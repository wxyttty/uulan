//! Host-side cursor shapes through the Wayland ext-image-copy-capture cursor session (niri,
//! sway, Hyprland with the protocol): the viewer gets the pointer image and hotspot so it can
//! draw the real cursor locally when `cursor_in_video` is off. Cursor buffers are tiny; frames
//! are only requested when the compositor reports the cursor entered/left/moved or on a slow
//! poll.

use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashMap;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};
use uulan_core::proto::T_CURSOR_SHAPE;
use uulan_host_core::SessionLink;
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{
    wl_buffer, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1, ext_output_image_capture_source_manager_v1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_cursor_session_v1, ext_image_copy_capture_frame_v1,
    ext_image_copy_capture_manager_v1, ext_image_copy_capture_session_v1,
};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};

pub struct CursorShapes {
    stop: Arc<AtomicBool>,
    scale: Arc<AtomicU32>,
}

impl CursorShapes {
    pub fn start(connector: String, link: Arc<SessionLink>) -> Result<CursorShapes> {
        let stop = Arc::new(AtomicBool::new(false));
        let scale = Arc::new(AtomicU32::new(1.0f32.to_bits()));
        let stop2 = stop.clone();
        let scale2 = scale.clone();
        std::thread::Builder::new()
            .name("uulan-cursor".into())
            .spawn(move || {
                if let Err(e) = run(&connector, link, &stop2, scale2) {
                    uulan_host_core::log(format!("cursor shapes: {e:#}"));
                }
            })
            .context("spawn cursor thread")?;
        Ok(CursorShapes { stop, scale })
    }
}

impl uulan_host_core::Cursor for CursorShapes {
    fn set_scale(&self, scale: f32) {
        if scale.is_finite() && scale > 0.0 {
            self.scale.store(scale.to_bits(), Relaxed);
        }
    }
    fn stop(&self) {
        self.stop.store(true, Relaxed);
    }
}

impl Drop for CursorShapes {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
    }
}

#[derive(Default)]
struct OutInfo {
    name: String,
    output: Option<wl_output::WlOutput>,
}

struct CursorBuf {
    buffer: wl_buffer::WlBuffer,
    _pool: wl_shm_pool::WlShmPool,
    _fd: OwnedFd,
    ptr: usize,
    len: usize,
    w: u32,
    h: u32,
}

impl CursorBuf {
    fn new(shm: &wl_shm::WlShm, qh: &QueueHandle<State>, w: u32, h: u32) -> Result<CursorBuf> {
        if w == 0 || h == 0 || w > 4096 || h > 4096 {
            bail!("bad cursor size {w}x{h}");
        }
        let stride = w
            .checked_mul(4)
            .ok_or_else(|| anyhow!("cursor size overflow"))?;
        let len = (stride as usize)
            .checked_mul(h as usize)
            .ok_or_else(|| anyhow!("cursor buffer overflow"))?;
        let fd = unsafe {
            libc::memfd_create(
                b"uulan-cursor\0".as_ptr() as *const libc::c_char,
                libc::MFD_CLOEXEC,
            )
        };
        if fd < 0 {
            bail!("memfd_create: {}", std::io::Error::last_os_error());
        }
        let fd: OwnedFd = unsafe { FromRawFd::from_raw_fd(fd) };
        if unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) } < 0 {
            bail!("ftruncate: {}", std::io::Error::last_os_error());
        }
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            bail!("mmap: {}", std::io::Error::last_os_error());
        }
        let pool = shm.create_pool(fd.as_fd(), len as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            w as i32,
            h as i32,
            stride as i32,
            wl_shm::Format::Argb8888,
            qh,
            (),
        );
        Ok(CursorBuf {
            buffer,
            _pool: pool,
            _fd: fd,
            ptr: ptr as usize,
            len,
            w,
            h,
        })
    }
}

impl Drop for CursorBuf {
    fn drop(&mut self) {
        self.buffer.destroy();
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.len);
        }
    }
}

struct LiveFrame {
    _frame: ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1,
    buf: CursorBuf,
}

struct State {
    outs: HashMap<usize, OutInfo>,
    next_out: usize,
    shm: Option<wl_shm::WlShm>,
    link: Arc<SessionLink>,
    capture_session: Option<ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1>,
    size: Option<(u32, u32)>,
    shm_format_ok: bool,
    entered: bool,
    hotspot: (u16, u16),
    frame: Option<LiveFrame>,
    last_pixels: Option<(u32, u32, Vec<u8>)>,
    shape_id: u32,
    announced: bool,
    last_capture: Instant,
    scale: Arc<AtomicU32>,
}

impl State {
    fn new(link: Arc<SessionLink>, scale: Arc<AtomicU32>) -> State {
        State {
            outs: HashMap::new(),
            next_out: 0,
            shm: None,
            link,
            capture_session: None,
            size: None,
            shm_format_ok: false,
            entered: false,
            hotspot: (0, 0),
            frame: None,
            last_pixels: None,
            shape_id: 0,
            announced: false,
            last_capture: Instant::now() - Duration::from_secs(1),
            scale,
        }
    }

    fn maybe_capture(&mut self, qh: &QueueHandle<State>, force: bool) {
        if !self.entered || self.frame.is_some() {
            return;
        }
        if !force && self.last_capture.elapsed() < Duration::from_millis(250) {
            return;
        }
        let (Some(shm), Some(session), Some((w, h))) =
            (self.shm.as_ref(), self.capture_session.as_ref(), self.size)
        else {
            return;
        };
        if !self.shm_format_ok {
            return;
        }
        let buf = match CursorBuf::new(shm, qh, w, h) {
            Ok(b) => b,
            Err(e) => {
                uulan_host_core::log(format!("cursor buffer: {e:#}"));
                return;
            }
        };
        let frame = session.create_frame(qh, ());
        frame.attach_buffer(&buf.buffer);
        frame.damage_buffer(0, 0, w as i32, h as i32);
        frame.capture();
        self.frame = Some(LiveFrame { _frame: frame, buf });
        self.last_capture = Instant::now();
    }

    fn send_shape(&mut self, w: u32, h: u32, pixels: &[u8]) {
        let scale = f32::from_bits(self.scale.load(Relaxed)).clamp(0.05, 8.0);
        let (dw, dh) = if (scale - 1.0).abs() > 0.01 {
            (
                ((w as f32 * scale).round() as u32).max(1),
                ((h as f32 * scale).round() as u32).max(1),
            )
        } else {
            (w, h)
        };
        let scaled: Vec<u8> = if (dw, dh) == (w, h) || w == 0 || h == 0 {
            pixels.to_vec()
        } else {
            let mut out = vec![0u8; dw as usize * dh as usize * 4];
            for y in 0..dh {
                let sy = (y * h / dh).min(h - 1) as usize;
                for x in 0..dw {
                    let sx = (x * w / dw).min(w - 1) as usize;
                    let si = (sy * w as usize + sx) * 4;
                    let di = (y as usize * dw as usize + x as usize) * 4;
                    out[di..di + 4].copy_from_slice(&pixels[si..si + 4]);
                }
            }
            out
        };
        let hot_x = (self.hotspot.0 as f32 * scale).round().max(0.0) as u16;
        let hot_y = (self.hotspot.1 as f32 * scale).round().max(0.0) as u16;
        let same = self.last_pixels.as_ref().is_some_and(|(lw, lh, lp)| {
            *lw == dw && *lh == dh && lp.as_slice() == scaled.as_slice()
        });
        if same {
            return;
        }
        self.shape_id = self.shape_id.wrapping_add(1).max(1);
        let mut p = Vec::with_capacity(16 + scaled.len());
        p.extend_from_slice(&self.shape_id.to_le_bytes());
        p.extend_from_slice(&hot_x.to_le_bytes());
        p.extend_from_slice(&hot_y.to_le_bytes());
        p.extend_from_slice(&(dw as u16).to_le_bytes());
        p.extend_from_slice(&(dh as u16).to_le_bytes());
        p.extend_from_slice(&scaled);
        self.link.send(T_CURSOR_SHAPE, &p);
        if !self.announced {
            self.announced = true;
            uulan_host_core::log(format!(
                "cursor shape {}x{} (source {w}x{h}) hotspot {hot_x},{hot_y}",
                dw, dh
            ));
        }
        self.last_pixels = Some((dw, dh, scaled));
    }
}

fn run(
    connector: &str,
    link: Arc<SessionLink>,
    stop: &AtomicBool,
    scale: Arc<AtomicU32>,
) -> Result<()> {
    let conn = Connection::connect_to_env()
        .context("连接 Wayland 显示服务失败（需要 WAYLAND_DISPLAY）")?;
    let (globals, mut queue): (_, EventQueue<State>) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let mut state = State::new(link, scale);
    state.shm = globals
        .bind::<wl_shm::WlShm, State, ()>(&qh, 1..=1, ())
        .ok();
    let xdg_mgr = globals
        .bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, State, ()>(&qh, 1..=3, ())
        .ok();
    for g in globals.contents().clone_list() {
        if g.interface == "wl_output" {
            let k = state.next_out;
            state.next_out += 1;
            state.outs.insert(k, OutInfo::default());
            let out = globals
                .registry()
                .bind::<wl_output::WlOutput, usize, State>(g.name, g.version.min(4), &qh, k);
            state.outs.get_mut(&k).unwrap().output = Some(out.clone());
            if let Some(m) = &xdg_mgr {
                m.get_xdg_output(&out, &qh, k);
            }
        }
    }
    for _ in 0..4 {
        queue.roundtrip(&mut state)?;
    }
    let key = state
        .outs
        .iter()
        .find(|(_, o)| o.name == connector || o.name.ends_with(connector))
        .map(|(k, _)| *k)
        .ok_or_else(|| {
            anyhow!(
                "cursor: output {connector} not found among {:?}",
                state.outs.values().map(|o| &o.name).collect::<Vec<_>>()
            )
        })?;
    let output = state.outs[&key]
        .output
        .clone()
        .ok_or_else(|| anyhow!("cursor: output object missing"))?;
    let source_mgr = globals
        .bind::<ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1, State, ()>(&qh, 1..=1, ())
        .map_err(|e| anyhow!("cursor: ext-output-image-capture-source unsupported: {e}"))?;
    let capture_mgr = globals
        .bind::<ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1, State, ()>(
            &qh,
            1..=1,
            (),
        )
        .map_err(|e| anyhow!("cursor: ext-image-copy-capture unsupported: {e}"))?;
    let seat = globals
        .contents()
        .clone_list()
        .into_iter()
        .find(|g| g.interface == "wl_seat")
        .ok_or_else(|| anyhow!("cursor: no wl_seat"))?;
    let seat = globals.registry().bind::<wl_seat::WlSeat, (), State>(
        seat.name,
        seat.version.min(9),
        &qh,
        (),
    );
    let pointer = seat.get_pointer(&qh, ());
    let source = source_mgr.create_source(&output, &qh, ());
    let cursor_session = capture_mgr.create_pointer_cursor_session(&source, &pointer, &qh, ());

    while !stop.load(Relaxed) {
        conn.flush()?;
        if let Some(guard) = queue.prepare_read() {
            let fd = guard.connection_fd().as_raw_fd();
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let r = unsafe { libc::poll(&mut pfd, 1, 80) };
            if r < 0 {
                bail!("cursor poll: {}", std::io::Error::last_os_error());
            }
            if r > 0 {
                guard.read()?;
            }
        }
        queue.dispatch_pending(&mut state)?;
        state.maybe_capture(&qh, false);
    }
    let _ = cursor_session;
    Ok(())
}

// ---- Dispatch impls ----

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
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

impl Dispatch<wl_output::WlOutput, usize> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        data: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            if let Some(o) = state.outs.get_mut(data) {
                o.name = name;
            }
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, usize> for State {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        data: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_output_v1::Event::Name { name } = event {
            if let Some(o) = state.outs.get_mut(data) {
                o.name = name;
            }
        }
    }
}

impl Dispatch<zxdg_output_manager_v1::ZxdgOutputManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &zxdg_output_manager_v1::ZxdgOutputManagerV1,
        _: <zxdg_output_manager_v1::ZxdgOutputManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm::WlShm, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_shm::WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: <wl_shm_pool::WlShmPool as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        _: <wl_buffer::WlBuffer as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: <wl_seat::WlSeat as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_pointer::WlPointer,
        _: <wl_pointer::WlPointer as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1, ()>
    for State
{
    fn event(
        _: &mut Self,
        _: &ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
        _: <ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_image_capture_source_v1::ExtImageCaptureSourceV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ext_image_capture_source_v1::ExtImageCaptureSourceV1,
        _: <ext_image_capture_source_v1::ExtImageCaptureSourceV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1,
        _: <ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_image_copy_capture_cursor_session_v1::ExtImageCopyCaptureCursorSessionV1, ()>
    for State
{
    fn event(
        state: &mut Self,
        session: &ext_image_copy_capture_cursor_session_v1::ExtImageCopyCaptureCursorSessionV1,
        event: ext_image_copy_capture_cursor_session_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_cursor_session_v1::Event::*;
        match event {
            Enter => {
                state.entered = true;
                if state.capture_session.is_none() {
                    state.capture_session = Some(session.get_capture_session(qh, ()));
                } else {
                    state.maybe_capture(qh, true);
                }
            }
            Leave => {
                state.entered = false;
                if let Some(f) = state.frame.take() {
                    f._frame.destroy();
                }
            }
            Position { x, y } => {
                let _ = (x, y);
                state.maybe_capture(qh, false);
            }
            Hotspot { x, y } => {
                state.hotspot = (x.max(0) as u16, y.max(0) as u16);
                state.maybe_capture(qh, true);
            }
            _ => {}
        }
    }
}

impl Dispatch<ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event::*;
        match event {
            BufferSize { width, height } => state.size = Some((width, height)),
            ShmFormat { format } => {
                if matches!(
                    format,
                    wayland_client::WEnum::Value(wl_shm::Format::Argb8888)
                ) {
                    state.shm_format_ok = true;
                }
            }
            Done => state.maybe_capture(qh, true),
            Stopped => {
                state.entered = false;
                state.capture_session = None;
            }
            _ => {}
        }
    }
}

impl Dispatch<ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_frame_v1::Event::*;
        match event {
            Ready => {
                if let Some(f) = state.frame.take() {
                    let (w, h) = (f.buf.w, f.buf.h);
                    let pixels =
                        unsafe { std::slice::from_raw_parts(f.buf.ptr as *const u8, f.buf.len) }
                            .to_vec();
                    f._frame.destroy();
                    state.send_shape(w, h, &pixels);
                }
                state.maybe_capture(qh, false);
            }
            Failed { reason } => {
                if let Some(f) = state.frame.take() {
                    f._frame.destroy();
                }
                uulan_host_core::log(format!("cursor frame failed: {:?}", reason));
            }
            _ => {}
        }
    }
}
