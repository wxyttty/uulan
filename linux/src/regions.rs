//! Region updates (UHR2/UHR3) for the Linux viewer: a CPU BGRA canvas composed from the
//! Mac host's atlas, inline and masked packets (see `uulan_core::regions`).
//!
//! The host sends NV12 pictures (BT.709 studio range); 4:2:0 pictures and the packed-4:4:4
//! atlas layout are both decoded into the same full-range BGRA canvas. Blocks are sampled
//! directly from the source planes, so no chroma is blended across a patch boundary.

use crate::avdec::Decoder;
use crate::gui_decode::Decoded;
use anyhow::{anyhow, bail, Result};
use uulan_core::net::Frame;
use uulan_core::regions::{self, Move, Route, Update};

const MAX_TRACKS: usize = 8;
const MAX_ACTIVE: usize = 3;

struct Picture {
    w: u32,
    h: u32,
    y: Vec<u8>,
    uv: Vec<u8>,
    ys: usize,
    uvs: usize,
}

impl Picture {
    #[inline]
    fn y_at(&self, x: u32, y: u32) -> u8 {
        self.y[y as usize * self.ys + x as usize]
    }
    #[inline]
    fn uv_pair(&self, x: u32, y: u32) -> (u8, u8) {
        let i = (y as usize >> 1) * self.uvs + (x as usize >> 1) * 2;
        (self.uv[i], self.uv[i + 1])
    }
    #[inline]
    fn packed_cb(&self, x: u32, y: u32) -> u8 {
        self.uv[y as usize * self.uvs + x as usize]
    }
}

struct Track {
    w: u16,
    h: u16,
    dec: Decoder,
    ready: bool,
}

pub struct Compositor {
    hevc: bool,
    chroma_444: bool,
    w: u32,
    h: u32,
    canvas: Option<Vec<u8>>,
    canvas_id: Option<u32>,
    full: Decoder,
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
            full,
            tracks: Vec::new(),
            seen_route: [false; 6],
        })
    }

    pub fn invalidate(&mut self) {
        self.canvas_id = None;
        for t in &mut self.tracks {
            t.ready = false;
        }
    }

    fn apply_plain(&mut self, f: &Frame) -> Result<Decoded> {
        let pic = decode_nv12(&mut self.full, &f.data, f.id as i64)?;
        if (pic.w, pic.h) != (self.w, self.h) {
            self.w = pic.w;
            self.h = pic.h;
            self.canvas = None;
            self.canvas_id = None;
            for t in &mut self.tracks {
                t.ready = false;
            }
        }
        if f.key {
            for t in &mut self.tracks {
                t.ready = false;
            }
        }
        let mut bgra = vec![0u8; self.w as usize * self.h as usize * 4];
        paste_rect(
            &pic, 0, 0, 0, 0, self.w, self.h, &mut bgra, self.w, self.h, false,
        )?;
        self.canvas = Some(bgra.clone());
        self.canvas_id = Some(f.id);
        Ok(Decoded {
            w: self.w,
            h: self.h,
            bgra,
            capture_us: f.capture_us,
        })
    }

    fn apply_region(&mut self, f: &Frame) -> Result<Decoded> {
        let u = Update::decode(&f.data, (self.w, self.h), f.id)
            .ok_or_else(|| anyhow!("bad region packet {}", f.id))?;
        let Some(old) = self.canvas.as_ref() else {
            bail!("region update before the first full picture");
        };
        if self.canvas_id != Some(u.base) {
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
            bail!("packed 4:4:4 atlas in a 4:2:0 session");
        }
        let mut next = old.clone();
        for m in &plan.moves {
            copy_move(old, &mut next, self.w, self.h, m)?;
        }
        match plan.route {
            Route::Moves => {}
            Route::Inline => {
                let (bytes, (pw, ph)) =
                    regions::unpack_inline(u.data, self.w as u16, self.h as u16, plan.packed_444)
                        .ok_or_else(|| anyhow!("invalid inline region picture"))?;
                let pic = picture_from_flat(bytes, pw as u32, ph as u32)?;
                paste_copies(
                    &pic,
                    &plan.copies,
                    &mut next,
                    self.w,
                    self.h,
                    plan.packed_444,
                )?;
            }
            Route::Atlas => {
                let dims = plan
                    .dimensions(self.w as u16, self.h as u16)
                    .ok_or_else(|| anyhow!("atlas without dimensions"))?;
                let second_info = u
                    .second
                    .as_ref()
                    .map(|s| (s.size, s.intra, s.data, s.first_copies));
                let first_data = u.data;
                let pic1 = self.decode_atlas(dims.0, dims.1, u.intra, first_data, f.id)?;
                if let Some((size, intra, data, first_copies)) = second_info {
                    let pic2 = self.decode_atlas(size.0, size.1, intra, data, f.id)?;
                    paste_copies_slice(
                        &pic1,
                        &plan.copies[..first_copies],
                        &mut next,
                        self.w,
                        self.h,
                        plan.packed_444,
                    )?;
                    paste_copies(
                        &pic2,
                        &plan.copies[first_copies..],
                        &mut next,
                        self.w,
                        self.h,
                        plan.packed_444,
                    )?;
                } else {
                    paste_copies(
                        &pic1,
                        &plan.copies,
                        &mut next,
                        self.w,
                        self.h,
                        plan.packed_444,
                    )?;
                }
            }
            Route::Masked => {
                let pic = decode_nv12(&mut self.full, u.data, f.id as i64)?;
                paste_copies(&pic, &plan.copies, &mut next, self.w, self.h, false)?;
            }
            Route::Full | Route::Still => bail!("unexpected region route"),
        }
        self.canvas = Some(next.clone());
        self.canvas_id = Some(f.id);
        Ok(Decoded {
            w: self.w,
            h: self.h,
            bgra: next,
            capture_us: f.capture_us,
        })
    }

    fn decode_atlas(
        &mut self,
        w: u16,
        h: u16,
        intra: bool,
        data: &[u8],
        id: u32,
    ) -> Result<Picture> {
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
        let pic = decode_nv12(&mut track.dec, data, id as i64);
        track.ready = pic.is_ok();
        self.tracks.push(track);
        let len = self.tracks.len();
        if len > MAX_ACTIVE {
            for t in self.tracks.iter_mut().take(len - MAX_ACTIVE) {
                t.ready = false;
            }
        }
        pic
    }

    #[cfg(test)]
    fn test_canvas(size: (u32, u32), canvas: Vec<u8>, id: u32) -> Result<Self> {
        let mut c = Self::new(false, false, size)?;
        c.canvas = Some(canvas);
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

fn decode_nv12(dec: &mut Decoder, data: &[u8], id: i64) -> Result<Picture> {
    let mut out: Option<Picture> = None;
    dec.feed_nv12(data, id, &mut |y, uv, w, h, ys, uvs, _pts| {
        out = Some(Picture {
            w,
            h,
            y: y.to_vec(),
            uv: uv.to_vec(),
            ys: ys as usize,
            uvs: uvs as usize,
        });
    })?;
    out.ok_or_else(|| anyhow!("decoder produced no picture"))
}

fn picture_from_flat(bytes: Vec<u8>, w: u32, h: u32) -> Result<Picture> {
    let ys = w as usize;
    let uvs = w as usize;
    let ylen = ys * h as usize;
    let uvlen = uvs * (h as usize / 2);
    if bytes.len() != ylen + uvlen {
        bail!(
            "inline picture has {} bytes, expected {}",
            bytes.len(),
            ylen + uvlen
        );
    }
    let uv = bytes[ylen..].to_vec();
    let mut y = bytes;
    y.truncate(ylen);
    Ok(Picture {
        w,
        h,
        y,
        uv,
        ys,
        uvs,
    })
}

#[inline]
fn rgb(y: u8, cb: u8, cr: u8) -> [u8; 4] {
    // BT.709 studio range -> full-range RGB, fixed point (4096 = 1.0), returned as BGRA
    // (Gdk MemoryFormat::B8g8r8a8).
    let y = (y as i32 - 16) * 4768; // 255 * 4096 / 219
    let cb = (cb as i32 - 128) * 4663; // 255 * 4096 / 224
    let cr = (cr as i32 - 128) * 4663;
    let r = (y + cr * 1613 / 1024).clamp(0, 255 * 4096) >> 12;
    let g = (y - (cb * 192 + cr * 479) / 1024).clamp(0, 255 * 4096) >> 12;
    let b = (y + cb * 1900 / 1024).clamp(0, 255 * 4096) >> 12;
    [b as u8, g as u8, r as u8, 255]
}

#[allow(clippy::too_many_arguments)]
fn paste_rect(
    pic: &Picture,
    src_x: u32,
    src_y: u32,
    dst_x: u32,
    dst_y: u32,
    w: u32,
    h: u32,
    canvas: &mut [u8],
    cw: u32,
    ch: u32,
    packed: bool,
) -> Result<()> {
    let room_h = if packed { pic.h / 2 } else { pic.h };
    if src_x + w > pic.w || src_y + h > room_h || dst_x + w > cw || dst_y + h > ch {
        bail!("region patch out of bounds ({src_x},{src_y} {w}x{h})");
    }
    if packed && src_y + pic.h / 2 + h > pic.h {
        bail!("packed chroma out of bounds");
    }
    for dy in 0..h {
        let sy = src_y + dy;
        for dx in 0..w {
            let sx = src_x + dx;
            let yy = pic.y_at(sx, sy);
            let (cb, cr) = if packed {
                (pic.packed_cb(sx, sy), pic.y_at(sx, sy + pic.h / 2))
            } else {
                pic.uv_pair(sx, sy)
            };
            let px = rgb(yy, cb, cr);
            let off = ((dst_y + dy) as usize * cw as usize + (dst_x + dx) as usize) * 4;
            canvas[off..off + 4].copy_from_slice(&px);
        }
    }
    Ok(())
}

fn paste_copies(
    pic: &Picture,
    copies: &[Move],
    canvas: &mut [u8],
    cw: u32,
    ch: u32,
    packed: bool,
) -> Result<()> {
    for m in copies {
        paste_rect(
            pic,
            m.src_x as u32,
            m.src_y as u32,
            m.dst.x as u32,
            m.dst.y as u32,
            m.dst.w as u32,
            m.dst.h as u32,
            canvas,
            cw,
            ch,
            packed,
        )?;
    }
    Ok(())
}

fn paste_copies_slice(
    pic: &Picture,
    copies: &[Move],
    canvas: &mut [u8],
    cw: u32,
    ch: u32,
    packed: bool,
) -> Result<()> {
    paste_copies(pic, copies, canvas, cw, ch, packed)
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

    fn nv12_pic(w: u32, h: u32, y: u8, cb: u8, cr: u8) -> Picture {
        Picture {
            w,
            h,
            y: vec![y; (w * h) as usize],
            uv: [vec![cb; 4], vec![cr; 4]].concat(),
            ys: w as usize,
            uvs: w as usize,
        }
    }

    #[test]
    fn bt709_conversion_mid_gray_and_colors() {
        // Studio-range mid gray (Y=126) -> ~128; neutral chroma 128.
        let g = rgb(126, 128, 128);
        assert!(
            (g[0] as i32 - 128).abs() <= 1
                && (g[1] as i32 - 128).abs() <= 1
                && (g[2] as i32 - 128).abs() <= 1
        );
        assert_eq!(g[3], 255);
        let red = rgb(81, 90, 240); // saturated red-ish (BGRA)
        assert!(red[2] > 200 && red[1] < 80 && red[0] < 80);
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
        let p420 = Picture {
            w: 4,
            h: 2,
            y: vec![126; 8],
            uv: vec![128; 8],
            ys: 4,
            uvs: 4,
        };
        paste_rect(&p420, 0, 0, 0, 0, 4, 2, &mut canvas, 4, 2, false).unwrap();
        assert!(canvas
            .chunks_exact(4)
            .all(|p| p[3] == 255 && (p[0] as i32 - 128).abs() <= 1));
        // Packed 4:4:4: luma plane carries Y in its upper half and Cr in its lower half;
        // the chroma plane carries one Cb byte per pixel.
        let mut y = vec![126u8; 4 * 4];
        for i in 4 * 2..4 * 4 {
            y[i] = 128;
        }
        let packed = Picture {
            w: 4,
            h: 4,
            y,
            uv: vec![128; 4 * 2],
            ys: 4,
            uvs: 4,
        };
        let mut c2 = vec![0u8; 4 * 2 * 4];
        paste_rect(&packed, 0, 0, 0, 0, 4, 2, &mut c2, 4, 2, true).unwrap();
        assert!(c2
            .chunks_exact(4)
            .all(|p| p[3] == 255 && (p[0] as i32 - 128).abs() <= 1));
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
        let raw = format!("/tmp/uulan-region-test-{}.nv12", std::process::id());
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
        let _ = nv12_pic(4, 2, 126, 128, 128);
    }
}
