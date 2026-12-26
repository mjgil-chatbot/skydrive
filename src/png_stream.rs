// 0BSD — see LICENSE.
//! Streaming PNG encoder (RGBA rows produced on demand) matching the `png` crate's
//! `Compression::Fast` bulk path: fixed Sub filter + fdeflate compressor. Verified by
//! tests to compress as well as the bulk encoder while never holding the full image.

use std::io::Cursor;

use crate::api::{ApiError, ErrorCode};

fn write_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(kind);
    hasher.update(data);
    out.extend_from_slice(&hasher.finalize().to_be_bytes());
}

/// Encode an RGBA8 image; `fill_row(y, dst)` fills one row (width * 4 bytes).
pub fn encode_png_stream<F>(width: u32, height: u32, mut fill_row: F) -> Result<Vec<u8>, ApiError>
where
    F: FnMut(u32, &mut [u8]) -> Result<(), String>,
{
    if width == 0 || height == 0 {
        return Err(ApiError::bad_request("cannot encode a zero-sized image"));
    }
    let row_len = width as usize * 4;
    let mut out = Vec::new();
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(6); // colour type RGBA
    ihdr.push(0); // compression
    ihdr.push(0); // filter method
    ihdr.push(0); // interlace
    write_chunk(&mut out, b"IHDR", &ihdr);

    let mut compressor = fdeflate::Compressor::new(Cursor::new(Vec::new()))
        .map_err(|e| ApiError::bad_request(format!("png compressor failed: {e}")))?;
    let mut row = vec![0u8; row_len];
    let mut line = vec![0u8; row_len + 1];
    for y in 0..height {
        fill_row(y, &mut row).map_err(|e| ApiError::new(ErrorCode::CaptureDenied, e))?;
        // PNG filter type 1 (Sub), the same default filter the bulk encoder uses.
        line[0] = 1;
        for i in 0..row_len {
            let left = if i >= 4 { row[i - 4] } else { 0 };
            line[1 + i] = row[i].wrapping_sub(left);
        }
        compressor
            .write_data(&line)
            .map_err(|e| ApiError::bad_request(format!("png compression failed: {e}")))?;
    }
    let compressed = compressor
        .finish()
        .map_err(|e| ApiError::bad_request(format!("png compression finish failed: {e}")))?
        .into_inner();
    write_chunk(&mut out, b"IDAT", &compressed);
    write_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_rgba(width: u32, height: u32) -> Vec<u8> {
        let mut rgba = vec![0u8; (width * height * 4) as usize];
        for y in 0..height {
            for x in 0..width {
                let i = ((y * width + x) * 4) as usize;
                rgba[i] = (x * 9 % 251) as u8;
                rgba[i + 1] = (y * 7 % 241) as u8;
                rgba[i + 2] = ((x + y) * 5 % 239) as u8;
                rgba[i + 3] = 255;
            }
        }
        rgba
    }

    fn decode_png(bytes: &[u8]) -> (u32, u32, Vec<u8>) {
        let decoder = png::Decoder::new(Cursor::new(bytes));
        let mut reader = decoder.read_info().unwrap();
        let mut buf = vec![0u8; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).unwrap();
        buf.truncate(info.buffer_size());
        (info.width, info.height, buf)
    }

    #[test]
    fn streamed_png_decodes_to_the_input_pixels() {
        let (w, h) = (37u32, 19u32);
        let rgba = fixture_rgba(w, h);
        let bytes = encode_png_stream(w, h, |y, dst| {
            let start = y as usize * w as usize * 4;
            dst.copy_from_slice(&rgba[start..start + dst.len()]);
            Ok(())
        })
        .unwrap();
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(decode_png(&bytes), (w, h, rgba));
    }

    #[test]
    fn streamed_png_compresses_like_the_bulk_encoder() {
        let (w, h) = (256u32, 128u32);
        let rgba = fixture_rgba(w, h);
        let streamed = encode_png_stream(w, h, |y, dst| {
            let start = y as usize * w as usize * 4;
            dst.copy_from_slice(&rgba[start..start + dst.len()]);
            Ok(())
        })
        .unwrap();
        let bulk = crate::png_util::encode_png(&rgba, w, h).unwrap();
        assert!(
            streamed.len() <= bulk.len() + 64,
            "streamed {} vs bulk {}",
            streamed.len(),
            bulk.len()
        );
    }

    #[test]
    fn rejects_zero_sized_images() {
        assert!(encode_png_stream(0, 5, |_, _| Ok(())).is_err());
        assert!(encode_png_stream(5, 0, |_, _| Ok(())).is_err());
    }
}
