// 0BSD — see LICENSE.
//! macOS status pill: a borderless, click-through, non-activating NSPanel.
//! Created and pumped on the process main thread; failure is reported, never fatal.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use objc2::rc::Retained;
use objc2::MainThreadMarker;
use objc2_app_kit::{NSBackingStoreType, NSColor, NSPanel, NSScreen, NSTextField, NSWindowStyleMask};
use objc2_foundation::{NSDate, NSPoint, NSRect, NSRunLoop, NSSize, NSString};

pub struct MacHud {
    panel: Retained<NSPanel>,
    label: Retained<NSTextField>,
}

impl MacHud {
    /// Create the overlay on the current (main) thread.
    pub fn create(initial: &str) -> Result<Self, String> {
        unsafe {
            let Some(mtm) = MainThreadMarker::new() else {
                return Err("HUD requires the main thread".into());
            };
            let screen = NSScreen::mainScreen(mtm)
                .ok_or_else(|| "no screen available for HUD".to_string())?;
            let visible = screen.visibleFrame();
            let width = 180.0_f64;
            let height = 28.0_f64;
            let x = visible.origin.x + visible.size.width - width - 12.0;
            let y = visible.origin.y + visible.size.height - height - 12.0;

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
            Ok(Self { panel, label })
        }
    }

    /// Pump the main-thread run loop, mirroring `text` into the label, until `stop`.
    pub fn run(self, text: Arc<Mutex<String>>, stop: Arc<AtomicBool>) {
        let mut last = String::new();
        while !stop.load(Ordering::SeqCst) {
            if let Ok(slot) = text.lock() {
                if *slot != last {
                    last = slot.clone();
                    unsafe {
                        self.label.setStringValue(&NSString::from_str(&last));
                    }
                }
            }
            let run_loop = NSRunLoop::currentRunLoop();
            let until = NSDate::dateWithTimeIntervalSinceNow(0.05);
            run_loop.runUntilDate(&until);
        }
        unsafe {
            self.panel.orderOut(None);
        }
    }
}

#[allow(dead_code)]
fn _unused(_: Duration) {}
