//! Input injection for the Linux host: virtual devices through `/dev/uinput` (an absolute
//! pointer for the viewer's coordinates, a relative one for game mode, and a keyboard). Works
//! under any compositor, Wayland or X11, because the kernel delivers the events like a real
//! mouse and keyboard.
//!
//! The protocol sends PC Set-1 scancodes (`0xE0xx` extended); Linux evdev key codes match the
//! Set-1 codes for the main keyboard and need the table below for the extended keys.

use anyhow::{bail, Context, Result};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::sync::Mutex;
use std::time::Duration;
use uulan_core::proto::ScrollKind;
use uulan_host_core::Input;

// linux/input-event-codes.h
const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const SYN_REPORT: u16 = 0;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const REL_X: u16 = 0;
const REL_Y: u16 = 1;
const REL_HWHEEL: u16 = 6;
const REL_WHEEL: u16 = 8;
const REL_WHEEL_HI_RES: u16 = 0x0b;
const REL_HWHEEL_HI_RES: u16 = 0x0c;
const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const BTN_SIDE: u16 = 0x113;
const BTN_EXTRA: u16 = 0x114;

// linux/uinput.h ioctls (x86_64 / aarch64: _IOC encoding is the same)
const UI_DEV_CREATE: libc::c_ulong = 0x5501;
const UI_DEV_DESTROY: libc::c_ulong = 0x5502;
const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
const UI_SET_RELBIT: libc::c_ulong = 0x4004_5566;
const UI_SET_ABSBIT: libc::c_ulong = 0x4004_5567;
const ABS_CNT: usize = 64;
const UINPUT_MAX_NAME_SIZE: usize = 80;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Timeval {
    tv_sec: i64,
    tv_usec: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct InputEvent {
    time: Timeval,
    type_: u16,
    code: u16,
    value: i32,
}

fn ioctl(fd: &File, req: libc::c_ulong, arg: libc::c_ulong) -> Result<()> {
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), req as _, arg) };
    if r < 0 {
        bail!("ioctl 0x{req:x}: {}", std::io::Error::last_os_error());
    }
    Ok(())
}

struct Device {
    f: File,
    name: String,
}

impl Device {
    fn create(
        name: &str,
        vendor: u16,
        product: u16,
        setup: impl FnOnce(&File) -> Result<()>,
        absmax: [(u32, u32); 2],
    ) -> Result<Device> {
        let f = OpenOptions::new()
            .write(true)
            .open("/dev/uinput")
            .with_context(|| "打开 /dev/uinput 失败：需要 uinput 内核模块和当前用户的写权限（udev 的 uaccess 规则，或把用户加进 input 组）")?;
        ioctl(&f, UI_SET_EVBIT, EV_SYN as _)?;
        setup(&f)?;
        let mut dev = vec![0u8; UINPUT_MAX_NAME_SIZE + 8 + 4 + ABS_CNT * 4 * 4];
        let nb = name.as_bytes();
        let n = nb.len().min(UINPUT_MAX_NAME_SIZE - 1);
        dev[..n].copy_from_slice(&nb[..n]);
        // struct input_id { bustype, vendor, product, version }
        let id = 80;
        dev[id..id + 2].copy_from_slice(&0x03u16.to_le_bytes()); // BUS_USB
        dev[id + 2..id + 4].copy_from_slice(&vendor.to_le_bytes());
        dev[id + 4..id + 6].copy_from_slice(&product.to_le_bytes());
        dev[id + 6..id + 8].copy_from_slice(&1u16.to_le_bytes());
        // absmax[] at 92, absmin[] at 348
        let amax = 92;
        let amin = 92 + ABS_CNT * 4;
        for i in 0..2 {
            dev[amax + i * 4..amax + i * 4 + 4].copy_from_slice(&absmax[i].1.to_le_bytes());
            dev[amin + i * 4..amin + i * 4 + 4].copy_from_slice(&absmax[i].0.to_le_bytes());
        }
        (&f).write_all(&dev).context("writing uinput_user_dev")?;
        ioctl(&f, UI_DEV_CREATE, 0)?;
        Ok(Device {
            f,
            name: name.to_string(),
        })
    }

    fn emit(&self, type_: u16, code: u16, value: i32) {
        let ev = InputEvent {
            time: Timeval::default(),
            type_,
            code,
            value,
        };
        let bytes = unsafe {
            std::slice::from_raw_parts(
                &ev as *const InputEvent as *const u8,
                std::mem::size_of::<InputEvent>(),
            )
        };
        let _ = (&self.f).write_all(bytes);
    }

    fn syn(&self) {
        self.emit(EV_SYN, SYN_REPORT, 0);
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        let _ = unsafe { libc::ioctl(self.f.as_raw_fd(), UI_DEV_DESTROY as _, 0) };
        let _ = &self.name;
    }
}

/// Set-1 scancode -> Linux evdev key code.
pub fn keycode(sc: u16) -> Option<u16> {
    Some(match sc {
        // main block: identical numbering
        0x0001..=0x0058 => sc,
        0xE036 => 0x36,
        // extended keys (0xE0 prefixed)
        0xE010 => 165, // previous track
        0xE019 => 163, // next track
        0xE01C => 96,  // KP Enter
        0xE01D => 97,  // Right Ctrl
        0xE020 => 113, // Mute
        0xE022 => 164, // Play/Pause
        0xE024 => 166, // Stop
        0xE02E => 114, // Volume Down
        0xE030 => 115, // Volume Up
        0xE032 => 172, // Browser Home
        0xE035 => 98,  // KP /
        0xE037 => 99,  // Print Screen
        0xE038 => 100, // Right Alt
        0xE046 => 119, // Pause
        0xE047 => 102, // Home
        0xE048 => 103, // Up
        0xE049 => 104, // Page Up
        0xE04B => 105, // Left
        0xE04D => 106, // Right
        0xE04F => 107, // End
        0xE050 => 108, // Down
        0xE051 => 109, // Page Down
        0xE052 => 110, // Insert
        0xE053 => 111, // Delete
        0xE05B => 125, // Left Meta (Win/Super)
        0xE05C => 126, // Right Meta
        0xE05D => 127, // Menu / Compose
        _ => return None,
    })
}

struct State {
    keys: HashSet<u16>,
    buttons: u8,
    /// Leftover 1/120 notch units not yet emitted as REL_WHEEL (whole notches).
    rem: (i32, i32),
}

pub struct Uinput {
    kb: Device,
    abs: Device,
    rel: Device,
    /// ABS range (max) of the virtual desktop.
    abs_max: (u32, u32),
    /// Desktop logical origin the ABS coordinates are relative to.
    origin: (i32, i32),
    /// The captured display's logical rectangle.
    scope: (i32, i32, u32, u32),
    state: Mutex<State>,
}

impl Uinput {
    /// `bounds`: the logical desktop bounding box; `scope`: the streamed display's rectangle in it.
    pub fn new(bounds: (i32, i32, u32, u32), scope: (i32, i32, u32, u32)) -> Result<Uinput> {
        let (bx, by, bw, bh) = bounds;
        let (sx, sy, sw, sh) = scope;
        if bw == 0 || bh == 0 || sw == 0 || sh == 0 {
            bail!("invalid display geometry");
        }
        let kb = Device::create(
            "uulan virtual keyboard",
            0x55aa,
            0x0001,
            |f| {
                for k in 0u16..=255 {
                    ioctl(f, UI_SET_KEYBIT, k as _)?;
                }
                Ok(())
            },
            [(0, 0), (0, 0)],
        )?;
        let max_x = bw.max(2) - 1;
        let max_y = bh.max(2) - 1;
        let abs = Device::create(
            "uulan virtual pointer",
            0x55aa,
            0x0002,
            |f| {
                for c in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA] {
                    ioctl(f, UI_SET_KEYBIT, c as _)?;
                }
                ioctl(f, UI_SET_ABSBIT, ABS_X as _)?;
                ioctl(f, UI_SET_ABSBIT, ABS_Y as _)?;
                for c in [REL_WHEEL, REL_HWHEEL, REL_WHEEL_HI_RES, REL_HWHEEL_HI_RES] {
                    ioctl(f, UI_SET_RELBIT, c as _)?;
                }
                Ok(())
            },
            [(0, max_x), (0, max_y)],
        )?;
        let rel = Device::create(
            "uulan virtual relative pointer",
            0x55aa,
            0x0003,
            |f| {
                ioctl(f, UI_SET_RELBIT, REL_X as _)?;
                ioctl(f, UI_SET_RELBIT, REL_Y as _)?;
                Ok(())
            },
            [(0, 0), (0, 0)],
        )?;
        // Let the compositor notice the new devices before the first event.
        std::thread::sleep(Duration::from_millis(150));
        let u = Uinput {
            kb,
            abs,
            rel,
            abs_max: (max_x, max_y),
            origin: (bx, by),
            scope: (sx, sy, sw, sh),
            state: Mutex::new(State {
                keys: HashSet::new(),
                buttons: 0,
                rem: (0, 0),
            }),
        };
        let _ = (&u.rel, &u.kb);
        Ok(u)
    }

    /// Stream coordinates (0..65535) -> the absolute pointer's value.
    fn abs_point(&self, x: u16, y: u16) -> (i32, i32) {
        let (sx, sy, sw, sh) = self.scope;
        let lx = sx as f64 + (x as f64 / 65536.0) * sw as f64;
        let ly = sy as f64 + (y as f64 / 65536.0) * sh as f64;
        let vx = (lx - self.origin.0 as f64).round() as i32;
        let vy = (ly - self.origin.1 as f64).round() as i32;
        (
            vx.clamp(0, self.abs_max.0 as i32),
            vy.clamp(0, self.abs_max.1 as i32),
        )
    }

    fn move_abs(&self, x: u16, y: u16) {
        let (vx, vy) = self.abs_point(x, y);
        self.abs.emit(EV_ABS, ABS_X, vx);
        self.abs.emit(EV_ABS, ABS_Y, vy);
        self.abs.syn();
    }

    fn key_one(&self, sc: u16, down: bool) {
        if let Some(k) = keycode(sc) {
            self.kb.emit(EV_KEY, k, if down { 1 } else { 0 });
            self.kb.syn();
        }
    }
}

impl Input for Uinput {
    fn key(&self, scancode: u16, down: bool, _repeat: bool) {
        let mut st = self.state.lock().unwrap();
        if down {
            st.keys.insert(scancode);
        } else {
            st.keys.remove(&scancode);
        }
        drop(st);
        self.key_one(scancode, down);
    }

    fn button(&self, button: u8, down: bool, x: u16, y: u16, at_current: bool) {
        let code = match button {
            0 => BTN_LEFT,
            1 => BTN_RIGHT,
            2 => BTN_MIDDLE,
            3 => BTN_SIDE,
            4 => BTN_EXTRA,
            _ => return,
        };
        if down {
            self.state.lock().unwrap().buttons |= 1 << button.min(7);
        } else {
            self.state.lock().unwrap().buttons &= !(1 << button.min(7));
        }
        if !at_current {
            self.move_abs(x, y);
        }
        self.abs.emit(EV_KEY, code, if down { 1 } else { 0 });
        self.abs.syn();
    }

    fn scroll(&self, dx: i16, dy: i16, kind: ScrollKind) {
        let mut st = self.state.lock().unwrap();
        let mut whole = (0i32, 0i32);
        let (hi_x, hi_y) = (dx as i32, dy as i32);
        if kind == ScrollKind::Wheel {
            whole = (hi_x / 120, hi_y / 120);
        } else {
            st.rem.0 += hi_x;
            st.rem.1 += hi_y;
            whole.0 = st.rem.0 / 120;
            whole.1 = st.rem.1 / 120;
            st.rem.0 -= whole.0 * 120;
            st.rem.1 -= whole.1 * 120;
        }
        drop(st);
        if hi_y != 0 {
            self.abs.emit(EV_REL, REL_WHEEL_HI_RES, hi_y);
        }
        if hi_x != 0 {
            self.abs.emit(EV_REL, REL_HWHEEL_HI_RES, hi_x);
        }
        if whole.1 != 0 {
            self.abs.emit(EV_REL, REL_WHEEL, whole.1);
        }
        if whole.0 != 0 {
            self.abs.emit(EV_REL, REL_HWHEEL, whole.0);
        }
        if hi_x != 0 || hi_y != 0 {
            self.abs.syn();
        }
    }

    fn mouse_move(&self, x: u16, y: u16) {
        self.move_abs(x, y);
    }

    fn mouse_rel(&self, dx: i16, dy: i16) {
        if dx != 0 {
            self.rel.emit(EV_REL, REL_X, dx as i32);
        }
        if dy != 0 {
            self.rel.emit(EV_REL, REL_Y, dy as i32);
        }
        if dx != 0 || dy != 0 {
            self.rel.syn();
        }
    }

    fn release_all(&self) {
        let mut st = self.state.lock().unwrap();
        let keys: Vec<u16> = st.keys.drain().collect();
        let buttons = std::mem::take(&mut st.buttons);
        drop(st);
        for k in keys {
            self.key_one(k, false);
        }
        for b in 0..5u8 {
            if buttons & (1 << b) != 0 {
                let code = match b {
                    0 => BTN_LEFT,
                    1 => BTN_RIGHT,
                    2 => BTN_MIDDLE,
                    3 => BTN_SIDE,
                    _ => BTN_EXTRA,
                };
                self.abs.emit(EV_KEY, code, 0);
            }
        }
        self.abs.syn();
    }

    fn paste(&self) {
        let held = {
            let st = self.state.lock().unwrap();
            st.keys.contains(&0x1D) || st.keys.contains(&0xE01D)
        };
        if !held {
            self.key_one(0x1D, true);
        }
        self.key_one(0x2F, true);
        self.key_one(0x2F, false);
        if !held {
            self.key_one(0x1D, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scancode_map() {
        assert_eq!(keycode(0x1E), Some(30)); // A
        assert_eq!(keycode(0x1C), Some(28)); // Enter
        assert_eq!(keycode(0xE048), Some(103)); // Up
        assert_eq!(keycode(0xE05B), Some(125)); // Left Meta
        assert_eq!(keycode(0xE036), Some(54)); // right Shift (old viewers)
        assert_eq!(keycode(0xE000), None);
    }
}
