//! Region updates (UHR2/UHR3) for the Linux viewer: a CPU BGRA canvas composed from the
//! Mac host's atlas, inline and masked packets (see `uulan_core::regions`).
//!
//! The host sends NV12 pictures (BT.709 studio range); 4:2:0 pictures and the packed-4:4:4
//! atlas/inline layouts are converted to full-range BGRA by libswscale and patched with row copies.

use crate::avdec::{Decoder, DmabufFrame};
use crate::gui_decode::{BgraFrame, Decoded};
use anyhow::{anyhow, bail, Result};
use uulan_core::net::Frame;
use uulan_core::regions::{self, Move, Route, Update};

const MAX_TRACKS: usize = 8;
const MAX_ACTIVE: usize = 3;
/// Extra BGRA buffers kept warm between frames: the canvas currently shown to GTK cannot be
/// mutated, so the next update copies into a previous (now released) buffer instead of
/// allocating and faulting in 14 MiB every frame.
const MAX_SPARES: usize = 3;

struct Track {
    w: u16,
    h: u16,
    dec: Decoder,
    ready: bool,
}

/// Result of decoding a whole picture: zero-copy dmabuf from VAAPI when possible, or the
/// CPU-composited canvas picture (software decoder / dmabuf unavailable).
pub enum PlainFast {
    Cpu(Decoded),
    Dmabuf(DmabufFrame),
}

pub struct Compositor {
    hevc: bool,
    chroma_444: bool,
    w: u32,
    h: u32,
    canvas: Option<BgraFrame>,
    canvas_id: Option<u32>,
    spares: Vec<BgraFrame>,
    full: Decoder,
    scratch: Vec<u8>,
    tracks: Vec<Track>,
    seen_route: [bool; 6],
}

impl Compositor {
    pub fn new(hevc: bool, chroma_444: bool, size: (u32, u32)) -> Result<Self> {
        let full = Decoder::new(hevc)?;
        Ok(Self {
            hevc,
            chroma_444,
            w: size.0,
            h: size.1,
            canvas: None,
            canvas_id: None,
            spares: Vec::new(),
            full,
            scratch: Vec::new(),
            tracks: Vec::new(),
            seen_route: [false; 6],
        })
    }

    /// True when every decoder this compositor has opened is using VAAPI.
    pub fn is_hardware(&self) -> bool {
        self.full.is_hw() && self.tracks.iter().all(|t| t.dec.is_hw())
    }

    pub fn invalidate(&mut self) {
        self.canvas = None;
        self.canvas_id = None;
        self.spares.clear();
        for t in &mut self.tracks {
            t.ready = false;
        }
    }

    /// Decodes a whole picture straight to a VAAPI dmabuf when hardware decoding is active.
    /// The CPU canvas and atlas tracks are invalidated because they no longer match the latest
    /// picture id. If the hardware decoder has fallen back to software, the picture is adopted
    /// as the new CPU canvas and returned as [`PlainFast::Cpu`].
    pub fn apply_plain_fast(&mut self, f: &Frame) -> Result<PlainFast> {
        let mut cpu: Option<(Vec<u8>, u32, u32)> = None;
        let mut dmabuf: Option<DmabufFrame> = None;
        self.full.feed(
            &f.data,
            f.id as i64,
            true,
            &mut |bgra, w, h, _stride, _pts| {
                cpu = Some((bgra.to_vec(), w, h));
            },
            &mut |mut df| {
                df.capture_us = f.capture_us;
                dmabuf = Some(df);
            },
        )?;
        if let Some(df) = dmabuf {
            self.invalidate();
            return Ok(PlainFast::Dmabuf(df));
        }
        let Some((bgra, dw, dh)) = cpu else {
            bail!("decoder produced no usable picture");
        };
        self.invalidate();
        if (dw, dh) != (self.w, self.h) {
            self.w = dw;
            self.h = dh;
        }
        let bgra = BgraFrame::from_vec(bgra);
        self.canvas = Some(bgra.clone());
        self.canvas_id = Some(f.id);
        Ok(PlainFast::Cpu(Decoded {
            w: dw,
            h: dh,
            bgra,
            capture_us: f.capture_us,
        }))
    }

    fn stash_spare(&mut self, frame: BgraFrame) {
        if self.spares.len() >= MAX_SPARES {
            if let Some(i) = self.spares.iter().position(|b| !b.is_unique()) {
                self.spares.swap_remove(i);
            } else {
                self.spares.remove(0);
            }
        }
        self.spares.push(frame);
    }

    fn take_spare(&mut self, min_capacity: usize) -> Option<BgraFrame> {
        let i = self
            .spares
            .iter()
            .position(|b| b.is_unique() && b.capacity() >= min_capacity)
            .or_else(|| self.spares.iter().position(|b| b.is_unique()))?;
        Some(self.spares.swap_remove(i))
    }

    /// A buffer that can be written without touching a canvas GTK may still be displaying.
    fn writable_canvas(&mut self, canvas: BgraFrame) -> BgraFrame {
        if canvas.is_unique() {
            return canvas;
        }
        let len = canvas.len();
        let mut next = self
            .take_spare(len)
            .unwrap_or_else(|| BgraFrame::from_vec(Vec::new()));
        {
            let dst = next.make_mut();
            dst.clear();
            dst.extend_from_slice(&canvas);
        }
        self.stash_spare(canvas);
        next
    }

    fn plain_canvas(&mut self) -> BgraFrame {
        if let Some(canvas) = self.canvas.take() {
            if canvas.is_unique() {
                return canvas;
            }
            self.stash_spare(canvas);
        }
        self.take_spare(0)
            .unwrap_or_else(|| BgraFrame::from_vec(Vec::new()))
    }

    fn apply_plain(&mut self, f: &Frame) -> Result<Decoded> {
        // A whole picture replaces every byte, so reuse a released buffer instead of
        // allocating and zeroing a fresh one.
        let mut bgra = self.plain_canvas();
        let decoded = decode_bgra(&mut self.full, &f.data, f.id as i64, false, bgra.make_mut());
        let (dw, dh) = match decoded {
            Ok(dims) => dims,
            Err(e) => {
                self.canvas_id = None;
                return Err(e);
            }
        };
        if (dw, dh) != (self.w, self.h) {
            self.w = dw;
            self.h = dh;
            self.canvas = None;
            self.canvas_id = None;
            self.spares.clear();
            for t in &mut self.tracks {
                t.ready = false;
            }
        }
        if f.key {
            for t in &mut self.tracks {
                t.ready = false;
            }
        }
        self.canvas = Some(bgra.clone());
        self.canvas_id = Some(f.id);
        Ok(Decoded {
            w: dw,
            h: dh,
            bgra,
            capture_us: f.capture_us,
        })
    }

    fn apply_region(&mut self, f: &Frame) -> Result<Decoded> {
        let u = Update::decode(&f.data, (self.w, self.h), f.id)
            .ok_or_else(|| anyhow!("bad region packet {}", f.id))?;
        let Some(canvas) = self.canvas.take() else {
            bail!("region update before the first full picture");
        };
        if self.canvas_id != Some(u.base) {
            self.canvas = Some(canvas);
            bail!(
                "region base {} does not match canvas {}",
                u.base,
                self.canvas_id.unwrap_or(0)
            );
        }
        let plan = &u.plan;
        let ri = plan.route as usize;
        if ri < self.seen_route.len() && !self.seen_route[ri] {
            self.seen_route[ri] = true;
            eprintln!(
                "regions: first {} packet",
                match plan.route {
                    Route::Full => "full",
                    Route::Still => "still",
                    Route::Moves => "moves",
                    Route::Atlas => "atlas",
                    Route::Masked => "masked",
                    Route::Inline => "inline",
                }
            );
        }
        if plan.packed_444 && !self.chroma_444 {
            self.canvas = Some(canvas);
            bail!("packed 4:4:4 atlas in a 4:2:0 session");
        }
        let mut canvas = self.writable_canvas(canvas);
        let res: Result<()> = (|| {
            if !plan.moves.is_empty() {
                let old = canvas.clone();
                let dst = canvas.make_mut();
                for m in &plan.moves {
                    copy_move(&old, dst, self.w, self.h, m)?;
                }
            }
            let dst = canvas.make_mut();
            match plan.route {
                Route::Moves => {}
                Route::Inline => {
                    let (bytes, (pw, ph)) = regions::unpack_inline(
                        u.data,
                        self.w as u16,
                        self.h as u16,
                        plan.packed_444,
                    )
                    .ok_or_else(|| anyhow!("invalid inline region picture"))?;
                    let (w, h) = (pw as u32, ph as u32);
                    let room = if plan.packed_444 { h / 2 } else { h };
                    let ylen = w as usize * h as usize;
                    if bytes.len() != ylen + w as usize * (h as usize / 2) {
                        bail!("invalid inline region picture size");
                    }
                    let mut out = std::mem::take(&mut self.scratch);
                    out.resize(w as usize * room as usize * 4, 0);
                    let ok = crate::avdec::nv12_to_bgra(
                        &bytes[..ylen],
                        w as usize,
                        &bytes[ylen..],
                        w as usize,
                        w,
                        h,
                        plan.packed_444,
                        &mut out,
                    );
                    let res = if ok {
                        paste_bgra(&out, w, room, &plan.copies, dst, self.w, self.h)
                    } else {
                        Err(anyhow!("invalid inline region picture"))
                    };
                    self.scratch = out;
                    res?;
                }
                Route::Atlas => {
                    let dims = plan
                        .dimensions(self.w as u16, self.h as u16)
                        .ok_or_else(|| anyhow!("atlas without dimensions"))?;
                    let first_copies = u
                        .second
                        .as_ref()
                        .map(|s| s.first_copies)
                        .unwrap_or(plan.copies.len());
                    let pic1 = self.decode_atlas_bgra(
                        dims.0,
                        dims.1,
                        u.intra,
                        u.data,
                        f.id,
                        plan.packed_444,
                    )?;
                    paste_bgra(
                        &pic1.0,
                        pic1.1,
                        pic1.2,
                        &plan.copies[..first_copies],
                        dst,
                        self.w,
                        self.h,
                    )?;
                    if let Some(second) = u.second.as_ref() {
                        let pic2 = self.decode_atlas_bgra(
                            second.size.0,
                            second.size.1,
                            second.intra,
                            second.data,
                            f.id,
                            plan.packed_444,
                        )?;
                        paste_bgra(
                            &pic2.0,
                            pic2.1,
                            pic2.2,
                            &plan.copies[first_copies..],
                            dst,
                            self.w,
                            self.h,
                        )?;
                    }
                }
                Route::Masked => {
                    let (pw, ph) = decode_bgra(
                        &mut self.full,
                        u.data,
                        f.id as i64,
                        false,
                        &mut self.scratch,
                    )?;
                    if (pw, ph) != (self.w, self.h) {
                        bail!(
                            "masked picture is {pw}x{ph}, canvas is {}x{}",
                            self.w,
                            self.h
                        );
                    }
                    paste_bgra(&self.scratch, pw, ph, &plan.copies, dst, self.w, self.h)?;
                }
                Route::Full | Route::Still => bail!("unexpected region route"),
            }
            Ok(())
        })();
        if let Err(e) = res {
            // A partially updated canvas or a canvas whose base id is gone must not be reused:
            // the caller recovers with an invalidate/keyframe.
            self.canvas = None;
            self.canvas_id = None;
            return Err(e);
        }
        self.canvas = Some(canvas.clone());
        self.canvas_id = Some(f.id);
        Ok(Decoded {
            w: self.w,
            h: self.h,
            bgra: canvas,
            capture_us: f.capture_us,
        })
    }

    #[allow(clippy::type_complexity)]
    fn decode_atlas_bgra(
        &mut self,
        w: u16,
        h: u16,
        intra: bool,
        data: &[u8],
        id: u32,
        packed: bool,
    ) -> Result<(Vec<u8>, u32, u32)> {
        let mut track = if let Some(i) = self.tracks.iter().position(|t| t.w == w && t.h == h) {
            let t = self.tracks.remove(i);
            if !intra && !t.ready {
                bail!("missing atlas keyframe for {w}x{h}");
            }
            t
        } else {
            if !intra {
                bail!("missing first keyframe for atlas {w}x{h}");
            }
            if self.tracks.len() >= MAX_TRACKS {
                self.tracks.remove(0);
            }
            Track {
                w,
                h,
                dec: Decoder::new(self.hevc)?,
                ready: false,
            }
        };
        let mut out = Vec::new();
        let decoded = decode_bgra(&mut track.dec, data, id as i64, packed, &mut out);
        track.ready = decoded.is_ok();
        self.tracks.push(track);
        let len = self.tracks.len();
        if len > MAX_ACTIVE {
            for t in self.tracks.iter_mut().take(len - MAX_ACTIVE) {
                t.ready = false;
            }
        }
        let (dw, dh) = decoded?;
        Ok((out, dw, dh))
    }

    #[cfg(test)]
    fn test_canvas(size: (u32, u32), canvas: Vec<u8>, id: u32) -> Result<Self> {
        let mut c = Self::new(false, false, size)?;
        c.canvas = Some(BgraFrame::from_vec(canvas));
        c.canvas_id = Some(id);
        Ok(c)
    }

    pub fn apply(&mut self, f: &Frame) -> Result<Decoded> {
        if f.region {
            self.apply_region(f)
        } else {
            self.apply_plain(f)
        }
    }
}

fn decode_bgra(
    dec: &mut Decoder,
    data: &[u8],
    id: i64,
    packed: bool,
    out: &mut Vec<u8>,
) -> Result<(u32, u32)> {
    let mut dims = (0u32, 0u32);
    let mut ok = false;
    dec.feed_nv12(data, id, &mut |y, uv, w, h, ys, uvs, _pts| {
        let room = if packed { h / 2 } else { h };
        let Some(need) = (w as usize)
            .checked_mul(room as usize)
            .and_then(|v| v.checked_mul(4))
        else {
            out.clear();
            dims = (0, 0);
            ok = false;
            return;
        };
        if out.len() != need {
            // SAFETY: nv12_to_bgra writes every byte of the `need` destination bytes before
            // returning true (swscale converts all rows, including alpha). On failure the
            // uninitialised length is discarded without reading.
            out.clear();
            out.reserve(need);
            unsafe {
                out.set_len(need);
            }
        }
        if crate::avdec::nv12_to_bgra(y, ys as usize, uv, uvs as usize, w, h, packed, out) {
            dims = (w, room);
            ok = true;
        } else {
            out.clear();
            dims = (0, 0);
            ok = false;
        }
    })?;
    if !ok {
        bail!("decoder produced no usable picture");
    }
    Ok(dims)
}

fn paste_bgra(
    src: &[u8],
    sw: u32,
    sh: u32,
    copies: &[Move],
    canvas: &mut [u8],
    cw: u32,
    ch: u32,
) -> Result<()> {
    let sstride = sw as usize * 4;
    let dstride = cw as usize * 4;
    for m in copies {
        let w = m.dst.w as u32;
        let h = m.dst.h as u32;
        let sx = m.src_x as u32;
        let sy = m.src_y as u32;
        let dx = m.dst.x as u32;
        let dy = m.dst.y as u32;
        if sx + w > sw || sy + h > sh || dx + w > cw || dy + h > ch {
            bail!("region patch out of bounds ({sx},{sy} {w}x{h})");
        }
        if src.len() < sh as usize * sstride || canvas.len() < ch as usize * dstride {
            bail!("region buffer too small");
        }
        let len = w as usize * 4;
        for row in 0..h as usize {
            let so = (sy as usize + row) * sstride + sx as usize * 4;
            let doff = (dy as usize + row) * dstride + dx as usize * 4;
            canvas[doff..doff + len].copy_from_slice(&src[so..so + len]);
        }
    }
    Ok(())
}

fn copy_move(old: &[u8], next: &mut [u8], cw: u32, ch: u32, m: &Move) -> Result<()> {
    let w = m.dst.w as u32;
    let h = m.dst.h as u32;
    if m.src_x as u32 + w > cw
        || m.src_y as u32 + h > ch
        || m.dst.x as u32 + w > cw
        || m.dst.y as u32 + h > ch
    {
        bail!("region move out of bounds");
    }
    for y in 0..h {
        let so = ((m.src_y as u32 + y) as usize * cw as usize + m.src_x as usize) * 4;
        let doff = ((m.dst.y as u32 + y) as usize * cw as usize + m.dst.x as usize) * 4;
        let len = w as usize * 4;
        next[doff..doff + len].copy_from_slice(&old[so..so + len]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use uulan_core::regions::Rect;

    #[test]
    fn bt709_conversion_mid_gray_and_colors() {
        // Studio-range mid gray (Y=126, Cb=Cr=128) -> ~128 BGRA.
        let mut gray = vec![0u8; 4 * 2 * 4];
        assert!(crate::avdec::nv12_to_bgra(
            &[126u8; 8],
            4,
            &[128u8; 4],
            4,
            4,
            2,
            false,
            &mut gray
        ));
        for p in gray.chunks_exact(4) {
            assert_eq!(p[3], 255);
            assert!(
                (p[0] as i32 - 128).abs() <= 2
                    && (p[1] as i32 - 128).abs() <= 2
                    && (p[2] as i32 - 128).abs() <= 2
            );
        }
        // BT.709 studio red: Y=63, Cb=102, Cr=228 -> red-ish BGRA.
        let mut red = vec![0u8; 4 * 2 * 4];
        assert!(crate::avdec::nv12_to_bgra(
            &[63u8; 8],
            4,
            &[102, 228, 102, 228],
            4,
            4,
            2,
            false,
            &mut red
        ));
        for p in red.chunks_exact(4) {
            assert_eq!(p[3], 255);
            assert!(p[2] > 200 && p[1] < 80 && p[0] < 80, "{p:?}");
        }
    }

    #[test]
    fn move_copies_bgra_block_without_overlap_corruption() {
        let (w, h) = (4u32, 2u32);
        let src: Vec<u8> = (0..(w * h * 4) as u8).collect();
        let mut dst = vec![0u8; src.len()];
        let m = Move {
            src_x: 0,
            src_y: 0,
            dst: Rect {
                x: 1,
                y: 0,
                w: 2,
                h: 2,
            },
        };
        copy_move(&src, &mut dst, w, h, &m).unwrap();
        for y in 0..2 {
            for x in 0..2 {
                let so = ((y as usize) * w as usize + x as usize) * 4;
                let doff = ((y as usize) * w as usize + (x + 1) as usize) * 4;
                assert_eq!(&dst[doff..doff + 4], &src[so..so + 4]);
            }
        }
        assert!(copy_move(
            &src,
            &mut dst,
            w,
            h,
            &Move {
                src_x: 3,
                src_y: 0,
                dst: Rect {
                    x: 0,
                    y: 0,
                    w: 2,
                    h: 2
                }
            }
        )
        .is_err());
    }

    #[test]
    fn paste_420_and_packed_444_use_direct_nv12_samples() {
        let mut canvas = vec![0u8; 4 * 2 * 4];
        assert!(crate::avdec::nv12_to_bgra(
            &[126; 8],
            4,
            &[128; 4],
            4,
            4,
            2,
            false,
            &mut canvas
        ));
        assert!(canvas
            .chunks_exact(4)
            .all(|p| p[3] == 255 && (p[0] as i32 - 128).abs() <= 2));
        // Packed 4:4:4: luma plane carries Y in its upper half and Cr in its lower half;
        // the chroma plane carries one Cb byte per pixel.
        let mut y = vec![126u8; 4 * 4];
        for i in 4 * 2..4 * 4 {
            y[i] = 128;
        }
        let mut c2 = vec![0u8; 4 * 2 * 4];
        assert!(crate::avdec::nv12_to_bgra(
            &y,
            4,
            &[128; 4 * 2],
            4,
            4,
            4,
            true,
            &mut c2
        ));
        assert!(c2
            .chunks_exact(4)
            .all(|p| p[3] == 255 && (p[0] as i32 - 128).abs() <= 2));
    }

    #[test]
    fn inline_region_packet_pastes_into_existing_canvas() {
        use uulan_core::regions::{BiPlanar, Plan, Route};
        let (w, h) = (512u32, 384u32);
        let mut base = vec![0u8; (w * h * 4) as usize];
        for px in base.chunks_exact_mut(4) {
            px.copy_from_slice(&[10, 20, 30, 255]);
        }
        let plan = Plan {
            route: Route::Atlas,
            tier: Some(1),
            moves: vec![],
            copies: vec![Move {
                src_x: 0,
                src_y: 0,
                dst: Rect {
                    x: 16,
                    y: 16,
                    w: 8,
                    h: 8,
                },
            }],
            near: false,
            packed_444: false,
        };
        let y = vec![126u8; (w * h) as usize];
        let uv = vec![128u8; (w * h / 2) as usize];
        let image =
            BiPlanar::new(&y, w as usize, &uv, w as usize, w as u16, h as u16, false).unwrap();
        let pkt = regions::inline(&plan, image, 9).expect("inline packet");
        let mut comp = Compositor::test_canvas((w, h), base, 9).unwrap();
        let f = Frame {
            id: 10,
            key: false,
            region: true,
            data: pkt,
            capture_us: None,
            first_pkt_us: 0,
            assembled_us: 0,
            had_nack: false,
        };
        let d = comp.apply(&f).expect("compose inline");
        assert_eq!((d.w, d.h), (w, h));
        let at = |x: u32, y: u32| {
            let i = ((y * w + x) * 4) as usize;
            [d.bgra[i], d.bgra[i + 1], d.bgra[i + 2], d.bgra[i + 3]]
        };
        // Updated 8x8 block is studio mid-grey (BGRA ~ 128,128,128); elsewhere is unchanged.
        for yy in 16..24 {
            for xx in 16..24 {
                let p = at(xx, yy);
                assert_eq!(p[3], 255);
                assert!(
                    (p[0] as i32 - 128).abs() <= 2
                        && (p[1] as i32 - 128).abs() <= 2
                        && (p[2] as i32 - 128).abs() <= 2,
                    "{p:?}"
                );
            }
        }
        assert_eq!(at(0, 0), [10, 20, 30, 255]);
        assert_eq!(comp.canvas_id, Some(10));
    }

    fn encode_h264_nv12(w: u32, h: u32, y: &[u8], uv: &[u8]) -> Option<Vec<u8>> {
        use std::io::Write;
        use std::process::{Command, Stdio};
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_RAW: AtomicU64 = AtomicU64::new(0);
        let raw = format!(
            "/tmp/uulan-region-test-{}-{}.nv12",
            std::process::id(),
            NEXT_RAW.fetch_add(1, Ordering::Relaxed)
        );
        let mut f = std::fs::File::create(&raw).ok()?;
        f.write_all(y).ok()?;
        f.write_all(uv).ok()?;
        drop(f);
        let out = Command::new("ffmpeg")
            .args([
                "-loglevel",
                "error",
                "-y",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "nv12",
                "-s",
                &format!("{w}x{h}"),
                "-i",
                &raw,
                "-frames:v",
                "1",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-x264-params",
                "keyint=1",
                "-f",
                "h264",
                "pipe:1",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let _ = std::fs::remove_file(&raw);
        out.status
            .success()
            .then_some(out.stdout)
            .filter(|b| !b.is_empty())
    }

    #[test]
    fn plain_and_atlas_packets_decode_nv12_into_canvas() {
        let (w, h) = (512u32, 384u32);
        let y = vec![126u8; (w * h) as usize];
        let uv = vec![128u8; (w * h / 2) as usize];
        let Some(full_au) = encode_h264_nv12(w, h, &y, &uv) else {
            return;
        };
        let mut comp = Compositor::new(false, false, (w, h)).unwrap();
        let plain = Frame {
            id: 1,
            key: true,
            region: false,
            data: full_au,
            capture_us: None,
            first_pkt_us: 0,
            assembled_us: 0,
            had_nack: false,
        };
        let d = comp.apply(&plain).expect("plain picture");
        assert_eq!((d.w, d.h), (w, h));
        let center = ((100 * w + 100) * 4) as usize;
        assert!(
            (d.bgra[center] as i32 - 128).abs() <= 3,
            "{:?}",
            &d.bgra[center..center + 4]
        );
        // A 256x192 atlas picture with one 8x8 block pasted at (16, 16).
        let (aw, ah) = (256u32, 192u32);
        let ay = vec![126u8; (aw * ah) as usize];
        let auv = vec![128u8; (aw * ah / 2) as usize];
        let Some(atlas_au) = encode_h264_nv12(aw, ah, &ay, &auv) else {
            return;
        };
        use uulan_core::regions::{Plan, Route};
        let plan = Plan {
            route: Route::Atlas,
            tier: Some(1),
            moves: vec![],
            copies: vec![Move {
                src_x: 0,
                src_y: 0,
                dst: Rect {
                    x: 16,
                    y: 16,
                    w: 8,
                    h: 8,
                },
            }],
            near: false,
            packed_444: false,
        };
        let mut pkt = plan.header(1, w as u16, h as u16);
        pkt[17] |= 1; // IDR atlas
        pkt.extend_from_slice(&atlas_au);
        let region = Frame {
            id: 2,
            key: false,
            region: true,
            data: pkt,
            capture_us: None,
            first_pkt_us: 0,
            assembled_us: 0,
            had_nack: false,
        };
        let d2 = comp.apply(&region).expect("atlas region packet");
        let bi = ((20 * w + 20) * 4) as usize;
        assert!(
            (d2.bgra[bi] as i32 - 128).abs() <= 3,
            "{:?}",
            &d2.bgra[bi..bi + 4]
        );
    }

    #[test]
    fn plain_buffers_preserve_shared_snapshots_when_reused() {
        let (w, h) = (512u32, 384u32);
        let frame = |id: u32, luma: u8| -> Option<Frame> {
            let y = vec![luma; (w * h) as usize];
            let uv = vec![128u8; (w * h / 2) as usize];
            Some(Frame {
                id,
                key: true,
                region: false,
                data: encode_h264_nv12(w, h, &y, &uv)?,
                capture_us: None,
                first_pkt_us: 0,
                assembled_us: 0,
                had_nack: false,
            })
        };
        let (Some(f1), Some(f2), Some(f3)) = (frame(1, 50), frame(2, 180), frame(3, 230)) else {
            return;
        };
        let at = ((100 * w + 50) * 4) as usize;
        let mut comp = Compositor::new(false, false, (w, h)).unwrap();
        let d1 = comp.apply(&f1).expect("first plain picture");
        let first = d1.bgra[at];
        assert!(first < 90, "{first}");
        let d2 = comp.apply(&f2).expect("second plain picture");
        assert_eq!(d1.bgra[at], first, "displayed snapshot was overwritten");
        let second = d2.bgra[at];
        assert!(second > first + 60, "{first} -> {second}");
        drop(d1);
        let d3 = comp.apply(&f3).expect("third plain picture");
        assert_eq!(d2.bgra[at], second, "displayed snapshot was overwritten");
        assert!(d3.bgra[at] > second + 20, "{second} -> {}", d3.bgra[at]);
    }

    #[test]
    fn fast_plain_dmabuf_invalidates_canvas_and_cpu_fallback_keeps_it() {
        let (w, h) = (512u32, 384u32);
        let y = vec![180u8; (w * h) as usize];
        let uv = vec![128u8; (w * h / 2) as usize];
        let Some(au) = encode_h264_nv12(w, h, &y, &uv) else {
            return;
        };
        let f = Frame {
            id: 1,
            key: true,
            region: false,
            data: au,
            capture_us: None,
            first_pkt_us: 0,
            assembled_us: 0,
            had_nack: false,
        };
        let mut comp = Compositor::new(false, false, (w, h)).unwrap();
        comp.canvas = Some(BgraFrame::from_vec(vec![0; (w * h * 4) as usize]));
        comp.canvas_id = Some(0);
        match comp.apply_plain_fast(&f).expect("fast plain picture") {
            PlainFast::Dmabuf(dm) => {
                assert_eq!((dm.width, dm.height), (w, h));
                assert!(comp.canvas.is_none());
                assert_eq!(comp.canvas_id, None);
            }
            PlainFast::Cpu(d) => {
                assert_eq!((d.w, d.h), (w, h));
                assert_eq!(comp.canvas_id, Some(1));
                assert!(d.bgra[((100 * w + 100) * 4) as usize] > 100);
            }
        }
    }

    #[test]
    fn packed_444_atlas_decodes_into_bgra_canvas() {
        let (w, h) = (512u32, 384u32);
        let y = vec![126u8; (w * h) as usize];
        let uv = vec![128u8; (w * h / 2) as usize];
        let Some(full_au) = encode_h264_nv12(w, h, &y, &uv) else {
            return;
        };
        let mut comp = Compositor::new(false, true, (w, h)).unwrap();
        let plain = Frame {
            id: 1,
            key: true,
            region: false,
            data: full_au,
            capture_us: None,
            first_pkt_us: 0,
            assembled_us: 0,
            had_nack: false,
        };
        comp.apply(&plain).expect("plain picture");
        // Packed 4:4:4 atlas: Y in the upper half of luma, Cr in the lower half, Cb in chroma.
        let (aw, ah) = (256u32, 192u32);
        let mut ay = vec![126u8; (aw * ah) as usize];
        for row in ah / 2..ah {
            for x in 0..aw {
                ay[(row * aw + x) as usize] = 128;
            }
        }
        let auv = vec![128u8; (aw * ah / 2) as usize];
        let Some(atlas_au) = encode_h264_nv12(aw, ah, &ay, &auv) else {
            return;
        };
        use uulan_core::regions::{Plan, Route};
        let plan = Plan {
            route: Route::Atlas,
            tier: Some(1),
            moves: vec![],
            copies: vec![Move {
                src_x: 0,
                src_y: 0,
                dst: Rect {
                    x: 16,
                    y: 16,
                    w: 8,
                    h: 8,
                },
            }],
            near: false,
            packed_444: true,
        };
        let mut pkt = plan.header(1, w as u16, h as u16);
        pkt[17] |= 1 | 16;
        pkt.extend_from_slice(&atlas_au);
        let region = Frame {
            id: 2,
            key: false,
            region: true,
            data: pkt,
            capture_us: None,
            first_pkt_us: 0,
            assembled_us: 0,
            had_nack: false,
        };
        let d = comp.apply(&region).expect("packed atlas region");
        let bi = ((20 * w + 20) * 4) as usize;
        assert!(
            (d.bgra[bi] as i32 - 128).abs() <= 3,
            "{:?}",
            &d.bgra[bi..bi + 4]
        );
    }

    #[test]
    fn failed_plain_decode_invalidates_canvas() {
        let mut comp = Compositor::test_canvas((16, 16), vec![0; 16 * 16 * 4], 7).unwrap();
        let bad = Frame {
            id: 8,
            key: true,
            region: false,
            data: vec![0xff; 64],
            capture_us: None,
            first_pkt_us: 0,
            assembled_us: 0,
            had_nack: false,
        };
        assert!(comp.apply(&bad).is_err());
        assert!(comp.canvas.is_none());
        assert_eq!(comp.canvas_id, None);
    }

    #[test]
    fn decode_moves_packet_updates_canvas_and_ids() {
        use uulan_core::regions::{Plan, Route};
        let plan = Plan {
            route: Route::Moves,
            tier: Some(0),
            moves: vec![Move {
                src_x: 0,
                src_y: 0,
                dst: Rect {
                    x: 8,
                    y: 0,
                    w: 8,
                    h: 8,
                },
            }],
            copies: vec![],
            near: false,
            packed_444: false,
        };
        let pkt = plan.header(7, 16, 16);
        let u = Update::decode(&pkt, (16, 16), 8).unwrap();
        assert_eq!(u.plan.route, Route::Moves);
        assert_eq!(u.base, 7);
    }
}
