//! Rust side of `native/vaenc.c`: hardware H.264 / HEVC encoding with the VAAPI encoders of
//! the system FFmpeg. BGRA frames (from the capture) go in; Annex-B access units come out.

use anyhow::{anyhow, bail, Result};
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::PathBuf;

#[repr(C)]
struct VaEnc {
    _private: [u8; 0],
}

type OutCb = unsafe extern "C" fn(*mut c_void, *const u8, usize, c_int);

extern "C" {
    fn vaenc_new(
        hevc: c_int,
        device: *const c_char,
        src_w: c_int,
        src_h: c_int,
        out_w: c_int,
        out_h: c_int,
        fps: c_int,
        kbps: c_int,
        err: *mut *mut c_char,
    ) -> *mut VaEnc;
    fn vaenc_free(e: *mut VaEnc);
    fn vaenc_set_rate(e: *mut VaEnc, fps: c_int, kbps: c_int);
    fn vaenc_encode(
        e: *mut VaEnc,
        src: *const u8,
        src_len: usize,
        stride: c_int,
        force_key: c_int,
        pts: i64,
        out: OutCb,
        ud: *mut c_void,
        err: *mut *mut c_char,
    ) -> c_int;
    fn vaenc_probe(device: *const c_char, hevc: c_int) -> c_int;
}

unsafe fn take_err(p: *mut c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    let s = CStr::from_ptr(p).to_string_lossy().into_owned();
    libc::free(p as *mut c_void);
    Some(s)
}

/// A hardware encoder for one codec, source size and output size.
pub struct Encoder {
    raw: *mut VaEnc,
    src: (u32, u32),
}

// The C encoder is only used under the worker's mutex; moving it between threads is fine.
unsafe impl Send for Encoder {}

impl Encoder {
    pub fn new(
        hevc: bool,
        device: &str,
        src: (u32, u32),
        out: (u32, u32),
        fps: u32,
        kbps: u32,
    ) -> Result<Encoder> {
        let dev = CString::new(device).map_err(|_| anyhow!("bad device path"))?;
        let mut err: *mut c_char = std::ptr::null_mut();
        let raw = unsafe {
            vaenc_new(
                hevc as c_int,
                dev.as_ptr(),
                src.0 as c_int,
                src.1 as c_int,
                out.0 as c_int,
                out.1 as c_int,
                fps.max(1) as c_int,
                kbps.max(500) as c_int,
                &mut err,
            )
        };
        if raw.is_null() {
            let why = unsafe { take_err(err) }.unwrap_or_else(|| "unknown error".into());
            bail!(
                "VAAPI {} 编码器打不开（{device}）: {why}",
                if hevc { "HEVC" } else { "H.264" }
            );
        }
        Ok(Encoder {
            raw,
            src: (src.0, src.1),
        })
    }

    /// The captured frame size this encoder was built for.
    pub fn source(&self) -> (u32, u32) {
        self.src
    }

    pub fn set_rate(&mut self, fps: u32, kbps: u32) {
        unsafe { vaenc_set_rate(self.raw, fps.max(1) as c_int, kbps.max(500) as c_int) };
    }

    /// Encodes one BGRA frame; `out` is called once per access unit with whether it is a keyframe.
    pub fn encode(
        &mut self,
        bgra: &[u8],
        stride: u32,
        force_key: bool,
        pts_us: i64,
        out: &mut dyn FnMut(&[u8], bool),
    ) -> Result<()> {
        validate_frame(self.src, bgra, stride)?;
        struct Ctx<'a> {
            f: &'a mut dyn FnMut(&[u8], bool),
        }
        unsafe extern "C" fn cb(ud: *mut c_void, data: *const u8, len: usize, key: c_int) {
            let ctx = &mut *(ud as *mut Ctx);
            let slice = std::slice::from_raw_parts(data, len);
            (ctx.f)(slice, key != 0);
        }
        let mut ctx = Ctx { f: out };
        let mut err: *mut c_char = std::ptr::null_mut();
        let r = unsafe {
            vaenc_encode(
                self.raw,
                bgra.as_ptr(),
                bgra.len(),
                stride as c_int,
                force_key as c_int,
                pts_us,
                cb,
                &mut ctx as *mut Ctx as *mut c_void,
                &mut err,
            )
        };
        if r < 0 {
            let why = unsafe { take_err(err) }.unwrap_or_else(|| "unknown error".into());
            return Err(anyhow!("encode: {why}"));
        }
        if let Some(e) = unsafe { take_err(err) } {
            return Err(anyhow!("encode: {e}"));
        }
        Ok(())
    }
}

/// Checks that a captured frame really contains a full frame of the encoder's source size. A
/// mode change on the output can deliver a smaller SHM buffer; never hand that to sws_scale.
pub fn validate_frame(src: (u32, u32), bgra: &[u8], stride: u32) -> Result<()> {
    let (w, h) = src;
    if w == 0 || h == 0 || w > i32::MAX as u32 || h > i32::MAX as u32 {
        bail!("invalid encoder source size {}x{}", w, h);
    }
    let min_stride = w
        .checked_mul(4)
        .ok_or_else(|| anyhow!("frame width overflow"))?;
    if stride < min_stride {
        bail!("frame stride {stride} is smaller than width {w} × 4 ({min_stride})");
    }
    let need = (stride as usize)
        .checked_mul(h as usize)
        .ok_or_else(|| anyhow!("frame buffer size overflow"))?;
    if bgra.len() < need {
        bail!(
            "frame buffer is too small: {} bytes, need {need} for {}x{} (stride {stride})",
            bgra.len(),
            w,
            h
        );
    }
    Ok(())
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { vaenc_free(self.raw) };
    }
}

fn render_nodes() -> Vec<String> {
    let mut v: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with("renderD"))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v.into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}

/// The first DRM render node whose VAAPI encoder opens for H.264, and whether HEVC also opens.
pub fn find_device() -> Result<(String, bool)> {
    for dev in render_nodes() {
        let c = CString::new(dev.as_str()).unwrap();
        let h264 = unsafe { vaenc_probe(c.as_ptr(), 0) } != 0;
        if h264 {
            let hevc = unsafe { vaenc_probe(c.as_ptr(), 1) } != 0;
            return Ok((dev, hevc));
        }
    }
    bail!(
        "没有可用的 VAAPI 硬件编码器（需要 Intel/AMD 显卡和相应的 VAAPI 驱动，/dev/dri/renderD*）"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_validation_rejects_short_and_mismatched_frames() {
        let src = (320, 240);
        let stride = 320 * 4;
        let good = vec![0u8; stride as usize * 240];
        assert!(validate_frame(src, &good, stride).is_ok());

        // Short buffer (truncated frame).
        assert!(validate_frame(src, &good[..good.len() - 1], stride).is_err());
        // Stride smaller than width * 4.
        assert!(validate_frame(src, &good, stride - 4).is_err());
        // Smaller capture mode handed to an encoder built for a larger source.
        let shrunk = vec![0u8; (160 * 4) as usize * 120];
        assert!(validate_frame(src, &shrunk, 160 * 4).is_err());
        // Overflow in stride * height cannot wrap around to a small length.
        let huge = (u32::MAX, 2);
        assert!(validate_frame(huge, &good, u32::MAX).is_err());
        // Zero dimensions are rejected.
        assert!(validate_frame((0, 240), &good, stride).is_err());
    }

    #[test]
    fn vaapi_encoder_rejects_short_and_shrunk_frames_before_ffi() {
        let Ok((device, _)) = find_device() else {
            return; // no VAAPI device in this environment
        };
        let Ok(mut enc) = Encoder::new(false, &device, (320, 240), (320, 240), 30, 800) else {
            return;
        };
        let stride = 320 * 4;
        let good = vec![0u8; stride as usize * 240];
        enc.encode(&good, stride, true, 0, &mut |_, _| {}).unwrap();

        // A truncated frame and a smaller-mode frame are both rejected without reading past
        // their end in sws_scale.
        let short = vec![0u8; good.len() - 4];
        assert!(enc
            .encode(&short, stride, false, 1, &mut |_, _| {})
            .is_err());
        let shrunk_stride = 160 * 4;
        let shrunk = vec![0u8; shrunk_stride as usize * 120];
        assert!(enc
            .encode(&shrunk, shrunk_stride, false, 2, &mut |_, _| {})
            .is_err());
    }
}
