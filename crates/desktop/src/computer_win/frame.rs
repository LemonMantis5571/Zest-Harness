//! Captured BGRA frame operations, 1:1 port of `freefall/clients/windows/src/frame.rs`.
//!
//! Includes D3D11 readback row unpacking, region cropping, Private-mode
//! black-canvas window compositing, mask blackout, MAX_EDGE box-filter
//! downscaling, 24-bit BGR packing for WIC JPEG, and fast 64x36 grayscale
//! thumbnail generation for Freefall's ChangeGate.

/// Packed 8-bit BGRA, `width * 4` bytes per row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bgra {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// Limit the longer edge before JPEG encoding (matches Freefall `config.py` default 1280:
/// ~2.25x fewer pixels for WIC JPEG, upload, and vision-encoder prefill every turn;
/// fine details remain accessible via `inspect`).
pub const MAX_EDGE: u32 = 1280;

/// Thumbnail dimensions for fast ChangeGate MAD comparison.
pub const THUMB_W: u32 = 64;
pub const THUMB_H: u32 = 36;

pub fn has_pixels(width: i32, height: i32) -> bool {
    width > 0 && height > 0
}

impl Bgra {
    pub fn black(width: u32, height: u32) -> Bgra {
        let mut data = vec![0u8; width as usize * height as usize * 4];
        for px in data.chunks_exact_mut(4) {
            px[3] = 255;
        }
        Bgra {
            width,
            height,
            data,
        }
    }

    pub fn from_rows(
        width: u32,
        height: u32,
        row_pitch: usize,
        src: &[u8],
    ) -> Result<Bgra, String> {
        let row = width as usize * 4;
        if row_pitch < row || src.len() < row_pitch * (height as usize).saturating_sub(1) + row {
            return Err("capture: short texture readback".into());
        }
        let mut data = Vec::with_capacity(row * height as usize);
        for y in 0..height as usize {
            data.extend_from_slice(&src[y * row_pitch..y * row_pitch + row]);
        }
        Ok(Bgra {
            width,
            height,
            data,
        })
    }

    #[inline]
    fn px(&self, x: u32, y: u32) -> &[u8] {
        let i = (y as usize * self.width as usize + x as usize) * 4;
        &self.data[i..i + 4]
    }

    /// Black out global rectangles (e.g. Zest companion bar or excluded apps)
    /// given the frame's top-left `origin` in global desktop pixels.
    pub fn apply_masks(&mut self, origin: [f64; 2], masks: &[[f64; 4]]) {
        for m in masks {
            let local = [m[0] - origin[0], m[1] - origin[1], m[2], m[3]];
            let Some([x, y, w, h]) = clamp_rect(local, self.width, self.height) else {
                continue;
            };
            for row in y..y + h {
                let start = (row as usize * self.width as usize + x as usize) * 4;
                let end = start + w as usize * 4;
                for px in self.data[start..end].chunks_exact_mut(4) {
                    px[0] = 0;
                    px[1] = 0;
                    px[2] = 0;
                    px[3] = 255;
                }
            }
        }
    }

    /// Crop a pixel sub-rectangle `[x, y, w, h]` directly in image pixel space
    /// (used by Freefall's `inspect` command for zoomed crops).
    pub fn crop_pixels(&self, x: u32, y: u32, w: u32, h: u32) -> Result<Bgra, String> {
        let [cx, cy, cw, ch] = clamp_rect(
            [x as f64, y as f64, w as f64, h as f64],
            self.width,
            self.height,
        )
        .ok_or("inspect: crop region outside frame")?;
        let mut data = Vec::with_capacity(cw as usize * ch as usize * 4);
        for row in cy..cy + ch {
            let start = (row as usize * self.width as usize + cx as usize) * 4;
            data.extend_from_slice(&self.data[start..start + cw as usize * 4]);
        }
        Ok(Bgra {
            width: cw,
            height: ch,
            data,
        })
    }

    /// Fast 64x36 grayscale luma thumbnail for ChangeGate frame-diff checks.
    pub fn thumbnail(&self) -> Vec<u8> {
        if self.width == 0 || self.height == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity((THUMB_W * THUMB_H) as usize);
        for ty in 0..THUMB_H {
            let sy = ((ty as u64 * self.height as u64 + self.height as u64 / 2) / THUMB_H as u64)
                .min(self.height as u64 - 1) as u32;
            for tx in 0..THUMB_W {
                let sx = ((tx as u64 * self.width as u64 + self.width as u64 / 2) / THUMB_W as u64)
                    .min(self.width as u64 - 1) as u32;
                let p = self.px(sx, sy);
                // Rec.601 luma from BGRA: (29*B + 150*G + 77*R) >> 8
                let y =
                    ((29u32 * p[0] as u32 + 150u32 * p[1] as u32 + 77u32 * p[2] as u32) >> 8) as u8;
                out.push(y);
            }
        }
        out
    }
}

fn clamp_rect(r: [f64; 4], w: u32, h: u32) -> Option<[u32; 4]> {
    let x0 = r[0].floor().max(0.0) as i64;
    let y0 = r[1].floor().max(0.0) as i64;
    let x1 = ((r[0] + r[2]).ceil() as i64).min(w as i64);
    let y1 = ((r[1] + r[3]).ceil() as i64).min(h as i64);
    (x1 > x0 && y1 > y0).then_some([x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32])
}

pub fn crop(src: &Bgra, origin: [f64; 2], region: [f64; 4]) -> Result<Bgra, String> {
    let local = [
        region[0] - origin[0],
        region[1] - origin[1],
        region[2],
        region[3],
    ];
    let [x, y, w, h] =
        clamp_rect(local, src.width, src.height).ok_or("capture: region outside the display")?;
    let mut data = Vec::with_capacity(w as usize * h as usize * 4);
    for row in y..y + h {
        let start = (row as usize * src.width as usize + x as usize) * 4;
        data.extend_from_slice(&src.data[start..start + w as usize * 4]);
    }
    Ok(Bgra {
        width: w,
        height: h,
        data,
    })
}

pub struct Layer<'a> {
    pub image: &'a Bgra,
    pub origin: [f64; 2],
    pub keep: [f64; 4],
}

pub fn composite(region: [f64; 4], layers: &[Layer<'_>]) -> Bgra {
    let w = region[2].round().max(1.0) as u32;
    let h = region[3].round().max(1.0) as u32;
    let mut out = Bgra::black(w, h);
    for l in layers {
        let local = [
            l.keep[0] - region[0],
            l.keep[1] - region[1],
            l.keep[2],
            l.keep[3],
        ];
        let Some([x, y, kw, kh]) = clamp_rect(local, w, h) else {
            continue;
        };
        let src_x = |ox: u32| region[0] + ox as f64 - l.origin[0];
        let mut ox = x;
        while ox < x + kw {
            let gx = src_x(ox);
            if !(0.0..l.image.width as f64).contains(&gx) {
                ox += 1;
                continue;
            }
            let sx = gx as u32;
            let limit = (x + kw - ox).min(l.image.width - sx);
            let len = (1..limit)
                .find(|&i| src_x(ox + i) as u32 != sx + i)
                .unwrap_or(limit);
            let bytes = len as usize * 4;
            for oy in y..y + kh {
                let gy = region[1] + oy as f64 - l.origin[1];
                if !(0.0..l.image.height as f64).contains(&gy) {
                    continue;
                }
                let s = (gy as usize * l.image.width as usize + sx as usize) * 4;
                let d = (oy as usize * w as usize + ox as usize) * 4;
                let src = &l.image.data[s..s + bytes];
                let dst = &mut out.data[d..d + bytes];
                for (to, from) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                    to[..3].copy_from_slice(&from[..3]);
                }
            }
            ox += len;
        }
    }
    out
}

pub fn fit(src: Bgra, max_edge: u32) -> Bgra {
    let edge = max_edge.max(1);
    if src.height <= src.width.max(edge) || src.width == 0 {
        return downscale(src, edge);
    }
    let width = ((src.width as u64 * edge as u64) / src.height as u64).max(1) as u32;
    resize(src, width, edge)
}

pub fn downscale(src: Bgra, max_width: u32) -> Bgra {
    if src.width <= max_width {
        return src;
    }
    let w = max_width;
    let h = ((src.height as u64 * w as u64) / src.width as u64).max(1) as u32;
    resize(src, w, h)
}

fn resize(src: Bgra, w: u32, h: u32) -> Bgra {
    let mut data = vec![0u8; w as usize * h as usize * 4];
    for y in 0..h {
        let y0 = y as u64 * src.height as u64 / h as u64;
        let y1 = ((y as u64 + 1) * src.height as u64 / h as u64).max(y0 + 1);
        for x in 0..w {
            let x0 = x as u64 * src.width as u64 / w as u64;
            let x1 = ((x as u64 + 1) * src.width as u64 / w as u64).max(x0 + 1);
            let mut acc = [0u64; 4];
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let p = src.px(sx as u32, sy as u32);
                    for c in 0..4 {
                        acc[c] += p[c] as u64;
                    }
                }
            }
            let n = (y1 - y0) * (x1 - x0);
            let i = (y as usize * w as usize + x as usize) * 4;
            for c in 0..4 {
                data[i + c] = (acc[c] / n) as u8;
            }
        }
    }
    Bgra {
        width: w,
        height: h,
        data,
    }
}

pub fn to_bgr24(src: &Bgra) -> (u32, Vec<u8>) {
    let stride = (src.width as usize * 3).div_ceil(4) * 4;
    let mut out = vec![0u8; stride * src.height as usize];
    for y in 0..src.height as usize {
        for x in 0..src.width as usize {
            let s = (y * src.width as usize + x) * 4;
            let d = y * stride + x * 3;
            out[d..d + 3].copy_from_slice(&src.data[s..s + 3]);
        }
    }
    (stride as u32, out)
}

pub fn capture_unavailable(
    session: Option<u32>,
    supported: Result<bool, String>,
) -> Option<String> {
    if session == Some(0) {
        return Some(
            "capture: process runs in Windows session 0 (service/SSH), which has no interactive desktop."
                .into(),
        );
    }
    match supported {
        Ok(true) => None,
        Ok(false) => Some(
            "capture: Windows.Graphics.Capture is not available in this desktop session.".into(),
        ),
        Err(e) => Some(format!(
            "capture: Windows.Graphics.Capture check failed: {e}"
        )),
    }
}
