//! Raw picture formats for the built-in encoder: the planar 4:2:0 frame it
//! takes, conversions from packed RGB/BGR and NV12, and a bilinear scaler that
//! keeps the shape of the picture.
//!
//! RGB → Y'CbCr uses the matrix of ITU-R BT.709 in 14-bit fixed point,
//! limited ("studio", 16-235/240) range. Chroma is the average of each 2x2
//! block of RGB samples.
//!
//! Sources: ITU-R BT.709-6 Table 3 items 3.2-3.5 (Kr/Kb and quantisation),
//! ITU-T H.273 §8.3 (equations 26-31, range).

use crate::error::{Error, Result};

/// A planar 8-bit 4:2:0 picture (I420). Planes are tightly packed: luma
/// stride = width, chroma stride = ceil(width / 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Yuv420Frame {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

impl Yuv420Frame {
    /// A black (limited range) frame.
    pub fn new(width: u32, height: u32) -> Yuv420Frame {
        let (cw, ch) = chroma_size(width, height);
        Yuv420Frame {
            width,
            height,
            y: vec![16; width as usize * height as usize],
            u: vec![128; cw * ch],
            v: vec![128; cw * ch],
        }
    }

    pub fn chroma_width(&self) -> usize {
        chroma_size(self.width, self.height).0
    }

    pub fn chroma_height(&self) -> usize {
        chroma_size(self.width, self.height).1
    }

    /// Packed I420 bytes.
    pub fn to_i420(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.y.len() + 2 * self.u.len());
        out.extend_from_slice(&self.y);
        out.extend_from_slice(&self.u);
        out.extend_from_slice(&self.v);
        out
    }
}

fn chroma_size(width: u32, height: u32) -> (usize, usize) {
    (width.div_ceil(2) as usize, height.div_ceil(2) as usize)
}

/// Input pixel layouts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    /// R, G, B, A bytes (alpha ignored).
    Rgba,
    /// B, G, R, A bytes (alpha ignored).
    Bgra,
    Rgb24,
    Bgr24,
    /// Luma plane, then interleaved Cb/Cr at half resolution.
    Nv12,
    /// Planar Y, U, V (4:2:0).
    I420,
}

impl PixelFormat {
    /// ffmpeg-style names (`rgba`, `bgra`, `rgb0`, `bgr0`, `rgb24`,
    /// `bgr24`, `nv12`, `yuv420p`).
    pub fn from_name(name: &str) -> Option<PixelFormat> {
        Some(match name {
            "rgba" | "rgb0" => PixelFormat::Rgba,
            "bgra" | "bgr0" => PixelFormat::Bgra,
            "rgb24" => PixelFormat::Rgb24,
            "bgr24" => PixelFormat::Bgr24,
            "nv12" => PixelFormat::Nv12,
            "yuv420p" | "i420" => PixelFormat::I420,
            _ => return None,
        })
    }

    /// Bytes of a tightly packed frame.
    pub fn frame_size(self, width: u32, height: u32) -> usize {
        let (w, h) = (width as usize, height as usize);
        let (cw, ch) = chroma_size(width, height);
        match self {
            PixelFormat::Rgba | PixelFormat::Bgra => w * h * 4,
            PixelFormat::Rgb24 | PixelFormat::Bgr24 => w * h * 3,
            PixelFormat::Nv12 | PixelFormat::I420 => w * h + 2 * cw * ch,
        }
    }
}

/// Fixed-point (Q14) coefficients: Y = (yr·R + yg·G + yb·B) >> 14 + 16,
/// etc.
struct Coeffs {
    yr: i32,
    yg: i32,
    yb: i32,
    ur: i32,
    ug: i32,
    ub: i32,
    vr: i32,
    vg: i32,
    vb: i32,
}

impl Coeffs {
    fn bt709() -> Coeffs {
        let (kr, kb) = (0.2126, 0.0722);
        let kg = 1.0 - kr - kb;
        // Limited range: 219 steps of luma, 224 of chroma.
        let (ys, cs) = (219.0 / 255.0, 224.0 / 255.0);
        let q = |v: f64| (v * 16384.0).round() as i32;
        let ud = 2.0 * (1.0 - kb);
        let vd = 2.0 * (1.0 - kr);
        Coeffs {
            yr: q(kr * ys),
            yg: q(kg * ys),
            yb: q(kb * ys),
            ur: q(-kr / ud * cs),
            ug: q(-kg / ud * cs),
            ub: q((1.0 - kb) / ud * cs),
            vr: q((1.0 - kr) / vd * cs),
            vg: q(-kg / vd * cs),
            vb: q(-kb / vd * cs),
        }
    }

    #[inline]
    fn y(&self, r: i32, g: i32, b: i32) -> u8 {
        (((self.yr * r + self.yg * g + self.yb * b + (1 << 13)) >> 14) + 16).clamp(0, 255) as u8
    }

    /// Cb, Cr from the sum of four RGB samples.
    #[inline]
    fn uv4(&self, r: i32, g: i32, b: i32) -> (u8, u8) {
        let u = ((self.ur * r + self.ug * g + self.ub * b + (1 << 15)) >> 16) + 128;
        let v = ((self.vr * r + self.vg * g + self.vb * b + (1 << 15)) >> 16) + 128;
        (u.clamp(0, 255) as u8, v.clamp(0, 255) as u8)
    }
}

/// Converts a packed frame to I420.
pub fn to_i420(fmt: PixelFormat, width: u32, height: u32, data: &[u8]) -> Result<Yuv420Frame> {
    if width == 0 || height == 0 || width > 16384 || height > 16384 {
        return Err(Error::malformed("convert: invalid frame size"));
    }
    if data.len() < fmt.frame_size(width, height) {
        return Err(Error::malformed("convert: frame buffer too short"));
    }
    let mut out = Yuv420Frame::new(width, height);
    let (luma, chroma) = data.split_at(out.y.len());
    match fmt {
        PixelFormat::Rgba => rgb_rows::<4, 0, 2>(data, &mut out),
        PixelFormat::Bgra => rgb_rows::<4, 2, 0>(data, &mut out),
        PixelFormat::Rgb24 => rgb_rows::<3, 0, 2>(data, &mut out),
        PixelFormat::Bgr24 => rgb_rows::<3, 2, 0>(data, &mut out),
        PixelFormat::Nv12 => {
            out.y.copy_from_slice(luma);
            for ((u, v), uv) in out
                .u
                .iter_mut()
                .zip(&mut out.v)
                .zip(chroma.as_chunks::<2>().0)
            {
                (*u, *v) = (uv[0], uv[1]);
            }
        }
        PixelFormat::I420 => {
            let n = out.u.len();
            out.y.copy_from_slice(luma);
            out.u.copy_from_slice(&chroma[..n]);
            out.v.copy_from_slice(&chroma[n..2 * n]);
        }
    }
    Ok(out)
}

/// Packed RGB → I420, two rows at a time. `BPP` bytes per pixel, red at
/// byte `R`, blue at byte `B`, green at 1. The caller checked the sizes.
fn rgb_rows<const BPP: usize, const R: usize, const B: usize>(data: &[u8], out: &mut Yuv420Frame) {
    let k = Coeffs::bt709();
    let (w, h) = (out.width as usize, out.height as usize);
    let cw = out.chroma_width();
    let row = |y: usize| &data[y * w * BPP..(y + 1) * w * BPP];
    let px = |r: &[u8], x: usize| -> (i32, i32, i32) {
        let p = &r[x * BPP..x * BPP + 3];
        (p[R] as i32, p[1] as i32, p[B] as i32)
    };
    for (cy, (yy, (uu, vv))) in out
        .y
        .chunks_mut(2 * w)
        .zip(out.u.chunks_exact_mut(cw).zip(out.v.chunks_exact_mut(cw)))
        .enumerate()
    {
        let y0 = 2 * cy;
        let y1 = (y0 + 1).min(h - 1);
        let (r0, r1) = (row(y0), row(y1));
        let (ya, yb) = yy.split_at_mut(w);
        for cx in 0..cw {
            let x0 = 2 * cx;
            let x1 = (x0 + 1).min(w - 1);
            let a = px(r0, x0);
            let b = px(r0, x1);
            let c = px(r1, x0);
            let d = px(r1, x1);
            ya[x0] = k.y(a.0, a.1, a.2);
            if x1 != x0 {
                ya[x1] = k.y(b.0, b.1, b.2);
            }
            if y1 != y0 {
                yb[x0] = k.y(c.0, c.1, c.2);
                if x1 != x0 {
                    yb[x1] = k.y(d.0, d.1, d.2);
                }
            }
            let (u, v) = k.uv4(
                a.0 + b.0 + c.0 + d.0,
                a.1 + b.1 + c.1 + d.1,
                a.2 + b.2 + c.2 + d.2,
            );
            uu[cx] = u;
            vv[cx] = v;
        }
    }
}

/// Bilinear resampling of one plane (sample centres aligned).
fn scale_plane(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    // 16.16 source positions of each destination column / row.
    let pos = |d: usize, s: usize, n: usize| -> (usize, usize, u32) {
        let x = ((2 * d as i64 + 1) * s as i64 * 65536 / (2 * n as i64) - 32768).max(0);
        let i = (x >> 16) as usize;
        if i + 1 >= s {
            (s - 1, s - 1, 0)
        } else {
            (i, i + 1, (x & 0xffff) as u32)
        }
    };
    let cols: Vec<_> = (0..dw).map(|x| pos(x, sw, dw)).collect();
    let mut out = vec![0u8; dw * dh];
    let mut tmp0 = vec![0u32; dw];
    let mut tmp1 = vec![0u32; dw];
    for y in 0..dh {
        let (r0, r1, fy) = pos(y, sh, dh);
        for (t, row) in [(&mut tmp0, r0), (&mut tmp1, r1)] {
            let s = &src[row * sw..row * sw + sw];
            for (x, &(c0, c1, fx)) in cols.iter().enumerate() {
                t[x] = s[c0] as u32 * (65536 - fx) + s[c1] as u32 * fx;
            }
        }
        let o = &mut out[y * dw..(y + 1) * dw];
        for x in 0..dw {
            let v = (tmp0[x] as u64 * (65536 - fy) as u64 + tmp1[x] as u64 * fy as u64 + (1 << 31))
                >> 32;
            o[x] = v as u8;
        }
    }
    out
}

/// Scales `src` until it fills `width`x`height` (both even), in the middle of
/// black bars where that has another shape.
pub fn fit(src: Yuv420Frame, width: u32, height: u32) -> Result<Yuv420Frame> {
    let (w, h) = (u64::from(width), u64::from(height));
    let (sw, sh) = (u64::from(src.width), u64::from(src.height));
    // As wide as it gets with the full height, and as high with the full width.
    let (wide, high) = (h * sw / sh, w * sh / sw);
    // Sizes are rounded to even numbers: that is no other shape.
    if wide.abs_diff(w) <= 2 || high.abs_diff(h) <= 2 {
        return scale(src, width, height);
    }
    let even = |n: u64| (n & !1).max(2) as u32;
    let inner = scale(src, even(wide.min(w)), even(high.min(h)))?;
    let mut out = Yuv420Frame::new(width, height);
    // At an even place, where the chroma samples are.
    let left = ((width - inner.width) / 4) as usize;
    let top = ((height - inner.height) / 4) as usize;
    let (from, to) = (inner.width as usize, width as usize);
    paste(&inner.y, from, &mut out.y, to, 2 * left, 2 * top);
    paste(&inner.u, from / 2, &mut out.u, to / 2, left, top);
    paste(&inner.v, from / 2, &mut out.v, to / 2, left, top);
    Ok(out)
}

/// Copies the plane `src`, `sw` samples wide, into the plane `dst`, `dw`
/// samples wide.
fn paste(src: &[u8], sw: usize, dst: &mut [u8], dw: usize, left: usize, top: usize) {
    for (from, to) in src.chunks(sw).zip(dst.chunks_mut(dw).skip(top)) {
        to[left..left + sw].copy_from_slice(from);
    }
}

/// Bilinear scaler for I420 frames.
fn scale(src: Yuv420Frame, width: u32, height: u32) -> Result<Yuv420Frame> {
    if width == 0 || height == 0 || width > 16384 || height > 16384 {
        return Err(Error::malformed("convert: invalid scale size"));
    }
    if (src.width, src.height) == (width, height) {
        return Ok(src);
    }
    let (w, h) = (width as usize, height as usize);
    let (cw, ch) = chroma_size(width, height);
    let (sw, sh) = (src.width as usize, src.height as usize);
    let (scw, sch) = (src.chroma_width(), src.chroma_height());
    Ok(Yuv420Frame {
        width,
        height,
        y: scale_plane(&src.y, sw, sh, w, h),
        u: scale_plane(&src.u, scw, sch, cw, ch),
        v: scale_plane(&src.v, scw, sch, cw, ch),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(fmt: PixelFormat, rgb: [u8; 3], w: u32, h: u32) -> Vec<u8> {
        let px: Vec<u8> = match fmt {
            PixelFormat::Rgba => vec![rgb[0], rgb[1], rgb[2], 255],
            PixelFormat::Bgra => vec![rgb[2], rgb[1], rgb[0], 0],
            PixelFormat::Rgb24 => rgb.to_vec(),
            PixelFormat::Bgr24 => vec![rgb[2], rgb[1], rgb[0]],
            _ => unreachable!(),
        };
        px.repeat((w * h) as usize)
    }

    #[test]
    fn bt709_limited_known_values() {
        // BT.709 limited range: white (235,128,128), black (16,128,128),
        // red (63,102,240), green (173,42,26), blue (32,240,118).
        let cases = [
            ([255, 255, 255], (235, 128, 128)),
            ([0, 0, 0], (16, 128, 128)),
            ([255, 0, 0], (63, 102, 240)),
            ([0, 255, 0], (173, 42, 26)),
            ([0, 0, 255], (32, 240, 118)),
        ];
        for fmt in [
            PixelFormat::Rgba,
            PixelFormat::Bgra,
            PixelFormat::Rgb24,
            PixelFormat::Bgr24,
        ] {
            for (rgb, (y, u, v)) in cases {
                let f = to_i420(fmt, 5, 3, &solid(fmt, rgb, 5, 3)).unwrap();
                assert_eq!((f.y[0], f.u[0], f.v[0]), (y, u, v), "{fmt:?} {rgb:?}");
                assert_eq!(f.u.len(), 3 * 2);
                assert!(f.y.iter().all(|&s| s == y));
                assert!(f.v.iter().all(|&s| s == v));
            }
        }
    }

    #[test]
    fn planar_formats() {
        let mut nv12: Vec<u8> = (1..=8).collect();
        let mut i420 = nv12.clone();
        nv12.extend([10, 20, 30, 40]);
        i420.extend([10, 30, 20, 40]);
        for (fmt, data) in [(PixelFormat::Nv12, nv12), (PixelFormat::I420, i420)] {
            let f = to_i420(fmt, 4, 2, &data).unwrap();
            assert_eq!(f.y, [1, 2, 3, 4, 5, 6, 7, 8]);
            assert_eq!((&f.u[..], &f.v[..]), (&[10, 30][..], &[20, 40][..]));
            assert!(to_i420(fmt, 4, 2, &data[..11]).is_err());
        }
        assert!(to_i420(PixelFormat::Rgba, 4, 2, &[0; 31]).is_err());
        assert!(to_i420(PixelFormat::Rgba, 0, 2, &[]).is_err());
    }

    #[test]
    fn scaler() {
        let mut f = Yuv420Frame::new(4, 4);
        f.y = (0..16).map(|i| (i % 4) as u8 * 60).collect();
        let s = scale(f.clone(), 8, 8).unwrap();
        assert_eq!(s.y.len(), 64);
        // Monotonic along x, constant along y, ends clamp to the edges.
        assert_eq!(s.y[0], 0);
        assert_eq!(s.y[7], 180);
        assert!(s.y[..8].windows(2).all(|p| p[0] <= p[1]));
        assert_eq!(&s.y[..8], &s.y[56..64]);
        let d = scale(s, 4, 4).unwrap();
        assert_eq!(d.y[1], 60);
        let odd = scale(f.clone(), 7, 5).unwrap();
        assert_eq!((odd.u.len(), odd.y.len()), (4 * 3, 35));
        assert!(scale(f, 0, 4).is_err());
    }

    /// Where the picture is in a black frame: left, top, width, height.
    fn shown(source: (u32, u32), size: (u32, u32)) -> (usize, usize, usize, usize) {
        let mut white = Yuv420Frame::new(source.0, source.1);
        white.y.fill(235);
        white.u.fill(200);
        let f = fit(white, size.0, size.1).unwrap();
        assert_eq!((f.width, f.height), size);
        let place = |plane: &[u8], width: usize, black: u8| {
            let lit = |i: &usize| plane[*i] != black;
            let first = (0..plane.len()).find(lit).unwrap();
            let last = (0..plane.len()).rfind(lit).unwrap();
            let (left, top) = (first % width, first / width);
            let (w, h) = (last % width + 1 - left, last / width + 1 - top);
            // All of it, and nothing else.
            assert_eq!((0..plane.len()).filter(lit).count(), w * h);
            (left, top, w, h)
        };
        let (left, top, w, h) = place(&f.y, size.0 as usize, 16);
        let chroma = place(&f.u, size.0 as usize / 2, 128);
        assert_eq!(chroma, (left / 2, top / 2, w / 2, h / 2));
        (left, top, w, h)
    }

    #[test]
    fn a_picture_of_another_shape_gets_bars() {
        for (source, size, place) in [
            ((1440, 1080), (1920, 1080), (240, 0, 1440, 1080)),
            ((640, 480), (1280, 720), (160, 0, 960, 720)),
            // A phone held upright, and a wide film.
            ((1080, 2400), (1280, 720), (478, 0, 324, 720)),
            ((1920, 800), (1280, 720), (0, 94, 1280, 532)),
            // As `session::fit` rounds them: no bars.
            ((1367, 769), (1366, 768), (0, 0, 1366, 768)),
            ((1920, 101), (1280, 66), (0, 0, 1280, 66)),
            ((3840, 2160), (1920, 1080), (0, 0, 1920, 1080)),
        ] {
            assert_eq!(shown(source, size), place, "{source:?} in {size:?}");
        }
    }
}

#[cfg(test)]
mod oracle {
    use super::*;
    use std::process::Command;

    /// Compares with ffmpeg's swscale (luma within ±1, chroma within ±2 on
    /// smooth content). Skipped without ffmpeg.
    #[test]
    #[cfg(feature = "h264")]
    fn matches_swscale() {
        let Some(ff) = crate::media::h264enc::tests::ffmpeg() else {
            eprintln!("ffmpeg not found; skipping");
            return;
        };
        let (w, h) = (64u32, 32u32);
        let mut rgba = Vec::new();
        for y in 0..h {
            for x in 0..w {
                rgba.extend_from_slice(&[(x * 4) as u8, (y * 8) as u8, (255 - x * 2) as u8, 255]);
            }
        }
        let dir = std::env::temp_dir();
        let inp = dir.join(format!("crabplay-conv-{}.rgba", std::process::id()));
        let out = dir.join(format!("crabplay-conv-{}.yuv", std::process::id()));
        std::fs::write(&inp, &rgba).unwrap();
        let o = Command::new(ff)
            .args([
                "-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "rgba", "-s", "64x32", "-i",
            ])
            .arg(&inp)
            .args([
                "-vf",
                "scale=out_color_matrix=bt709:out_range=tv:flags=accurate_rnd+full_chroma_int",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&out)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let theirs = std::fs::read(&out).unwrap();
        let _ = std::fs::remove_file(&inp);
        let _ = std::fs::remove_file(&out);
        let ours = to_i420(PixelFormat::Rgba, w, h, &rgba).unwrap().to_i420();
        let ys = (w * h) as usize;
        for (i, (a, b)) in ours.iter().zip(&theirs).enumerate() {
            let tol = if i < ys { 1 } else { 2 };
            assert!(a.abs_diff(*b) <= tol, "sample {i}: ours {a} ffmpeg {b}");
        }
    }
}

#[cfg(test)]
mod bench {
    use super::*;

    /// `cargo test --release -- --ignored --nocapture convert_speed`.
    #[test]
    #[ignore]
    fn convert_speed() {
        let (w, h) = (1920u32, 1080u32);
        let rgba: Vec<u8> = (0..w * h * 4).map(|i| (i * 7 % 251) as u8).collect();
        let n = 50;
        let t = std::time::Instant::now();
        for _ in 0..n {
            std::hint::black_box(to_i420(PixelFormat::Rgba, w, h, &rgba).unwrap());
        }
        let rgb_ms = t.elapsed().as_secs_f64() * 1000.0 / n as f64;
        let f = to_i420(PixelFormat::Rgba, w, h, &rgba).unwrap();
        let t = std::time::Instant::now();
        for _ in 0..n {
            std::hint::black_box(scale(f.clone(), 1280, 720).unwrap());
        }
        let scale_ms = t.elapsed().as_secs_f64() * 1000.0 / n as f64;
        eprintln!("1080p rgba->i420 {rgb_ms:.2} ms, 1080p->720p scale {scale_ms:.2} ms");
    }
}
