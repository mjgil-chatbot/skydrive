// 0BSD — see LICENSE.
//! Minimal RGBA8 -> PNG encoder (the only image codec needed).

use crate::api::ApiError;

pub fn encode_png(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, ApiError> {
    if width == 0 || height == 0 {
        return Err(ApiError::bad_request("cannot encode a zero-sized image"));
    }
    let expected = (width as usize) * (height as usize) * 4;
    if rgba.len() < expected {
        return Err(ApiError::bad_request("image buffer too short to encode"));
    }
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
