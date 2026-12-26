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
    fn uulan_nv12_to_bgra(
        y: *const u8,
        ys: c_int,
        uv: *const u8,
        uvs: c_int,
        w: c_int,
        h: c_int,
        packed: c_int,
        dst: *mut u8,
        dst_stride: c_int,
    ) -> c_int;
}

/// Calls the C converter directly (no Rust-side slicing) for one worker slice.
unsafe fn convert_worker_slice(
    y: *const u8,
    ys: c_int,
    uv: *const u8,
    uvs: c_int,
    w: c_int,
    h: c_int,
    dst: *mut u8,
    stride: c_int,
) -> bool {
    uulan_nv12_to_bgra(y, ys, uv, uvs, w, h, 0, dst, stride) == 0
}

/// Converts an NV12 picture (or the packed 4:4:4 atlas layout) into BGRA with libswscale.
/// Returns false when the buffer is too small, the geometry is invalid, or swscale refuses it.
pub fn nv12_to_bgra(
    y: &[u8],
    ys: usize,
    uv: &[u8],
    uvs: usize,
    w: u32,
    h: u32,
    packed: bool,
    dst: &mut [u8],
) -> bool {
    // Both layouts are 4:2:0-shaped on the wire (a packed 4:4:4 picture is h rows tall, with
    // Y in the top half and Cr in the bottom half of the Y plane); odd heights would make
    // swscale read a chroma row beyond the buffer.
    if w == 0 || h == 0 || h % 2 != 0 || ys < w as usize || uvs < w as usize {
        return false;
    }
    let (w_us, h_us) = (w as usize, h as usize);
    let room = if packed { h_us / 2 } else { h_us };
    let Some(stride) = w_us.checked_mul(4) else {
        return false;
    };
    let Some(need) = w_us.checked_mul(room).and_then(|v| v.checked_mul(4)) else {
        return false;
    };
    let Some(y_need) = h_us.checked_mul(ys) else {
        return false;
    };
    let uv_rows = if packed { room } else { h_us / 2 };
    let Some(uv_need) = uv_rows.checked_mul(uvs) else {
        return false;
    };
    if dst.len() < need || y.len() < y_need || uv.len() < uv_need {
        return false;
    }
    let (Ok(wc), Ok(hc), Ok(ysc), Ok(uvsc), Ok(stridec)) = (
        c_int::try_from(w),
        c_int::try_from(h),
        c_int::try_from(ys),
        c_int::try_from(uvs),
        c_int::try_from(stride),
    ) else {
        return false;
    };
    // Large full-frame NV12 conversions dominate CPU decode time; libswscale works on one
    // thread, so split the picture into even-height slices with a context per slice. Each
    // worker has its own thread-local SwsContext in the C shim; the output rows are disjoint.
    let threads = if !packed && h >= 512 && w >= 768 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(4)
    } else {
        1
    };
    if threads > 1 {
        let stride = stride as usize;
        let rows_each = ((h as usize / threads) / 2 * 2).max(2);
        let dst = &mut dst[..need];
        let done = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for (i, chunk) in dst.chunks_mut(rows_each * stride).enumerate() {
                let y0 = i * rows_each;
                let rows = chunk.len() / stride;
                if rows == 0 || rows % 2 != 0 {
                    continue;
                }
                let y_slice = &y[y0 * ys..(y0 + rows) * ys];
                let uv_slice = &uv[(y0 / 2) * uvs..((y0 + rows) / 2) * uvs];
                let rows_c = rows as c_int;
                handles.push(scope.spawn(move || unsafe {
                    convert_worker_slice(
                        y_slice.as_ptr(),
                        ysc,
                        uv_slice.as_ptr(),
                        uvsc,
                        wc,
                        rows_c,
                        chunk.as_mut_ptr(),
                        stridec,
                    )
                }));
            }
            handles.into_iter().all(|h| h.join().unwrap_or(false))
        });
        return done;
    }
    unsafe {
        uulan_nv12_to_bgra(
            y.as_ptr(),
            ysc,
            uv.as_ptr(),
            uvsc,
            wc,
            hc,
            packed as c_int,
            dst.as_mut_ptr(),
            stridec,
        ) == 0
    }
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

#[cfg(test)]
mod tests {
    use super::nv12_to_bgra;

    #[test]
    fn packed_conversion_rejects_truncated_planes_and_bad_geometry() {
        let (w, h, ys, uvs) = (4u32, 4u32, 4usize, 4usize);
        let mut dst = vec![0u8; (w * (h / 2) * 4) as usize];
        let y = vec![126u8; (h as usize) * ys];
        let uv = vec![128u8; (h as usize / 2) * uvs];

        // Old check accepted only the top Y half; C also reads Cr from the bottom half.
        assert!(!nv12_to_bgra(&y[..8], ys, &uv, uvs, w, h, true, &mut dst));
        assert!(!nv12_to_bgra(
            &y,
            ys,
            &uv[..uv.len() - 1],
            uvs,
            w,
            h,
            true,
            &mut dst
        ));
        assert!(nv12_to_bgra(&y, ys, &uv, uvs, w, h, true, &mut dst));

        // Strides must cover a row, and packed heights must be even.
        assert!(!nv12_to_bgra(&y, 3, &uv, uvs, w, h, true, &mut dst));
        assert!(!nv12_to_bgra(&y, ys, &uv, 3, w, h, true, &mut dst));
        assert!(!nv12_to_bgra(&y, ys, &uv, uvs, w, 3, true, &mut dst));
        let short = dst.len() - 1;
        assert!(!nv12_to_bgra(
            &y,
            ys,
            &uv,
            uvs,
            w,
            h,
            true,
            &mut dst[..short]
        ));

        // Values that do not fit the C ABI/overflowing sizes are rejected before FFI.
        assert!(!nv12_to_bgra(
            &y,
            usize::MAX,
            &uv,
            uvs,
            w,
            h,
            true,
            &mut dst
        ));
        assert!(!nv12_to_bgra(&y, ys, &uv, uvs, u32::MAX, 2, true, &mut dst));
    }

    #[test]
    fn parallel_large_conversion_keeps_rows_aligned() {
        let (w, h) = (800u32, 512u32);
        let (ys, uvs) = (w as usize, w as usize);
        let mut y = vec![126u8; ys * h as usize];
        for row in &mut y[ys * 256..] {
            *row = 200;
        }
        let uv = vec![128u8; uvs * (h as usize / 2)];
        let mut dst = vec![0u8; w as usize * h as usize * 4];
        assert!(nv12_to_bgra(&y, ys, &uv, uvs, w, h, false, &mut dst));
        for row in 0..h as usize {
            let expected = if row < 256 { 128 } else { 214 };
            for px in dst[row * w as usize * 4..(row + 1) * w as usize * 4].chunks_exact(4) {
                assert_eq!(px[3], 255);
                assert!(
                    (px[0] as i32 - expected).abs() <= 4
                        && (px[1] as i32 - expected).abs() <= 4
                        && (px[2] as i32 - expected).abs() <= 4,
                    "row {row}: {px:?}"
                );
            }
        }
    }

    #[test]
    fn packed_conversion_maps_gray_bgra() {
        let (w, h, ys, uvs) = (4u32, 4u32, 4usize, 4usize);
        let mut y = vec![126u8; (h as usize) * ys];
        for b in &mut y[(h as usize / 2) * ys..] {
            *b = 128; // Cr plane packed into the lower half of Y
        }
        let uv = vec![128u8; (h as usize / 2) * uvs];
        let mut dst = vec![0u8; (w * (h / 2) * 4) as usize];
        assert!(nv12_to_bgra(&y, ys, &uv, uvs, w, h, true, &mut dst));
        for px in dst.chunks_exact(4) {
            assert_eq!(px[3], 255);
            assert!(
                px[..3].iter().all(|c| (*c as i32 - 128).abs() <= 2),
                "{px:?}"
            );
        }
    }
}
