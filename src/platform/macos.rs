// 0BSD — see LICENSE.
#![allow(deprecated, unused_unsafe)]
//! macOS backend: ScreenCaptureKit capture, CGEvent input, AXUIElement semantics.

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Mutex;
use std::time::Duration;

use block2::RcBlock;
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2_app_kit::NSWorkspace;
use objc2_application_services::{
    AXError, AXIsProcessTrusted, AXIsProcessTrustedWithOptions, AXUIElement, AXValue, AXValueType,
};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, CGPoint, CGSize,
};
use objc2_core_graphics::{
    CGDataProvider, CGDirectDisplayID, CGDisplayBounds, CGDisplayCopyDisplayMode,
    CGDisplayModeGetHeight, CGDisplayModeGetPixelHeight, CGDisplayModeGetPixelWidth,
    CGDisplayModeGetWidth, CGDisplayPixelsHigh, CGDisplayPixelsWide, CGEvent, CGEventField,
    CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventTapLocation, CGEventType,
    CGGetOnlineDisplayList, CGImage, CGMainDisplayID, CGMouseButton,
    CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess, CGScrollEventUnit,
    CGWarpMouseCursorPosition,
};
use objc2_core_media::CMSampleBuffer;
use objc2_core_video::CVImageBuffer;
use objc2_foundation::{NSArray, NSError, NSMutableArray};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCScreenshotManager, SCShareableContent, SCStreamConfiguration,
    SCWindow,
};

use super::{Backend, DisplayInfo, Frame, Permissions, RawElement};
use crate::api::{ApiError, Button, Capabilities, ErrorCode};
use crate::config::Config;
use crate::keys::{Chord, Modifier};

/// AXUIElement is a CoreFoundation object; CFRetained already handles refcounting.
/// We only touch it from the daemon's single-writer lock, so moving it between
/// threads is sound.
struct SendAx(CFRetained<AXUIElement>);
unsafe impl Send for SendAx {}
unsafe impl Sync for SendAx {}
impl std::ops::Deref for SendAx {
    type Target = AXUIElement;
    fn deref(&self) -> &AXUIElement {
        &self.0
    }
}

pub struct MacBackend {
    registry: Mutex<HashMap<u64, SendAx>>,
    exclude_self: bool,
    exclude_apps: Vec<String>,
}

impl MacBackend {
    pub fn new() -> Self {
        Self {
            registry: Mutex::new(HashMap::new()),
            exclude_self: true,
            exclude_apps: Vec::new(),
        }
    }

    fn hide_self_window(&self) -> bool {
        self.exclude_self
    }
}

impl Backend for MacBackend {
    fn configure(&mut self, cfg: &Config) {
        self.exclude_self = cfg.capture.exclude_self;
        self.exclude_apps = cfg.capture.exclude_apps.clone();
    }

    fn name(&self) -> &'static str {
        "macos"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            capture: true,
            input: true,
            semantics: true,
            wayland: false,
        }
    }

    fn permissions(&self) -> Permissions {
        Permissions {
            screen_recording: CGPreflightScreenCaptureAccess(),
            accessibility: unsafe { AXIsProcessTrusted() },
        }
    }

    fn request_permissions(&self) -> Permissions {
        // Screen Recording: pops the system prompt and adds the daemon (path + code
        // signature) to System Settings > Screen & System Audio Recording.
        let _ = CGRequestScreenCaptureAccess();
        // Accessibility: `prompt: true` shows the "would like to control this computer"
        // dialog once and adds the daemon to System Settings > Accessibility.
        if !unsafe { AXIsProcessTrusted() } {
            unsafe {
                let key = CFString::from_static_str("AXTrustedCheckOptionPrompt");
                let value = CFBoolean::new(true);
                let options = CFDictionary::<CFString, CFBoolean>::from_slices(&[&*key], &[value]);
                let _ = AXIsProcessTrustedWithOptions(Some(options.as_opaque()));
            }
        }
        self.permissions()
    }

    fn displays(&self) -> Result<Vec<DisplayInfo>, ApiError> {
        let mut ids = [0u32; 16];
        let mut count: u32 = 0;
        let err = unsafe {
            CGGetOnlineDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count as *mut u32)
        };
        if err.0 != 0 || count == 0 {
            return Ok(Vec::new());
        }
        let main_id = CGMainDisplayID();
        let mut out = Vec::new();
        for &id in ids.iter().take(count as usize) {
            out.push(display_info(id, id == main_id));
        }
        Ok(out)
    }

    fn capture(&self, display: &DisplayInfo, _exclude_windows: &[u64]) -> Result<Frame, ApiError> {
        if !CGPreflightScreenCaptureAccess() {
            return Err(ApiError::new(
                ErrorCode::CaptureDenied,
                "Screen Recording is not granted to skydrive",
            ));
        }
        let target_display_id: CGDirectDisplayID = display
            .display_id
            .parse()
            .map_err(|_| ApiError::new(ErrorCode::NoDisplay, "invalid display id"))?;
        let exclude_self = self.hide_self_window();
        let exclude_apps = self.exclude_apps.clone();
        let pixel_w = display.width;
        let pixel_h = display.height;

        // Phase 1: shareable content -> SCContentFilter + SCStreamConfiguration.
        // Building these inside the completion handler is fine, but the screenshot
        // request must NOT wait for a completion on the same queue (deadlock).
        struct SendContent {
            filter: *mut SCContentFilter,
            config: *mut SCStreamConfiguration,
        }
        unsafe impl Send for SendContent {}

        let (tx_content, rx_content) =
            std::sync::mpsc::sync_channel::<Result<SendContent, String>>(1);
        let content_block = RcBlock::new(
            move |content: *mut SCShareableContent, error: *mut NSError| {
                let result = (|| -> Result<SendContent, String> {
                    if content.is_null() {
                        let msg = if error.is_null() {
                            "ScreenCaptureKit returned no content".to_string()
                        } else {
                            unsafe { (*error).localizedDescription().to_string() }
                        };
                        return Err(msg);
                    }
                    let content = unsafe { &*content };
                    let displays = unsafe { content.displays() };
                    let sc_display = find_sc_display(&displays, target_display_id)?;
                    let windows = unsafe { content.windows() };
                    let excluded = collect_excluded_windows(&windows, exclude_self, &exclude_apps);
                    let filter = unsafe {
                        SCContentFilter::initWithDisplay_excludingWindows(
                            SCContentFilter::alloc(),
                            &sc_display,
                            &excluded,
                        )
                    };
                    let config = unsafe { SCStreamConfiguration::new() };
                    unsafe {
                        // SCDisplay::width/height are points; the API works in screenshot
                        // pixels (SPEC §5), so scale to the monitor's pixel dimensions.
                        config.setWidth(pixel_w as usize);
                        config.setHeight(pixel_h as usize);
                        config.setShowsCursor(false);
                        config.setScalesToFit(false);
                        // Ask for BGRA so the sample buffer's pixel buffer is directly
                        // readable (the default is a planar YUV '420v' format).
                        config.setPixelFormat(PIXEL_FORMAT_BGRA);
                    }
                    Ok(SendContent {
                        filter: Retained::into_raw(filter),
                        config: Retained::into_raw(config),
                    })
                })();
                let _ = tx_content.send(result);
            },
        );
        crate::log::info(format!(
            "capture: requesting shareable content for display {target_display_id}"
        ));
        unsafe {
            SCShareableContent::getShareableContentWithCompletionHandler(&content_block);
        }
        let content = match rx_content.recv_timeout(Duration::from_secs(4)) {
            Ok(Ok(content)) => content,
            Ok(Err(msg)) => return Err(ApiError::new(ErrorCode::CaptureDenied, msg)),
            Err(_) => {
                return Err(ApiError::new(
                    ErrorCode::CaptureDenied,
                    "ScreenCaptureKit shareable-content request timed out",
                ));
            }
        };
        let filter = unsafe { Retained::<SCContentFilter>::from_raw(content.filter) }
            .ok_or_else(|| ApiError::new(ErrorCode::CaptureDenied, "null content filter"))?;
        let config = unsafe { Retained::<SCStreamConfiguration>::from_raw(content.config) }
            .ok_or_else(|| ApiError::new(ErrorCode::CaptureDenied, "null stream configuration"))?;

        // Phase 2: take the screenshot from this thread. The sample-buffer variant hands
        // us the CVPixelBuffer directly, so the frame is copied exactly once into our
        // RGBA vector (no CGImage / CFData copies of the ~22 MB frame).
        let (tx_shot, rx_shot) = std::sync::mpsc::sync_channel::<Result<Frame, String>>(1);
        let shot_block = RcBlock::new(move |sample: *mut CMSampleBuffer, error: *mut NSError| {
            let result = (|| -> Result<Frame, String> {
                if sample.is_null() {
                    let msg = if error.is_null() {
                        "ScreenCaptureKit returned no sample".to_string()
                    } else {
                        unsafe { (*error).localizedDescription().to_string() }
                    };
                    return Err(msg);
                }
                let sample = unsafe { &*sample };
                let image_buffer = unsafe { sample.image_buffer() }
                    .ok_or_else(|| "sample buffer has no image buffer".to_string())?;
                cvpixelbuffer_to_rgba(&image_buffer)
            })();
            let _ = tx_shot.send(result);
        });
        crate::log::info("capture: requesting screenshot");
        unsafe {
            SCScreenshotManager::captureSampleBufferWithFilter_configuration_completionHandler(
                &filter,
                &config,
                Some(&shot_block),
            );
        }
        let result = match rx_shot.recv_timeout(Duration::from_secs(5)) {
            Ok(result) => result,
            Err(_) => Err("screenshot timed out".to_string()),
        };
        result.map_err(|msg| ApiError::new(ErrorCode::CaptureDenied, msg))
    }

    fn active_window_elements(&self) -> Result<Vec<RawElement>, ApiError> {
        if !unsafe { AXIsProcessTrusted() } {
            return Err(ApiError::new(
                ErrorCode::AccessibilityDenied,
                "Accessibility is not granted to skydrive",
            ));
        }
        let system_wide = unsafe { objc2_application_services::AXUIElementCreateSystemWide() };
        // AXFocusedApplication is sometimes missing (no key window); fall back to
        // NSWorkspace's frontmost application.
        let app = match attr_element(&system_wide, "AXFocusedApplication") {
            Some(app) => app,
            None => {
                let workspace = NSWorkspace::sharedWorkspace();
                let running = workspace.frontmostApplication().ok_or_else(|| {
                    ApiError::new(
                        ErrorCode::AccessibilityDenied,
                        "no focused application (accessibility unavailable)",
                    )
                })?;
                let pid = running.processIdentifier();
                unsafe { objc2_application_services::AXUIElementCreateApplication(pid) }
            }
        };
        let window = attr_element(&app, "AXFocusedWindow")
            .or_else(|| attr_element(&app, "AXMainWindow"))
            .or_else(|| {
                attr_objects(&app, "AXWindows")
                    .into_iter()
                    .find_map(|item| item.downcast::<AXUIElement>().ok())
            })
            .ok_or_else(|| {
                ApiError::new(ErrorCode::NoDisplay, "no focused window for the active app")
            })?;

        let mut registry: HashMap<u64, SendAx> = HashMap::new();
        let mut elements: Vec<RawElement> = Vec::new();
        walk_ax(&window, &mut elements, &mut registry, 0);

        // Focused element: prefer the per-element AXFocused flag; fall back to system-wide.
        if !elements.iter().any(|e| e.focused) {
            if let Some(focused_el) = attr_element(&system_wide, "AXFocusedUIElement") {
                if let Some(info) = element_info(&focused_el) {
                    let matched = elements.iter_mut().find(|e| {
                        e.role == info.0
                            && (e.frame[0] - info.1[0]).abs() < 2.0
                            && (e.frame[1] - info.1[1]).abs() < 2.0
                    });
                    match matched {
                        Some(found) => found.focused = true,
                        None => {
                            // The focused control is outside the bounded walk (deep web
                            // content, popovers): report it as an extra element.
                            let handle = (&*focused_el as *const AXUIElement) as usize as u64;
                            if let Some(mut raw) = element_info_with_handle(&focused_el, handle) {
                                raw.focused = true;
                                registry.insert(handle, SendAx(focused_el.clone()));
                                elements.push(raw);
                            }
                        }
                    }
                }
            }
        }
        let mut guard = self.registry.lock().unwrap();
        *guard = registry;
        Ok(elements)
    }

    fn recheck_element(&self, handle: u64) -> Option<RawElement> {
        let guard = self.registry.lock().unwrap();
        let element = guard.get(&handle)?;
        element_info_with_handle(&element.0, handle)
    }

    fn pointer_position(&self) -> Option<(f64, f64)> {
        let event = CGEvent::new(None)?;
        let loc = CGEvent::location(Some(&event));
        Some((loc.x, loc.y))
    }

    fn move_pointer(&self, gx: f64, gy: f64) -> Result<(), ApiError> {
        let point = CGPoint { x: gx, y: gy };
        unsafe {
            CGWarpMouseCursorPosition(point);
        }
        self.post_mouse(CGEventType::MouseMoved, point, CGMouseButton::Left, 0);
        Ok(())
    }

    fn click(&self, gx: f64, gy: f64, button: Button, count: u32) -> Result<(), ApiError> {
        let point = CGPoint { x: gx, y: gy };
        let (down, up, mb) = mouse_events(button);
        self.post_mouse(CGEventType::MouseMoved, point, CGMouseButton::Left, 0);
        for click_index in 1..=count.max(1) as i64 {
            self.post_mouse(down, point, mb, click_index);
            std::thread::sleep(Duration::from_millis(12));
            self.post_mouse(up, point, mb, click_index);
            if count > 1 {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        Ok(())
    }

    fn drag(&self, from: (f64, f64), to: (f64, f64), button: Button) -> Result<(), ApiError> {
        let (down, up, mb) = mouse_events(button);
        let drag_type = match button {
            Button::Left => CGEventType::LeftMouseDragged,
            Button::Right => CGEventType::RightMouseDragged,
            Button::Middle => CGEventType::OtherMouseDragged,
        };
        let start = CGPoint {
            x: from.0,
            y: from.1,
        };
        let end = CGPoint { x: to.0, y: to.1 };
        self.post_mouse(CGEventType::MouseMoved, start, CGMouseButton::Left, 0);
        self.post_mouse(down, start, mb, 1);
        for step in 1..=8 {
            let t = step as f64 / 8.0;
            let p = CGPoint {
                x: start.x + (end.x - start.x) * t,
                y: start.y + (end.y - start.y) * t,
            };
            self.post_mouse(drag_type, p, mb, 0);
            std::thread::sleep(Duration::from_millis(8));
        }
        self.post_mouse(up, end, mb, 1);
        Ok(())
    }

    fn scroll(&self, gx: f64, gy: f64, dx: i32, dy: i32) -> Result<(), ApiError> {
        let point = CGPoint { x: gx, y: gy };
        self.post_mouse(CGEventType::MouseMoved, point, CGMouseButton::Left, 0);
        if let Some(event) = CGEvent::new_scroll_wheel_event2(
            event_source().as_deref(),
            CGScrollEventUnit::Pixel,
            2,
            -dy,
            -dx,
            0,
        ) {
            CGEvent::set_location(Some(&event), point);
            CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
        }
        Ok(())
    }

    fn key(&self, chord: &Chord) -> Result<(), ApiError> {
        self.key_down(chord)?;
        std::thread::sleep(Duration::from_millis(8));
        self.key_up(chord)
    }

    fn key_down(&self, chord: &Chord) -> Result<(), ApiError> {
        let flags = chord_flags(chord);
        if chord.key_is_modifier {
            let code = modifier_keycode(&chord.key).ok_or_else(|| {
                ApiError::bad_request(format!("unknown modifier key: {}", chord.key))
            })?;
            self.post_key(code, true, flags);
            return Ok(());
        }
        // Press modifiers first, then the key, all carrying the full flag set.
        for m in &chord.modifiers {
            if let Some(code) = modifier_keycode(m.name()) {
                self.post_key(code, true, flags);
            }
        }
        let code = keycode(&chord.key)
            .ok_or_else(|| ApiError::bad_request(format!("unsupported key: {}", chord.key)))?;
        self.post_key(code, true, flags);
        Ok(())
    }

    fn key_up(&self, chord: &Chord) -> Result<(), ApiError> {
        let flags = chord_flags(chord);
        if chord.key_is_modifier {
            if let Some(code) = modifier_keycode(&chord.key) {
                self.post_key(code, false, flags);
            }
            return Ok(());
        }
        if let Some(code) = keycode(&chord.key) {
            self.post_key(code, false, flags);
        }
        for m in chord.modifiers.iter().rev() {
            if let Some(code) = modifier_keycode(m.name()) {
                self.post_key(code, false, CGEventFlags::empty());
            }
        }
        Ok(())
    }

    fn type_text(&self, text: &str, delay_ms: u64) -> Result<(), ApiError> {
        for ch in text.chars() {
            let mut buf = [0u16; 2];
            let units = ch.encode_utf16(&mut buf);
            for down in [true, false] {
                if let Some(event) = CGEvent::new_keyboard_event(event_source().as_deref(), 0, down)
                {
                    unsafe {
                        CGEvent::keyboard_set_unicode_string(
                            Some(&event),
                            units.len() as u64,
                            units.as_ptr(),
                        );
                    }
                    CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
                }
            }
            if delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
        }
        Ok(())
    }

    fn press_element(&self, handle: u64) -> Result<(), ApiError> {
        let guard = self.registry.lock().unwrap();
        let element = guard
            .get(&handle)
            .map(|e| SendAx(e.0.clone()))
            .ok_or_else(|| {
                ApiError::new(
                    ErrorCode::ElementChanged,
                    "element handle is no longer valid",
                )
            })?;
        drop(guard);
        let action = CFString::from_static_str("AXPress");
        let err = unsafe { element.0.perform_action(&action) };
        if err != AXError::Success {
            return Err(ApiError::new(
                ErrorCode::AccessibilityDenied,
                format!("AXPress failed ({})", err.0),
            ));
        }
        Ok(())
    }

    fn focus_element(&self, handle: u64) -> Result<(), ApiError> {
        let guard = self.registry.lock().unwrap();
        let element = guard
            .get(&handle)
            .map(|e| SendAx(e.0.clone()))
            .ok_or_else(|| {
                ApiError::new(
                    ErrorCode::ElementChanged,
                    "element handle is no longer valid",
                )
            })?;
        drop(guard);
        let attr = CFString::from_static_str("AXFocused");
        let value: CFRetained<CFBoolean> = CFBoolean::new(true).into();
        let cf: CFRetained<CFType> = value.into();
        let err = unsafe { element.0.set_attribute_value(&attr, &cf) };
        if err != AXError::Success {
            return Err(ApiError::new(
                ErrorCode::AccessibilityDenied,
                format!("setting AXFocused failed ({})", err.0),
            ));
        }
        Ok(())
    }
}

impl MacBackend {
    fn post_mouse(
        &self,
        event_type: CGEventType,
        point: CGPoint,
        button: CGMouseButton,
        click_state: i64,
    ) {
        if let Some(event) =
            CGEvent::new_mouse_event(event_source().as_deref(), event_type, point, button)
        {
            if click_state > 0 {
                CGEvent::set_integer_value_field(
                    Some(&event),
                    CGEventField::MouseEventClickState,
                    click_state,
                );
            }
            CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
        }
    }

    fn post_key(&self, keycode: u16, down: bool, flags: CGEventFlags) {
        if let Some(event) = CGEvent::new_keyboard_event(event_source().as_deref(), keycode, down) {
            CGEvent::set_flags(Some(&event), flags);
            CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
        }
    }
}

fn event_source() -> Option<CFRetained<CGEventSource>> {
    CGEventSource::new(CGEventSourceStateID::HIDSystemState)
}

fn display_info(id: CGDirectDisplayID, primary: bool) -> DisplayInfo {
    let bounds = CGDisplayBounds(id);
    let mut pixel_w = CGDisplayPixelsWide(id) as u32;
    let mut pixel_h = CGDisplayPixelsHigh(id) as u32;
    let mut scale = 1.0f64;
    if let Some(mode) = CGDisplayCopyDisplayMode(id) {
        let mode_ref = Some(&*mode);
        let pw = CGDisplayModeGetPixelWidth(mode_ref) as u32;
        let ph = CGDisplayModeGetPixelHeight(mode_ref) as u32;
        let ww = CGDisplayModeGetWidth(mode_ref) as f64;
        let wh = CGDisplayModeGetHeight(mode_ref) as f64;
        if pw > 0 && ph > 0 {
            pixel_w = pw;
            pixel_h = ph;
        }
        if ww > 0.0 {
            scale = pw as f64 / ww;
        } else if wh > 0.0 {
            scale = ph as f64 / wh;
        }
    }
    if scale <= 0.0 {
        scale = 1.0;
    }
    DisplayInfo {
        monitor_id: format!("m{id}"),
        display_id: id.to_string(),
        width: pixel_w,
        height: pixel_h,
        scale,
        origin_x: bounds.origin.x,
        origin_y: bounds.origin.y,
        primary,
    }
}

fn find_sc_display(
    displays: &NSArray<SCDisplay>,
    target: CGDirectDisplayID,
) -> Result<Retained<SCDisplay>, String> {
    for i in 0..displays.count() {
        let d = displays.objectAtIndex(i);
        if unsafe { d.displayID() } == target {
            return Ok(d);
        }
    }
    Err(format!(
        "display {target} not found in ScreenCaptureKit content"
    ))
}

fn collect_excluded_windows(
    windows: &NSArray<SCWindow>,
    exclude_self: bool,
    exclude_apps: &[String],
) -> Retained<NSMutableArray<SCWindow>> {
    let result: Retained<NSMutableArray<SCWindow>> = NSMutableArray::new();
    let own_pid = std::process::id() as i32;
    for i in 0..windows.count() {
        let w = windows.objectAtIndex(i);
        let app = unsafe { w.owningApplication() };
        let mut excluded = false;
        if let Some(app) = &app {
            let pid = unsafe { app.processID() };
            if exclude_self && pid == own_pid {
                excluded = true;
            }
            if !excluded && !exclude_apps.is_empty() {
                let bundle = unsafe { app.bundleIdentifier() }.to_string();
                if exclude_apps.iter().any(|a| a == &bundle) {
                    excluded = true;
                }
            }
        }
        if excluded {
            result.addObject(&w);
        }
    }
    result
}

// CoreVideo pixel-buffer accessors are not generated by objc2-core-video 0.3 yet.
#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    fn CVPixelBufferLockBaseAddress(pixel_buffer: *mut c_void, lock_flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(pixel_buffer: *mut c_void, unlock_flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(pixel_buffer: *mut c_void) -> *mut c_void;
    fn CVPixelBufferGetBytesPerRow(pixel_buffer: *mut c_void) -> usize;
    fn CVPixelBufferGetWidth(pixel_buffer: *mut c_void) -> usize;
    fn CVPixelBufferGetHeight(pixel_buffer: *mut c_void) -> usize;
    fn CVPixelBufferGetPixelFormatType(pixel_buffer: *mut c_void) -> u32;
}

const K_CV_PIXEL_BUFFER_LOCK_READ_ONLY: u64 = 1;
const PIXEL_FORMAT_BGRA: u32 = u32::from_be_bytes(*b"BGRA");

/// Copy a ScreenCaptureKit CVPixelBuffer (BGRA) into RGBA8 with a single frame copy.
fn cvpixelbuffer_to_rgba(image_buffer: &CVImageBuffer) -> Result<Frame, String> {
    let pixel_buffer = (image_buffer as *const CVImageBuffer) as *mut c_void;
    let format = unsafe { CVPixelBufferGetPixelFormatType(pixel_buffer) };
    if format != PIXEL_FORMAT_BGRA {
        return Err(format!(
            "unsupported CVPixelBuffer pixel format 0x{format:08x} (expected BGRA)"
        ));
    }
    let locked =
        unsafe { CVPixelBufferLockBaseAddress(pixel_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) };
    if locked != 0 {
        return Err(format!("CVPixelBufferLockBaseAddress failed: {locked}"));
    }
    let result = (|| -> Result<Frame, String> {
        let width = unsafe { CVPixelBufferGetWidth(pixel_buffer) };
        let height = unsafe { CVPixelBufferGetHeight(pixel_buffer) };
        let row_bytes = unsafe { CVPixelBufferGetBytesPerRow(pixel_buffer) };
        let base = unsafe { CVPixelBufferGetBaseAddress(pixel_buffer) } as *const u8;
        if width == 0 || height == 0 || base.is_null() || row_bytes < width * 4 {
            return Err("empty or malformed pixel buffer".to_string());
        }
        let mut rgba = vec![0u8; width * height * 4];
        // SAFETY: the buffer is locked read-only for `row_bytes * height` bytes.
        let source = unsafe { std::slice::from_raw_parts(base, row_bytes * height) };
        for y in 0..height {
            let src_row = &source[y * row_bytes..y * row_bytes + width * 4];
            let dst_row = &mut rgba[y * width * 4..(y + 1) * width * 4];
            for x in 0..width {
                let s = x * 4;
                let d = x * 4;
                dst_row[d] = src_row[s + 2];
                dst_row[d + 1] = src_row[s + 1];
                dst_row[d + 2] = src_row[s];
                dst_row[d + 3] = src_row[s + 3];
            }
        }
        Ok(Frame {
            width: width as u32,
            height: height as u32,
            rgba,
        })
    })();
    unsafe {
        CVPixelBufferUnlockBaseAddress(pixel_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY);
    }
    result
}

fn mouse_events(button: Button) -> (CGEventType, CGEventType, CGMouseButton) {
    match button {
        Button::Left => (
            CGEventType::LeftMouseDown,
            CGEventType::LeftMouseUp,
            CGMouseButton::Left,
        ),
        Button::Right => (
            CGEventType::RightMouseDown,
            CGEventType::RightMouseUp,
            CGMouseButton::Right,
        ),
        Button::Middle => (
            CGEventType::OtherMouseDown,
            CGEventType::OtherMouseUp,
            CGMouseButton::Center,
        ),
    }
}

fn chord_flags(chord: &Chord) -> CGEventFlags {
    let mut flags = CGEventFlags::empty();
    for m in &chord.modifiers {
        flags |= match m {
            Modifier::Ctrl => CGEventFlags::MaskControl,
            Modifier::Shift => CGEventFlags::MaskShift,
            Modifier::Alt => CGEventFlags::MaskAlternate,
            Modifier::Meta => CGEventFlags::MaskCommand,
        };
    }
    flags
}

fn modifier_keycode(name: &str) -> Option<u16> {
    match name {
        "ctrl" => Some(59),
        "shift" => Some(56),
        "alt" => Some(58),
        "meta" => Some(55),
        _ => None,
    }
}

fn keycode(key: &str) -> Option<u16> {
    let code = match key {
        "a" => 0,
        "s" => 1,
        "d" => 2,
        "f" => 3,
        "h" => 4,
        "g" => 5,
        "z" => 6,
        "x" => 7,
        "c" => 8,
        "v" => 9,
        "b" => 11,
        "q" => 12,
        "w" => 13,
        "e" => 14,
        "r" => 15,
        "y" => 16,
        "t" => 17,
        "1" => 18,
        "2" => 19,
        "3" => 20,
        "4" => 21,
        "6" => 22,
        "5" => 23,
        "=" => 24,
        "9" => 25,
        "7" => 26,
        "-" => 27,
        "8" => 28,
        "0" => 29,
        "]" => 30,
        "o" => 31,
        "u" => 32,
        "[" => 33,
        "i" => 34,
        "p" => 35,
        "enter" => 36,
        "l" => 37,
        "j" => 38,
        "'" => 39,
        "k" => 40,
        ";" => 41,
        "\\" => 42,
        "," => 43,
        "/" => 44,
        "n" => 45,
        "m" => 46,
        "." => 47,
        "tab" => 48,
        "space" => 49,
        "`" => 50,
        "backspace" => 51,
        "esc" => 53,
        "delete" => 117,
        "home" => 115,
        "end" => 119,
        "pageup" => 116,
        "pagedown" => 121,
        "left" => 123,
        "right" => 124,
        "down" => 125,
        "up" => 126,
        _ => return None,
    };
    Some(code)
}

// ----------------------------------------------------------------- AX helpers

fn attr(element: &AXUIElement, name: &str) -> Option<CFRetained<CFType>> {
    let attr_name = CFString::from_str(name);
    let mut value: *const CFType = std::ptr::null();
    let err = unsafe {
        element.copy_attribute_value(
            &attr_name,
            NonNull::new_unchecked(&mut value as *mut *const CFType),
        )
    };
    if err != AXError::Success || value.is_null() {
        return None;
    }
    Some(unsafe { CFRetained::from_raw(NonNull::new_unchecked(value as *mut CFType)) })
}

fn attr_string(element: &AXUIElement, name: &str) -> Option<String> {
    let value = attr(element, name)?;
    let string = value.downcast::<CFString>().ok()?;
    Some(string.to_string())
}

fn attr_bool(element: &AXUIElement, name: &str) -> Option<bool> {
    let value = attr(element, name)?;
    let boolean = value.downcast::<CFBoolean>().ok()?;
    Some(boolean.as_bool())
}

fn attr_point(element: &AXUIElement, name: &str) -> Option<CGPoint> {
    let value = attr(element, name)?;
    let ax_value = value.downcast::<AXValue>().ok()?;
    let mut point = CGPoint::default();
    let ok = unsafe {
        ax_value.value(
            AXValueType::CGPoint,
            NonNull::new_unchecked(&mut point as *mut CGPoint as *mut c_void),
        )
    };
    if ok { Some(point) } else { None }
}

fn attr_size(element: &AXUIElement, name: &str) -> Option<CGSize> {
    let value = attr(element, name)?;
    let ax_value = value.downcast::<AXValue>().ok()?;
    let mut size = CGSize::default();
    let ok = unsafe {
        ax_value.value(
            AXValueType::CGSize,
            NonNull::new_unchecked(&mut size as *mut CGSize as *mut c_void),
        )
    };
    if ok { Some(size) } else { None }
}

fn attr_element(element: &AXUIElement, name: &str) -> Option<CFRetained<AXUIElement>> {
    let value = attr(element, name)?;
    value.downcast::<AXUIElement>().ok()
}

fn attr_objects(element: &AXUIElement, name: &str) -> Vec<CFRetained<CFType>> {
    let Some(value) = attr(element, name) else {
        return Vec::new();
    };
    let Ok(array) = value.downcast::<CFArray>() else {
        return Vec::new();
    };
    // SAFETY: AX attribute arrays contain CoreFoundation objects (CFType).
    let typed: &CFArray<CFType> = unsafe { array.as_opaque().cast_unchecked::<CFType>() };
    typed.iter().collect()
}

fn attr_text_value(element: &AXUIElement) -> Option<String> {
    let value = attr(element, "AXValue")?;
    if let Ok(string) = value.clone().downcast::<CFString>() {
        return Some(string.to_string());
    }
    if let Ok(number) = value.downcast::<CFNumber>() {
        if let Some(i) = number.as_i64() {
            return Some(i.to_string());
        }
        if let Some(f) = number.as_f64() {
            return Some(f.to_string());
        }
    }
    None
}

/// Returns (role, frame global points) of an element.
fn element_info(element: &AXUIElement) -> Option<(String, [f64; 4])> {
    let role = attr_string(element, "AXRole")?;
    let position = attr_point(element, "AXPosition")?;
    let size = attr_size(element, "AXSize")?;
    Some((role, [position.x, position.y, size.width, size.height]))
}

fn element_info_with_handle(element: &AXUIElement, handle: u64) -> Option<RawElement> {
    let (role, frame) = element_info(element)?;
    if frame[2] <= 0.0 || frame[3] <= 0.0 {
        return None;
    }
    let subrole = attr_string(element, "AXSubrole").unwrap_or_default();
    let secure = role == "AXTextField" && subrole == "AXSecureTextField";
    let title = attr_string(element, "AXTitle")
        .or_else(|| attr_string(element, "AXDescription"))
        .unwrap_or_default();
    let value = if secure {
        None
    } else {
        attr_text_value(element)
    };
    let enabled = attr_bool(element, "AXEnabled").unwrap_or(true);
    let focused = attr_bool(element, "AXFocused").unwrap_or(false);
    Some(RawElement {
        handle,
        role,
        title,
        frame,
        enabled,
        value,
        secure,
        focused,
    })
}

const MAX_AX_NODES: usize = 400;
const MAX_AX_DEPTH: usize = 6;

fn walk_ax(
    element: &AXUIElement,
    out: &mut Vec<RawElement>,
    registry: &mut HashMap<u64, SendAx>,
    depth: usize,
) {
    if out.len() >= MAX_AX_NODES || depth > MAX_AX_DEPTH {
        return;
    }
    // Retain a copy so the handle address stays stable for re-check/press/focus.
    let owned = unsafe { CFRetained::retain(NonNull::from(element)) };
    let handle = (&*owned as *const AXUIElement) as usize as u64;
    if let Some(info) = element_info_with_handle(&owned, handle) {
        out.push(info);
        registry.insert(handle, SendAx(owned.clone()));
    }
    if depth == MAX_AX_DEPTH {
        return;
    }
    for child in attr_objects(element, "AXChildren") {
        if out.len() >= MAX_AX_NODES {
            break;
        }
        if let Ok(child) = child.downcast::<AXUIElement>() {
            walk_ax(&child, out, registry, depth + 1);
        }
    }
}
