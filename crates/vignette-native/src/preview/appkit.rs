//! The preview window on macOS: a plain AppKit window. With Chromium running, its pump delivers
//! the window's events; without it, [`Preview::pump`] does.
#![allow(unsafe_code)]

use std::sync::{Arc, Mutex};

use super::{PreviewSink, Shared};
use crate::gpu::Gpu;

/// The preview window, on the main thread.
pub struct Preview {
    window: objc2::rc::Retained<objc2_app_kit::NSWindow>,
    shared: Arc<Mutex<Shared>>,
    /// Whether [`pump`](Self::pump) delivers AppKit's events (no Chromium pump does).
    pump_events: bool,
}

impl Preview {
    /// Opens the preview window, and the sink the runtime draws to. Call on the main thread, after
    /// Chromium starts if it does; `pump_events` when nothing else pumps AppKit's events.
    pub fn new(gpu: &Gpu, title: &str, pump_events: bool) -> Result<(Self, PreviewSink), String> {
        use objc2::{MainThreadMarker, MainThreadOnly as _};
        use objc2_app_kit::{
            NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSWindow, NSWindowStyleMask,
        };
        use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

        let main = MainThreadMarker::new().ok_or("the preview must open on the main thread")?;
        let app = NSApplication::sharedApplication(main);
        app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
        if pump_events {
            app.finishLaunching();
        }
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable
            | NSWindowStyleMask::Resizable;
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(960.0, 540.0));
        // SAFETY: on the main thread; the window is not released when closed, so `window` stays
        // valid for the surface, which is dropped first.
        let window = unsafe {
            let window = NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(main),
                frame,
                style,
                NSBackingStoreType::Buffered,
                false,
            );
            window.setReleasedWhenClosed(false);
            window
        };
        window.setTitle(&NSString::from_str(title));
        window.center();
        window.makeKeyAndOrderFront(None);
        app.activate();

        let view = window.contentView().ok_or("the window has no content view")?;
        let pointer = std::ptr::NonNull::new(objc2::rc::Retained::as_ptr(&view).cast_mut().cast())
            .ok_or("the content view is null")?;
        let target = wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: Some(wgpu::rwh::RawDisplayHandle::AppKit(wgpu::rwh::AppKitDisplayHandle::new())),
            raw_window_handle: wgpu::rwh::RawWindowHandle::AppKit(wgpu::rwh::AppKitWindowHandle::new(pointer)),
        };
        // SAFETY: the view outlives the surface: the window keeps it, and `Preview` keeps the window
        // until the surface is dropped.
        let surface = unsafe { gpu.instance.create_surface_unsafe(target) }.map_err(|error| error.to_string())?;
        let shared = Arc::new(Mutex::new(Shared { surface: Some(surface), ..Default::default() }));
        let sink = PreviewSink::new(&shared);
        let mut preview = Self { window, shared, pump_events };
        preview.measure();
        Ok((preview, sink))
    }

    /// Delivers AppKit's waiting events (when asked to) and follows the window's size, without
    /// blocking. `false` once the window is closed.
    pub fn pump(&mut self) -> bool {
        if self.pump_events {
            use objc2_app_kit::{NSApplication, NSEventMask};
            use objc2_foundation::{NSDate, NSDefaultRunLoopMode};
            if let Some(main) = objc2::MainThreadMarker::new() {
                let app = NSApplication::sharedApplication(main);
                let past = NSDate::distantPast();
                // SAFETY: a static AppKit constant.
                let mode = unsafe { NSDefaultRunLoopMode };
                while let Some(event) =
                    app.nextEventMatchingMask_untilDate_inMode_dequeue(NSEventMask::Any, Some(&past), mode, true)
                {
                    app.sendEvent(&event);
                }
            }
        }
        if !self.window.isVisible() && !self.window.isMiniaturized() {
            let mut shared = self.shared.lock().expect("preview");
            shared.closed = true;
            shared.surface = None;
            return false;
        }
        self.measure();
        true
    }

    fn measure(&mut self) {
        let Some(view) = self.window.contentView() else { return };
        let bounds = view.bounds();
        let scale = self.window.backingScaleFactor();
        let size = ((bounds.size.width * scale).round() as u32, (bounds.size.height * scale).round() as u32);
        self.shared.lock().expect("preview").size = size;
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        // The surface goes before the window that holds its view.
        self.shared.lock().expect("preview").surface = None;
        self.window.close();
    }
}
