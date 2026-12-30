// 0BSD — see LICENSE.
#![allow(deprecated, unused_unsafe)]
//! macOS backend: ScreenCaptureKit capture, CGEvent input, AXUIElement semantics.

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication, NSWorkspace};
use objc2_application_services::{
    AXError, AXIsProcessTrusted, AXIsProcessTrustedWithOptions, AXUIElement, AXValue, AXValueType,
};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, CGPoint, CGRect,
    CGSize,
};
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayModeGetHeight,
    CGDisplayModeGetPixelHeight, CGDisplayModeGetPixelWidth, CGDisplayModeGetWidth,
    CGDisplayPixelsHigh, CGDisplayPixelsWide, CGEvent, CGEventField, CGEventFlags, CGEventSource,
    CGEventSourceStateID, CGEventTapLocation, CGEventType, CGGetOnlineDisplayList, CGMainDisplayID,
    CGMouseButton, CGPreflightScreenCaptureAccess, CGRectMakeWithDictionaryRepresentation,
    CGRequestScreenCaptureAccess, CGScrollEventUnit, CGWarpMouseCursorPosition,
    CGWindowListCopyWindowInfo, CGWindowListOption, kCGNullWindowID, kCGWindowBounds,
    kCGWindowLayer, kCGWindowName, kCGWindowNumber, kCGWindowOwnerPID,
};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::CVImageBuffer;
use objc2_foundation::{NSArray, NSBundle, NSError, NSMutableArray, NSString, NSURL};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCScreenshotManager, SCShareableContent, SCStream,
    SCStreamConfiguration, SCStreamOutput, SCStreamOutputType, SCWindow,
};

use super::focus::{FocusCandidate, FocusInputs, resolve_focus};
use super::{Backend, BgraSource, DisplayInfo, Frame, Permissions, RawElement};
use crate::api::{ActiveWindowOut, ApiError, AppSelector, Button, Capabilities, ErrorCode};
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

/// Retained ScreenCaptureKit objects are immutable; the daemon's single-writer
/// lock serialises use, so moving them between threads is sound.
struct SendFilter(Retained<SCContentFilter>);
unsafe impl Send for SendFilter {}
unsafe impl Sync for SendFilter {}

struct SendConfig(Retained<SCStreamConfiguration>);
unsafe impl Send for SendConfig {}
unsafe impl Sync for SendConfig {}

#[derive(Clone, PartialEq, Eq)]
struct FilterKey {
    display_id: String,
    exclude_self: bool,
    exclude_apps: Vec<String>,
}

struct FilterCache {
    key: FilterKey,
    filter: SendFilter,
    config: SendConfig,
}

pub struct MacBackend {
    registry: Mutex<HashMap<u64, SendAx>>,
    exclude_self: bool,
    exclude_apps: Vec<String>,
    streaming: bool,
    stream: Mutex<Option<StreamSession>>,
    filter_cache: Mutex<Option<FilterCache>>,
    action_start_seq: AtomicU64,
}

impl MacBackend {
    pub fn new() -> Self {
        Self {
            registry: Mutex::new(HashMap::new()),
            exclude_self: true,
            exclude_apps: Vec::new(),
            streaming: true,
            stream: Mutex::new(None),
            filter_cache: Mutex::new(None),
            action_start_seq: AtomicU64::new(0),
        }
    }

    fn hide_self_window(&self) -> bool {
        self.exclude_self
    }

    /// The display filter and one-shot screenshot configuration, cached across
    /// captures. Querying `SCShareableContent` costs ~70-90 ms per call, which
    /// dominated every screenshot before this cache.
    fn cold_filter_config(
        &self,
        display: &DisplayInfo,
    ) -> Result<(Retained<SCContentFilter>, Retained<SCStreamConfiguration>), String> {
        let key = FilterKey {
            display_id: display.display_id.clone(),
            exclude_self: self.exclude_self,
            exclude_apps: self.exclude_apps.clone(),
        };
        if let Ok(guard) = self.filter_cache.lock() {
            if let Some(cache) = guard.as_ref() {
                if cache.key == key {
                    return Ok((cache.filter.0.clone(), cache.config.0.clone()));
                }
            }
        }
        let (filter, config) =
            shareable_filter_config(display, self.hide_self_window(), &self.exclude_apps, None)?;
        if let Ok(mut guard) = self.filter_cache.lock() {
            *guard = Some(FilterCache {
                key,
                filter: SendFilter(filter.clone()),
                config: SendConfig(config.clone()),
            });
        }
        Ok((filter, config))
    }
}

impl Backend for MacBackend {
    fn configure(&mut self, cfg: &Config) {
        self.exclude_self = cfg.capture.exclude_self;
        self.exclude_apps = cfg.capture.exclude_apps.clone();
        if let Ok(mut guard) = self.filter_cache.lock() {
            *guard = None;
        }
        if self.streaming && !cfg.capture.streaming {
            if let Ok(mut guard) = self.stream.lock() {
                let stale = guard.take();
                drop(stale);
            }
        }
        self.streaming = cfg.capture.streaming;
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
        let capture_started = Instant::now();
        // Warm path: a running SCStream already produced a frame (no round-trip, no
        // shareable-content query, no per-call ScreenCaptureKit allocations).
        if self.streaming {
            if let Some(frame) = self.try_stream_frame(display) {
                crate::log::info(format!(
                    "capture: warm {:.1} ms",
                    capture_started.elapsed().as_secs_f64() * 1000.0
                ));
                return Ok(frame);
            }
        }

        // Cold path: one-shot screenshot from the cached filter/config (also seeds
        // the stream for the next calls so a burst of observes/acts uses the warm path).
        let (filter, config) = self
            .cold_filter_config(display)
            .map_err(|msg| ApiError::new(ErrorCode::CaptureDenied, msg))?;

        // Start the stream first so its pipeline warms while the one-shot screenshot
        // is taken; subsequent captures within the idle window use the warm path.
        let stream_config = unsafe { SCStreamConfiguration::new() };
        unsafe {
            stream_config.setWidth(display.width as usize);
            stream_config.setHeight(display.height as usize);
            stream_config.setShowsCursor(false);
            stream_config.setScalesToFit(false);
            stream_config.setPixelFormat(PIXEL_FORMAT_BGRA);
            stream_config
                .setMinimumFrameInterval(CMTime::new(STREAM_FRAME_INTERVAL_MS as i64, 1000));
            // Depth 1 starves the stream: after its first frame ScreenCaptureKit
            // stops delivering until the queue drains, so a static screen never
            // produces a new frame and every capture falls back to a cold shot.
            stream_config.setQueueDepth(5);
        }
        if self.streaming {
            let stream_start = Instant::now();
            match self.ensure_stream(display, &filter, &stream_config) {
                Ok(()) => crate::log::info(format!(
                    "stream start took {:.1} ms",
                    stream_start.elapsed().as_secs_f64() * 1000.0
                )),
                Err(msg) => {
                    crate::log::warn(format!("stream start failed (using cold capture): {msg}"))
                }
            }
        }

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
                let pixel_frame = PixelBufferFrame::new(image_buffer)?;
                Ok(Arc::new(pixel_frame).into_frame())
            })();
            let _ = tx_shot.send(result);
        });
        crate::log::info("capture: cold screenshot");
        unsafe {
            SCScreenshotManager::captureSampleBufferWithFilter_configuration_completionHandler(
                &filter,
                &config,
                Some(&shot_block),
            );
        }
        match rx_shot.recv_timeout(Duration::from_secs(5)) {
            Ok(result) => {
                crate::log::info(format!(
                    "capture: cold {:.1} ms",
                    capture_started.elapsed().as_secs_f64() * 1000.0
                ));
                result.map_err(|msg| ApiError::new(ErrorCode::CaptureDenied, msg))
            }
            Err(_) => Err(ApiError::new(
                ErrorCode::CaptureDenied,
                "screenshot timed out",
            )),
        }
    }

    fn active_window_elements(&self) -> Result<Vec<RawElement>, ApiError> {
        self.active_window_elements_for(None)
    }

    fn active_window_elements_for(
        &self,
        app_filter: Option<&AppSelector>,
    ) -> Result<Vec<RawElement>, ApiError> {
        if !unsafe { AXIsProcessTrusted() } {
            return Err(ApiError::new(
                ErrorCode::AccessibilityDenied,
                "Accessibility is not granted to skydrive",
            ));
        }
        let system_wide = unsafe { objc2_application_services::AXUIElementCreateSystemWide() };
        let mut selected_window: Option<CgWindow> = None;
        let app: CFRetained<AXUIElement> = match app_filter {
            Some(selector) => {
                let running = find_running_app(selector).ok_or_else(|| {
                    ApiError::bad_request(format!(
                        "no running application matches '{}'",
                        selector.describe()
                    ))
                })?;
                let pid = running.processIdentifier().max(0) as u32;
                if selector.selects_window() {
                    let windows = cg_windows_for_pid(pid);
                    let candidates: Vec<ActiveWindowOut> =
                        windows.iter().map(cg_window_active).collect();
                    let matched: Vec<&ActiveWindowOut> = candidates
                        .iter()
                        .filter(|w| w.matches_selector(selector))
                        .collect();
                    let chosen = match matched.len() {
                        0 => {
                            return Err(ApiError::bad_request(format!(
                                "no window of {} matches the window selector (windows: {})",
                                selector.describe(),
                                describe_window_candidates(&candidates)
                            )));
                        }
                        1 => matched[0].clone(),
                        _ => {
                            let owned: Vec<ActiveWindowOut> =
                                matched.iter().map(|w| (*w).clone()).collect();
                            return Err(ApiError::bad_request(format!(
                                "window selector {} is ambiguous; matches: {}",
                                selector.describe(),
                                describe_window_candidates(&owned)
                            )));
                        }
                    };
                    selected_window = windows
                        .into_iter()
                        .find(|w| Some(w.window_id) == chosen.window_id);
                }
                app_element_for_pid(pid as libc::pid_t)
            }
            None => {
                // Resolve the frontmost app across AX / NSWorkspace / CGWindowList
                // stacking order (CG wins, mismatch recorded in `active_window`).
                let Some(choice) = resolve_focused_window() else {
                    return Err(ApiError::new(
                        ErrorCode::AccessibilityDenied,
                        "no focused application (accessibility unavailable)",
                    ));
                };
                app_element_for_pid(choice.pid as libc::pid_t)
            }
        };
        let window = match &selected_window {
            Some(cg) => ax_window_matching(&app, cg).ok_or_else(|| {
                ApiError::new(
                    ErrorCode::NoDisplay,
                    format!(
                        "no accessibility window matches selected window {:?} (window_id={})",
                        cg.title.clone().unwrap_or_default(),
                        cg.window_id
                    ),
                )
            })?,
            None => ax_app_window(&app).ok_or_else(|| {
                ApiError::new(ErrorCode::NoDisplay, "no focused window for the active app")
            })?,
        };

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

    fn active_window(&self) -> Option<ActiveWindowOut> {
        resolve_focused_window()
    }

    fn focused_window(&self) -> Option<ActiveWindowOut> {
        resolve_focused_window()
    }

    fn begin_action_frame_mark(&self) {
        let seq = self
            .stream
            .lock()
            .ok()
            .and_then(|guard| {
                guard
                    .as_ref()
                    .map(|session| session.shared.seq.load(Ordering::SeqCst))
            })
            .unwrap_or(0);
        self.action_start_seq.store(seq, Ordering::SeqCst);
    }

    fn invalidate_frame_cache(&self) {
        if let Ok(guard) = self.stream.lock() {
            if let Some(session) = guard.as_ref() {
                // Accept a frame delivered while the action was executing; only an
                // older frame must wait briefly for a repaint (or fall back unchanged).
                let next = self
                    .action_start_seq
                    .load(Ordering::SeqCst)
                    .saturating_add(1);
                session.shared.fresh_after_seq.store(next, Ordering::SeqCst);
            }
        }
    }

    fn focused_window_for(&self, app: Option<&AppSelector>) -> Option<ActiveWindowOut> {
        match app {
            Some(selector) => {
                let running = find_running_app(selector)?;
                let pid = running.processIdentifier().max(0) as u32;
                let candidates: Vec<ActiveWindowOut> = cg_windows_for_pid(pid)
                    .iter()
                    .map(cg_window_active)
                    .collect();
                if selector.selects_window() {
                    return candidates
                        .into_iter()
                        .find(|w| w.matches_selector(selector));
                }
                // Default: the app's AX focused/main window, mapped to its
                // CGWindowID by frame bounds so callers can verify the identity.
                let app_el = app_element_for_pid(pid as libc::pid_t);
                if let Some(axw) = ax_app_window(&app_el) {
                    let frame = ax_window_frame(&axw);
                    let title = attr_string(&axw, "AXTitle");
                    if let Some(found) = candidates.iter().find(|w| {
                        frames_close(w.bounds.as_ref(), frame.as_ref())
                            || (title.is_some() && w.title == title)
                    }) {
                        return Some(found.clone());
                    }
                    // AX knows a window that CGWindowList did not expose.
                    return Some(ActiveWindowOut {
                        app: running.bundleIdentifier().map(|s| s.to_string()),
                        name: running.localizedName().map(|s| s.to_string()),
                        path: running_bundle_path(&running),
                        pid,
                        title,
                        bounds: frame,
                        layer: Some(0),
                        window_id: None,
                        source: "ax-app".into(),
                        mismatch: None,
                    });
                }
                candidates.into_iter().next()
            }
            None => self.focused_window(),
        }
    }

    fn app_windows(&self, selector: &AppSelector) -> Vec<ActiveWindowOut> {
        let Some(running) = find_running_app(selector) else {
            return Vec::new();
        };
        let pid = running.processIdentifier().max(0) as u32;
        cg_windows_for_pid(pid)
            .iter()
            .map(cg_window_active)
            .collect()
    }

    fn window_at_point(&self, gx: f64, gy: f64) -> Option<ActiveWindowOut> {
        let hit = cg_windows_on_screen().into_iter().find(|w| {
            let [x, y, width, height] = w.bounds;
            gx >= x && gx <= x + width && gy >= y && gy <= y + height
        })?;
        Some(cg_window_active(&hit))
    }

    fn activate_app(&self, selector: &AppSelector) -> Result<ActiveWindowOut, ApiError> {
        if selector.is_empty() {
            return Err(ApiError::bad_request(
                "activate_app needs app, bundle_id, name, or pid",
            ));
        }
        let running = find_running_app(selector).ok_or_else(|| {
            ApiError::bad_request(format!(
                "no running application matches {} (use open_app to launch it)",
                selector.describe()
            ))
        })?;
        let pid = running.processIdentifier();
        let pid_u32 = pid.max(0) as u32;

        // Resolve the exact window when the selector names one; otherwise the
        // target is the app's frontmost window.
        let candidates: Vec<CgWindow> = cg_windows_for_pid(pid_u32);
        let target: Option<CgWindow> = if selector.selects_window() {
            let marked: Vec<ActiveWindowOut> =
                candidates.iter().map(cg_window_active).collect();
            let matched: Vec<&ActiveWindowOut> = marked
                .iter()
                .filter(|w| w.matches_selector(selector))
                .collect();
            match matched.len() {
                0 => {
                    return Err(ApiError::bad_request(format!(
                        "no window of {} matches the window selector (windows: {})",
                        selector.describe(),
                        describe_window_candidates(&marked)
                    )));
                }
                1 => {
                    let id = matched[0].window_id;
                    candidates
                        .iter()
                        .find(|w| Some(w.window_id) == id)
                        .cloned()
                }
                _ => {
                    let matched_owned: Vec<ActiveWindowOut> =
                        matched.iter().map(|w| (*w).clone()).collect();
                    return Err(ApiError::bad_request(format!(
                        "window selector {} is ambiguous; matches: {}",
                        selector.describe(),
                        describe_window_candidates(&matched_owned)
                    )));
                }
            }
        } else {
            None
        };

        // Already frontmost? Compare the window identity, not just the pid: an
        // application with several windows may have a different one in front.
        if let Some(front) = resolve_focused_window() {
            let same_app = front.pid == pid_u32;
            let same_window = match &target {
                Some(t) => front.window_id == Some(t.window_id),
                None => same_app,
            };
            if same_app && same_window {
                return Ok(front);
            }
        }

        // `/usr/bin/open` performs the WindowServer activation that makes key
        // events actually route to the app on current macOS, and returns as soon
        // as LaunchServices accepts it instead of waiting on AppKit polling.
        let mut activated = false;
        if let Some(bundle_id) = running.bundleIdentifier() {
            activated = std::process::Command::new("/usr/bin/open")
                .arg("-b")
                .arg(bundle_id.to_string())
                .status()
                .map(|status| status.success())
                .unwrap_or(false);
        }
        if !activated {
            if let Some(path) = running_bundle_path(&running) {
                activated = std::process::Command::new("/usr/bin/open")
                    .arg(path)
                    .status()
                    .map(|status| status.success())
                    .unwrap_or(false);
            }
        }
        if !activated {
            let _ = running
                .activateWithOptions(NSApplicationActivationOptions::ActivateIgnoringOtherApps);
        }

        // Raise the selected AX window so the app's own choice of key window
        // cannot bring a different window of the same app to the front.
        if let Some(t) = &target {
            let app_el = app_element_for_pid(pid);
            if let Some(axw) = ax_window_matching(&app_el, t) {
                let raise = CFString::from_str("AXRaise");
                let _ = unsafe { axw.perform_action(&raise) };
            }
        }

        let deadline = Instant::now() + Duration::from_millis(1500);
        loop {
            if let Some(window) = resolve_focused_window() {
                let same_app = window.pid == pid_u32;
                let ok = same_app
                    && match &target {
                        Some(t) => window.window_id == Some(t.window_id),
                        None => true,
                    };
                if ok {
                    return Ok(window);
                }
            }
            if Instant::now() >= deadline {
                let actual = resolve_focused_window();
                let actual_desc = actual
                    .as_ref()
                    .map(|w| {
                        format!(
                            "app={:?} name={:?} title={:?} window_id={:?} layer={:?}",
                            w.app, w.name, w.title, w.window_id, w.layer
                        )
                    })
                    .unwrap_or_else(|| "none".into());
                return match &target {
                    Some(t) => {
                        let all: Vec<ActiveWindowOut> = candidates
                            .iter()
                            .map(cg_window_active)
                            .collect();
                        Err(ApiError::new(
                            ErrorCode::WindowMismatch,
                            format!(
                                "activated {} but selected window {:?} (window_id={}) is not frontmost; frontmost: {actual_desc}; windows: {}",
                                selector.describe(),
                                t.title.clone().unwrap_or_default(),
                                t.window_id,
                                describe_window_candidates(&all)
                            ),
                        ))
                    }
                    None => Err(ApiError::new(
                        ErrorCode::Timeout,
                        format!(
                            "activated {} (pid {pid}) but the frontmost window is {actual_desc}",
                            selector.describe()
                        ),
                    )),
                };
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    fn open_app(&self, selector: &AppSelector) -> Result<ActiveWindowOut, ApiError> {
        if selector.is_empty() {
            return Err(ApiError::bad_request(
                "open_app needs bundle_id, path, app, name, or pid",
            ));
        }
        // Launch by bundle id whenever we can resolve one: `open -a <name>` is
        // ambiguous when two apps share a name (a custom "Terminal" next to the
        // system one), while a bundle id selects exactly one app.
        let resolved_id = resolve_bundle_id(selector);
        let effective = match &resolved_id {
            Some(id) => AppSelector {
                bundle_id: Some(id.clone()),
                window_title: selector.window_title.clone(),
                window_id: selector.window_id,
                ..AppSelector::default()
            },
            None => selector.clone(),
        };
        if find_running_app(&effective).is_none() {
            let launch = launch_target(selector, resolved_id.as_deref())?;
            run_open(&launch)?;
            let deadline = Instant::now() + Duration::from_millis(5000);
            loop {
                if find_running_app(&effective).is_some() {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err(ApiError::new(
                        ErrorCode::Timeout,
                        format!(
                            "{} did not appear within 5s of launching",
                            selector.describe()
                        ),
                    ));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
        self.activate_app(&effective)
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

/// Stream frames are produced at this interval while a capture burst is active.
const STREAM_FRAME_INTERVAL_MS: u64 = 16;
/// Stop the stream this long after the last capture so idle CPU returns to ~0.
const STREAM_IDLE_TIMEOUT_MS: u64 = 6_000;
/// How long a warm capture waits for a frame before falling back to a cold shot.
const STREAM_FRAME_WAIT: Duration = Duration::from_millis(50);

/// SCStream is an ObjC object; the daemon's single-writer lock serialises access, so
/// moving the retained handle between the worker, watchdog and delegate threads is sound.
struct SendStream(Retained<SCStream>);
unsafe impl Send for SendStream {}
unsafe impl Sync for SendStream {}

/// A retained ScreenCaptureKit frame (IOSurface-backed CVPixelBuffer). Retaining it is
/// cheap; BGRA pixels are converted row-by-row only where a consumer needs them.
struct SendImageBuffer(CFRetained<CVImageBuffer>);
unsafe impl Send for SendImageBuffer {}
unsafe impl Sync for SendImageBuffer {}

/// `BgraSource` over a retained CVPixelBuffer; locking happens per access.
struct PixelBufferFrame {
    buffer: CFRetained<CVImageBuffer>,
    width: u32,
    height: u32,
}

// SAFETY: CFRetained refcounts the immutable pixel buffer; access is serialized by the
// daemon's single-writer lock and CoreVideo's base-address lock.
unsafe impl Send for PixelBufferFrame {}
unsafe impl Sync for PixelBufferFrame {}

impl PixelBufferFrame {
    fn new(buffer: CFRetained<CVImageBuffer>) -> Result<Self, String> {
        let pixel_buffer = (&*buffer as *const CVImageBuffer) as *mut c_void;
        let format = unsafe { CVPixelBufferGetPixelFormatType(pixel_buffer) };
        if format != PIXEL_FORMAT_BGRA {
            return Err(format!(
                "unsupported CVPixelBuffer pixel format 0x{format:08x} (expected BGRA)"
            ));
        }
        let width = unsafe { CVPixelBufferGetWidth(pixel_buffer) } as u32;
        let height = unsafe { CVPixelBufferGetHeight(pixel_buffer) } as u32;
        if width == 0 || height == 0 {
            return Err("empty pixel buffer".to_string());
        }
        Ok(Self {
            buffer,
            width,
            height,
        })
    }

    fn into_frame(self: Arc<Self>) -> Frame {
        Frame::from_bgra(self.width, self.height, self)
    }
}

impl BgraSource for PixelBufferFrame {
    fn with_bgra(&self, f: &mut dyn FnMut(&[u8], usize)) -> Result<(), String> {
        let pixel_buffer = (&*self.buffer as *const CVImageBuffer) as *mut c_void;
        let locked =
            unsafe { CVPixelBufferLockBaseAddress(pixel_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) };
        if locked != 0 {
            return Err(format!("CVPixelBufferLockBaseAddress failed: {locked}"));
        }
        let result = (|| -> Result<(), String> {
            let row_bytes = unsafe { CVPixelBufferGetBytesPerRow(pixel_buffer) };
            let base = unsafe { CVPixelBufferGetBaseAddress(pixel_buffer) } as *const u8;
            if base.is_null() || row_bytes < self.width as usize * 4 {
                return Err("malformed pixel buffer".to_string());
            }
            // SAFETY: the buffer is locked read-only for row_bytes * height bytes.
            let data =
                unsafe { std::slice::from_raw_parts(base, row_bytes * self.height as usize) };
            f(data, row_bytes);
            Ok(())
        })();
        unsafe {
            CVPixelBufferUnlockBaseAddress(pixel_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY);
        }
        result
    }
}

struct StreamShared {
    display_id: String,
    /// Newest stream pixel buffer and its monotonic frame sequence number.
    latest: Mutex<Option<(SendImageBuffer, u64)>>,
    last_used_ms: AtomicU64,
    generation: AtomicU64,
    active: AtomicBool,
    seq: AtomicU64,
    /// After an action, a cached frame older than this sequence is only a fallback.
    fresh_after_seq: AtomicU64,
    stream: Mutex<Option<SendStream>>,
    output: Mutex<Option<Retained<StreamOutput>>>,
    sample_queue: Mutex<Option<dispatch2::DispatchRetained<dispatch2::DispatchQueue>>>,
}

static NEXT_STREAM_GENERATION: AtomicU64 = AtomicU64::new(1);

struct StreamSession {
    display_id: String,
    shared: Arc<StreamShared>,
}

impl Drop for StreamSession {
    fn drop(&mut self) {
        // Stop the SCStream (and its capture pipeline) when the session is replaced or
        // dropped; just flipping `active` would leave the stream running and leak it.
        stop_stream(&self.shared);
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Pure helper so the idle-stop rule is unit-testable.
fn stream_idle_expired(last_used_ms: u64, now_ms: u64, idle_timeout_ms: u64) -> bool {
    now_ms.saturating_sub(last_used_ms) >= idle_timeout_ms
}

struct StreamOutputIvars {
    shared: Arc<StreamShared>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "SkyDriveStreamOutput"]
    #[ivars = StreamOutputIvars]
    struct StreamOutput;

    unsafe impl NSObjectProtocol for StreamOutput {}

    unsafe impl SCStreamOutput for StreamOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn stream_did_output_sample_buffer(
            &self,
            _stream: &SCStream,
            sample_buffer: &CMSampleBuffer,
            of_type: SCStreamOutputType,
        ) {
            if of_type != SCStreamOutputType::Screen {
                return;
            }
            let shared = &self.ivars().shared;
            if !shared.active.load(Ordering::SeqCst) {
                return;
            }
            // Retain the pixel buffer only — no per-frame pixel copy on this thread.
            let Some(image_buffer) = (unsafe { sample_buffer.image_buffer() }) else {
                return;
            };
            let frame_seq = shared.seq.fetch_add(1, Ordering::SeqCst) + 1;
            *shared.latest.lock().unwrap() = Some((SendImageBuffer(image_buffer), frame_seq));
        }
    }
);

impl StreamOutput {
    fn new(shared: Arc<StreamShared>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(StreamOutputIvars { shared });
        unsafe { msg_send![super(this), init] }
    }
}

/// Build the SCContentFilter + SCStreamConfiguration for a display (shareable content).
fn shareable_filter_config(
    display: &DisplayInfo,
    exclude_self: bool,
    exclude_apps: &[String],
    min_frame_interval_ms: Option<u64>,
) -> Result<(Retained<SCContentFilter>, Retained<SCStreamConfiguration>), String> {
    let target_display_id: CGDirectDisplayID = display
        .display_id
        .parse()
        .map_err(|_| "invalid display id".to_string())?;
    let pixel_w = display.width;
    let pixel_h = display.height;
    let exclude_apps = exclude_apps.to_vec();

    struct SendContent {
        filter: *mut SCContentFilter,
        config: *mut SCStreamConfiguration,
    }
    unsafe impl Send for SendContent {}

    let (tx_content, rx_content) = std::sync::mpsc::sync_channel::<Result<SendContent, String>>(1);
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
                    // BGRA so the sample buffer's pixel buffer is directly readable
                    // (the default is a planar YUV '420v' format).
                    config.setPixelFormat(PIXEL_FORMAT_BGRA);
                    if let Some(interval_ms) = min_frame_interval_ms {
                        config.setMinimumFrameInterval(CMTime::new(interval_ms as i64, 1000));
                    }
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
        Ok(Err(msg)) => return Err(msg),
        Err(_) => return Err("ScreenCaptureKit shareable-content request timed out".to_string()),
    };
    let filter = unsafe { Retained::<SCContentFilter>::from_raw(content.filter) }
        .ok_or_else(|| "null content filter".to_string())?;
    let config = unsafe { Retained::<SCStreamConfiguration>::from_raw(content.config) }
        .ok_or_else(|| "null stream configuration".to_string())?;
    Ok((filter, config))
}

impl MacBackend {
    /// Warm path: convert the newest streaming pixel buffer into an RGBA frame,
    /// waiting briefly for the first frame right after the stream starts.
    fn try_stream_frame(&self, display: &DisplayInfo) -> Option<Frame> {
        let shared = {
            let guard = self.stream.lock().unwrap();
            let session = guard.as_ref()?;
            if session.display_id != display.display_id
                || !session.shared.active.load(Ordering::SeqCst)
            {
                return None;
            }
            session.shared.clone()
        };
        shared.last_used_ms.store(now_ms(), Ordering::SeqCst);
        let required = shared.fresh_after_seq.load(Ordering::SeqCst);
        let deadline = Instant::now() + STREAM_FRAME_WAIT;
        loop {
            // Prefer a frame captured after the last action; if the screen has not
            // changed, fall back to the retained latest frame after a bounded wait
            // instead of paying a long timeout plus a cold screenshot.
            let candidate = {
                let guard = shared.latest.lock().unwrap();
                guard.as_ref().map(|(frame, seq)| {
                    (
                        SendImageBuffer(unsafe { CFRetained::retain(NonNull::from(&*frame.0)) }),
                        *seq,
                    )
                })
            };
            let has_latest = candidate.is_some();
            if let Some((buffer, frame_seq)) = candidate {
                if required == 0 || frame_seq >= required {
                    match PixelBufferFrame::new(buffer.0) {
                        Ok(pixel_frame) => return Some(Arc::new(pixel_frame).into_frame()),
                        Err(err) => {
                            crate::log::warn(format!("stream frame unusable: {err}"));
                            return None;
                        }
                    }
                }
            }
            if Instant::now() >= deadline {
                // No post-action frame arrived quickly; fall back to a fresh cold
                // screenshot instead of returning a stale pre-action frame.
                return None;
            }
            // ScreenCaptureKit only delivers frames when the display changes. If
            // the stream has never produced a frame and we are not warming up,
            // waiting cannot help; take the cold screenshot immediately.
            if !has_latest && required != 0 {
                return None;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Start the SCStream for a display using an existing filter/config.
    fn ensure_stream(
        &self,
        display: &DisplayInfo,
        filter: &SCContentFilter,
        config: &SCStreamConfiguration,
    ) -> Result<(), String> {
        {
            let guard = self.stream.lock().unwrap();
            if let Some(session) = guard.as_ref() {
                if session.display_id == display.display_id
                    && session.shared.active.load(Ordering::SeqCst)
                {
                    return Ok(());
                }
            }
        }
        // Drop any stale session (stopping its stream) before starting a new one.
        let stale = self.stream.lock().unwrap().take();
        drop(stale);

        let generation = NEXT_STREAM_GENERATION.fetch_add(1, Ordering::SeqCst);
        let shared = Arc::new(StreamShared {
            display_id: display.display_id.clone(),
            latest: Mutex::new(None),
            last_used_ms: AtomicU64::new(now_ms()),
            generation: AtomicU64::new(generation),
            active: AtomicBool::new(true),
            seq: AtomicU64::new(0),
            fresh_after_seq: AtomicU64::new(0),
            stream: Mutex::new(None),
            output: Mutex::new(None),
            sample_queue: Mutex::new(None),
        });
        let output = StreamOutput::new(shared.clone());
        let queue = dispatch2::DispatchQueue::new("com.rustchatbot.skydrive.capture", None);
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(SCStream::alloc(), filter, config, None)
        };
        unsafe {
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*output),
                    SCStreamOutputType::Screen,
                    Some(&queue),
                )
                .map_err(|e| format!("addStreamOutput: {}", e.localizedDescription()))?;
        }
        *shared.stream.lock().unwrap() = Some(SendStream(stream.clone()));
        *shared.output.lock().unwrap() = Some(output);
        // Retain the sample-handler queue for the stream lifetime so callbacks keep arriving.
        *shared.sample_queue.lock().unwrap() = Some(queue);

        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let start_block = RcBlock::new(move |error: *mut NSError| {
            let result = if error.is_null() {
                Ok(())
            } else {
                Err(unsafe { (*error).localizedDescription().to_string() })
            };
            let _ = tx.send(result);
        });
        unsafe {
            stream.startCaptureWithCompletionHandler(Some(&start_block));
        }
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                stop_stream(&shared);
                return Err(format!("startCapture: {err}"));
            }
            Err(_) => {
                stop_stream(&shared);
                return Err("startCapture timed out".to_string());
            }
        }
        crate::log::info(format!(
            "stream started for display {} (gen {generation})",
            display.display_id
        ));

        // Idle watchdog: stop the stream once no capture has used it for a while.
        let watchdog = shared.clone();
        let spawned = std::thread::Builder::new()
            .name("skydrive-stream-idle".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_millis(250));
                    if !watchdog.active.load(Ordering::SeqCst) {
                        break;
                    }
                    if stream_idle_expired(
                        watchdog.last_used_ms.load(Ordering::SeqCst),
                        now_ms(),
                        STREAM_IDLE_TIMEOUT_MS,
                    ) {
                        crate::log::info("stream idle timeout; stopping capture stream");
                        stop_stream(&watchdog);
                        break;
                    }
                }
            });
        if let Err(err) = spawned {
            crate::log::warn(format!("stream watchdog spawn failed: {err}"));
        }

        *self.stream.lock().unwrap() = Some(StreamSession {
            display_id: display.display_id.clone(),
            shared,
        });
        Ok(())
    }
}

fn stop_stream(shared: &Arc<StreamShared>) {
    if !shared.active.swap(false, Ordering::SeqCst) {
        return;
    }
    let stream = shared.stream.lock().unwrap().take();
    if let Some(SendStream(stream)) = stream {
        let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
        let block = RcBlock::new(move |_error: *mut NSError| {
            let _ = tx.send(());
        });
        unsafe {
            stream.stopCaptureWithCompletionHandler(Some(&block));
        }
        let _ = rx.recv_timeout(Duration::from_millis(800));
    }
    *shared.output.lock().unwrap() = None;
    *shared.sample_queue.lock().unwrap() = None;
    shared.latest.lock().unwrap().take();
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

// ------------------------------------------------------- frontmost app helpers

fn running_candidate(app: &NSRunningApplication) -> FocusCandidate {
    FocusCandidate {
        pid: app.processIdentifier().max(0) as u32,
        app: app.bundleIdentifier().map(|s| s.to_string()),
        name: app.localizedName().map(|s| s.to_string()),
        path: running_bundle_path(app),
        title: None,
        bounds: None,
        layer: None,
        window_id: None,
    }
}

fn app_element_for_pid(pid: libc::pid_t) -> CFRetained<AXUIElement> {
    unsafe { objc2_application_services::AXUIElementCreateApplication(pid) }
}

fn ax_focused_application(system_wide: &AXUIElement) -> Option<CFRetained<AXUIElement>> {
    attr_element(system_wide, "AXFocusedApplication")
}

fn ax_app_pid(app: &AXUIElement) -> Option<libc::pid_t> {
    let mut pid: libc::pid_t = 0;
    let ptr = NonNull::new(&mut pid as *mut libc::pid_t)?;
    let err = unsafe { app.pid(ptr) };
    if err == AXError::Success && pid > 0 {
        Some(pid)
    } else {
        None
    }
}

/// Focused/main window of an application element (falls back to its first window).
fn ax_app_window(app: &AXUIElement) -> Option<CFRetained<AXUIElement>> {
    attr_element(app, "AXFocusedWindow")
        .or_else(|| attr_element(app, "AXMainWindow"))
        .or_else(|| {
            attr_objects(app, "AXWindows")
                .into_iter()
                .find_map(|item| item.downcast::<AXUIElement>().ok())
        })
}

fn ax_window_frame(window: &AXUIElement) -> Option<[f64; 4]> {
    let pos = attr_point(window, "AXPosition")?;
    let size = attr_size(window, "AXSize")?;
    Some([pos.x, pos.y, size.width, size.height])
}

fn ax_focus_candidate() -> Option<FocusCandidate> {
    let system_wide = unsafe { objc2_application_services::AXUIElementCreateSystemWide() };
    let app = ax_focused_application(&system_wide)?;
    let pid = ax_app_pid(&app)?;
    let mut candidate = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
        .map(|running| running_candidate(&running))
        .unwrap_or_else(|| FocusCandidate::new(pid as u32));
    if candidate.pid == 0 {
        candidate.pid = pid as u32;
    }
    if let Some(window) = ax_app_window(&app) {
        if candidate.title.is_none() {
            candidate.title = attr_string(&window, "AXTitle");
        }
        if candidate.bounds.is_none() {
            candidate.bounds = ax_window_frame(&window);
        }
    }
    Some(candidate)
}

fn workspace_focus_candidate() -> Option<FocusCandidate> {
    let workspace = NSWorkspace::sharedWorkspace();
    workspace
        .frontmostApplication()
        .map(|app| running_candidate(&app))
}

/// One on-screen window from CGWindowListCopyWindowInfo (front-to-back order).
#[derive(Debug, Clone)]
struct CgWindow {
    window_id: u64,
    pid: u32,
    layer: i64,
    title: Option<String>,
    bounds: [f64; 4],
}

fn cg_windows_on_screen() -> Vec<CgWindow> {
    let options =
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
    let Some(list) = CGWindowListCopyWindowInfo(options, kCGNullWindowID) else {
        return Vec::new();
    };
    let typed: &CFArray<CFType> = unsafe { list.as_opaque().cast_unchecked::<CFType>() };
    let (key_number, key_layer, key_pid, key_name, key_bounds) = unsafe {
        (
            kCGWindowNumber,
            kCGWindowLayer,
            kCGWindowOwnerPID,
            kCGWindowName,
            kCGWindowBounds,
        )
    };
    let mut out = Vec::new();
    for item in typed.iter() {
        let Ok(dict) = item.downcast::<CFDictionary>() else {
            continue;
        };
        let dict: &CFDictionary<CFString, CFType> = unsafe { dict.cast_unchecked() };
        let Some(layer) = dict
            .get(key_layer)
            .and_then(|v| v.downcast::<CFNumber>().ok())
            .and_then(|n| n.as_i64())
        else {
            continue;
        };
        let Some(pid) = dict
            .get(key_pid)
            .and_then(|v| v.downcast::<CFNumber>().ok())
            .and_then(|n| n.as_i64())
            .filter(|p| *p > 0)
        else {
            continue;
        };
        let Some(window_id) = dict
            .get(key_number)
            .and_then(|v| v.downcast::<CFNumber>().ok())
            .and_then(|n| n.as_i64())
            .filter(|v| *v >= 0)
            .map(|v| v as u64)
        else {
            continue;
        };
        let title = dict
            .get(key_name)
            .and_then(|v| v.downcast::<CFString>().ok())
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty());
        let bounds = dict
            .get(key_bounds)
            .and_then(|v| v.downcast::<CFDictionary>().ok())
            .and_then(|bd| {
                let mut rect = CGRect::default();
                let ok = unsafe {
                    CGRectMakeWithDictionaryRepresentation(Some(bd.as_opaque()), &mut rect)
                };
                if ok && rect.size.width > 0.0 && rect.size.height > 0.0 {
                    Some([
                        rect.origin.x,
                        rect.origin.y,
                        rect.size.width,
                        rect.size.height,
                    ])
                } else {
                    None
                }
            });
        let Some(bounds) = bounds else {
            continue;
        };
        out.push(CgWindow {
            window_id,
            pid: pid as u32,
            layer,
            title,
            bounds,
        });
    }
    out
}

fn cg_window_active(window: &CgWindow) -> ActiveWindowOut {
    let mut out = ActiveWindowOut {
        app: None,
        name: None,
        path: None,
        pid: window.pid,
        title: window.title.clone(),
        bounds: Some(window.bounds),
        layer: Some(window.layer),
        window_id: Some(window.window_id),
        source: "cg".into(),
        mismatch: None,
    };
    enrich_from_running(&mut out);
    out
}

/// Normal-layer (layer 0) on-screen windows of one process, front-to-back.
fn cg_windows_for_pid(pid: u32) -> Vec<CgWindow> {
    cg_windows_on_screen()
        .into_iter()
        .filter(|w| w.pid == pid && w.layer == 0)
        .collect()
}

fn describe_window_candidates(windows: &[ActiveWindowOut]) -> String {
    if windows.is_empty() {
        return "<none>".into();
    }
    windows
        .iter()
        .map(|w| {
            format!(
                "{:?} (window_id={})",
                w.title.clone().unwrap_or_default(),
                w.window_id
                    .map(|id| id.to_string())
                    .unwrap_or_else(|| "?".into())
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn frames_close(bounds: Option<&[f64; 4]>, frame: Option<&[f64; 4]>) -> bool {
    match (bounds, frame) {
        (Some(b), Some(f)) => (0..4).all(|i| (b[i] - f[i]).abs() <= 4.0),
        _ => false,
    }
}

fn ax_windows_of(app: &AXUIElement) -> Vec<CFRetained<AXUIElement>> {
    attr_objects(app, "AXWindows")
        .into_iter()
        .filter_map(|item| item.downcast::<AXUIElement>().ok())
        .collect()
}

/// AX window matching a CG window by frame bounds (preferred) or exact title.
fn ax_window_matching(app: &AXUIElement, cg: &CgWindow) -> Option<CFRetained<AXUIElement>> {
    let windows = ax_windows_of(app);
    if let Some(found) = windows.iter().find(|w| {
        let frame = ax_window_frame(w);
        frames_close(Some(&cg.bounds), frame.as_ref())
    }) {
        return Some(found.clone());
    }
    if let Some(title) = &cg.title {
        return windows
            .iter()
            .find(|w| attr_string(w, "AXTitle").as_deref() == Some(title.as_str()))
            .cloned();
    }
    None
}

/// First normal-layer (layer 0) on-screen window in CGWindowList front-to-back order.
fn cg_front_window() -> Option<FocusCandidate> {
    let window = cg_windows_on_screen().into_iter().find(|w| w.layer == 0)?;
    let running =
        NSRunningApplication::runningApplicationWithProcessIdentifier(window.pid as libc::pid_t);
    let mut candidate = running
        .as_deref()
        .map(running_candidate)
        .unwrap_or_else(|| FocusCandidate::new(window.pid));
    candidate.pid = window.pid;
    candidate.title = window.title;
    candidate.bounds = Some(window.bounds);
    candidate.layer = Some(window.layer);
    candidate.window_id = Some(window.window_id);
    Some(candidate)
}

fn resolve_focused_window() -> Option<ActiveWindowOut> {
    let cg = cg_front_window();
    if let Some(cg) = &cg {
        // The physically frontmost window is already known; only ask AX/NSWorkspace
        // for the disagreement note (cheaper than a full AX walk).
        let ax = ax_focus_candidate();
        let workspace = workspace_focus_candidate();
        let mut out = resolve_focus(&FocusInputs {
            ax,
            workspace,
            cg: Some(cg.clone()),
        })?;
        enrich_from_running(&mut out);
        return Some(out);
    }
    let inputs = FocusInputs {
        ax: ax_focus_candidate(),
        workspace: workspace_focus_candidate(),
        cg: None,
    };
    let mut out = resolve_focus(&inputs)?;
    enrich_from_running(&mut out);
    Some(out)
}

fn enrich_from_running(out: &mut ActiveWindowOut) {
    if out.app.is_some() && out.name.is_some() && out.path.is_some() {
        return;
    }
    if let Some(running) =
        NSRunningApplication::runningApplicationWithProcessIdentifier(out.pid as libc::pid_t)
    {
        if out.app.is_none() {
            out.app = running.bundleIdentifier().map(|s| s.to_string());
        }
        if out.name.is_none() {
            out.name = running.localizedName().map(|s| s.to_string());
        }
        if out.path.is_none() {
            out.path = running_bundle_path(&running);
        }
    }
}

/// Filesystem path of a running app's `.app` bundle (`/Applications/Terminal.app`).
fn running_bundle_path(app: &NSRunningApplication) -> Option<String> {
    app.bundleURL()
        .and_then(|url| url.path())
        .map(|p| p.to_string())
}

fn selector_matches_running_exact(app: &NSRunningApplication, selector: &AppSelector) -> bool {
    if let Some(pid) = selector.pid {
        if app.processIdentifier() != pid as libc::pid_t {
            return false;
        }
    }
    let wanted = selector_strings(selector);
    if wanted.is_empty() {
        return selector.pid.is_some();
    }
    let candidates = running_strings(app);
    wanted
        .iter()
        .any(|want| candidates.iter().any(|have| have == want))
}

fn selector_matches_running(app: &NSRunningApplication, selector: &AppSelector) -> bool {
    if let Some(pid) = selector.pid {
        if app.processIdentifier() != pid as libc::pid_t {
            return false;
        }
    }
    let wanted = selector_strings(selector);
    if wanted.is_empty() {
        return selector.pid.is_some();
    }
    let candidates = running_strings(app);
    wanted.iter().any(|want| {
        candidates
            .iter()
            .any(|have| have == want || (want.len() >= 3 && have.contains(want)))
    })
}

/// Lowercased selector values: bundle id, bundle path, app, name.
fn selector_strings(selector: &AppSelector) -> Vec<String> {
    [
        selector.bundle_id.as_deref(),
        selector.path.as_deref(),
        selector.app.as_deref(),
        selector.name.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .filter(|v| !v.is_empty())
    .map(str::to_ascii_lowercase)
    .collect()
}

/// Lowercased strings a running app can be matched against.
fn running_strings(app: &NSRunningApplication) -> Vec<String> {
    [
        app.bundleIdentifier().map(|s| s.to_string()),
        running_bundle_path(app),
        app.localizedName().map(|s| s.to_string()),
    ]
    .into_iter()
    .flatten()
    .filter(|v| !v.is_empty())
    .map(|v| v.to_ascii_lowercase())
    .collect()
}

fn find_running_app(selector: &AppSelector) -> Option<Retained<NSRunningApplication>> {
    if let Some(pid) = selector.pid {
        return NSRunningApplication::runningApplicationWithProcessIdentifier(pid as libc::pid_t)
            .filter(|app| !app.isTerminated());
    }
    let workspace = NSWorkspace::sharedWorkspace();
    let mut fuzzy: Option<Retained<NSRunningApplication>> = None;
    for app in workspace.runningApplications().iter() {
        // NSWorkspace can list an app briefly (or longer, if its NSRunningApplication
        // object outlives the process) while it is terminating. Matching the stale
        // pid made activate_app report a timeout even though the freshly launched
        // instance was already frontmost.
        if app.isTerminated() {
            continue;
        }
        // Exact matches win over substring matches so a name like "Terminal"
        // does not pick a look-alike app before the exact one.
        if selector_matches_running_exact(&app, selector) {
            return Some(app);
        }
        if fuzzy.is_none() && selector_matches_running(&app, selector) {
            fuzzy = Some(app);
        }
    }
    fuzzy
}

/// Bundle identifier for an application bundle at `path` (via NSBundle/Info.plist).
fn bundle_id_for_path(path: &str) -> Option<String> {
    let url = NSURL::fileURLWithPath(&NSString::from_str(path));
    NSBundle::bundleWithURL(&url)?
        .bundleIdentifier()
        .map(|s| s.to_string())
}

/// Resolve a selector to a bundle id: `bundle_id` as given, a `path` read from
/// the bundle, or a `name`/`app` looked up through LaunchServices.
fn resolve_bundle_id(selector: &AppSelector) -> Option<String> {
    if let Some(bundle) = selector
        .bundle_id
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
    {
        return Some(bundle.to_string());
    }
    if let Some(path) = selector
        .path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        if let Some(id) = bundle_id_for_path(path) {
            return Some(id);
        }
    }
    // `app` may itself be a path, a bundle id, or a name.
    if let Some(app) = selector
        .app
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty())
    {
        let classified = AppSelector::from_app_string(app);
        if let Some(path) = classified.path.as_deref() {
            if let Some(id) = bundle_id_for_path(path) {
                return Some(id);
            }
        }
        if let Some(bundle) = classified.bundle_id.as_deref() {
            return Some(bundle.to_string());
        }
    }
    let name = selector
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .or_else(|| selector.app.as_deref().map(str::trim))
        .filter(|n| !n.is_empty())?;
    let workspace = NSWorkspace::sharedWorkspace();
    let path = workspace.fullPathForApplication(&NSString::from_str(name))?;
    bundle_id_for_path(&path.to_string())
}

/// How `open_app` asks LaunchServices to launch the app.
enum LaunchTarget {
    BundleId(String),
    Path(String),
    Name(String),
}

fn launch_target(
    selector: &AppSelector,
    resolved_id: Option<&str>,
) -> Result<LaunchTarget, ApiError> {
    if let Some(id) = resolved_id {
        return Ok(LaunchTarget::BundleId(id.to_string()));
    }
    if let Some(path) = selector.path.clone().filter(|p| !p.trim().is_empty()) {
        return Ok(LaunchTarget::Path(path));
    }
    if let Some(app) = selector.app.clone().filter(|a| !a.trim().is_empty()) {
        let classified = AppSelector::from_app_string(&app);
        if classified.path.is_some() {
            return Ok(LaunchTarget::Path(app));
        }
        if let Some(bundle) = classified.bundle_id {
            return Ok(LaunchTarget::BundleId(bundle));
        }
    }
    if let Some(name) = selector.name.clone().filter(|n| !n.trim().is_empty()) {
        return Ok(LaunchTarget::Name(name));
    }
    if let Some(app) = selector.app.clone().filter(|a| !a.trim().is_empty()) {
        return Ok(LaunchTarget::Name(app));
    }
    Err(ApiError::bad_request(
        "open_app needs bundle_id, path, app, name, or pid",
    ))
}

/// Run `/usr/bin/open` for the launch target; falls back to name/path when
/// LaunchServices has no record of the bundle id.
fn run_open(target: &LaunchTarget) -> Result<(), ApiError> {
    let mut cmd = std::process::Command::new("/usr/bin/open");
    match target {
        LaunchTarget::BundleId(id) => {
            cmd.arg("-b").arg(id);
        }
        LaunchTarget::Path(path) => {
            cmd.arg(path);
        }
        LaunchTarget::Name(name) => {
            cmd.arg("-a").arg(name);
        }
    }
    let status = cmd
        .status()
        .map_err(|e| ApiError::new(ErrorCode::InputUnavailable, format!("open failed: {e}")))?;
    if status.success() {
        return Ok(());
    }
    Err(ApiError::new(
        ErrorCode::InputUnavailable,
        format!("open exited with {:?}", status.code()),
    ))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_idle_rule() {
        assert!(!stream_idle_expired(1_000, 1_500, 6_000));
        assert!(!stream_idle_expired(1_000, 6_999, 6_000));
        assert!(stream_idle_expired(1_000, 7_000, 6_000));
        assert!(stream_idle_expired(1_000, 100_000, 6_000));
    }
}
