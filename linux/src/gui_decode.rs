//! Decode and control-event worker threads for a viewer session, plus the state they hand to
//! the GTK main thread.

use crate::avdec::Decoder;
use crate::regions::PlainFast;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering::*};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use uulan_core::files::ClipFiles;
use uulan_core::net::{now_us, Event, Frame, InputSender, Stats};
use uulan_core::session::bye_message;

/// A BGRA frame shared with the compositor canvas without copying. GTK's `Bytes` keeps the
/// `Arc` alive until the texture is released; `make_mut` clones only when the previous frame is
/// still on screen.
#[derive(Clone)]
pub struct BgraFrame(Arc<Vec<u8>>);

impl BgraFrame {
    pub fn from_vec(bytes: Vec<u8>) -> Self {
        Self(Arc::new(bytes))
    }

    pub fn make_mut(&mut self) -> &mut Vec<u8> {
        Arc::make_mut(&mut self.0)
    }

    pub fn is_unique(&self) -> bool {
        Arc::strong_count(&self.0) == 1
    }

    pub fn capacity(&self) -> usize {
        self.0.capacity()
    }
}

impl std::ops::Deref for BgraFrame {
    type Target = Vec<u8>;
    fn deref(&self) -> &Vec<u8> {
        &self.0
    }
}

impl std::ops::DerefMut for BgraFrame {
    fn deref_mut(&mut self) -> &mut Vec<u8> {
        Arc::make_mut(&mut self.0)
    }
}

impl AsRef<[u8]> for BgraFrame {
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

pub struct Decoded {
    pub w: u32,
    pub h: u32,
    pub bgra: BgraFrame,
    pub capture_us: Option<u64>,
}

pub enum DecodedFrame {
    Cpu(Decoded),
    Dmabuf(crate::avdec::DmabufFrame),
}

#[derive(Clone)]
pub struct CursorShape {
    pub hot_x: u16,
    pub hot_y: u16,
    pub w: u16,
    pub h: u16,
    /// BGRA, non-premultiplied.
    pub bgra: Vec<u8>,
    /// Width of the display in shape pixels; 0: relative to the stream.
    pub display_w: u32,
}

pub struct Shared {
    /// 1 = VAAPI hardware decoding, 0 = software.
    pub decoder_hw: std::sync::atomic::AtomicBool,
    pub stop: AtomicBool,
    pub closing: AtomicBool,
    pub latest: Mutex<Option<DecodedFrame>>,
    /// Set when a dmabuf texture could not be created; the decoder then downloads to CPU.
    pub dmabuf_disabled: AtomicBool,
    pub has_frame: AtomicBool,
    pub stream_size: AtomicU64,
    pub clipboard_in: Mutex<Vec<String>>,
    pub clip_events: Mutex<Vec<ClipFiles>>,
    pub notices: Mutex<Vec<String>>,
    pub end: Mutex<Option<String>>,
    pub secure: AtomicBool,
    pub input_blocked: Mutex<Option<String>>,
    pub privacy_events: Mutex<Vec<(u8, String)>>,
    /// -1: nothing seen, 0: 4:2:0, 1: 4:4:4.
    pub chroma: AtomicI32,
    pub shapes: Mutex<HashMap<u32, CursorShape>>,
    pub shape_version: AtomicU64,
    pub cursor_set: Mutex<Option<u32>>,
    pub cursor_version: AtomicU64,
}

impl Shared {
    pub fn new(width: u32, height: u32) -> Shared {
        Shared {
            decoder_hw: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            latest: Mutex::new(None),
            dmabuf_disabled: AtomicBool::new(false),
            has_frame: AtomicBool::new(false),
            stream_size: AtomicU64::new(((width as u64) << 32) | height as u64),
            clipboard_in: Mutex::new(Vec::new()),
            clip_events: Mutex::new(Vec::new()),
            notices: Mutex::new(Vec::new()),
            end: Mutex::new(None),
            secure: AtomicBool::new(false),
            input_blocked: Mutex::new(None),
            privacy_events: Mutex::new(Vec::new()),
            chroma: AtomicI32::new(-1),
            shapes: Mutex::new(HashMap::new()),
            shape_version: AtomicU64::new(0),
            cursor_set: Mutex::new(None),
            cursor_version: AtomicU64::new(0),
        }
    }

    pub fn notice(&self, text: impl Into<String>) {
        self.notices.lock().unwrap().push(text.into());
    }
}

fn set_decoder_status(shared: &Shared, d: &Decoder, hevc: bool) {
    let hw = d.is_hw();
    shared.decoder_hw.store(hw, Relaxed);
    eprintln!(
        "decode: {} using {}",
        if hevc { "HEVC" } else { "H.264" },
        if hw {
            "VAAPI hardware decoding"
        } else {
            "software decoding"
        }
    );
}

pub fn spawn_decode(
    frames: Receiver<Frame>,
    stats: Arc<Stats>,
    input: Arc<InputSender>,
    shared: Arc<Shared>,
    hevc: bool,
    regions: bool,
    chroma_444: bool,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("decode".into())
        .spawn(move || {
            if regions {
                decode_loop_regions(frames, stats, input, shared, hevc, chroma_444)
            } else {
                decode_loop(frames, stats, input, shared, hevc)
            }
        })
        .expect("spawn decode thread")
}

/// Region-update stream (UHR2/UHR3): plain pictures and region packets go through the
/// CPU compositor (`crate::regions`), which keeps the canvas and decodes atlas pictures
/// with one decoder per atlas size.
fn decode_loop_regions(
    frames: Receiver<Frame>,
    stats: Arc<Stats>,
    input: Arc<InputSender>,
    shared: Arc<Shared>,
    hevc: bool,
    chroma_444: bool,
) {
    let ss = shared.stream_size.load(Relaxed);
    let size = ((ss >> 32) as u32, (ss & 0xFFFF_FFFF) as u32);
    let mut comp = match crate::regions::Compositor::new(hevc, chroma_444, size) {
        Ok(c) => c,
        Err(e) => {
            *shared.end.lock().unwrap() = Some(format!(
                "无法打开 {} 解码器：{e:#}",
                if hevc { "HEVC" } else { "H.264" }
            ));
            return;
        }
    };
    shared.chroma.store(if chroma_444 { 1 } else { 0 }, Relaxed);
    eprintln!(
        "decode: {} using region compositor ({})",
        if hevc { "HEVC" } else { "H.264" },
        if chroma_444 { "4:4:4" } else { "4:2:0" },
    );
    let mut skip_until_key = false;
    let mut logged_hw = false;
    let mut errors = 0u32;
    let mut batch: Vec<Frame> = Vec::with_capacity(16);
    // A sustained run of whole pictures means the host left region updates for a full-frame
    // stream (video/animation). Show those zero-copy through VAAPI/dmabuf instead of converting
    // and uploading every frame on the CPU; coming back to a region packet rebuilds the canvas
    // from the next plain keyframe.
    const FAST_PLAIN_AFTER: u32 = 6;
    let mut plain_streak = 0u32;
    let mut prefer_dmabuf = false;
    let mut canvas_stale = false;
    let mut last_key_req: Option<Instant> = None;

    while !shared.stop.load(Relaxed) {
        let first = match frames.recv_timeout(Duration::from_millis(10)) {
            Ok(f) => f,
            Err(RecvTimeoutError::Timeout) => {
                if skip_until_key && input.request_keyframe_throttled() {
                    last_key_req = Some(Instant::now());
                }
                // The host normally sends a keyframe on connect, but a lost initial packet or a
                // display that was asleep when the session opened can leave it silent forever.
                // Retry once a second until the first picture arrives.
                if !shared.has_frame.load(Relaxed)
                    && last_key_req.is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
                {
                    input.request_keyframe();
                    last_key_req = Some(Instant::now());
                    if std::env::var_os("UULAN_STATS_LOG").is_some() {
                        eprintln!("decode: no picture yet; requesting a keyframe");
                    }
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        batch.clear();
        batch.push(first);
        while let Ok(f) = frames.try_recv() {
            batch.push(f);
        }
        stats.record_decode_queue_len(batch.len() as u32);

        // Region packets are delta-coded: dropping one would require a fresh full keyframe.
        // Telemetry (decode time and queueing) lets the host lower fps/bitrate instead.
        if skip_until_key {
            if let Some(k) = batch.iter().rposition(|f| f.key && !f.region) {
                if k > 0 {
                    stats.record_drop_decode(k as u64);
                }
                batch.drain(..k);
                skip_until_key = false;
                comp.invalidate();
                plain_streak = 0;
                prefer_dmabuf = false;
                canvas_stale = false;
            } else {
                stats.record_drop_decode(batch.len() as u64);
                batch.clear();
                input.request_keyframe_throttled();
                continue;
            }
        }

        for f in batch.drain(..) {
            if shared.stop.load(Relaxed) {
                return;
            }
            if skip_until_key {
                if !f.key || f.region {
                    stats.record_drop_decode(1);
                    continue;
                }
                skip_until_key = false;
                comp.invalidate();
                plain_streak = 0;
                prefer_dmabuf = false;
                canvas_stale = false;
            }
            let decode_start = now_us();
            stats.record_queue_wait(decode_start.saturating_sub(f.assembled_us));
            if f.region && canvas_stale {
                // Last pictures went out as dmabufs, so the CPU canvas is stale. Region
                // packets are delta-coded: request a plain keyframe to rebuild it.
                stats.record_drop_decode(1);
                comp.invalidate();
                skip_until_key = true;
                input.request_keyframe_throttled();
                if std::env::var_os("UULAN_STATS_LOG").is_some() {
                    eprintln!("decode: region update after plain dmabuf; rebuilding canvas");
                }
                plain_streak = 0;
                prefer_dmabuf = false;
                canvas_stale = false;
                continue;
            }
            let can_dmabuf = !f.region
                && prefer_dmabuf
                && comp.is_hardware()
                && !shared.dmabuf_disabled.load(Relaxed);
            let res = if can_dmabuf {
                comp.apply_plain_fast(&f)
            } else {
                comp.apply(&f).map(PlainFast::Cpu)
            };
            stats.record_decode(now_us().saturating_sub(decode_start));
            match res {
                Ok(out) => {
                    errors = 0;
                    if f.region {
                        plain_streak = 0;
                        prefer_dmabuf = false;
                        canvas_stale = false;
                    }
                    let hw = comp.is_hardware();
                    shared.decoder_hw.store(hw, Relaxed);
                    if !logged_hw {
                        logged_hw = true;
                        eprintln!(
                            "decode: region decoder {}",
                            if hw { "VAAPI hardware" } else { "software" }
                        );
                    }
                    match out {
                        PlainFast::Cpu(d) => {
                            if !f.region {
                                if can_dmabuf {
                                    // The hardware decoder fell back to software.
                                    plain_streak = 0;
                                    prefer_dmabuf = false;
                                } else if shared.dmabuf_disabled.load(Relaxed) {
                                    plain_streak = 0;
                                    prefer_dmabuf = false;
                                } else {
                                    plain_streak = plain_streak.saturating_add(1);
                                    if plain_streak >= FAST_PLAIN_AFTER && hw {
                                        prefer_dmabuf = true;
                                        if std::env::var_os("UULAN_STATS_LOG").is_some() {
                                            eprintln!(
                                                "decode: switching plain pictures to VAAPI dmabuf"
                                            );
                                        }
                                    }
                                }
                                canvas_stale = false;
                            }
                            if !shared.has_frame.swap(true, Relaxed) {
                                shared
                                    .stream_size
                                    .store(((d.w as u64) << 32) | d.h as u64, Relaxed);
                            }
                            *shared.latest.lock().unwrap() = Some(DecodedFrame::Cpu(d));
                        }
                        PlainFast::Dmabuf(dm) => {
                            plain_streak = 0;
                            canvas_stale = true;
                            let (w, h) = (dm.width, dm.height);
                            if !shared.has_frame.swap(true, Relaxed) {
                                shared
                                    .stream_size
                                    .store(((w as u64) << 32) | h as u64, Relaxed);
                            }
                            *shared.latest.lock().unwrap() = Some(DecodedFrame::Dmabuf(dm));
                        }
                    }
                }
                Err(e) => {
                    errors += 1;
                    eprintln!("region decode error (frame {} key={}): {e:#}", f.id, f.key);
                    comp.invalidate();
                    skip_until_key = true;
                    input.request_keyframe_throttled();
                    plain_streak = 0;
                    prefer_dmabuf = false;
                    canvas_stale = false;
                    if errors > 30 {
                        *shared.end.lock().unwrap() = Some(format!("画面解码连续失败：{e:#}"));
                        return;
                    }
                }
            }
        }
    }
}

fn decode_loop(
    frames: Receiver<Frame>,
    stats: Arc<Stats>,
    input: Arc<InputSender>,
    shared: Arc<Shared>,
    hevc: bool,
) {
    let mut decoder = match Decoder::new(hevc) {
        Ok(d) => {
            set_decoder_status(&shared, &d, hevc);
            d
        }
        Err(e) => {
            *shared.end.lock().unwrap() = Some(format!(
                "无法打开 {} 解码器：{e:#}",
                if hevc { "HEVC" } else { "H.264" }
            ));
            return;
        }
    };
    let mut last_id: Option<u32> = None;
    let mut skip_until_key = false;
    let mut errors = 0u32;
    let mut timings: VecDeque<(u32, Option<u64>)> = VecDeque::with_capacity(48);
    let mut batch: Vec<Frame> = Vec::with_capacity(16);
    let mut last_key_req: Option<Instant> = None;

    while !shared.stop.load(Relaxed) {
        let first = match frames.recv_timeout(Duration::from_millis(10)) {
            Ok(f) => f,
            Err(RecvTimeoutError::Timeout) => {
                if skip_until_key && input.request_keyframe_throttled() {
                    last_key_req = Some(Instant::now());
                }
                if !shared.has_frame.load(Relaxed)
                    && last_key_req.is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
                {
                    input.request_keyframe();
                    last_key_req = Some(Instant::now());
                    if std::env::var_os("UULAN_STATS_LOG").is_some() {
                        eprintln!("decode: no picture yet; requesting a keyframe");
                    }
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        batch.clear();
        batch.push(first);
        while let Ok(f) = frames.try_recv() {
            batch.push(f);
        }
        stats.record_decode_queue_len(batch.len() as u32);

        // Hardware decoding feeds every frame like the Android viewer: dropping P-frames
        // would wait for (and request) a new keyframe, causing bandwidth spikes and stalls.
        // Queue-wait telemetry lets the host lower fps/bitrate if the stream outpaces it.
        let target_fps = stats.target_fps.load(Relaxed).max(1) as u64;
        let interval = 1_000_000 / target_fps;
        let oldest_age = now_us().saturating_sub(batch[0].assembled_us);
        let behind = !decoder.is_hw() && (oldest_age > interval * 2 || batch.len() > 6);

        if skip_until_key {
            if let Some(k) = batch.iter().rposition(|f| f.key) {
                if k > 0 {
                    stats.record_drop_decode(k as u64);
                }
                batch.drain(..k);
                skip_until_key = false;
                last_id = None;
                decoder.flush();
            } else {
                stats.record_drop_decode(batch.len() as u64);
                batch.clear();
                input.request_keyframe_throttled();
                continue;
            }
        } else if behind {
            if let Some(k) = batch.iter().rposition(|f| f.key) {
                if k > 0 {
                    stats.record_drop_decode(k as u64);
                    batch.drain(..k);
                    last_id = None;
                    decoder.flush();
                } else if batch.len() > 3 {
                    stats.record_drop_decode(batch.len() as u64);
                    batch.clear();
                    decoder.flush();
                    last_id = None;
                    skip_until_key = true;
                    input.request_keyframe_throttled();
                    continue;
                }
            } else {
                stats.record_drop_decode(batch.len() as u64);
                batch.clear();
                decoder.flush();
                last_id = None;
                skip_until_key = true;
                input.request_keyframe_throttled();
                continue;
            }
        }

        for f in batch.drain(..) {
            if shared.stop.load(Relaxed) {
                return;
            }
            let ps = stats.pending_size.load(Relaxed);
            if ps != 0 && (f.id.wrapping_sub(ps as u32) as i32) >= 0 {
                let w = (ps >> 48) as u32;
                let h = ((ps >> 32) & 0xFFFF) as u32;
                let cur = shared.stream_size.load(Relaxed);
                let same_size = (cur >> 32) as u32 == w && (cur & 0xFFFF_FFFF) as u32 == h;
                let already_past = last_id.is_some_and(|l| (l.wrapping_sub(ps as u32) as i32) >= 0);
                if same_size && already_past {
                    // The control message arrived after the first frames of this very stream
                    // (the viewer already decoded the announced keyframe); recreating the
                    // decoder would drop P-frames until the next requested keyframe.
                    if std::env::var_os("UULAN_STATS_LOG").is_some() {
                        eprintln!(
                            "decode: ignoring late same-size stream resize ({}x{} from frame {})",
                            w, h, ps as u32
                        );
                    }
                    let _ = stats.pending_size.compare_exchange(ps, 0, Relaxed, Relaxed);
                } else {
                    if !f.key {
                        stats.record_drop_decode(1);
                        input.request_keyframe_throttled();
                        continue;
                    }
                    match Decoder::new(hevc) {
                        Ok(d) => {
                            set_decoder_status(&shared, &d, hevc);
                            decoder = d;
                        }
                        Err(e) => {
                            *shared.end.lock().unwrap() = Some(format!(
                                "无法打开 {} 解码器：{e:#}",
                                if hevc { "HEVC" } else { "H.264" }
                            ));
                            return;
                        }
                    }
                    last_id = None;
                    skip_until_key = false;
                    if w > 0 && h > 0 {
                        shared
                            .stream_size
                            .store(((w as u64) << 32) | h as u64, Relaxed);
                    }
                    let _ = stats.pending_size.compare_exchange(ps, 0, Relaxed, Relaxed);
                }
            }
            if skip_until_key {
                if !f.key {
                    stats.record_drop_decode(1);
                    continue;
                }
                skip_until_key = false;
                last_id = None;
                decoder.flush();
            }
            if f.key && last_id.is_some_and(|l| f.id != l.wrapping_add(1)) {
                decoder.flush();
            }
            last_id = Some(f.id);
            timings.push_back((f.id, f.capture_us));
            while timings.len() > 48 {
                timings.pop_front();
            }

            let decode_start = now_us();
            stats.record_queue_wait(decode_start.saturating_sub(f.assembled_us));
            let newest_cpu: std::cell::RefCell<Option<Decoded>> = std::cell::RefCell::new(None);
            let newest_dmabuf: std::cell::RefCell<Option<crate::avdec::DmabufFrame>> =
                std::cell::RefCell::new(None);
            let cap_for = |pts: i64| -> Option<u64> {
                timings
                    .iter()
                    .rev()
                    .find(|(tid, _)| *tid == pts as u32)
                    .and_then(|(_, c)| *c)
            };
            let want_dmabuf = decoder.is_hw() && !shared.dmabuf_disabled.load(Relaxed);
            let res = decoder.feed(
                &f.data,
                f.id as i64,
                want_dmabuf,
                &mut |bgra, w, h, _stride, pts| {
                    *newest_cpu.borrow_mut() = Some(Decoded {
                        w,
                        h,
                        bgra: BgraFrame::from_vec(bgra.to_vec()),
                        capture_us: cap_for(pts),
                    });
                },
                &mut |mut df| {
                    df.capture_us = cap_for(df.pts);
                    *newest_dmabuf.borrow_mut() = Some(df);
                },
            );
            stats.record_decode(now_us().saturating_sub(decode_start));
            match res {
                Ok(()) => {
                    errors = 0;
                    if let Some(dm) = newest_dmabuf.into_inner() {
                        let (w, h) = (dm.width, dm.height);
                        if !shared.has_frame.swap(true, Relaxed) {
                            shared
                                .stream_size
                                .store(((w as u64) << 32) | h as u64, Relaxed);
                        }
                        *shared.latest.lock().unwrap() = Some(DecodedFrame::Dmabuf(dm));
                    } else if let Some(d) = newest_cpu.into_inner() {
                        if !shared.has_frame.swap(true, Relaxed) {
                            shared
                                .stream_size
                                .store(((d.w as u64) << 32) | d.h as u64, Relaxed);
                        }
                        *shared.latest.lock().unwrap() = Some(DecodedFrame::Cpu(d));
                    }
                }
                Err(e) => {
                    errors += 1;
                    eprintln!("decode error (frame {} key={}): {e:#}", f.id, f.key);
                    decoder.flush();
                    last_id = None;
                    skip_until_key = true;
                    input.request_keyframe_throttled();
                    if errors > 30 {
                        *shared.end.lock().unwrap() = Some(format!("画面解码连续失败：{e:#}"));
                        return;
                    }
                }
            }
        }
    }
}

pub fn spawn_events(
    events: Receiver<Event>,
    shared: Arc<Shared>,
    clipboard: bool,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("events".into())
        .spawn(move || {
            while !shared.stop.load(Relaxed) {
                match events.recv_timeout(Duration::from_millis(50)) {
                    Ok(Event::SecondScreen(_)) => {}
                    Ok(Event::Clipboard(t)) => {
                        if clipboard {
                            let mut q = shared.clipboard_in.lock().unwrap();
                            q.push(t);
                            if q.len() > 8 {
                                q.remove(0);
                            }
                        }
                    }
                    Ok(Event::ClipboardFiles(clip)) => {
                        if clipboard {
                            shared.clip_events.lock().unwrap().push(clip);
                        }
                    }
                    Ok(Event::CursorShape {
                        id,
                        hot_x,
                        hot_y,
                        w,
                        h,
                        bgra,
                        display_w,
                    }) => {
                        shared.shapes.lock().unwrap().insert(
                            id,
                            CursorShape {
                                hot_x,
                                hot_y,
                                w,
                                h,
                                bgra,
                                display_w,
                            },
                        );
                        // A new shape is immediately current; hosts only send CursorSet for a
                        // shape id that was already sent before.
                        *shared.cursor_set.lock().unwrap() = Some(id);
                        shared.shape_version.fetch_add(1, Relaxed);
                        shared.cursor_version.fetch_add(1, Relaxed);
                    }
                    Ok(Event::CursorSet(id)) => {
                        *shared.cursor_set.lock().unwrap() = Some(id);
                        shared.cursor_version.fetch_add(1, Relaxed);
                    }
                    Ok(Event::Privacy(state, why)) => {
                        shared.privacy_events.lock().unwrap().push((state, why))
                    }
                    Ok(Event::StreamTargets { .. }) => {}
                    Ok(Event::Bye(code)) => shared
                        .notices
                        .lock()
                        .unwrap()
                        .push(bye_message(code).to_string()),
                    Ok(Event::SecureDesktop(on)) => shared.secure.store(on, Relaxed),
                    Ok(Event::InputBlocked(app)) => *shared.input_blocked.lock().unwrap() = app,
                    Ok(Event::Chroma(on)) => shared.chroma.store(on as i32, Relaxed),
                    Ok(Event::HostError { text, .. }) => {
                        if !shared.stop.load(Relaxed) {
                            *shared.end.lock().unwrap() = Some(text);
                        }
                        break;
                    }
                    Ok(Event::Notice(t)) => shared.notices.lock().unwrap().push(t),
                    Ok(Event::Disconnected(msg)) => {
                        if !shared.stop.load(Relaxed) {
                            *shared.end.lock().unwrap() = Some(msg);
                        }
                        break;
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => {
                        if !shared.stop.load(Relaxed) {
                            *shared.end.lock().unwrap() = Some("与被控端的连接已断开".to_string());
                        }
                        break;
                    }
                }
            }
        })
        .expect("spawn events thread")
}
