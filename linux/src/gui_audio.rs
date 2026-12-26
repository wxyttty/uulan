use crate::audio::{
    pa_simple_free, pa_simple_new, pa_simple_write, PaBufferAttr, PaSampleSpec, PaSimple,
};
use anyhow::{bail, Context, Result};
use std::ffi::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;
use uulan_core::audio::AudioQueue;

const PA_STREAM_PLAYBACK: c_int = 1;
const PA_SAMPLE_S16LE: c_int = 3;
const RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
/// PCM queued in PulseAudio: two 10 ms writes, so a late write does not underrun.
const TARGET_LATENCY_MS: usize = 20;
const PREBUFFER_MS: u32 = 30;

fn open() -> Result<*mut PaSimple> {
    let name = b"uulan\0";
    let stream = b"remote audio\0";
    let ss = PaSampleSpec {
        format: PA_SAMPLE_S16LE,
        rate: RATE,
        channels: CHANNELS as u8,
    };
    let tlength = (RATE as usize * CHANNELS as usize * 2 * TARGET_LATENCY_MS / 1000) as u32;
    let attr = PaBufferAttr {
        maxlength: u32::MAX,
        tlength,
        prebuf: u32::MAX,
        minreq: u32::MAX,
        fragsize: u32::MAX,
    };
    let mut err: c_int = 0;
    let h = unsafe {
        pa_simple_new(
            std::ptr::null(),
            name.as_ptr() as *const c_char,
            PA_STREAM_PLAYBACK,
            std::ptr::null(),
            stream.as_ptr() as *const c_char,
            &ss,
            std::ptr::null(),
            &attr,
            &mut err,
        )
    };
    if h.is_null() {
        bail!("打开 PulseAudio 播放失败（错误码 {err}）");
    }
    Ok(h)
}

pub fn spawn(queue: Arc<AudioQueue>, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    thread::Builder::new()
        .name("audio-out".into())
        .spawn(move || {
            let mut backoff = 500u64;
            while !stop.load(Relaxed) {
                match play(&queue, &stop) {
                    Ok(()) => break,
                    Err(e) => {
                        eprintln!("audio out: {e:#}");
                        // A user who starts PipeWire later gets sound without restarting the session.
                        for _ in 0..(backoff / 100).max(1) {
                            if stop.load(Relaxed) {
                                return;
                            }
                            thread::sleep(Duration::from_millis(100));
                        }
                        backoff = (backoff * 2).min(5000);
                    }
                }
            }
        })
        .expect("spawn audio-out thread")
}

fn play(queue: &AudioQueue, stop: &AtomicBool) -> Result<()> {
    let h = open().context("audio playback")?;
    let mut out = vec![0i16; (RATE as usize / 100) * CHANNELS as usize]; // 10 ms
    let result = (|| -> Result<()> {
        while !stop.load(Relaxed) {
            if queue.format() != Some((RATE, CHANNELS)) {
                out.fill(0);
            } else {
                let need = out.len();
                let n = queue.pull(&mut out, need, PREBUFFER_MS);
                if n == 0 {
                    out.fill(0);
                }
            }
            let bytes = out.len() * 2;
            let mut err: c_int = 0;
            let r = unsafe { pa_simple_write(h, out.as_ptr() as *const c_void, bytes, &mut err) };
            if r < 0 {
                bail!("写入音频失败（错误码 {err}）");
            }
        }
        Ok(())
    })();
    unsafe { pa_simple_free(h) };
    result
}
