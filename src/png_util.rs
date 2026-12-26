// 0BSD — see LICENSE.
//! Image encoders: RGBA8 -> PNG or JPEG.

use crate::api::ApiError;

pub fn encode_png(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, ApiError> {
    let expected = check_buffer(rgba, width, height)?;
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder
            .write_header()
            .map_err(|e| ApiError::bad_request(format!("png header failed: {e}")))?;
        writer
            .write_image_data(&rgba[..expected])
            .map_err(|e| ApiError::bad_request(format!("png encode failed: {e}")))?;
    }
    Ok(out)
}

/// JPEG at quality 85; alpha is dropped (matches the JPEG format).
pub fn encode_jpeg(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, ApiError> {
    let expected = check_buffer(rgba, width, height)?;
    if width > u16::MAX as u32 || height > u16::MAX as u32 {
        return Err(ApiError::bad_request("image too large for JPEG"));
    }
    let mut out = Vec::new();
    jpeg_encoder::Encoder::new(&mut out, 85)
        .encode(
            &rgba[..expected],
            width as u16,
            height as u16,
            jpeg_encoder::ColorType::Rgba,
        )
        .map_err(|e| ApiError::bad_request(format!("jpeg encode failed: {e}")))?;
    Ok(out)
}

fn check_buffer(rgba: &[u8], width: u32, height: u32) -> Result<usize, ApiError> {
    if width == 0 || height == 0 {
        return Err(ApiError::bad_request("cannot encode a zero-sized image"));
    }
    let expected = (width as usize) * (height as usize) * 4;
    if rgba.len() < expected {
        return Err(ApiError::bad_request("image buffer too short to encode"));
    }
    Ok(expected)
}
