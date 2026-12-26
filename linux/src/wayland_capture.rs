//! Screen capture for the Linux host: the Wayland `wlr-screencopy` protocol (v3, with the cursor
//! composited into the frame), which niri, sway, Hyprland and other compositors implement.
//!
//! Outputs are listed through `wl_output` + `xdg-output` so that a display's connector name,
//! physical resolution and place in the logical desktop are known; the latter is what absolute
//! pointer injection needs.

use anyhow::{anyhow, bail, Context, Result};
use std::collections::{HashMap, HashSet};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};
use uulan_core::proto::DisplayInfo;
use wayland_client::globals::GlobalListContents;
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1,
};

/// One output as the rest of the host sees it.
#[derive(Clone, Debug)]
pub struct Output {
    pub info: DisplayInfo,
    /// Connector name (e.g. "DP-3").
    pub connector: String,
    /// Logical position and size in the compositor's coordinate space.
    pub logical: (i32, i32, u32, u32),
    pub scale: f64,
    pub refresh_mhz: u32,
}

#[derive(Clone, Debug, Default)]
struct OutState {
    name: String,
    desc: String,
    w: u32,
    h: u32,
    refresh: u32,
    scale_int: i32,
    transform: Option<wl_output::Transform>,
    logical: Option<(i32, i32, u32, u32)>,
    logical_scale: f64,
}

struct State {
    outs: HashMap<usize, OutState>,
    /// Screencopy frame events, by the capture's key.
    frames: HashMap<usize, FrameEvent>,
    next: usize,
}

impl State {
    fn new() -> Self {
        State {
            outs: HashMap::new(),
            frames: HashMap::new(),
            next: 0,
        }
    }
    fn key(&mut self) -> usize {
        self.next += 1;
        self.next
    }
    fn out(&mut self, k: usize) -> &mut OutState {
        self.outs.entry(k).or_default()
    }
    fn list(&self) -> Vec<Output> {
        let mut v: Vec<(
            String,
            i32,
            i32,
            u32,
            u32,
            u32,
            u32,
            u32,
            f64,
            Option<wl_output::Transform>,
        )> = self
            .outs
            .values()
            .filter(|o| o.w > 0 && o.h > 0 && o.logical.is_some() && !o.name.is_empty())
            .map(|o| {
                let (lx, ly, lw, lh) = o.logical.unwrap();
                let scale = if o.logical_scale > 0.0 {
                    o.logical_scale
                } else if o.scale_int > 0 {
                    o.scale_int as f64
                } else {
                    1.0
                };
                (
                    o.name.clone(),
                    lx,
                    ly,
                    lw,
                    lh,
                    o.w,
                    o.h,
                    o.refresh,
                    scale,
                    o.transform,
                )
            })
            .collect();
        // Several wl_output globals can describe the same connector (compositors duplicate them
        // for older clients): keep one of each name.
        let mut seen = HashSet::new();
        v.retain(|t| seen.insert(t.0.clone()));
        v.sort_by(|a, b| (a.2, a.1, &a.0).cmp(&(b.2, b.1, &b.0)));
        let origin = v
            .iter()
            .position(|t| t.1 <= 0 && t.2 <= 0 && t.1 + t.3 as i32 > 0 && t.2 + t.4 as i32 > 0)
            .unwrap_or(0);
        v.iter()
            .enumerate()
            .map(|(i, t)| {
                let rotated = matches!(
                    t.9,
                    Some(wl_output::Transform::_90)
                        | Some(wl_output::Transform::_270)
                        | Some(wl_output::Transform::Flipped90)
                        | Some(wl_output::Transform::Flipped270)
                );
                let (w, h) = if rotated { (t.6, t.5) } else { (t.5, t.6) };
                Output {
                    info: DisplayInfo {
                        id: i as u32 + 1,
                        width: w as u16,
                        height: h as u16,
                        main: i == origin,
                        name: t.0.clone(),
                    },
                    connector: t.0.clone(),
                    logical: (t.1, t.2, t.3, t.4),
                    scale: t.8,
                    refresh_mhz: t.7,
                }
            })
            .collect()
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
        let o = state.out(*data);
        match event {
            wl_output::Event::Name { name } => o.name = name,
            wl_output::Event::Description { description } => o.desc = description,
            wl_output::Event::Mode {
                flags,
                width,
                height,
                refresh,
            } => {
                let f: u32 = flags.into();
                if f & 1 != 0 || (o.w == 0 && f & 2 != 0) {
                    o.w = width as u32;
                    o.h = height as u32;
                    o.refresh = refresh as u32;
                }
            }
            wl_output::Event::Scale { factor } => o.scale_int = factor,
            wl_output::Event::Geometry { transform, .. } => {
                if let WEnum::Value(t) = transform {
                    o.transform = Some(t);
                }
            }
            _ => {}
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
        let o = state.out(*data);
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                let (_, _, w, h) = o.logical.unwrap_or((0, 0, 0, 0));
                o.logical = Some((x, y, w, h));
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                let (x, y, _, _) = o.logical.unwrap_or((0, 0, 0, 0));
                o.logical = Some((x, y, width as u32, height as u32));
                if width > 0 && o.w > 0 {
                    o.logical_scale = o.w as f64 / width as f64;
                }
            }
            zxdg_output_v1::Event::Name { name } => {
                if o.name.is_empty() {
                    o.name = name;
                }
            }
            zxdg_output_v1::Event::Description { description } => {
                if o.desc.is_empty() {
                    o.desc = description;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_manager_v1::ZxdgOutputManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &zxdg_output_manager_v1::ZxdgOutputManagerV1,
        _: <zxdg_output_manager_v1::ZxdgOutputManagerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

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

impl Dispatch<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
        _: <zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1 as wayland_client::Proxy>::Event,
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
        _: <wl_shm::WlShm as wayland_client::Proxy>::Event,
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
        _: <wl_shm_pool::WlShmPool as wayland_client::Proxy>::Event,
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
        _: <wl_buffer::WlBuffer as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[derive(Default)]
struct FrameEvent {
    buffer: Option<(u32, u32, u32, u32)>,
    buffer_done: bool,
    flags: u32,
    ready: Option<(u64, u32)>,
    failed: bool,
}

impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, usize> for State {
    fn event(
        state: &mut Self,
        _: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        data: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let f = state.frames.entry(*data).or_default();
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                f.buffer = Some((format.into(), width, height, stride));
            }
            zwlr_screencopy_frame_v1::Event::BufferDone => f.buffer_done = true,
            zwlr_screencopy_frame_v1::Event::Flags { flags } => f.flags = flags.into(),
            zwlr_screencopy_frame_v1::Event::Ready {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                let secs = ((tv_sec_hi as u64) << 32) | tv_sec_lo as u64;
                f.ready = Some((secs, tv_nsec));
            }
            zwlr_screencopy_frame_v1::Event::Failed => f.failed = true,
            _ => {}
        }
    }
}

struct ShmBuf {
    buffer: wl_buffer::WlBuffer,
    pool: wl_shm_pool::WlShmPool,
    fd: OwnedFd,
    ptr: *mut u8,
    len: usize,
    w: u32,
    h: u32,
    stride: u32,
}

fn checked_shm_len(w: u32, h: u32, stride: u32) -> Result<usize> {
    if w == 0 || h == 0 {
        bail!("bad shm buffer size {w}x{h}");
    }
    let min_stride = w
        .checked_mul(4)
        .ok_or_else(|| anyhow!("shm width overflow: {w}"))?;
    if stride < min_stride {
        bail!("shm stride {stride} is smaller than width {w} x 4 ({min_stride})");
    }
    let len = (stride as usize)
        .checked_mul(h as usize)
        .ok_or_else(|| anyhow!("shm buffer size overflow: {w}x{h} stride {stride}"))?;
    if len > isize::MAX as usize {
        bail!("shm buffer too large: {len} bytes");
    }
    Ok(len)
}

impl ShmBuf {
    fn new(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<State>,
        w: u32,
        h: u32,
        stride: u32,
    ) -> Result<ShmBuf> {
        let len = checked_shm_len(w, h, stride)?;
        let name = b"uulan-shm\0";
        let fd =
            unsafe { libc::memfd_create(name.as_ptr() as *const libc::c_char, libc::MFD_CLOEXEC) };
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
            wl_shm::Format::Xrgb8888,
            qh,
            (),
        );
        Ok(ShmBuf {
            buffer,
            pool,
            fd,
            ptr: ptr as *mut u8,
            len,
            w,
            h,
            stride,
        })
    }
}

impl Drop for ShmBuf {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.len);
        }
        let _ = self.fd.as_raw_fd();
    }
}

/// Lists the outputs of the running Wayland compositor.
pub fn list_outputs() -> Result<Vec<Output>> {
    let conn = Connection::connect_to_env()
        .context("连接 Wayland 显示服务失败（需要 WAYLAND_DISPLAY）")?;
    let (globals, mut queue) = wayland_client::globals::registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let mut state = State::new();
    let manager = globals
        .bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, State, ()>(&qh, 1..=3, ())
        .ok();
    for g in globals.contents().clone_list() {
        if g.interface == "wl_output" {
            let k = state.key();
            state.outs.insert(k, OutState::default());
            let out = globals
                .registry()
                .bind::<wl_output::WlOutput, usize, State>(g.name, g.version.min(4), &qh, k);
            if let Some(m) = &manager {
                m.get_xdg_output(&out, &qh, k);
            }
        }
    }
    for _ in 0..4 {
        queue.roundtrip(&mut state)?;
    }
    for o in state.outs.values_mut() {
        if o.logical.is_none() && o.w > 0 {
            let s = if o.scale_int > 0 {
                o.scale_int as f64
            } else {
                1.0
            };
            let (lw, lh) = (
                (o.w as f64 / s).round() as u32,
                (o.h as f64 / s).round() as u32,
            );
            o.logical = Some((0, 0, lw, lh));
            o.logical_scale = s;
        }
        if o.name.is_empty() {
            o.name = format!("output-{}", o.w);
        }
    }
    Ok(state.list())
}

/// The desktop bounding box in logical coordinates (for absolute pointer injection).
pub fn logical_bounds(outs: &[Output]) -> Option<(i32, i32, u32, u32)> {
    let mut it = outs.iter().filter(|o| o.logical.2 > 0 && o.logical.3 > 0);
    let first = it.next()?;
    let (mut x0, mut y0) = (first.logical.0, first.logical.1);
    let (mut x1, mut y1) = (x0 + first.logical.2 as i32, y0 + first.logical.3 as i32);
    for o in it {
        x0 = x0.min(o.logical.0);
        y0 = y0.min(o.logical.1);
        x1 = x1.max(o.logical.0 + o.logical.2 as i32);
        y1 = y1.max(o.logical.1 + o.logical.3 as i32);
    }
    Some((x0, y0, (x1 - x0) as u32, (y1 - y0) as u32))
}

/// A live capture of one output.
pub struct Capture {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    qh: QueueHandle<State>,
    manager: zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
    output: wl_output::WlOutput,
    shm: wl_shm::WlShm,
    buf: Option<ShmBuf>,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    overlay_cursor: bool,
}

/// One captured frame: BGRA bytes (XRGB8888 little-endian, alpha undefined) in `pixels`.
pub struct Frame<'a> {
    pub pixels: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub captured_us: u64,
}

impl Capture {
    /// Opens a capture for the output named `connector` (as listed by `list_outputs`); an empty
    /// name picks the main output.
    pub fn open(connector: &str, overlay_cursor: bool) -> Result<Capture> {
        let conn = Connection::connect_to_env()
            .context("连接 Wayland 显示服务失败（需要 WAYLAND_DISPLAY，要在图形会话里运行）")?;
        let (globals, mut queue) = wayland_client::globals::registry_queue_init::<State>(&conn)?;
        let qh = queue.handle();
        let mut state = State::new();
        let manager = globals
            .bind::<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1, State, ()>(&qh, 1..=3, ())
            .map_err(|e| {
                anyhow!(
                    "这个 Wayland 合成器不支持 wlr-screencopy（niri / sway / Hyprland 支持）: {e}"
                )
            })?;
        let shm = globals
            .bind::<wl_shm::WlShm, State, ()>(&qh, 1..=1, ())
            .map_err(|e| anyhow!("wl_shm: {e}"))?;
        let xdg_mgr = globals
            .bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, State, ()>(&qh, 1..=3, ())
            .ok();
        let mut proxies: Vec<(usize, wl_output::WlOutput)> = Vec::new();
        for g in globals.contents().clone_list() {
            if g.interface != "wl_output" {
                continue;
            }
            let k = state.key();
            state.outs.insert(k, OutState::default());
            let out = globals
                .registry()
                .bind::<wl_output::WlOutput, usize, State>(g.name, g.version.min(4), &qh, k);
            if let Some(m) = &xdg_mgr {
                m.get_xdg_output(&out, &qh, k);
            }
            proxies.push((k, out));
        }
        for _ in 0..4 {
            queue.roundtrip(&mut state)?;
        }
        for o in state.outs.values_mut() {
            if o.logical.is_none() && o.w > 0 {
                let s = if o.scale_int > 0 {
                    o.scale_int as f64
                } else {
                    1.0
                };
                let (lw, lh) = (
                    (o.w as f64 / s).round() as u32,
                    (o.h as f64 / s).round() as u32,
                );
                o.logical = Some((0, 0, lw, lh));
                o.logical_scale = s;
            }
            if o.name.is_empty() {
                o.name = format!("output-{}", o.w);
            }
        }
        // Pick the requested connector, or the output at the logical origin.
        let listed = state.list();
        let want = if connector.is_empty() {
            listed
                .iter()
                .find(|o| o.info.main)
                .or_else(|| listed.first())
                .map(|o| o.connector.clone())
                .unwrap_or_default()
        } else {
            connector.to_string()
        };
        let chosen_key = proxies
            .iter()
            .find(|(k, _)| state.outs.get(k).is_some_and(|o| o.name == want))
            .map(|(k, _)| *k)
            .or_else(|| proxies.first().map(|(k, _)| *k))
            .ok_or_else(|| anyhow!("找不到显示器 {want}"))?;
        let output = proxies
            .into_iter()
            .find(|(k, _)| *k == chosen_key)
            .map(|(_, p)| p)
            .unwrap();
        let os = state.outs.get(&chosen_key).cloned().unwrap_or_default();
        let rotated = matches!(
            os.transform,
            Some(wl_output::Transform::_90)
                | Some(wl_output::Transform::_270)
                | Some(wl_output::Transform::Flipped90)
                | Some(wl_output::Transform::Flipped270)
        );
        let (width, height) = if rotated { (os.h, os.w) } else { (os.w, os.h) };
        if width == 0 || height == 0 {
            bail!("显示器 {want} 没有当前模式");
        }
        Ok(Capture {
            conn,
            queue,
            state,
            qh,
            manager,
            output,
            shm,
            buf: None,
            width,
            height,
            stride: width * 4,
            overlay_cursor,
        })
    }

    fn wait(&mut self, mut cond: impl FnMut(&State) -> bool) -> Result<()> {
        let deadline = Instant::now() + Duration::from_millis(2500);
        loop {
            if cond(&self.state) {
                return Ok(());
            }
            if Instant::now() > deadline {
                bail!("screencopy timeout");
            }
            self.conn.flush()?;
            if let Some(guard) = self.queue.prepare_read() {
                let fd = guard.connection_fd().as_raw_fd();
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let r = unsafe { libc::poll(&mut pfd, 1, 500) };
                if r < 0 {
                    bail!("poll: {}", std::io::Error::last_os_error());
                }
                if r > 0 {
                    guard.read()?;
                }
            }
            self.queue.dispatch_pending(&mut self.state)?;
        }
    }

    /// Captures the next frame of the output, cursor composited in. The returned pixels borrow
    /// the shared buffer and are valid until the next call.
    pub fn next_frame(&mut self) -> Result<Frame<'_>> {
        let key = self.state.key();
        self.state.frames.insert(key, FrameEvent::default());
        let frame =
            self.manager
                .capture_output(self.overlay_cursor as i32, &self.output, &self.qh, key);
        self.wait(|s| {
            s.frames
                .get(&key)
                .is_some_and(|f| f.buffer_done || f.failed)
        })?;
        if self.state.frames.get(&key).is_some_and(|f| f.failed) {
            let _ = frame;
            self.state.frames.remove(&key);
            bail!("screencopy failed");
        }
        let (format, w, h, stride) = self.state.frames[&key]
            .buffer
            .ok_or_else(|| anyhow!("screencopy: no shm buffer offered"))?;
        if format != 1 {
            let _ = frame;
            self.state.frames.remove(&key);
            bail!("screencopy: unsupported shm format {format}");
        }
        let need_new = self
            .buf
            .as_ref()
            .is_none_or(|b| b.w != w || b.h != h || b.stride != stride);
        if need_new {
            self.buf = None;
            self.buf = Some(ShmBuf::new(&self.shm, &self.qh, w, h, stride)?);
            self.width = w;
            self.height = h;
            self.stride = stride;
        }
        frame.copy(&self.buf.as_ref().unwrap().buffer);
        self.wait(|s| {
            s.frames
                .get(&key)
                .is_some_and(|f| f.ready.is_some() || f.failed)
        })?;
        let ev = self.state.frames.remove(&key).unwrap();
        frame.destroy();
        if ev.failed || ev.ready.is_none() {
            bail!("screencopy failed");
        }
        if ev.flags & 1 != 0 {
            // y_invert: not expected from niri; flip if ever seen. (Done in place below.)
        }
        let captured_us = uulan_core::net::now_us();
        let b = self.buf.as_ref().unwrap();
        let pixels = unsafe { std::slice::from_raw_parts(b.ptr, b.len) };
        if ev.flags & 1 != 0 {
            // Flip vertically in place (rows of equal stride).
            let ptr = b.ptr as *mut u8;
            for y in 0..(h as usize / 2) {
                let a = unsafe {
                    std::slice::from_raw_parts_mut(ptr.add(y * stride as usize), stride as usize)
                };
                let c = y + (h as usize - 1 - y);
                for x in 0..stride as usize {
                    let other = unsafe { *ptr.add(c * stride as usize + x) };
                    std::mem::swap(&mut a[x], unsafe { &mut *ptr.add(c * stride as usize + x) });
                    let _ = other;
                }
            }
            let pixels = unsafe { std::slice::from_raw_parts(b.ptr, b.len) };
            return Ok(Frame {
                pixels,
                width: w,
                height: h,
                stride,
                captured_us,
            });
        }
        Ok(Frame {
            pixels,
            width: w,
            height: h,
            stride,
            captured_us,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::checked_shm_len;

    #[test]
    fn shm_size_validation_handles_shrink_and_bad_strides() {
        // A normal full frame.
        assert_eq!(
            checked_shm_len(1920, 1080, 1920 * 4).unwrap(),
            1920 * 4 * 1080
        );
        // A smaller mode is a smaller valid buffer; the encoder side must reject it if it still
        // expects the old size, but the SHM mapping itself is safe and complete.
        assert_eq!(
            checked_shm_len(1280, 720, 1280 * 4).unwrap(),
            1280 * 4 * 720
        );
        assert!(checked_shm_len(1280, 720, 1024 * 4).is_err());
        assert!(checked_shm_len(0, 720, 0).is_err());
        assert!(checked_shm_len(1280, 720, 5120).is_ok());
        // Overflowing stride * height is rejected instead of wrapping to a small mapping.
        assert!(checked_shm_len(u32::MAX, 2, u32::MAX).is_err());
        assert!(checked_shm_len(2, u32::MAX, u32::MAX).is_err());
    }
}
