// 0BSD — see LICENSE.
//! PNG decoding to RGBA8 (used by the Wayland portal screenshot path and tests).

use crate::api::ApiError;

/// Decode PNG bytes into (rgba, width, height).
pub fn decode_png(bytes: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("png header: {e}"))?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("png frame: {e}"))?;
    let width = info.width;
    let height = info.height;
    let data = &buf[..info.buffer_size()];
    let pixels = (width as usize) * (height as usize);
    let rgba = match (info.color_type, info.bit_depth) {
        (png::ColorType::Rgba, png::BitDepth::Eight) => data.to_vec(),
        (png::ColorType::Rgb, png::BitDepth::Eight) => {
            let mut out = vec![255u8; pixels * 4];
            for i in 0..pixels {
                out[i * 4] = data[i * 3];
                out[i * 4 + 1] = data[i * 3 + 1];
                out[i * 4 + 2] = data[i * 3 + 2];
            }
            out
        }
        (png::ColorType::Grayscale, png::BitDepth::Eight) => {
            let mut out = vec![255u8; pixels * 4];
            for i in 0..pixels {
                let g = data[i];
                out[i * 4] = g;
                out[i * 4 + 1] = g;
                out[i * 4 + 2] = g;
            }
            out
        }
        (png::ColorType::GrayscaleAlpha, png::BitDepth::Eight) => {
            let mut out = vec![0u8; pixels * 4];
            for i in 0..pixels {
                let g = data[i * 2];
                out[i * 4] = g;
                out[i * 4 + 1] = g;
                out[i * 4 + 2] = g;
                out[i * 4 + 3] = data[i * 2 + 1];
            }
            out
        }
        (ct, bd) => {
            return Err(format!("unsupported PNG format: {ct:?} {bd:?}"));
        }
    };
    if rgba.len() != pixels * 4 {
        return Err("decoded PNG size mismatch".to_string());
    }
    Ok((rgba, width, height))
}

/// Convert a `file://` URI from the XDG desktop portal into a local path
/// (percent-decoded; only file URIs are accepted).
pub fn file_uri_to_path(uri: &str) -> Result<std::path::PathBuf, String> {
    let rest = uri
        .strip_prefix("file://")
        .ok_or_else(|| format!("unsupported portal URI (expected file://): {uri}"))?;
    // `file:///abs/path` -> `/abs/path`; optional `localhost` host is ignored.
    let path_part = if let Some(after) = rest.strip_prefix("localhost/") {
        format!("/{after}")
    } else if rest.starts_with('/') {
        rest.to_string()
    } else {
        return Err(format!("unsupported file URI: {uri}"));
    };
    let mut out = Vec::with_capacity(path_part.len());
    let bytes = path_part.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(byte) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out)
        .map(std::path::PathBuf::from)
        .map_err(|_| "portal URI path is not valid UTF-8".to_string())
}

pub fn decode_portal_png(bytes: &[u8]) -> Result<(Vec<u8>, u32, u32), ApiError> {
    decode_png(bytes).map_err(ApiError::bad_request)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_our_png_roundtrip() {
        let rgba: Vec<u8> = (0..(16u16 * 12 * 4)).map(|i| (i % 251) as u8).collect();
        let png = crate::png_util::encode_png(&rgba, 16, 12).unwrap();
        let (decoded, w, h) = decode_png(&png).unwrap();
        assert_eq!((w, h), (16, 12));
        assert_eq!(decoded, rgba);
    }

    #[test]
    fn rejects_invalid_png() {
        assert!(decode_png(b"not a png").is_err());
    }

    #[test]
    fn parses_file_uris() {
        assert_eq!(
            file_uri_to_path("file:///tmp/shot.png").unwrap(),
            std::path::PathBuf::from("/tmp/shot.png")
        );
        assert_eq!(
            file_uri_to_path("file:///tmp/my%20shot%2F1.png").unwrap(),
            std::path::PathBuf::from("/tmp/my shot/1.png")
        );
        assert_eq!(
            file_uri_to_path("file://localhost/tmp/a.png").unwrap(),
            std::path::PathBuf::from("/tmp/a.png")
        );
        assert!(file_uri_to_path("https://example.com/x.png").is_err());
        assert!(file_uri_to_path("file://relative/path.png").is_err());
    }
}
