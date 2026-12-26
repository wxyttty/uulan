//! Input injection through the compositor's own virtual devices: `zwp_virtual_keyboard_v1`
//! and `zwlr_virtual_pointer_v1` (niri, sway, Hyprland, ...). No kernel module or device
//! permissions needed; used in preference to `/dev/uinput` when both protocols are there.

use crate::input::keycode;
use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashSet;
use std::ffi::{c_char, c_void};
use std::io::Write;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::sync::Mutex;
use uulan_core::proto::ScrollKind;
use uulan_host_core::Input;
use wayland_client::globals::GlobalListContents;
use wayland_client::protocol::{wl_pointer, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};

mod vk_proto {
    use wayland_client;
    use wayland_client::protocol::*;
    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/virtual-keyboard-unstable-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocols/virtual-keyboard-unstable-v1.xml");
}

mod vp_proto {
    use wayland_client;
    use wayland_client::protocol::*;
    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/wlr-virtual-pointer-unstable-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocols/wlr-virtual-pointer-unstable-v1.xml");
}

use vk_proto::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use vk_proto::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;
use vp_proto::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
use vp_proto::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;

// xkbcommon (keymap generation)
#[repr(C)]
struct XkbRuleNames {
    rules: *const c_char,
    model: *const c_char,
    layout: *const c_char,
    variant: *const c_char,
    options: *const c_char,
}
extern "C" {
    fn xkb_context_new(flags: u32) -> *mut c_void;
    fn xkb_context_unref(ctx: *mut c_void);
    fn xkb_keymap_new_from_names(
        ctx: *mut c_void,
        names: *const XkbRuleNames,
        flags: u32,
    ) -> *mut c_void;
    fn xkb_keymap_get_as_string(keymap: *mut c_void, format: u32) -> *mut c_char;
    fn xkb_keymap_unref(keymap: *mut c_void);
}

/// The system's default XKB keymap as a string (XKB_KEYMAP_FORMAT_TEXT_V1), environment's
/// XKB_DEFAULT_* respected through the empty rule names.
fn default_keymap() -> Result<Vec<u8>> {
    unsafe {
        let ctx = xkb_context_new(0);
        if ctx.is_null() {
            bail!("xkb_context_new failed");
        }
        let names = XkbRuleNames {
            rules: std::ptr::null(),
            model: std::ptr::null(),
            layout: std::ptr::null(),
            variant: std::ptr::null(),
            options: std::ptr::null(),
        };
        let km = xkb_keymap_new_from_names(ctx, &names, 0);
        if km.is_null() {
            xkb_context_unref(ctx);
            bail!("xkb_keymap_new_from_names failed (no XKB keymap data installed?)");
        }
        let s = xkb_keymap_get_as_string(km, 1);
        xkb_keymap_unref(km);
        xkb_context_unref(ctx);
        if s.is_null() {
            bail!("xkb_keymap_get_as_string failed");
        }
        let cs = std::ffi::CStr::from_ptr(s);
        let mut v = cs.to_bytes().to_vec();
        v.push(0);
        libc::free(s as *mut c_void);
        Ok(v)
    }
}

struct VState;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for VState {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<wl_seat::WlSeat, ()> for VState {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<ZwpVirtualKeyboardManagerV1, ()> for VState {
    fn event(
        _: &mut Self,
        _: &ZwpVirtualKeyboardManagerV1,
        _: <ZwpVirtualKeyboardManagerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<ZwpVirtualKeyboardV1, ()> for VState {
    fn event(
        _: &mut Self,
        _: &ZwpVirtualKeyboardV1,
        _: <ZwpVirtualKeyboardV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<ZwlrVirtualPointerManagerV1, ()> for VState {
    fn event(
        _: &mut Self,
        _: &ZwlrVirtualPointerManagerV1,
        _: <ZwlrVirtualPointerManagerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<ZwlrVirtualPointerV1, ()> for VState {
    fn event(
        _: &mut Self,
        _: &ZwlrVirtualPointerV1,
        _: <ZwlrVirtualPointerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

struct State {
    keys: HashSet<u16>,
    buttons: u8,
}

struct Inner {
    conn: Connection,
    kb: ZwpVirtualKeyboardV1,
    ptr: ZwlrVirtualPointerV1,
    bounds: (i32, i32, u32, u32),
    scope: (i32, i32, u32, u32),
    state: State,
    _queue: EventQueue<VState>,
    _managers: (
        ZwpVirtualKeyboardManagerV1,
        ZwlrVirtualPointerManagerV1,
        wl_seat::WlSeat,
    ),
}

pub struct WaylandVirtualInput {
    inner: Mutex<Inner>,
}

fn now_ms() -> u32 {
    (uulan_core::net::now_us() / 1000) as u32
}

impl WaylandVirtualInput {
    pub fn new(
        bounds: (i32, i32, u32, u32),
        scope: (i32, i32, u32, u32),
    ) -> Result<WaylandVirtualInput> {
        let conn = Connection::connect_to_env().context("Wayland connection")?;
        let (globals, mut queue) = wayland_client::globals::registry_queue_init::<VState>(&conn)?;
        let qh = queue.handle();
        let names: Vec<String> = globals
            .contents()
            .clone_list()
            .iter()
            .map(|g| g.interface.clone())
            .collect();
        let has = |n: &str| names.iter().any(|x| x == n);
        if !has("zwp_virtual_keyboard_manager_v1") {
            bail!("compositor has no zwp_virtual_keyboard_manager_v1");
        }
        if !has("zwlr_virtual_pointer_manager_v1") {
            bail!("compositor has no zwlr_virtual_pointer_manager_v1");
        }
        let seat = globals
            .bind::<wl_seat::WlSeat, VState, ()>(&qh, 1..=9, ())
            .map_err(|e| anyhow!("wl_seat: {e}"))?;
        let kb_mgr = globals
            .bind::<ZwpVirtualKeyboardManagerV1, VState, ()>(&qh, 1..=1, ())
            .map_err(|e| anyhow!("virtual keyboard manager: {e}"))?;
        let ptr_mgr = globals
            .bind::<ZwlrVirtualPointerManagerV1, VState, ()>(&qh, 1..=2, ())
            .map_err(|e| anyhow!("virtual pointer manager: {e}"))?;
        for _ in 0..2 {
            queue.roundtrip(&mut VState)?;
        }
        let kb = kb_mgr.create_virtual_keyboard(&seat, &qh, ());
        let ptr = ptr_mgr.create_virtual_pointer(Some(&seat), &qh, ());
        let keymap = default_keymap()?;
        let fd = unsafe {
            libc::memfd_create(b"uulan-xkb\0".as_ptr() as *const c_char, libc::MFD_CLOEXEC)
        };
        if fd < 0 {
            bail!("memfd_create: {}", std::io::Error::last_os_error());
        }
        let fd: OwnedFd = unsafe { FromRawFd::from_raw_fd(fd) };
        {
            let mut f = std::fs::File::from(fd.try_clone()?);
            f.write_all(&keymap)?;
            f.flush()?;
        }
        kb.keymap(1, fd.as_fd(), keymap.len() as u32);
        conn.flush()?;
        drop(fd);
        // Give the compositor a moment to activate the new virtual devices before the first event.
        std::thread::sleep(std::time::Duration::from_millis(80));
        Ok(WaylandVirtualInput {
            inner: Mutex::new(Inner {
                conn,
                kb,
                ptr,
                bounds,
                scope,
                state: State {
                    keys: HashSet::new(),
                    buttons: 0,
                },
                _queue: queue,
                _managers: (kb_mgr, ptr_mgr, seat),
            }),
        })
    }
}

impl Inner {
    fn flush(&self) {
        let _ = self.conn.flush();
    }

    fn motion_abs(&self, x: u16, y: u16) {
        let (bx, by, bw, bh) = self.bounds;
        let (sx, sy, sw, sh) = self.scope;
        let lx = sx as f64 + (x as f64 / 65536.0) * sw as f64 - bx as f64;
        let ly = sy as f64 + (y as f64 / 65536.0) * sh as f64 - by as f64;
        let ex = (bw.max(2) - 1) as u32;
        let ey = (bh.max(2) - 1) as u32;
        let vx = (lx.round().max(0.0) as u32).min(ex);
        let vy = (ly.round().max(0.0) as u32).min(ey);
        self.ptr.motion_absolute(now_ms(), vx, vy, ex, ey);
    }

    fn frame(&self) {
        if self.ptr.version() >= 2 {
            self.ptr.frame();
        }
    }

    fn key_one(&self, sc: u16, down: bool) {
        if let Some(k) = keycode(sc) {
            self.kb.key(now_ms(), k as u32, if down { 1 } else { 0 });
        }
    }
}

impl Input for WaylandVirtualInput {
    fn key(&self, scancode: u16, down: bool, _repeat: bool) {
        let mut g = self.inner.lock().unwrap();
        if down {
            g.state.keys.insert(scancode);
        } else {
            g.state.keys.remove(&scancode);
        }
        g.key_one(scancode, down);
        g.flush();
    }

    fn button(&self, button: u8, down: bool, x: u16, y: u16, at_current: bool) {
        let code = match button {
            0 => 0x110, // BTN_LEFT
            1 => 0x111, // BTN_RIGHT
            2 => 0x112, // BTN_MIDDLE
            3 => 0x113, // BTN_SIDE
            4 => 0x114, // BTN_EXTRA
            _ => return,
        };
        let mut g = self.inner.lock().unwrap();
        if down {
            g.state.buttons |= 1 << button.min(7);
        } else {
            g.state.buttons &= !(1 << button.min(7));
        }
        if !at_current {
            g.motion_abs(x, y);
        }
        g.ptr.button(
            now_ms(),
            code,
            if down {
                wl_pointer::ButtonState::Pressed
            } else {
                wl_pointer::ButtonState::Released
            },
        );
        g.frame();
        g.flush();
    }

    fn scroll(&self, dx: i16, dy: i16, kind: ScrollKind) {
        if dx == 0 && dy == 0 {
            return;
        }
        let g = self.inner.lock().unwrap();
        // wl_pointer axis: positive vertical = down, positive horizontal = right; our dy > 0 is up.
        // One notch is 15 units (libinput's default scroll step) and is also sent discrete.
        let v = -(dy as f64 / 120.0) * 15.0;
        let h = (dx as f64 / 120.0) * 15.0;
        let src = match kind {
            ScrollKind::Wheel => wl_pointer::AxisSource::Wheel,
            _ => wl_pointer::AxisSource::Finger,
        };
        g.ptr.axis_source(src);
        if dy != 0 {
            g.ptr.axis(now_ms(), wl_pointer::Axis::VerticalScroll, v);
            if kind == ScrollKind::Wheel {
                g.ptr.axis_discrete(
                    now_ms(),
                    wl_pointer::Axis::VerticalScroll,
                    v,
                    -(dy / 120) as i32,
                );
            }
        }
        if dx != 0 {
            g.ptr.axis(now_ms(), wl_pointer::Axis::HorizontalScroll, h);
            if kind == ScrollKind::Wheel {
                g.ptr.axis_discrete(
                    now_ms(),
                    wl_pointer::Axis::HorizontalScroll,
                    h,
                    (dx / 120) as i32,
                );
            }
        }
        g.frame();
        g.flush();
    }

    fn mouse_move(&self, x: u16, y: u16) {
        let g = self.inner.lock().unwrap();
        g.motion_abs(x, y);
        g.frame();
        g.flush();
    }

    fn mouse_rel(&self, dx: i16, dy: i16) {
        if dx == 0 && dy == 0 {
            return;
        }
        let g = self.inner.lock().unwrap();
        g.ptr.motion(now_ms(), dx as f64, dy as f64);
        g.frame();
        g.flush();
    }

    fn release_all(&self) {
        let mut g = self.inner.lock().unwrap();
        let keys: Vec<u16> = g.state.keys.drain().collect();
        let buttons = std::mem::take(&mut g.state.buttons);
        for k in keys {
            g.key_one(k, false);
        }
        for b in 0..5u8 {
            if buttons & (1 << b) != 0 {
                let code = match b {
                    0 => 0x110,
                    1 => 0x111,
                    2 => 0x112,
                    3 => 0x113,
                    _ => 0x114,
                };
                g.ptr
                    .button(now_ms(), code, wl_pointer::ButtonState::Released);
            }
        }
        g.frame();
        g.flush();
    }

    fn paste(&self) {
        let g = self.inner.lock().unwrap();
        let held = g.state.keys.contains(&0x1D) || g.state.keys.contains(&0xE01D);
        if !held {
            g.key_one(0x1D, true);
        }
        g.key_one(0x2F, true);
        g.key_one(0x2F, false);
        if !held {
            g.key_one(0x1D, false);
        }
        g.flush();
    }
}
