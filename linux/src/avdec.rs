//! H.264 / HEVC decoder for the desktop viewer (`native/avdec.c`): VAAPI hardware decoding when
//! available, with automatic fallback to the software decoder.

use anyhow::{anyhow, bail, Result};
use std::ffi::{c_char, c_int, c_void, CStr};

#[repr(C)]
struct AvDec {
    _private: [u8; 0],
}

type OutCb = unsafe extern "C" fn(*mut c_void, *const u8, c_int, c_int, c_int, i64);
type DmabufCb = unsafe extern "C" fn(*mut c_void, *mut c_void);

#[repr(C)]
struct UulanDmabuf {
    _private: [u8; 0],
}

extern "C" {
    fn avdec_new(hevc: c_int, err: *mut *mut c_char) -> *mut AvDec;
    fn avdec_is_hw(d: *mut AvDec) -> c_int;
    fn avdec_free(d: *mut AvDec);
    fn avdec_flush(d: *mut AvDec);
    fn avdec_feed_nv12(
        d: *mut AvDec,
        pkt: *const u8,
        len: c_int,
        pts: i64,
        out: unsafe extern "C" fn(
            *mut c_void,
            *const u8,
            *const u8,
            c_int,
            c_int,
            c_int,
            c_int,
            i64,
        ),
        ud: *mut c_void,
        err: *mut *mut c_char,
    ) -> c_int;
    fn avdec_feed(
        d: *mut AvDec,
        pkt: *const u8,
        len: c_int,
        pts: i64,
        want_dmabuf: c_int,
        dout: DmabufCb,
        out: OutCb,
        ud: *mut c_void,
        err: *mut *mut c_char,
    ) -> c_int;
    fn uulan_dmabuf_read(
        f: *mut UulanDmabuf,
        fourcc: *mut u32,
        modifier: *mut u64,
        n_planes: *mut c_int,
        fds: *mut c_int,
        strides: *mut u32,
        offsets: *mut u32,
        width: *mut c_int,
        height: *mut c_int,
        pts: *mut i64,
    ) -> c_int;
    fn uulan_dmabuf_free(f: *mut UulanDmabuf);
}

/// Releases a raw dmabuf frame and its dup'ed fds (used by the GTK dmabuf texture callback).
pub unsafe fn release_dmabuf_raw(ptr: usize, fds: [i32; 4], n_planes: usize) {
    if ptr == 0 {
        return;
    }
    for i in 0..n_planes.min(4) {
        if fds[i] >= 0 {
            libc::close(fds[i]);
        }
    }
    uulan_dmabuf_free(ptr as *mut UulanDmabuf);
}

/// A decoded frame mapped as DRM PRIME. Safe to move to the GTK thread: it owns dup'ed fds and
/// the mapped AVFrame reference until dropped.
pub struct DmabufFrame {
    ptr: usize,
    pub fourcc: u32,
    pub modifier: u64,
    pub n_planes: usize,
    pub fds: [i32; 4],
    pub strides: [u32; 4],
    pub offsets: [u32; 4],
    pub width: u32,
    pub height: u32,
    pub pts: i64,
    pub capture_us: Option<u64>,
}

unsafe impl Send for DmabufFrame {}

impl DmabufFrame {
    /// Hands the raw frame and fds to the texture release callback, disarming Drop.
    pub fn into_parts(
        mut self,
    ) -> (
        usize,
        u32,
        u64,
        usize,
        [i32; 4],
        [u32; 4],
        [u32; 4],
        u32,
        u32,
        Option<u64>,
    ) {
        let parts = (
            self.ptr,
            self.fourcc,
            self.modifier,
            self.n_planes,
            self.fds,
            self.strides,
            self.offsets,
            self.width,
            self.height,
            self.capture_us,
        );
        self.ptr = 0;
        self.fds = [-1; 4];
        parts
    }
}

impl Drop for DmabufFrame {
    fn drop(&mut self) {
        if self.ptr != 0 {
            for i in 0..self.n_planes.min(4) {
                if self.fds[i] >= 0 {
                    unsafe { libc::close(self.fds[i]) };
                }
            }
            unsafe { uulan_dmabuf_free(self.ptr as *mut UulanDmabuf) };
        }
    }
}

fn take_err(err: *mut c_char) -> Option<String> {
    if err.is_null() {
        None
    } else {
        unsafe {
            let s = CStr::from_ptr(err).to_string_lossy().into_owned();
            libc::free(err as *mut c_void);
            Some(s)
        }
    }
}

pub struct Decoder {
    raw: *mut AvDec,
}

unsafe impl Send for Decoder {}

struct Ctx<'a> {
    out: &'a mut dyn FnMut(&[u8], u32, u32, u32, i64),
    dmabuf: &'a mut dyn FnMut(DmabufFrame),
}

unsafe extern "C" fn dmabuf_cb(ud: *mut c_void, raw: *mut c_void) {
    if raw.is_null() {
        return;
    }
    let ctx = &mut *(ud as *mut Ctx);
    let f = raw as *mut UulanDmabuf;
    let (mut fourcc, mut modifier, mut n_planes, mut w, mut h, mut pts) =
        (0u32, 0u64, 0i32, 0i32, 0i32, 0i64);
    let (mut fds, mut strides, mut offsets) = ([0i32; 4], [0u32; 4], [0u32; 4]);
    let r = unsafe {
        uulan_dmabuf_read(
            f,
            &mut fourcc,
            &mut modifier,
            &mut n_planes,
            fds.as_mut_ptr(),
            strides.as_mut_ptr(),
            offsets.as_mut_ptr(),
            &mut w,
            &mut h,
            &mut pts,
        )
    };
    if r != 0 || w <= 0 || h <= 0 || n_planes <= 0 {
        unsafe {
            for i in 0..4 {
                if fds[i] >= 0 {
                    libc::close(fds[i]);
                }
            }
            uulan_dmabuf_free(f);
        }
        return;
    }
    (ctx.dmabuf)(DmabufFrame {
        ptr: f as usize,
        fourcc,
        modifier,
        n_planes: n_planes as usize,
        fds,
        strides,
        offsets,
        width: w as u32,
        height: h as u32,
        pts,
        capture_us: None,
    });
}

unsafe extern "C" fn out_cb(
    ud: *mut c_void,
    bgra: *const u8,
    w: c_int,
    h: c_int,
    stride: c_int,
    pts: i64,
) {
    let ctx = &mut *(ud as *mut Ctx);
    if w > 0 && h > 0 && stride >= w * 4 && !bgra.is_null() {
        let len = (h as usize) * (stride as usize);
        (ctx.out)(
            std::slice::from_raw_parts(bgra, len),
            w as u32,
            h as u32,
            stride as u32,
            pts,
        );
    }
}

struct Nv12Ctx<'a> {
    out: &'a mut dyn FnMut(&[u8], &[u8], u32, u32, u32, u32, i64),
}

unsafe extern "C" fn nv12_cb(
    ud: *mut c_void,
    y: *const u8,
    uv: *const u8,
    w: c_int,
    h: c_int,
    y_stride: c_int,
    uv_stride: c_int,
    pts: i64,
) {
    if y.is_null() || uv.is_null() || w <= 0 || h <= 0 || y_stride < w || uv_stride < w {
        return;
    }
    let ctx = &mut *(ud as *mut Nv12Ctx);
    let ylen = (y_stride as usize) * (h as usize);
    let uvlen = (uv_stride as usize) * (h as usize / 2);
    let ys = std::slice::from_raw_parts(y, ylen);
    let uvs = std::slice::from_raw_parts(uv, uvlen);
    (ctx.out)(
        ys,
        uvs,
        w as u32,
        h as u32,
        y_stride as u32,
        uv_stride as u32,
        pts,
    );
}

impl Decoder {
    pub fn new(hevc: bool) -> Result<Self> {
        let mut err: *mut c_char = std::ptr::null_mut();
        let raw = unsafe { avdec_new(hevc as c_int, &mut err) };
        if raw.is_null() {
            return Err(anyhow!(
                take_err(err).unwrap_or_else(|| "decoder open failed".into())
            ));
        }
        Ok(Decoder { raw })
    }

    /// True when libavcodec is decoding through VAAPI (false: software fallback).
    pub fn is_hw(&self) -> bool {
        unsafe { avdec_is_hw(self.raw) != 0 }
    }

    /// Feed one access unit and return its picture as raw NV12 (studio range, no colour
    /// conversion). Used by the region-update compositor for atlases and full-size pictures.
    #[allow(clippy::too_many_arguments)]
    pub fn feed_nv12(
        &mut self,
        packet: &[u8],
        pts: i64,
        out: &mut dyn FnMut(&[u8], &[u8], u32, u32, u32, u32, i64),
    ) -> Result<()> {
        let len: c_int = packet
            .len()
            .try_into()
            .map_err(|_| anyhow!("packet too large"))?;
        let mut ctx = Nv12Ctx { out };
        let mut err: *mut c_char = std::ptr::null_mut();
        let r = unsafe {
            avdec_feed_nv12(
                self.raw,
                packet.as_ptr(),
                len,
                pts,
                nv12_cb,
                &mut ctx as *mut Nv12Ctx as *mut c_void,
                &mut err,
            )
        };
        if r < 0 {
            let msg = take_err(err).unwrap_or_else(|| "decode failed".into());
            bail!(msg);
        }
        if let Some(e) = take_err(err) {
            bail!(e);
        }
        Ok(())
    }
    /// Feeds one access unit. Calls `out_cpu` with BGRA pictures, or `out_dmabuf` with DRM PRIME
    /// frames when `want_dmabuf` and VAAPI decoding is active (falling back to CPU otherwise).
    pub fn feed(
        &mut self,
        packet: &[u8],
        pts: i64,
        want_dmabuf: bool,
        out_cpu: &mut dyn FnMut(&[u8], u32, u32, u32, i64),
        out_dmabuf: &mut dyn FnMut(DmabufFrame),
    ) -> Result<()> {
        let len: c_int = packet
            .len()
            .try_into()
            .map_err(|_| anyhow!("packet too large"))?;
        let mut ctx = Ctx {
            out: out_cpu,
            dmabuf: out_dmabuf,
        };
        let mut err: *mut c_char = std::ptr::null_mut();
        let r = unsafe {
            avdec_feed(
                self.raw,
                packet.as_ptr(),
                len,
                pts,
                want_dmabuf as c_int,
                dmabuf_cb,
                out_cb,
                &mut ctx as *mut Ctx as *mut c_void,
                &mut err,
            )
        };
        if r < 0 {
            let msg = take_err(err).unwrap_or_else(|| "decode failed".into());
            bail!(msg);
        }
        if let Some(e) = take_err(err) {
            bail!(e);
        }
        Ok(())
    }

    pub fn flush(&mut self) {
        unsafe { avdec_flush(self.raw) }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { avdec_free(self.raw) }
    }
}
