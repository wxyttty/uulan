//! The Linux host's video pipeline: `wlr-screencopy` capture -> VAAPI encode -> paced UDP
//! (`FrameOut`). Implements `uulan_host_core::Video` and does the capture/encode work on a
//! thread of its own.

use crate::vaenc::Encoder;
use crate::wayland_capture::Capture;
use anyhow::{anyhow, Result};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use uulan_core::net::now_us;
use uulan_host_core::stats::{StageSampler, StageSummary};
use uulan_host_core::VideoStats;
use uulan_host_core::{stream, FrameOut, Video, VideoInfo, VideoSpec};

struct Slot {
    enc: Encoder,
    size: (u32, u32),
    announce: Option<Box<dyn FnOnce(u32, bool) + Send>>,
}

struct Inner {
    hevc: bool,
    device: String,
    info: Mutex<VideoInfo>,
    stop: AtomicBool,
    fps: AtomicU32,
    kbps: AtomicU32,
    force_key: AtomicBool,
    captured: AtomicU64,
    encoded: AtomicU64,
    keyframes: AtomicU64,
    encode: Mutex<StageSampler>,
    slot: Mutex<Slot>,
    /// The size the current capture is actually producing (updates if the output mode changes).
    src_size: Mutex<(u32, u32)>,
    capture: Mutex<Option<JoinHandle<()>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

pub struct LinuxVideo {
    inner: Arc<Inner>,
}

impl LinuxVideo {
    /// Opens the capture and encoder for a display (`connector`, `native` pixels) and starts
    /// streaming to `out`.
    pub fn start(
        connector: String,
        native: (u32, u32),
        spec: &VideoSpec,
        out: FrameOut,
        hevc_ok: bool,
        device: String,
    ) -> Result<Arc<LinuxVideo>> {
        let overlay_cursor = spec.cursor_in_video;
        let plan = |hevc: bool| {
            let base = stream::base_size(native, spec.req, hevc, false);
            let size = stream::window_size(native, base, spec.viewport, 0);
            (base, size)
        };
        let (hevc, base, size) = if spec.hevc && hevc_ok {
            let (b, s) = plan(true);
            if spec.hevc_optional && !hevc_fast(&device, native, s) {
                // The viewer takes H.264 as well and encodes it twice as fast here (typical of
                // VAAPI at large sizes): the protocol's auto mode then uses H.264.
                uulan_host_core::log(
                    "H.264 instead of HEVC: this VAAPI encoder is slower with HEVC",
                );
                let (b2, s2) = plan(false);
                (false, b2, s2)
            } else {
                (true, b, s)
            }
        } else {
            let (b, s) = plan(false);
            (false, b, s)
        };
        let (fps0, kbps0) = (spec.rates)(base, size);
        let (fps0, kbps0) = (fps0.clamp(1, 240), kbps0.max(500));
        let info = VideoInfo {
            native,
            base,
            size,
            hevc,
            chroma_444: false,
            regions: false,
            encoder: if hevc {
                "VAAPI HEVC".into()
            } else {
                "VAAPI H.264".into()
            },
            adapter: device.clone(),
        };
        // Open the encoder before returning so that a failure reaches the viewer; the capture
        // is opened on the worker thread (a Wayland connection stays on one thread).
        let enc = Encoder::new(hevc, &device, native, size, fps0, kbps0)?;
        let inner = Arc::new(Inner {
            hevc,
            device,
            info: Mutex::new(info),
            stop: AtomicBool::new(false),
            fps: AtomicU32::new(fps0),
            kbps: AtomicU32::new(kbps0),
            force_key: AtomicBool::new(true),
            captured: AtomicU64::new(0),
            encoded: AtomicU64::new(0),
            keyframes: AtomicU64::new(0),
            encode: Mutex::new(StageSampler::default()),
            slot: Mutex::new(Slot {
                enc,
                size,
                announce: None,
            }),
            src_size: Mutex::new(native),
            capture: Mutex::new(None),
            thread: Mutex::new(None),
        });
        let shared = Arc::new(FrameShared::new());
        let (tx, rx) = std::sync::mpsc::channel::<Result<()>>();
        let ci = inner.clone();
        let cs = shared.clone();
        let init_conn = connector.clone();
        let capture_thread = std::thread::Builder::new()
            .name("linux-capture".into())
            .spawn(move || match Capture::open(&init_conn, overlay_cursor) {
                Ok(cap) => {
                    let _ = tx.send(Ok(()));
                    capture_loop(connector, overlay_cursor, Some(cap), cs, ci);
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                }
            })?;
        match rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let _ = capture_thread.join();
                return Err(e);
            }
            Err(_) => return Err(anyhow!("capture thread ended during startup")),
        }
        *inner.capture.lock().unwrap() = Some(capture_thread);
        let i2 = inner.clone();
        let h = std::thread::Builder::new()
            .name("linux-video".into())
            .spawn(move || worker(i2, shared, out))?;
        *inner.thread.lock().unwrap() = Some(h);
        Ok(Arc::new(LinuxVideo { inner }))
    }
}

struct CapturedFrame {
    pixels: Vec<u8>,
    width: u32,
    height: u32,
    stride: u32,
    capture_us: u64,
    captured_at: Instant,
    seq: u64,
}

struct FrameState {
    latest: Option<CapturedFrame>,
    spare: Option<Vec<u8>>,
    seq: u64,
}

struct FrameShared {
    state: Mutex<FrameState>,
    cv: std::sync::Condvar,
}

impl FrameShared {
    fn new() -> FrameShared {
        FrameShared {
            state: Mutex::new(FrameState {
                latest: None,
                spare: None,
                seq: 0,
            }),
            cv: std::sync::Condvar::new(),
        }
    }
    fn put_back(&self, pixels: Vec<u8>) {
        let mut g = self.state.lock().unwrap();
        if g.spare.is_none() {
            g.spare = Some(pixels);
        }
    }
}

/// Capture is decoupled from encoding: it requests the next screencopy immediately after the
/// previous one is ready (no sleep keyed to an unrelated phase), keeps only the newest frame,
/// and recycles two BGRA buffers. Encoding wakes as soon as a frame arrives instead of waiting
/// for a fixed `next_at`; pacing only limits how often the encoder runs, so vblank phase and
/// encode overruns no longer add a whole refresh interval to end-to-end latency.
fn capture_loop(
    connector: String,
    overlay_cursor: bool,
    mut cap: Option<Capture>,
    shared: Arc<FrameShared>,
    inner: Arc<Inner>,
) {
    let mut logged_capture = false;
    loop {
        if inner.stop.load(Relaxed) {
            break;
        }
        if cap.is_none() {
            match Capture::open(&connector, overlay_cursor) {
                Ok(c) => {
                    uulan_host_core::log(format!("capture back on {connector}"));
                    logged_capture = false;
                    cap = Some(c);
                }
                Err(e) => {
                    if !logged_capture {
                        uulan_host_core::log(format!(
                            "capture unavailable on {connector}: {e:#}; retrying"
                        ));
                        logged_capture = true;
                    }
                    std::thread::sleep(Duration::from_millis(300));
                    continue;
                }
            }
        }
        let frame = match cap.as_mut().unwrap().next_frame() {
            Ok(f) => f,
            Err(e) => {
                uulan_host_core::log(format!("capture failed: {e:#}; reopening"));
                cap = None;
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        let (width, height, stride, captured_us) =
            (frame.width, frame.height, frame.stride, frame.captured_us);
        let mut buf = {
            let mut g = shared.state.lock().unwrap();
            g.spare.take().unwrap_or_default()
        };
        buf.clear();
        buf.extend_from_slice(frame.pixels);
        let mut data = CapturedFrame {
            pixels: buf,
            width,
            height,
            stride,
            capture_us: captured_us,
            captured_at: Instant::now(),
            seq: 0,
        };
        let mut g = shared.state.lock().unwrap();
        g.seq += 1;
        data.seq = g.seq;
        g.latest = Some(data);
        shared.cv.notify_one();
    }
    // Dropping the Capture here closes its Wayland connection; the encoder drops its references.
    drop(cap);
}

fn worker(inner: Arc<Inner>, shared: Arc<FrameShared>, out: FrameOut) {
    let mut next_id: u32 = 1;
    let mut next_at = Instant::now();
    let mut last_seq: u64 = 0;
    loop {
        if inner.stop.load(Relaxed) {
            break;
        }
        let fps = inner.fps.load(Relaxed).clamp(1, 240);
        let period = Duration::from_micros(1_000_000 / fps as u64);
        // Wait for the pacing slot first, then take a frame captured after the previous slot.
        // This keeps an old queued frame from being encoded just because the encoder slept,
        // while still capping the output rate.
        if next_at > Instant::now() {
            while Instant::now() < next_at {
                if inner.stop.load(Relaxed) {
                    break;
                }
                let left = next_at.saturating_duration_since(Instant::now());
                std::thread::sleep(left.min(Duration::from_millis(4)));
            }
        }
        if inner.stop.load(Relaxed) {
            break;
        }
        let frame = {
            let mut g = shared.state.lock().unwrap();
            loop {
                if g.latest.as_ref().is_some_and(|f| {
                    f.seq > last_seq && f.captured_at.elapsed() <= Duration::from_millis(2)
                }) {
                    break g.latest.take().unwrap();
                }
                if inner.stop.load(Relaxed) {
                    break CapturedFrame {
                        pixels: Vec::new(),
                        width: 0,
                        height: 0,
                        stride: 0,
                        capture_us: 0,
                        captured_at: Instant::now(),
                        seq: 0,
                    };
                }
                let (ng, _) = shared
                    .cv
                    .wait_timeout(g, Duration::from_millis(100))
                    .unwrap();
                g = ng;
            }
        };
        if inner.stop.load(Relaxed) {
            if !frame.pixels.is_empty() {
                shared.put_back(frame.pixels);
            }
            break;
        }
        if frame.pixels.is_empty() {
            continue;
        }
        last_seq = frame.seq;
        let capture_us = frame.capture_us;
        let cap_size = (frame.width, frame.height);
        let stride = frame.stride;
        let pixels = frame.pixels;
        let mut skip = false;
        let mut err = None;
        let mut key_seen = false;
        let mut sent = 0u32;
        let encode_us;
        let cur_size;
        {
            let mut slot = inner.slot.lock().unwrap();
            let kbps = inner.kbps.load(Relaxed).max(500);
            slot.enc.set_rate(fps, kbps);
            if slot.enc.source() != cap_size {
                let old = slot.enc.source();
                uulan_host_core::log(format!(
                    "capture size changed {}x{} -> {}x{}; rebuilding encoder",
                    old.0, old.1, cap_size.0, cap_size.1
                ));
                match Encoder::new(inner.hevc, &inner.device, cap_size, slot.size, fps, kbps) {
                    Ok(enc) => {
                        slot.enc = enc;
                        *inner.src_size.lock().unwrap() = cap_size;
                        inner.force_key.store(true, Relaxed);
                    }
                    Err(e) => {
                        uulan_host_core::log(format!(
                            "encoder rebuild after size change failed: {e:#}"
                        ));
                        skip = true;
                    }
                }
            }
            cur_size = slot.size;
            if skip {
                encode_us = 0;
            } else {
                if let Some(a) = slot.announce.take() {
                    a(next_id, false);
                }
                let force = inner.force_key.swap(false, Relaxed);
                let id = next_id;
                let t0 = Instant::now();
                {
                    let mut cb = |data: &[u8], key: bool| {
                        if key {
                            key_seen = true;
                        }
                        sent += 1;
                        out.send_frame(data.to_vec(), key, capture_us, now_us(), id);
                    };
                    if let Err(e) = slot.enc.encode(&pixels, stride, force, id as i64, &mut cb) {
                        err = Some(e);
                    }
                }
                encode_us = t0.elapsed().as_micros() as u64;
            }
        }
        shared.put_back(pixels);
        if skip {
            next_at = Instant::now() + Duration::from_millis(100);
            continue;
        }
        if let Some(e) = err {
            uulan_host_core::log(format!(
                "video encode failed: {e:#}; recreating the encoder"
            ));
            let (fps2, kbps2) = (inner.fps.load(Relaxed), inner.kbps.load(Relaxed));
            let src = *inner.src_size.lock().unwrap();
            match Encoder::new(inner.hevc, &inner.device, src, cur_size, fps2, kbps2) {
                Ok(enc) => {
                    let mut s = inner.slot.lock().unwrap();
                    s.enc = enc;
                }
                Err(e) => {
                    uulan_host_core::log(format!("encoder restart failed: {e:#}"));
                    std::thread::sleep(Duration::from_millis(300));
                }
            }
            inner.force_key.store(true, Relaxed);
            next_at = Instant::now() + Duration::from_millis(50);
            continue;
        }
        inner.captured.fetch_add(1, Relaxed);
        if sent > 0 {
            inner.encoded.fetch_add(1, Relaxed);
        }
        if key_seen {
            inner.keyframes.fetch_add(1, Relaxed);
        }
        inner.encode.lock().unwrap().record(encode_us);
        next_id = next_id.wrapping_add(1).max(1);
        next_at += period;
        if next_at < Instant::now() {
            next_at = Instant::now();
        }
    }
}

/// Whether HEVC encodes about as fast as H.264 at this size on this device (the viewer's auto
/// codec mode uses H.264 otherwise). Cached per device and size.
fn hevc_fast(device: &str, native: (u32, u32), size: (u32, u32)) -> bool {
    static CACHE: LazyLock<Mutex<HashMap<(String, u32, u32, u32, u32), bool>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    let key = (device.to_string(), native.0, native.1, size.0, size.1);
    if let Some(v) = CACHE.lock().unwrap().get(&key) {
        return *v;
    }
    let speed = |is_hevc: bool| -> Option<f64> {
        let mut enc = Encoder::new(is_hevc, device, native, size, 60, 12_000).ok()?;
        // Textured content (a fixed pseudo-random pattern), not a flat colour: VAAPI encoders
        // take about as long on this as on a typical desktop, whereas a flat frame flatters HEVC.
        let mut src = vec![0u8; native.0 as usize * native.1 as usize * 4];
        let mut x = 0x1234_5678u32;
        for chunk in src.chunks_exact_mut(4) {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            chunk.copy_from_slice(&x.to_le_bytes());
        }
        let mut best = f64::MAX;
        for i in 0..4 {
            let t = Instant::now();
            enc.encode(&src, native.0 * 4, i == 0, i as i64, &mut |_, _| {})
                .ok()?;
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            if i >= 1 {
                best = best.min(ms);
            }
        }
        Some(best)
    };
    let fast = match (speed(false), speed(true)) {
        (Some(h264), Some(hevc)) => {
            uulan_host_core::log(format!(
                "codec speed at {}x{}: H.264 {h264:.1} ms, HEVC {hevc:.1} ms per picture",
                size.0, size.1
            ));
            hevc <= h264 * 1.25 + 0.5
        }
        _ => false,
    };
    CACHE.lock().unwrap().insert(key, fast);
    fast
}

impl Video for LinuxVideo {
    fn info(&self) -> VideoInfo {
        self.inner.info.lock().unwrap().clone()
    }

    fn set_rate(&self, fps: u32, kbps: u32) {
        let fps = fps.clamp(1, 240);
        let kbps = kbps.max(500);
        self.inner.fps.store(fps, Relaxed);
        self.inner.kbps.store(kbps, Relaxed);
        // Apply the bitrate to the encoder now (the C shim reopens it on the next picture if it
        // changed, with an IDR).
        if let Ok(mut s) = self.inner.slot.lock() {
            s.enc.set_rate(fps, kbps);
        }
    }

    fn resize(
        &self,
        size: (u32, u32),
        fps: u32,
        kbps: u32,
        announce: Box<dyn FnOnce(u32, bool) + Send>,
    ) -> Result<()> {
        let fps = fps.clamp(1, 240);
        let kbps = kbps.max(500);
        let mut slot = self.inner.slot.lock().unwrap();
        let src = *self.inner.src_size.lock().unwrap();
        let enc = Encoder::new(self.inner.hevc, &self.inner.device, src, size, fps, kbps)?;
        slot.enc = enc;
        slot.size = size;
        slot.announce = Some(announce);
        drop(slot);
        self.inner.fps.store(fps, Relaxed);
        self.inner.kbps.store(kbps, Relaxed);
        self.inner.info.lock().unwrap().size = size;
        self.inner.force_key.store(true, Relaxed);
        Ok(())
    }

    fn request_keyframe(&self) {
        self.inner.force_key.store(true, Relaxed);
    }

    fn take_stats(&self) -> VideoStats {
        let captured = self.inner.captured.swap(0, Relaxed) as u32;
        let encoded = self.inner.encoded.swap(0, Relaxed) as u32;
        let keyframes = self.inner.keyframes.swap(0, Relaxed) as u32;
        let encode: StageSummary = self.inner.encode.lock().unwrap().take();
        VideoStats {
            captured,
            encoded,
            superseded: captured.saturating_sub(encoded),
            dropped: 0,
            keyframes,
            whole: None,
            desktop: None,
            enc_queue: StageSummary::default(),
            encode,
            capture_delay: StageSummary::default(),
        }
    }

    fn stop(&self) {
        self.inner.stop.store(true, Relaxed);
        let h = self.inner.thread.lock().unwrap().take();
        if let Some(h) = h {
            let _ = h.join();
        }
        let c = self.inner.capture.lock().unwrap().take();
        if let Some(c) = c {
            let _ = c.join();
        }
    }
}

impl Drop for LinuxVideo {
    fn drop(&mut self) {
        if self.inner.thread.lock().unwrap().is_some()
            || self.inner.capture.lock().unwrap().is_some()
        {
            self.stop();
        }
    }
}
