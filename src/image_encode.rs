// 0BSD — see LICENSE.
//! Frame encoding (PNG/JPEG). RGBA-backed frames encode directly; BGRA-backed frames
//! (macOS `CVPixelBuffer`) are converted to RGBA once, then encoded with the bulk
//! encoders (their adaptive-filter/fdeflate path is both faster and much smaller than
//! streaming the rows through `png::StreamWriter`).
//!
//! ROI crops, downscales and verifier hashes never come through here with a BGRA
//! frame: `Frame::crop`/`downscale`/`hash_roi` convert only the pixels they need.

use crate::api::{ApiError, ErrorCode};
use crate::platform::{Frame, bgra_row_to_rgba};
use crate::png_util::{encode_jpeg, encode_png};

pub fn encode_frame(frame: &Frame, format: &str) -> Result<Vec<u8>, ApiError> {
    match format {
        "png" => match frame.rgba_slice() {
            Some(rgba) => encode_png(rgba, frame.width, frame.height),
            None => encode_png_bgra(frame),
        },
        "jpeg" | "jpg" => match frame.rgba_slice() {
            Some(rgba) => encode_jpeg(rgba, frame.width, frame.height),
            None => encode_jpeg_bgra(frame),
        },
        other => Err(ApiError::bad_request(format!(
            "unsupported image format '{other}' (expected png or jpeg)"
        ))),
    }
}

fn source_or_err(
    frame: &Frame,
) -> Result<std::sync::Arc<dyn crate::platform::BgraSource>, ApiError> {
    frame
        .bgra_source()
        .ok_or_else(|| ApiError::new(ErrorCode::CaptureDenied, "frame has no pixel source"))
}

/// Stream PNG rows straight from the BGRA pixel buffer (Sub filter + fdeflate), so no
/// full RGBA copy is allocated.
fn encode_png_bgra(frame: &Frame) -> Result<Vec<u8>, ApiError> {
    let source = source_or_err(frame)?;
    let width = frame.width;
    let height = frame.height;
    let row_len = width as usize * 4;
    let mut out: Option<Vec<u8>> = None;
    let mut error: Option<ApiError> = None;
    source
        .with_bgra(&mut |data, row_bytes| {
            if row_bytes < row_len || data.len() < row_bytes * height as usize {
                error = Some(ApiError::new(
                    ErrorCode::CaptureDenied,
                    "BGRA buffer is smaller than the frame",
                ));
                return;
            }
            let result = crate::png_stream::encode_png_stream(width, height, |y, dst| {
                let start = y as usize * row_bytes;
                bgra_row_to_rgba(&data[start..start + row_len], dst);
                Ok(())
            });
            match result {
                Ok(bytes) => out = Some(bytes),
                Err(e) => error = Some(e),
            }
        })
        .map_err(|e| ApiError::new(ErrorCode::CaptureDenied, e))?;
    if let Some(error) = error {
        return Err(error);
    }
    out.ok_or_else(|| ApiError::new(ErrorCode::CaptureDenied, "frame has no pixel data"))
}

/// Row-strided BGRA image buffer for `jpeg-encoder` (no packed copy): ScreenCaptureKit's
/// CVPixelBuffer rows are 64-byte aligned/padded (e.g. 11776 bytes for 2940 px), so
/// encoding straight from the locked buffer needs stride-aware row access.
struct StridedBgraJpeg<'a> {
    data: &'a [u8],
    width: u16,
    height: u16,
    row_bytes: usize,
}

impl jpeg_encoder::ImageBuffer for StridedBgraJpeg<'_> {
    fn get_jpeg_color_type(&self) -> jpeg_encoder::JpegColorType {
        // Matches `ColorType::Bgra`: BGR pixels converted to YCbCr in the JFIF file.
        jpeg_encoder::JpegColorType::Ycbcr
    }

    fn width(&self) -> u16 {
        self.width
    }

    fn height(&self) -> u16 {
        self.height
    }

    fn fill_buffers(&self, y: u16, buffers: &mut [Vec<u8>; 4]) {
        let row_len = self.width as usize * 4;
        let start = y as usize * self.row_bytes;
        let row = &self.data[start..start + row_len];
        for chunk in row.chunks_exact(4) {
            let (luma, cb, cr) = jpeg_encoder::rgb_to_ycbcr(chunk[2], chunk[1], chunk[0]);
            buffers[0].push(luma);
            buffers[1].push(cb);
            buffers[2].push(cr);
        }
    }
}

fn encode_jpeg_bgra(frame: &Frame) -> Result<Vec<u8>, ApiError> {
    let source = source_or_err(frame)?;
    let width = frame.width;
    let height = frame.height;
    if width > u16::MAX as u32 || height > u16::MAX as u32 {
        return Err(ApiError::bad_request("image too large for JPEG"));
    }
    let row_len = width as usize * 4;
    let mut out = Vec::new();
    let mut error: Option<String> = None;
    let mut done = false;
    source
        .with_bgra(&mut |data, row_bytes| {
            if row_bytes < row_len || data.len() < row_bytes * height as usize {
                error = Some("BGRA buffer is smaller than the frame".to_string());
                return;
            }
            let image = StridedBgraJpeg {
                data,
                width: width as u16,
                height: height as u16,
                row_bytes,
            };
            match jpeg_encoder::Encoder::new(&mut out, 85).encode_image(image) {
                Ok(()) => done = true,
                Err(e) => error = Some(format!("jpeg encode failed: {e}")),
            }
        })
        .map_err(|e| ApiError::new(ErrorCode::CaptureDenied, e))?;
    if let Some(error) = error {
        return Err(ApiError::bad_request(error));
    }
    if !done {
        return Err(ApiError::new(
            ErrorCode::CaptureDenied,
            "frame has no pixel data",
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::BgraSource;
    use std::sync::Arc;

    struct FakeBgra {
        data: Vec<u8>,
        row_bytes: usize,
    }

    impl BgraSource for FakeBgra {
        fn with_bgra(&self, f: &mut dyn FnMut(&[u8], usize)) -> Result<(), String> {
            f(&self.data, self.row_bytes);
            Ok(())
        }
    }

    fn fixtures(width: u32, height: u32, padding: usize) -> (Frame, Frame) {
        let mut rgba = vec![0u8; (width * height * 4) as usize];
        let row_bytes = width as usize * 4 + padding;
        let mut bgra = vec![0u8; row_bytes * height as usize];
        for y in 0..height as usize {
            for x in 0..width as usize {
                let i = (y * width as usize + x) * 4;
                rgba[i] = (x * 11 % 253) as u8;
                rgba[i + 1] = (y * 13 % 251) as u8;
                rgba[i + 2] = ((x + y) * 7 % 249) as u8;
                rgba[i + 3] = 255;
                let d = y * row_bytes + x * 4;
                bgra[d] = rgba[i + 2];
                bgra[d + 1] = rgba[i + 1];
                bgra[d + 2] = rgba[i];
                bgra[d + 3] = rgba[i + 3];
            }
        }
        let bgra_frame = Frame::from_bgra(
            width,
            height,
            Arc::new(FakeBgra {
                data: bgra,
                row_bytes,
            }),
        );
        (Frame::from_vec(width, height, rgba), bgra_frame)
    }

    fn decode_png(bytes: &[u8]) -> (u32, u32, Vec<u8>) {
        let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
        let mut reader = decoder.read_info().unwrap();
        let mut buf = vec![0u8; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).unwrap();
        buf.truncate(info.buffer_size());
        (info.width, info.height, buf)
    }

    #[test]
    fn png_and_jpeg_from_bgra_match_rgba() {
        for padding in [0usize, 12] {
            let (rgba, bgra) = fixtures(31, 17, padding);
            let png_a = encode_frame(&rgba, "png").unwrap();
            let png_b = encode_frame(&bgra, "png").unwrap();
            assert_eq!(&png_b[..8], b"\x89PNG\r\n\x1a\n");
            assert_eq!(
                decode_png(&png_a),
                decode_png(&png_b),
                "png padding {padding}"
            );
            assert!(
                png_b.len() <= png_a.len() + 64,
                "png size {} vs {} (padding {padding})",
                png_b.len(),
                png_a.len()
            );

            let jpg_a = encode_frame(&rgba, "jpeg").unwrap();
            let jpg_b = encode_frame(&bgra, "jpeg").unwrap();
            assert_eq!(&jpg_b[..2], &[0xFF, 0xD8]);
            assert_eq!(jpg_a, jpg_b, "jpeg padding {padding}");
        }
    }

    #[test]
    fn rejects_unknown_format() {
        let (rgba, _) = fixtures(4, 4, 0);
        let err = encode_frame(&rgba, "webp").unwrap_err();
        assert_eq!(err.code, ErrorCode::BadRequest);
    }
}
