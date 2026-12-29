// 0BSD — see LICENSE.
//! §5 coordinate model — the only place coordinate math lives.
//!
//! * Screenshot pixel space: origin top-left of the monitor image returned by observe.
//! * Normalized space: x,y in [0,1] relative to the same monitor image.
//! * Display points (macOS global CG coordinates): origin top-left of the primary display.
//!   A display's `origin_x/origin_y` is its top-left in that point space; `scale` maps
//!   pixels to points (`points = origin + px / scale`).

use crate::api::{ApiError, DisplayOut, ErrorCode, PointSpec, Roi, Space};

pub const MAX_STEPS: usize = 12;

pub fn clamp01(v: f64) -> f64 {
    if v.is_nan() { 0.0 } else { v.clamp(0.0, 1.0) }
}

/// Normalized [0,1] -> screenshot pixels on an image of `width` x `height`.
pub fn norm_to_px(x: f64, y: f64, width: u32, height: u32) -> (f64, f64) {
    (clamp01(x) * width as f64, clamp01(y) * height as f64)
}

/// Screenshot pixels -> normalized [0,1].
pub fn px_to_norm(x: f64, y: f64, width: u32, height: u32) -> (f64, f64) {
    if width == 0 || height == 0 {
        return (0.0, 0.0);
    }
    (clamp01(x / width as f64), clamp01(y / height as f64))
}

/// Resolve a coordinate (not ref) point against a monitor image.
pub fn resolve_coord(x: f64, y: f64, space: Space, width: u32, height: u32) -> (f64, f64) {
    match space {
        Space::Px => (x.clamp(0.0, width as f64), y.clamp(0.0, height as f64)),
        Space::Norm => norm_to_px(x, y, width, height),
    }
}

/// Screenshot pixels -> display points (relative to the display origin).
pub fn px_to_local_points(px: f64, py: f64, scale: f64) -> (f64, f64) {
    let s = if scale > 0.0 { scale } else { 1.0 };
    (px / s, py / s)
}

/// Display points (relative to display origin) -> screenshot pixels.
pub fn local_points_to_px(x: f64, y: f64, scale: f64) -> (f64, f64) {
    let s = if scale > 0.0 { scale } else { 1.0 };
    (x * s, y * s)
}

/// Global display point (CG coordinates) -> screenshot pixels on `display`.
pub fn global_points_to_px(gx: f64, gy: f64, display: &DisplayOut) -> (f64, f64) {
    local_points_to_px(gx - display.origin_x, gy - display.origin_y, display.scale)
}

/// Screenshot pixels -> global display point.
pub fn px_to_global_points(px: f64, py: f64, display: &DisplayOut) -> (f64, f64) {
    let (lx, ly) = px_to_local_points(px, py, display.scale);
    (display.origin_x + lx, display.origin_y + ly)
}

/// Validate an ROI against the image bounds; the ROI must lie inside the image.
pub fn validate_roi(roi: &Roi, width: u32, height: u32) -> Result<Roi, ApiError> {
    if roi.width == 0 || roi.height == 0 {
        return Err(ApiError::bad_request("roi width/height must be > 0"));
    }
    if roi.x < 0 || roi.y < 0 {
        return Err(ApiError::bad_request("roi origin must be non-negative"));
    }
    let x2 = roi.x as i64 + roi.width as i64;
    let y2 = roi.y as i64 + roi.height as i64;
    if x2 > width as i64 || y2 > height as i64 {
        return Err(ApiError::bad_request(format!(
            "roi {}x{}+{}+{} is outside the {}x{} image",
            roi.width, roi.height, roi.x, roi.y, width, height
        )));
    }
    Ok(*roi)
}

/// Copy an RGBA8 region out of an image buffer.
pub fn crop_rgba(rgba: &[u8], width: u32, height: u32, roi: &Roi) -> Result<Vec<u8>, ApiError> {
    let roi = validate_roi(roi, width, height)?;
    let mut out = Vec::with_capacity((roi.width as usize) * (roi.height as usize) * 4);
    for row in 0..roi.height {
        let y = roi.y as usize + row as usize;
        let start = (y * width as usize + roi.x as usize) * 4;
        let end = start + roi.width as usize * 4;
        if end > rgba.len() {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                "image buffer too short",
            ));
        }
        out.extend_from_slice(&rgba[start..end]);
    }
    Ok(out)
}

/// Nearest-neighbor downscale to fit within `max_w` x `max_h` (no upscaling).
pub fn downscale_rgba(
    rgba: &[u8],
    width: u32,
    height: u32,
    max_w: u32,
    max_h: u32,
) -> (Vec<u8>, u32, u32) {
    let (w, h) = fit_size(width, height, max_w, max_h);
    if w == width && h == height {
        return (rgba.to_vec(), width, height);
    }
    let mut out = vec![0u8; (w as usize) * (h as usize) * 4];
    for y in 0..h {
        let sy = (y as f64 * height as f64 / h as f64) as u32;
        for x in 0..w {
            let sx = (x as f64 * width as f64 / w as f64) as u32;
            let src = ((sy.min(height - 1)) * width + sx.min(width - 1)) as usize * 4;
            let dst = (y as usize * w as usize + x as usize) * 4;
            out[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
        }
    }
    (out, w, h)
}

pub fn fit_size(width: u32, height: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if width == 0 || height == 0 || max_w == 0 || max_h == 0 {
        return (width, height);
    }
    if width <= max_w && height <= max_h {
        return (width, height);
    }
    let sx = max_w as f64 / width as f64;
    let sy = max_h as f64 / height as f64;
    let s = sx.min(sy);
    (
        ((width as f64 * s).round() as u32).max(1),
        ((height as f64 * s).round() as u32).max(1),
    )
}

/// A cheap streaming change detector for the verifier.
///
/// Processes eight bytes per multiply (instead of one) and can be fed a frame
/// row by row, so hashing a region of a BGRA pixel buffer never has to copy
/// out the whole frame as RGBA first.
#[derive(Clone)]
pub struct ChunkHasher {
    hash: u64,
    buffer: [u8; 8],
    buffered: usize,
}

impl Default for ChunkHasher {
    fn default() -> Self {
        Self::new()
    }
}

impl ChunkHasher {
    pub fn new() -> Self {
        Self {
            hash: 0xcbf2_9ce4_8422_2325,
            buffer: [0u8; 8],
            buffered: 0,
        }
    }

    #[inline]
    fn mix_word(&mut self, word: u64) {
        self.hash ^= word;
        self.hash = self.hash.wrapping_mul(0x0000_0100_0000_01b3);
    }

    #[inline]
    fn mix_byte(&mut self, byte: u8) {
        self.hash ^= byte as u64;
        self.hash = self.hash.wrapping_mul(0x0000_0100_0000_01b3);
    }

    pub fn write(&mut self, mut bytes: &[u8]) {
        if self.buffered > 0 {
            let take = (8 - self.buffered).min(bytes.len());
            self.buffer[self.buffered..self.buffered + take].copy_from_slice(&bytes[..take]);
            self.buffered += take;
            bytes = &bytes[take..];
            if self.buffered == 8 {
                let word = u64::from_le_bytes(self.buffer);
                self.mix_word(word);
                self.buffered = 0;
            }
        }
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            let word = u64::from_le_bytes(chunk.try_into().expect("chunk is 8 bytes"));
            self.mix_word(word);
        }
        let remaining = chunks.remainder();
        if !remaining.is_empty() {
            self.buffer[..remaining.len()].copy_from_slice(remaining);
            self.buffered = remaining.len();
        }
    }

    /// Feed a BGRA pixel row (width*4 bytes) as if it were the RGBA-equivalent
    /// bytes. Swizzles two pixels per 8-byte word so the result matches
    /// `write` on a converted RGBA row without building an intermediate row.
    ///
    /// A row whose length is not a multiple of 8 cannot be swizzled word-wise
    /// across the row boundary (the caller's rows are streamed back to back),
    /// so those rows go through a scratch RGBA row instead.
    pub fn write_bgra_as_rgba(&mut self, bytes: &[u8]) {
        debug_assert_eq!(bytes.len() % 4, 0);
        if bytes.len() % 8 != 0 {
            let mut row = vec![0u8; bytes.len()];
            for (px, out) in bytes.chunks_exact(4).zip(row.chunks_exact_mut(4)) {
                out[0] = px[2];
                out[1] = px[1];
                out[2] = px[0];
                out[3] = px[3];
            }
            self.write(&row);
            return;
        }
        for chunk in bytes.chunks_exact(8) {
            let word = u64::from_le_bytes(chunk.try_into().expect("chunk is 8 bytes"));
            let swizzled = (word & 0xff00_ff00_ff00_ff00)
                | ((word & 0x00ff_0000_00ff_0000) >> 16)
                | ((word & 0x0000_00ff_0000_00ff) << 16);
            self.mix_word(swizzled);
        }
    }

    pub fn finish(mut self) -> u64 {
        for index in 0..self.buffered {
            let byte = self.buffer[index];
            self.mix_byte(byte);
        }
        self.hash
    }
}

/// Hash over a byte buffer (cheap change detector for the verifier).
pub fn hash_bytes(data: &[u8]) -> u64 {
    let mut hasher = ChunkHasher::new();
    hasher.write(data);
    hasher.finish()
}

/// Fraction of bytes that differ between two equally sized buffers (0..=1).
pub fn diff_fraction(a: &[u8], b: &[u8]) -> f64 {
    if a.is_empty() || a.len() != b.len() {
        return if a == b { 0.0 } else { 1.0 };
    }
    let changed = a.iter().zip(b.iter()).filter(|(x, y)| x != y).count();
    changed as f64 / a.len() as f64
}

/// Resolve a point spec's coordinate part; refs are resolved by the daemon.
pub fn reshape(target: &PointSpec) -> Option<(f64, f64, Space)> {
    match target {
        PointSpec::Ref { .. } => None,
        PointSpec::Coord { x, y, space } => Some((*x, *y, *space)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn norm_px_roundtrip() {
        let (px, py) = norm_to_px(0.5, 0.25, 1280, 800);
        assert!((px - 640.0).abs() < 1e-9);
        assert!((py - 200.0).abs() < 1e-9);
        let (nx, ny) = px_to_norm(px, py, 1280, 800);
        assert!((nx - 0.5).abs() < 1e-9);
        assert!((ny - 0.25).abs() < 1e-9);
    }

    #[test]
    fn norm_clamps_out_of_range() {
        assert_eq!(norm_to_px(-1.0, 2.0, 100, 50), (0.0, 50.0));
    }

    #[test]
    fn resolve_px_and_norm() {
        assert_eq!(resolve_coord(10.0, 20.0, Space::Px, 100, 50), (10.0, 20.0));
        assert_eq!(resolve_coord(0.5, 0.5, Space::Norm, 100, 50), (50.0, 25.0));
        // px is clamped into the image
        assert_eq!(resolve_coord(500.0, -5.0, Space::Px, 100, 50), (100.0, 0.0));
    }

    #[test]
    fn display_point_roundtrip() {
        let d = DisplayOut {
            monitor_id: "m1".into(),
            width: 2560,
            height: 1664,
            scale: 2.0,
            origin_x: 0.0,
            origin_y: 0.0,
            primary: true,
        };
        let (gx, gy) = px_to_global_points(640.0, 320.0, &d);
        assert_eq!((gx, gy), (320.0, 160.0));
        let (px, py) = global_points_to_px(gx, gy, &d);
        assert!((px - 640.0).abs() < 1e-9);
        assert!((py - 320.0).abs() < 1e-9);
    }

    #[test]
    fn display_point_with_offset() {
        let d = DisplayOut {
            monitor_id: "m2".into(),
            width: 1920,
            height: 1080,
            scale: 1.0,
            origin_x: 1440.0,
            origin_y: 100.0,
            primary: false,
        };
        let (px, py) = global_points_to_px(1440.0 + 10.0, 100.0 + 20.0, &d);
        assert_eq!((px, py), (10.0, 20.0));
    }

    #[test]
    fn roi_validation() {
        let ok = Roi {
            x: 0,
            y: 0,
            width: 100,
            height: 50,
        };
        assert!(validate_roi(&ok, 100, 50).is_ok());
        let outside = Roi {
            x: 90,
            y: 0,
            width: 20,
            height: 10,
        };
        assert!(validate_roi(&outside, 100, 50).is_err());
        let negative = Roi {
            x: -1,
            y: 0,
            width: 10,
            height: 10,
        };
        assert!(validate_roi(&negative, 100, 50).is_err());
        let zero = Roi {
            x: 0,
            y: 0,
            width: 0,
            height: 10,
        };
        assert!(validate_roi(&zero, 100, 50).is_err());
    }

    #[test]
    fn crop_copies_exact_region() {
        // 4x2 image, each pixel = its own index
        let mut buf = Vec::new();
        for i in 0..8u8 {
            buf.extend_from_slice(&[i, i, i, i]);
        }
        let roi = Roi {
            x: 1,
            y: 1,
            width: 2,
            height: 1,
        };
        let out = crop_rgba(&buf, 4, 2, &roi).unwrap();
        assert_eq!(out, vec![5, 5, 5, 5, 6, 6, 6, 6]);
    }

    #[test]
    fn downscale_fits_cap() {
        let buf = vec![9u8; 100 * 50 * 4];
        let (out, w, h) = downscale_rgba(&buf, 100, 50, 50, 100);
        assert_eq!((w, h), (50, 25));
        assert_eq!(out.len(), 50 * 25 * 4);
        // no upscale
        let (_, w2, h2) = downscale_rgba(&buf, 100, 50, 500, 500);
        assert_eq!((w2, h2), (100, 50));
    }

    #[test]
    fn the_streaming_hash_matches_a_single_write() {
        let data: Vec<u8> = (0..137u32).map(|i| (i * 31 % 251) as u8).collect();
        let mut hasher = ChunkHasher::new();
        for chunk in data.chunks(7) {
            hasher.write(chunk);
        }
        assert_eq!(hasher.finish(), hash_bytes(&data));
    }

    #[test]
    fn bgra_rows_hash_like_their_rgba_equivalent() {
        // Rows that are multiples of 8 bytes (even pixel counts) take the
        // word-swizzle path; a trailing odd pixel goes through the scratch row.
        for width in [2u32, 3, 4, 5, 7] {
            let mut bgra = Vec::new();
            let mut rgba = Vec::new();
            for i in 0..width {
                let (b, g, r, a) = (i as u8, (i + 40) as u8, (i + 80) as u8, 255u8);
                bgra.extend_from_slice(&[b, g, r, a]);
                rgba.extend_from_slice(&[r, g, b, a]);
            }
            let mut expect = ChunkHasher::new();
            expect.write(&rgba);
            let mut got = ChunkHasher::new();
            got.write_bgra_as_rgba(&bgra);
            assert_eq!(got.finish(), expect.finish(), "width {width}");
        }
    }

    #[test]
    fn hash_changes_with_content() {
        assert_ne!(hash_bytes(b"abc"), hash_bytes(b"abd"));
        assert_eq!(diff_fraction(&[1, 2, 3], &[1, 2, 4]), 1.0 / 3.0);
        assert_eq!(diff_fraction(&[1, 2], &[1, 2]), 0.0);
    }
}
