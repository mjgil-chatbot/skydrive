// 0BSD — see LICENSE.
//! macOS HUD pill + click-through annotation overlay. Both windows are AppKit
//! panels created and pumped on the process main thread; failure is reported, never fatal.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use objc2::rc::Retained;
use objc2::{AnyThread, MainThreadMarker};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSEvent, NSImage, NSImageView, NSPanel, NSScreen, NSTextField,
    NSWindowStyleMask,
};
use objc2_foundation::{NSData, NSDate, NSPoint, NSRect, NSRunLoop, NSSize, NSString};

use crate::daemon::hud::{OverlayShape, OverlayState};

pub struct MacHud {
    panel: Retained<NSPanel>,
    label: Retained<NSTextField>,
    overlay_panel: Retained<NSPanel>,
    overlay_view: Retained<NSImageView>,
    frame: NSRect,
    main_top: f64,
}

impl MacHud {
    /// Create the overlays on the current (main) thread.
    pub fn create(initial: &str, anchor: &str) -> Result<Self, String> {
        unsafe {
            let Some(mtm) = MainThreadMarker::new() else {
                return Err("HUD requires the main thread".into());
            };
            let screen = NSScreen::mainScreen(mtm)
                .ok_or_else(|| "no screen available for HUD".to_string())?;
            let visible = screen.visibleFrame();
            let frame = screen.frame();
            let main_top = frame.origin.y + frame.size.height;

            let width = 180.0_f64;
            let height = 28.0_f64;
            let margin = 12.0_f64;
            let (x, y) = match anchor {
                "top-left" => (
                    visible.origin.x + margin,
                    visible.origin.y + visible.size.height - height - margin,
                ),
                "bottom-left" => (visible.origin.x + margin, visible.origin.y + margin),
                "bottom-right" => (
                    visible.origin.x + visible.size.width - width - margin,
                    visible.origin.y + margin,
                ),
                _ => (
                    visible.origin.x + visible.size.width - width - margin,
                    visible.origin.y + visible.size.height - height - margin,
                ),
            };

            let panel: Retained<NSPanel> = NSPanel::initWithContentRect_styleMask_backing_defer(
                mtm.alloc(),
                NSRect {
                    origin: NSPoint { x, y },
                    size: NSSize { width, height },
                },
                NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
                NSBackingStoreType::Buffered,
                false,
            );
            panel.setLevel(3); // NSFloatingWindowLevel
            panel.setIgnoresMouseEvents(true);
            panel.setOpaque(false);
            panel.setHasShadow(false);
            panel.setHidesOnDeactivate(false);

            let label: Retained<NSTextField> = NSTextField::initWithFrame(
                mtm.alloc(),
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, height)),
            );
            label.setStringValue(&NSString::from_str(initial));
            label.setBezeled(false);
            label.setDrawsBackground(false);
            label.setEditable(false);
            label.setSelectable(false);
            label.setTextColor(Some(&NSColor::whiteColor()));
            label.setFont(Some(&objc2_app_kit::NSFont::systemFontOfSize(12.0)));
            panel.setContentView(Some(&label));
            panel.setBackgroundColor(Some(&NSColor::colorWithRed_green_blue_alpha(
                0.0, 0.0, 0.0, 0.55,
            )));
            panel.orderFrontRegardless();

            // Full-screen transparent click-through overlay for annotation shapes.
            let overlay_panel: Retained<NSPanel> =
                NSPanel::initWithContentRect_styleMask_backing_defer(
                    mtm.alloc(),
                    frame,
                    NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
                    NSBackingStoreType::Buffered,
                    false,
                );
            overlay_panel.setLevel(25); // NSStatusWindowLevel
            overlay_panel.setIgnoresMouseEvents(true);
            overlay_panel.setOpaque(false);
            overlay_panel.setHasShadow(false);
            overlay_panel.setHidesOnDeactivate(false);
            overlay_panel.setBackgroundColor(Some(&NSColor::clearColor()));

            let overlay_view: Retained<NSImageView> = NSImageView::initWithFrame(
                mtm.alloc(),
                NSRect::new(NSPoint::new(0.0, 0.0), frame.size),
            );
            overlay_view.setEditable(false);
            overlay_panel.setContentView(Some(&overlay_view));
            overlay_panel.orderOut(None);

            Ok(Self {
                panel,
                label,
                overlay_panel,
                overlay_view,
                frame,
                main_top,
            })
        }
    }

    /// Pump the main-thread run loop, mirroring status text and overlay shapes.
    pub fn run(
        self,
        text: Arc<Mutex<String>>,
        overlay: Arc<Mutex<OverlayState>>,
        stop: Arc<AtomicBool>,
    ) {
        let mut last_text = String::new();
        let mut last_version: u64 = 0;
        while !stop.load(Ordering::SeqCst) {
            if let Ok(slot) = text.lock() {
                if *slot != last_text {
                    last_text = slot.clone();
                    unsafe {
                        self.label.setStringValue(&NSString::from_str(&last_text));
                    }
                }
            }

            // Expire / hover-clear annotations, repaint when the state version changes.
            let (render, clear_now) = {
                let mut state = overlay.lock().unwrap();
                let mut dirty = state.version != last_version;
                let mut clear = false;
                if !state.shapes.is_empty() {
                    if let Some(at) = state.auto_clear_at {
                        if Instant::now() >= at {
                            clear = true;
                        }
                    }
                    if state.hover_to_clear {
                        let loc = unsafe { NSEvent::mouseLocation() };
                        // AppKit mouse location -> global display points (top-left origin).
                        let gx = loc.x;
                        let gy = self.main_top - loc.y;
                        if state.shapes.iter().any(|s| s.contains(gx, gy)) {
                            clear = true;
                        }
                    }
                }
                if clear {
                    state.shapes.clear();
                    state.auto_clear_at = None;
                    state.version += 1;
                    dirty = true;
                }
                let render = if dirty && !state.shapes.is_empty() {
                    Some(render_overlay(&state.shapes, &self.frame, self.main_top))
                } else {
                    None
                };
                (render, clear && state.shapes.is_empty())
            };
            if let Ok(state) = overlay.lock() {
                last_version = state.version;
            }

            unsafe {
                if let Some((rgba, w, h)) = render {
                    let png = crate::png_util::encode_png(&rgba, w, h).ok();
                    let mut applied = false;
                    if let Some(png) = png {
                        let data = NSData::initWithBytes_length(
                            NSData::alloc(),
                            png.as_ptr() as *const std::ffi::c_void,
                            png.len(),
                        );
                        if let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) {
                            self.overlay_view.setImage(Some(&image));
                            self.overlay_panel.orderFrontRegardless();
                            applied = true;
                        }
                    }
                    if !applied {
                        self.overlay_panel.orderOut(None);
                    }
                } else if clear_now {
                    self.overlay_panel.orderOut(None);
                }
                if let Ok(state) = overlay.lock() {
                    if state.shapes.is_empty() {
                        self.overlay_panel.orderOut(None);
                    }
                }
            }

            let run_loop = NSRunLoop::currentRunLoop();
            let until = NSDate::dateWithTimeIntervalSinceNow(0.05);
            run_loop.runUntilDate(&until);
        }
        unsafe {
            self.panel.orderOut(None);
            self.overlay_panel.orderOut(None);
        }
    }
}

fn render_overlay(shapes: &[OverlayShape], frame: &NSRect, main_top: f64) -> (Vec<u8>, u32, u32) {
    let width = frame.size.width.round().max(1.0) as usize;
    let height = frame.size.height.round().max(1.0) as usize;
    let mut buf = vec![0u8; width * height * 4];
    let color = [255u8, 96, 48, 235];
    for shape in shapes {
        // Global display points (top-left origin) -> overlay window-local pixels.
        let to_local = |gx: f64, gy: f64| -> (f64, f64) {
            let lx = gx - frame.origin.x;
            let ly = main_top - gy - frame.origin.y;
            (lx, ly)
        };
        match shape {
            OverlayShape::Circle { x, y, r } => {
                let (cx, cy) = to_local(*x, *y);
                draw_circle(&mut buf, width, height, cx, cy, *r, color);
            }
            OverlayShape::Box { x, y, w, h } => {
                let (x0, y0) = to_local(*x, *y);
                let (x1, y1) = to_local(x + w, y + h);
                draw_line(&mut buf, width, height, x0, y0, x1, y0, color);
                draw_line(&mut buf, width, height, x1, y0, x1, y1, color);
                draw_line(&mut buf, width, height, x1, y1, x0, y1, color);
                draw_line(&mut buf, width, height, x0, y1, x0, y0, color);
            }
            OverlayShape::Arrow { from, to } => {
                let (x0, y0) = to_local(from.0, from.1);
                let (x1, y1) = to_local(to.0, to.1);
                draw_line(&mut buf, width, height, x0, y0, x1, y1, color);
                let angle = (y1 - y0).atan2(x1 - x0);
                let head = 14.0;
                for spread in [-0.45_f64, 0.45_f64] {
                    let ax = x1 - head * (angle + spread).cos();
                    let ay = y1 - head * (angle + spread).sin();
                    draw_line(&mut buf, width, height, x1, y1, ax, ay, color);
                }
            }
        }
    }
    (buf, width as u32, height as u32)
}

const STROKE: f64 = 1.4;

fn stamp(buf: &mut [u8], w: usize, h: usize, cx: f64, cy: f64, radius: f64, color: [u8; 4]) {
    let min_x = ((cx - radius).floor()) as i64;
    let max_x = ((cx + radius).ceil()) as i64;
    let min_y = ((cy - radius).floor()) as i64;
    let max_y = ((cy + radius).ceil()) as i64;
    for py in min_y..=max_y {
        if py < 0 || py >= h as i64 {
            continue;
        }
        for px in min_x..=max_x {
            if px < 0 || px >= w as i64 {
                continue;
            }
            let dx = px as f64 - cx;
            let dy = py as f64 - cy;
            if dx * dx + dy * dy <= radius * radius {
                let i = (py as usize * w + px as usize) * 4;
                buf[i..i + 4].copy_from_slice(&color);
            }
        }
    }
}

fn draw_line(
    buf: &mut [u8],
    w: usize,
    h: usize,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    color: [u8; 4],
) {
    let dist = ((x1 - x0).powi(2) + (y1 - y0).powi(2)).sqrt();
    let steps = (dist * 2.0).ceil().max(1.0) as usize;
    for step in 0..=steps {
        let t = step as f64 / steps as f64;
        let x = x0 + (x1 - x0) * t;
        let y = y0 + (y1 - y0) * t;
        stamp(buf, w, h, x, y, STROKE, color);
    }
}

fn draw_circle(buf: &mut [u8], w: usize, h: usize, cx: f64, cy: f64, r: f64, color: [u8; 4]) {
    let steps = ((2.0 * std::f64::consts::PI * r.max(1.0)) * 2.0)
        .ceil()
        .max(24.0) as usize;
    let mut prev: Option<(f64, f64)> = None;
    for step in 0..=steps {
        let t = step as f64 / steps as f64 * 2.0 * std::f64::consts::PI;
        let p = (cx + r * t.cos(), cy + r * t.sin());
        if let Some(q) = prev {
            draw_line(buf, w, h, q.0, q.1, p.0, p.1, color);
        }
        prev = Some(p);
    }
}
