//! System sound of the Linux host: the default sink's monitor through PulseAudio / PipeWire's
//! pulse socket (`libpulse-simple`), 48 kHz stereo S16, 10 ms packets.

use std::ffi::{c_char, c_int, c_void, CString};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;
use uulan_core::net::now_us;

#[repr(C)]
pub(crate) struct PaSimple {
    _p: [u8; 0],
}

#[repr(C)]
pub(crate) struct PaSampleSpec {
    pub(crate) format: c_int,
    pub(crate) rate: u32,
    pub(crate) channels: u8,
}

#[repr(C)]
pub(crate) struct PaBufferAttr {
    pub(crate) maxlength: u32,
    pub(crate) tlength: u32,
    pub(crate) prebuf: u32,
    pub(crate) minreq: u32,
    pub(crate) fragsize: u32,
}

extern "C" {
    pub(crate) fn pa_simple_new(
        server: *const c_char,
        name: *const c_char,
        dir: c_int,
        dev: *const c_char,
        stream_name: *const c_char,
        ss: *const PaSampleSpec,
        map: *const c_void,
        attr: *const PaBufferAttr,
        error: *mut c_int,
    ) -> *mut PaSimple;
    pub(crate) fn pa_simple_write(
        s: *mut PaSimple,
        data: *const c_void,
        bytes: usize,
        error: *mut c_int,
    ) -> c_int;
    fn pa_simple_read(
        s: *mut PaSimple,
        data: *mut c_void,
        bytes: usize,
        error: *mut c_int,
    ) -> c_int;
    pub(crate) fn pa_simple_free(s: *mut PaSimple);
}

const PA_STREAM_RECORD: c_int = 2;
const PA_SAMPLE_S16LE: c_int = 3;

pub struct PulseAudio {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl PulseAudio {
    pub fn start(out: uulan_host_core::FrameOut) -> Option<PulseAudio> {
        // Probe first: if there is no sound server, don't advertise audio.
        let (name, dev, stream) = (
            CString::new("uulan").unwrap(),
            CString::new("@DEFAULT_SINK@.monitor").unwrap(),
            CString::new("system sound").unwrap(),
        );
        let ss = PaSampleSpec {
            format: PA_SAMPLE_S16LE,
            rate: 48000,
            channels: 2,
        };
        let mut errno = 0;
        let handle = unsafe {
            pa_simple_new(
                std::ptr::null(),
                name.as_ptr(),
                PA_STREAM_RECORD,
                dev.as_ptr(),
                stream.as_ptr(),
                &ss,
                std::ptr::null(),
                std::ptr::null(),
                &mut errno,
            )
        };
        let handle = handle as usize;
        if handle == 0 {
            uulan_host_core::log(format!(
                "audio: PulseAudio / PipeWire-Pulse not available (error {errno})"
            ));
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let st = stop.clone();
        let h = std::thread::Builder::new()
            .name("linux-audio".into())
            .spawn(move || {
                let h = handle as *mut PaSimple;
                let mut buf = vec![0i16; 480 * 2];
                let mut next_at = std::time::Instant::now();
                while !st.load(Relaxed) {
                    let mut e = 0;
                    let r = unsafe {
                        pa_simple_read(h, buf.as_mut_ptr() as *mut c_void, buf.len() * 2, &mut e)
                    };
                    if r < 0 {
                        std::thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    out.send_audio(&buf, 2, 48000, now_us());
                    // Keep the pacing close to real time even if the capture returns in bursts.
                    next_at += Duration::from_millis(10);
                    let now = std::time::Instant::now();
                    if next_at > now {
                        std::thread::sleep((next_at - now).min(Duration::from_millis(10)));
                    } else {
                        next_at = now;
                    }
                }
                unsafe { pa_simple_free(h) };
            })
            .ok()?;
        Some(PulseAudio {
            stop,
            thread: Some(h),
        })
    }
}

impl uulan_host_core::Service for PulseAudio {
    fn stop(&self) {
        self.stop.store(true, Relaxed);
    }
}

impl Drop for PulseAudio {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(h) = self.thread.take() {
            // pa_simple_read blocks until the next 10 ms of sound arrives, so this joins quickly.
            let _ = h.join();
        }
    }
}
