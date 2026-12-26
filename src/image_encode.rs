// 0BSD — see LICENSE.
//! Frame encoding (PNG/JPEG). RGBA-backed frames encode directly; BGRA-backed frames
//! (macOS `CVPixelBuffer`) are converted to RGBA once, then encoded with the bulk
//! encoders (their adaptive-filter/fdeflate path is both faster and much smaller than
//! streaming the rows through `png::StreamWriter`).
//!
//! ROI crops, downscales and verifier hashes never come through here with a BGRA
//! frame: `Frame::crop`/`downscale`/`hash_roi` convert only the pixels they need.

use crate::api::{ApiError, ErrorCode};
use crate::platform::Frame;
use crate::png_util::{encode_jpeg, encode_png};

pub fn encode_frame(frame: &Frame, format: &str) -> Result<Vec<u8>, ApiError> {
    match format {
        "png" => match frame.rgba_slice() {
            Some(rgba) => encode_png(rgba, frame.width, frame.height),
            None => {
                let rgba = frame.to_rgba_vec()?;
                encode_png(&rgba, frame.width, frame.height)
            }
        },
        "jpeg" | "jpg" => match frame.rgba_slice() {
            Some(rgba) => encode_jpeg(rgba, frame.width, frame.height),
            None => {
                let rgba = frame.to_rgba_vec()?;
                encode_jpeg(&rgba, frame.width, frame.height)
            }
        },
        other => Err(ApiError::bad_request(format!(
            "unsupported image format '{other}' (expected png or jpeg)"
        ))),
    }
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

    #[test]
    fn png_and_jpeg_from_bgra_match_rgba() {
        for padding in [0usize, 12] {
            let (rgba, bgra) = fixtures(31, 17, padding);
            let png_a = encode_frame(&rgba, "png").unwrap();
            let png_b = encode_frame(&bgra, "png").unwrap();
            assert_eq!(png_a, png_b, "png padding {padding}");
            assert_eq!(&png_b[..8], b"\x89PNG\r\n\x1a\n");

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
