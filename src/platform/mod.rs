// 0BSD — see LICENSE.
//! Platform backends: capture, input, semantics behind one trait.

use std::sync::Arc;

use crate::api::{
    ActiveWindowOut, ApiError, AppSelector, Button, Capabilities, DisplayOut, ErrorCode,
};
use crate::keys::Chord;

pub mod focus;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
pub mod linux_atspi;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "linux")]
pub mod wayland;

pub mod fake;

#[derive(Debug, Clone, PartialEq)]
pub struct DisplayInfo {
    pub monitor_id: String,
    pub display_id: String,
    /// Screenshot pixel width of the monitor image.
    pub width: u32,
    pub height: u32,
    /// pixels per display point (2.0 on Retina).
    pub scale: f64,
    /// Display origin in global display points (CG coordinates on macOS, root coords on X11).
    pub origin_x: f64,
    pub origin_y: f64,
    pub primary: bool,
}

impl DisplayInfo {
    pub fn out(&self) -> DisplayOut {
        DisplayOut {
            monitor_id: self.monitor_id.clone(),
            width: self.width,
            height: self.height,
            scale: self.scale,
            origin_x: self.origin_x,
            origin_y: self.origin_y,
            primary: self.primary,
        }
    }
}

/// Pixels of a captured frame: either an RGBA buffer (most backends) or a
/// platform BGRA source (macOS `CVPixelBuffer`) that is converted row-by-row only
/// when needed, avoiding a full ~22 MB RGBA copy.
pub trait BgraSource: Send + Sync {
    /// Call `f(data, row_bytes)` while the BGRA buffer is locked/readable.
    fn with_bgra(&self, f: &mut dyn FnMut(&[u8], usize)) -> Result<(), String>;
}

#[derive(Clone)]
pub enum FramePixels {
    Rgba(Arc<Vec<u8>>),
    Bgra(Arc<dyn BgraSource>),
}

impl std::fmt::Debug for FramePixels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FramePixels::Rgba(_) => write!(f, "FramePixels::Rgba(..)"),
            FramePixels::Bgra(_) => write!(f, "FramePixels::Bgra(..)"),
        }
    }
}

/// RGBA8 or BGRA8 pixels, top-left origin.
#[derive(Debug, Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: FramePixels,
}

/// Convert one BGRA row to RGBA in place (dst must be at least 4 * px bytes).
pub fn bgra_row_to_rgba(src: &[u8], dst: &mut [u8]) {
    let pixels = src.len() / 4;
    for x in 0..pixels {
        let s = x * 4;
        dst[s] = src[s + 2];
        dst[s + 1] = src[s + 1];
        dst[s + 2] = src[s];
        dst[s + 3] = src[s + 3];
    }
}

impl Frame {
    pub fn from_vec(width: u32, height: u32, rgba: Vec<u8>) -> Self {
        Self {
            width,
            height,
            pixels: FramePixels::Rgba(Arc::new(rgba)),
        }
    }

    pub fn from_shared(width: u32, height: u32, rgba: Arc<Vec<u8>>) -> Self {
        Self {
            width,
            height,
            pixels: FramePixels::Rgba(rgba),
        }
    }

    pub fn from_bgra(width: u32, height: u32, source: Arc<dyn BgraSource>) -> Self {
        Self {
            width,
            height,
            pixels: FramePixels::Bgra(source),
        }
    }

    /// The RGBA buffer when this frame is RGBA-backed.
    pub fn rgba_slice(&self) -> Option<&[u8]> {
        match &self.pixels {
            FramePixels::Rgba(buf) => Some(buf.as_slice()),
            FramePixels::Bgra(_) => None,
        }
    }

    pub fn bgra_source(&self) -> Option<Arc<dyn BgraSource>> {
        match &self.pixels {
            FramePixels::Bgra(source) => Some(source.clone()),
            FramePixels::Rgba(_) => None,
        }
    }

    /// Full RGBA copy (converts BGRA frames).
    pub fn to_rgba_vec(&self) -> Result<Vec<u8>, ApiError> {
        match &self.pixels {
            FramePixels::Rgba(buf) => Ok(buf.as_ref().clone()),
            FramePixels::Bgra(source) => {
                let mut out = vec![0u8; self.width as usize * self.height as usize * 4];
                let row_len = self.width as usize * 4;
                let mut error: Option<String> = None;
                source
                    .with_bgra(&mut |data, row_bytes| {
                        if row_bytes < row_len || data.len() < row_bytes * self.height as usize {
                            error = Some("BGRA buffer is smaller than the frame".to_string());
                            return;
                        }
                        for y in 0..self.height as usize {
                            let src = &data[y * row_bytes..y * row_bytes + row_len];
                            let dst = &mut out[y * row_len..(y + 1) * row_len];
                            bgra_row_to_rgba(src, dst);
                        }
                    })
                    .map_err(|e| ApiError::new(ErrorCode::CaptureDenied, e))?;
                if let Some(error) = error {
                    return Err(ApiError::new(ErrorCode::CaptureDenied, error));
                }
                Ok(out)
            }
        }
    }

    /// Extract an ROI as an RGBA-backed frame (row-by-row for BGRA frames).
    pub fn crop(&self, roi: &crate::api::Roi) -> Result<Frame, ApiError> {
        let r = crate::coords::validate_roi(roi, self.width, self.height)?;
        match &self.pixels {
            FramePixels::Rgba(buf) => {
                let rgba = crate::coords::crop_rgba(buf, self.width, self.height, &r)?;
                Ok(Frame::from_vec(r.width, r.height, rgba))
            }
            FramePixels::Bgra(source) => {
                let row_len = self.width as usize * 4;
                let out_row = r.width as usize * 4;
                let mut out = vec![0u8; out_row * r.height as usize];
                let mut error: Option<String> = None;
                source
                    .with_bgra(&mut |data, row_bytes| {
                        if row_bytes < row_len || data.len() < row_bytes * self.height as usize {
                            error = Some("BGRA buffer is smaller than the frame".to_string());
                            return;
                        }
                        for row in 0..r.height as usize {
                            let sy = r.y as usize + row;
                            let start = sy * row_bytes + r.x as usize * 4;
                            let src = &data[start..start + out_row];
                            let dst = &mut out[row * out_row..(row + 1) * out_row];
                            bgra_row_to_rgba(src, dst);
                        }
                    })
                    .map_err(|e| ApiError::new(ErrorCode::CaptureDenied, e))?;
                if let Some(error) = error {
                    return Err(ApiError::new(ErrorCode::CaptureDenied, error));
                }
                Ok(Frame::from_vec(r.width, r.height, out))
            }
        }
    }

    /// Nearest-neighbor downscale to fit within `max_w` x `max_h`; returns RGBA.
    pub fn downscale(&self, max_w: u32, max_h: u32) -> Result<(Vec<u8>, u32, u32), ApiError> {
        let (w, h) = crate::coords::fit_size(self.width, self.height, max_w, max_h);
        if w == self.width && h == self.height {
            return Ok((self.to_rgba_vec()?, w, h));
        }
        match &self.pixels {
            FramePixels::Rgba(buf) => Ok(crate::coords::downscale_rgba(
                buf,
                self.width,
                self.height,
                max_w,
                max_h,
            )),
            FramePixels::Bgra(source) => {
                let row_len = self.width as usize * 4;
                let out_row = w as usize * 4;
                let mut out = vec![0u8; out_row * h as usize];
                let mut error: Option<String> = None;
                source
                    .with_bgra(&mut |data, row_bytes| {
                        if row_bytes < row_len || data.len() < row_bytes * self.height as usize {
                            error = Some("BGRA buffer is smaller than the frame".to_string());
                            return;
                        }
                        for y in 0..h as usize {
                            let sy = (y as f64 * self.height as f64 / h as f64) as usize;
                            for x in 0..w as usize {
                                let sx = (x as f64 * self.width as f64 / w as f64) as usize;
                                let s = sy * row_bytes + sx * 4;
                                let d = y * out_row + x * 4;
                                out[d] = data[s + 2];
                                out[d + 1] = data[s + 1];
                                out[d + 2] = data[s];
                                out[d + 3] = data[s + 3];
                            }
                        }
                    })
                    .map_err(|e| ApiError::new(ErrorCode::CaptureDenied, e))?;
                if let Some(error) = error {
                    return Err(ApiError::new(ErrorCode::CaptureDenied, error));
                }
                Ok((out, w, h))
            }
        }
    }

    /// Box-averaged luma thumbnail used for tolerant change detection.
    ///
    /// Returns `(luma, width, height)` with the longer side at most `max_side`.
    /// Averages each target cell over the source pixels that map to it, so a
    /// 1-2 px caret is diluted while a real text/glyph change stays visible.
    pub fn luma_signature(&self, max_side: u32) -> Option<(Vec<u8>, u32, u32)> {
        let (w, h) = (self.width, self.height);
        if w == 0 || h == 0 || max_side == 0 {
            return None;
        }
        let (tw, th) = crate::coords::fit_size(w, h, max_side, max_side);
        if tw == 0 || th == 0 {
            return None;
        }
        let tw_usize = tw as usize;
        let th_usize = th as usize;
        let xmap: Vec<usize> = (0..w as usize)
            .map(|x| (x * tw_usize) / w as usize)
            .collect();
        let mut xcounts = vec![0u32; tw_usize];
        for &tx in &xmap {
            xcounts[tx] += 1;
        }
        let mut ycounts = vec![0u32; th_usize];
        for y in 0..h as usize {
            ycounts[(y * th_usize) / h as usize] += 1;
        }
        let mut sums = vec![0u32; tw_usize * th_usize];

        fn accumulate_row(
            sums: &mut [u32],
            tw: usize,
            ty: usize,
            xmap: &[usize],
            src: &[u8],
            bgra: bool,
        ) {
            let row = &mut sums[ty * tw..(ty + 1) * tw];
            for (x, &tx) in xmap.iter().enumerate() {
                let i = x * 4;
                if i + 2 >= src.len() {
                    break;
                }
                let (r, g, b) = if bgra {
                    (src[i + 2], src[i + 1], src[i])
                } else {
                    (src[i], src[i + 1], src[i + 2])
                };
                let luma = (77 * r as u32 + 150 * g as u32 + 29 * b as u32) >> 8;
                row[tx] += luma;
            }
        }

        let row_len = w as usize * 4;
        match &self.pixels {
            FramePixels::Rgba(buf) => {
                for y in 0..h as usize {
                    let ty = (y * th_usize) / h as usize;
                    accumulate_row(
                        &mut sums,
                        tw_usize,
                        ty,
                        &xmap,
                        &buf[y * row_len..(y + 1) * row_len],
                        false,
                    );
                }
            }
            FramePixels::Bgra(source) => {
                let mut failed = false;
                let result = source.with_bgra(&mut |data, row_bytes| {
                    if row_bytes < row_len || data.len() < row_bytes * h as usize {
                        failed = true;
                        return;
                    }
                    for y in 0..h as usize {
                        let ty = (y * th_usize) / h as usize;
                        accumulate_row(
                            &mut sums,
                            tw_usize,
                            ty,
                            &xmap,
                            &data[y * row_bytes..y * row_bytes + row_len],
                            true,
                        );
                    }
                });
                if failed || result.is_err() {
                    return None;
                }
            }
        }

        let mut out = vec![0u8; tw_usize * th_usize];
        for ty in 0..th_usize {
            for tx in 0..tw_usize {
                let count = xcounts[tx] * ycounts[ty];
                if count > 0 {
                    out[ty * tw_usize + tx] = (sums[ty * tw_usize + tx] / count) as u8;
                }
            }
        }
        Some((out, tw, th))
    }

    /// Hash of an ROI's RGBA-equivalent bytes (used by the post-action verifier).
    ///
    /// Reads only the ROI rows and streams them through the hasher; a
    /// BGRA-backed frame converts one row into a small reusable buffer instead
    /// of materialising the whole cropped frame as RGBA.
    pub fn hash_roi(&self, roi: &crate::api::Roi) -> Option<u64> {
        let r = crate::coords::validate_roi(roi, self.width, self.height).ok()?;
        let row_len = self.width as usize * 4;
        let out_len = r.width as usize * 4;
        let mut hasher = crate::coords::ChunkHasher::new();
        match &self.pixels {
            FramePixels::Rgba(buf) => {
                for row in 0..r.height as usize {
                    let sy = r.y as usize + row;
                    let start = sy * row_len + r.x as usize * 4;
                    hasher.write(&buf[start..start + out_len]);
                }
                Some(hasher.finish())
            }
            FramePixels::Bgra(source) => {
                let mut failed = false;
                let result = source.with_bgra(&mut |data, row_bytes| {
                    if row_bytes < row_len || data.len() < row_bytes * self.height as usize {
                        failed = true;
                        return;
                    }
                    for row_index in 0..r.height as usize {
                        let sy = r.y as usize + row_index;
                        let start = sy * row_bytes + r.x as usize * 4;
                        hasher.write_bgra_as_rgba(&data[start..start + out_len]);
                    }
                });
                if failed || result.is_err() {
                    return None;
                }
                Some(hasher.finish())
            }
        }
    }
}

/// Per-pixel luma delta that counts as a change.
pub const CHANGE_LUMA_DELTA: i32 = 20;
/// Minimum changed signature pixels before a frame is considered different;
/// smaller diffs (a blinking text cursor, a spinner tick) are ignored.
pub const CHANGE_MIN_PIXELS: usize = 24;
/// Also require at least this fraction (1/20000) of signature pixels.
pub const CHANGE_FRACTION_DIVISOR: usize = 20_000;

/// True when the two luma signatures differ enough to count as a new screen
/// (not a blinking text cursor or similar tiny redraw).
pub fn is_significant_change(prev: &[u8], cur: &[u8], width: u32, height: u32) -> bool {
    let total = width as usize * height as usize;
    if total == 0 || prev.len() != total || cur.len() != total {
        return true;
    }
    let min_changed = (total / CHANGE_FRACTION_DIVISOR).max(CHANGE_MIN_PIXELS);
    let mut changed = 0usize;
    for (a, b) in prev.iter().zip(cur.iter()) {
        if (*a as i32 - *b as i32).abs() > CHANGE_LUMA_DELTA {
            changed += 1;
            if changed >= min_changed {
                return true;
            }
        }
    }
    false
}

#[derive(Debug, Clone)]
pub struct RawElement {
    /// Opaque backend handle used to re-check / press / focus the element.
    pub handle: u64,
    pub role: String,
    pub title: String,
    /// Global display points: x, y, w, h.
    pub frame: [f64; 4],
    pub enabled: bool,
    pub value: Option<String>,
    pub secure: bool,
    pub focused: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Permissions {
    pub screen_recording: bool,
    pub accessibility: bool,
}

pub trait Backend: Send {
    /// Optional configuration hook (capture exclusions, HUD).
    fn configure(&mut self, _cfg: &crate::config::Config) {}
    fn name(&self) -> &'static str;
    fn capabilities(&self) -> Capabilities;
    fn permissions(&self) -> Permissions;
    /// Trigger the OS permission prompts (macOS: adds the daemon to the System
    /// Settings lists for Screen Recording and Accessibility). Never blocks.
    fn request_permissions(&self) -> Permissions {
        self.permissions()
    }
    fn displays(&self) -> Result<Vec<DisplayInfo>, ApiError>;
    fn capture(&self, display: &DisplayInfo, exclude_windows: &[u64]) -> Result<Frame, ApiError>;
    /// Elements of the active window, top-level walk order.
    fn active_window_elements(&self) -> Result<Vec<RawElement>, ApiError>;
    /// Re-read an element's role/frame; None when it disappeared.
    fn recheck_element(&self, handle: u64) -> Option<RawElement>;
    /// Pointer position in global display points.
    fn pointer_position(&self) -> Option<(f64, f64)>;
    fn move_pointer(&self, gx: f64, gy: f64) -> Result<(), ApiError>;
    fn click(&self, gx: f64, gy: f64, button: Button, count: u32) -> Result<(), ApiError>;
    fn drag(&self, from: (f64, f64), to: (f64, f64), button: Button) -> Result<(), ApiError>;
    fn scroll(&self, gx: f64, gy: f64, dx: i32, dy: i32) -> Result<(), ApiError>;
    fn key(&self, chord: &Chord) -> Result<(), ApiError>;
    fn key_down(&self, chord: &Chord) -> Result<(), ApiError>;
    fn key_up(&self, chord: &Chord) -> Result<(), ApiError>;
    fn type_text(&self, text: &str, delay_ms: u64) -> Result<(), ApiError>;
    fn press_element(&self, handle: u64) -> Result<(), ApiError>;
    fn focus_element(&self, handle: u64) -> Result<(), ApiError>;
    /// Window ids owned by skydrive (the HUD) to exclude from captures.
    fn hud_windows(&self) -> Vec<u64> {
        Vec::new()
    }
    /// The frontmost application window (SPEC §6.1 `active_window`). None when the
    /// backend cannot tell (e.g. no display / no accessibility).
    fn active_window(&self) -> Option<ActiveWindowOut> {
        None
    }
    /// The window the accessibility walk used. Defaults to `active_window`.
    fn focused_window(&self) -> Option<ActiveWindowOut> {
        self.active_window()
    }
    /// The window the walk used for an optional app-targeted observation.
    /// A selector carrying `window_title` / `window_id` selects one specific
    /// window of that application instead of its focused/main window.
    fn focused_window_for(&self, app: Option<&AppSelector>) -> Option<ActiveWindowOut> {
        if app.is_some() {
            None
        } else {
            self.focused_window()
        }
    }
    /// Elements of the active window; when `app` is set, walk the selected
    /// application window instead of relying on ambient frontmost state.
    fn active_window_elements_for(
        &self,
        app: Option<&AppSelector>,
    ) -> Result<Vec<RawElement>, ApiError> {
        if app.is_some() {
            return Err(ApiError::new(
                ErrorCode::InputUnavailable,
                "this backend cannot target a specific application for semantics",
            ));
        }
        self.active_window_elements()
    }
    /// Normal-layer on-screen windows of the selected application, front-to-back.
    fn app_windows(&self, _selector: &AppSelector) -> Vec<ActiveWindowOut> {
        Vec::new()
    }
    /// Frontmost window at a global display point, when the backend can tell.
    /// Used to refuse input that would land in a different window than the
    /// one selected by the last app/window-targeted observe or act.
    fn window_at_point(&self, _gx: f64, _gy: f64) -> Option<ActiveWindowOut> {
        None
    }
    /// Bring a running application to the front (macOS: NSRunningApplication activate).
    fn activate_app(&self, selector: &AppSelector) -> Result<ActiveWindowOut, ApiError> {
        Err(ApiError::new(
            ErrorCode::InputUnavailable,
            format!(
                "activate_app is not supported on this backend ({})",
                selector.describe()
            ),
        ))
    }
    /// Record the stream frame sequence at the start of an action so the next
    /// observation can accept a frame delivered while the action was executing.
    fn begin_action_frame_mark(&self) {}
    /// Drop any cached warm-capture frame because the screen changed (input action).
    /// The next capture waits for a fresh stream frame or falls back to a screenshot.
    fn invalidate_frame_cache(&self) {}

    /// Launch an application if needed and bring it to the front.
    fn open_app(&self, selector: &AppSelector) -> Result<ActiveWindowOut, ApiError> {
        Err(ApiError::new(
            ErrorCode::InputUnavailable,
            format!(
                "open_app is not supported on this backend ({})",
                selector.describe()
            ),
        ))
    }
}

/// Build the backend for this platform. `SKYDRIVE_BACKEND=fake` selects the test backend.
pub fn default_backend() -> Box<dyn Backend> {
    if std::env::var("SKYDRIVE_BACKEND").as_deref() == Ok("fake") {
        return Box::new(fake::FakeBackend::from_env());
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::MacBackend::new())
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(linux::LinuxBackend::new())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Box::new(fake::FakeBackend::from_env())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Roi;

    struct FakeBgra {
        data: Vec<u8>,
        row_bytes: usize,
        width: u32,
        height: u32,
    }

    impl BgraSource for FakeBgra {
        fn with_bgra(&self, f: &mut dyn FnMut(&[u8], usize)) -> Result<(), String> {
            f(&self.data, self.row_bytes);
            Ok(())
        }
    }

    fn rgba_fixture(width: u32, height: u32) -> Vec<u8> {
        let mut rgba = vec![0u8; (width * height * 4) as usize];
        for y in 0..height {
            for x in 0..width {
                let i = ((y * width + x) * 4) as usize;
                rgba[i] = (x * 7 % 251) as u8;
                rgba[i + 1] = (y * 5 % 251) as u8;
                rgba[i + 2] = ((x + y) * 3 % 251) as u8;
                rgba[i + 3] = 255;
            }
        }
        rgba
    }

    fn bgra_frame(width: u32, height: u32, padding: usize) -> (Vec<u8>, Frame) {
        let rgba = rgba_fixture(width, height);
        let row_bytes = width as usize * 4 + padding;
        let mut data = vec![0u8; row_bytes * height as usize];
        for y in 0..height as usize {
            for x in 0..width as usize {
                let s = (y * width as usize + x) * 4;
                let d = y * row_bytes + x * 4;
                data[d] = rgba[s + 2];
                data[d + 1] = rgba[s + 1];
                data[d + 2] = rgba[s];
                data[d + 3] = rgba[s + 3];
            }
        }
        let frame = Frame::from_bgra(
            width,
            height,
            Arc::new(FakeBgra {
                data: data.clone(),
                row_bytes,
                width,
                height,
            }),
        );
        (rgba, frame)
    }

    #[test]
    fn bgra_frame_converts_and_crops_like_rgba() {
        let (rgba, bgra) = bgra_frame(37, 23, 8);
        let reference = Frame::from_vec(37, 23, rgba);
        assert_eq!(
            bgra.to_rgba_vec().unwrap(),
            reference.to_rgba_vec().unwrap()
        );
        let roi = Roi {
            x: 5,
            y: 3,
            width: 11,
            height: 7,
        };
        let a = bgra.crop(&roi).unwrap();
        let b = reference.crop(&roi).unwrap();
        assert_eq!(a.rgba_slice().unwrap(), b.rgba_slice().unwrap());
        assert_eq!(bgra.hash_roi(&roi), reference.hash_roi(&roi));
    }

    #[test]
    fn bgra_frame_downscales_like_rgba() {
        let (rgba, bgra) = bgra_frame(40, 30, 4);
        let reference = Frame::from_vec(40, 30, rgba);
        let (a, aw, ah) = bgra.downscale(20, 20).unwrap();
        let (b, bw, bh) = reference.downscale(20, 20).unwrap();
        assert_eq!((aw, ah), (bw, bh));
        assert_eq!(a, b);
        // Downscale cap larger than the frame returns the unchanged full frame.
        let (full, w, h) = bgra.downscale(200, 200).unwrap();
        assert_eq!((w, h), (40, 30));
        assert_eq!(full, reference.to_rgba_vec().unwrap());
    }

    fn white_frame_with(w: u32, h: u32, rects: &[(u32, u32, u32, u32)]) -> Frame {
        let mut rgba = vec![255u8; (w * h * 4) as usize];
        for &(rx, ry, rw, rh) in rects {
            for y in ry..(ry + rh).min(h) {
                for x in rx..(rx + rw).min(w) {
                    let i = ((y * w + x) * 4) as usize;
                    rgba[i] = 0;
                    rgba[i + 1] = 0;
                    rgba[i + 2] = 0;
                }
            }
        }
        Frame::from_vec(w, h, rgba)
    }

    #[test]
    fn luma_signature_ignores_cursor_blink_but_sees_text() {
        let base = white_frame_with(800, 600, &[]);
        let cursor = white_frame_with(800, 600, &[(60, 200, 1, 12)]);
        let text = white_frame_with(800, 600, &[(100, 100, 10, 16)]);
        let (b, w, h) = base.luma_signature(1024).unwrap();
        let (c, cw, ch) = cursor.luma_signature(1024).unwrap();
        let (t, tw, th) = text.luma_signature(1024).unwrap();
        assert_eq!((w, h), (800, 600));
        assert_eq!((cw, ch), (800, 600));
        assert_eq!((tw, th), (800, 600));
        assert!(
            !is_significant_change(&b, &c, w, h),
            "a 1x12 cursor blink must be ignored"
        );
        assert!(
            is_significant_change(&b, &t, w, h),
            "a 10x16 text change must be significant"
        );
        // Cursor toggling back off compares equal to the delivered baseline.
        assert!(!is_significant_change(&c, &b, w, h));
    }

    #[test]
    fn luma_signature_averages_when_downscaling() {
        let frame = white_frame_with(40, 30, &[(10, 10, 8, 8)]);
        let (sig, w, h) = frame.luma_signature(20).unwrap();
        assert_eq!((w, h), (20, 15));
        assert_eq!(sig.len(), 300);
        assert!(sig.iter().any(|&v| v < 50), "black block stays dark");
        assert!(sig.iter().any(|&v| v > 200), "white area stays light");
    }

    #[test]
    fn crop_rejects_out_of_bounds_roi() {
        let (_, bgra) = bgra_frame(10, 10, 0);
        let roi = Roi {
            x: 8,
            y: 8,
            width: 5,
            height: 5,
        };
        assert!(bgra.crop(&roi).is_err());
    }
}
