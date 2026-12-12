//! The preview window off macOS: a winit window whose events [`Preview::pump`] delivers from the
//! main thread's loop, between Chromium's turns, without blocking.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::platform::pump_events::{EventLoopExtPumpEvents as _, PumpStatus};
use winit::window::{Window, WindowId};

use super::{PreviewSink, Shared};
use crate::gpu::Gpu;

/// How long [`Preview::new`] waits for the window to open.
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);

/// The preview window, on the main thread.
pub struct Preview {
    event_loop: EventLoop<()>,
    handler: Handler,
}

struct Handler {
    gpu: Gpu,
    title: String,
    shared: Arc<Mutex<Shared>>,
    window: Option<Arc<Window>>,
    error: Option<String>,
    closed: bool,
}

impl Handler {
    fn close(&mut self) {
        self.closed = true;
        let mut shared = self.shared.lock().expect("preview");
        shared.closed = true;
        // The surface goes before the window it draws to.
        shared.surface = None;
        drop(shared);
        self.window = None;
    }
}

impl ApplicationHandler for Handler {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() || self.closed {
            return;
        }
        let attributes =
            Window::default_attributes().with_title(&self.title).with_inner_size(LogicalSize::new(960.0, 540.0));
        let window = match event_loop.create_window(attributes) {
            Ok(window) => Arc::new(window),
            Err(error) => {
                self.error = Some(error.to_string());
                return;
            }
        };
        match self.gpu.instance.create_surface(Arc::clone(&window)) {
            Ok(surface) => {
                let size = window.inner_size();
                let mut shared = self.shared.lock().expect("preview");
                shared.surface = Some(surface);
                shared.size = (size.width, size.height);
            }
            Err(error) => {
                self.error = Some(error.to_string());
                return;
            }
        }
        self.window = Some(window);
    }

    fn window_event(&mut self, _event_loop: &ActiveEventLoop, _window: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested | WindowEvent::Destroyed => self.close(),
            WindowEvent::Resized(size) => self.shared.lock().expect("preview").size = (size.width, size.height),
            _ => {}
        }
    }
}

impl Preview {
    /// Opens the preview window, and the sink the runtime draws to. Call on the main thread.
    /// `_pump_events` is for macOS: here [`pump`](Self::pump) always delivers the window's events.
    pub fn new(gpu: &Gpu, title: &str, _pump_events: bool) -> Result<(Self, PreviewSink), String> {
        let event_loop = EventLoop::new().map_err(|error| error.to_string())?;
        let shared = Arc::new(Mutex::new(Shared::default()));
        let handler = Handler {
            gpu: gpu.clone(),
            title: title.to_owned(),
            shared: Arc::clone(&shared),
            window: None,
            error: None,
            closed: false,
        };
        let mut preview = Self { event_loop, handler };
        // The window opens once the event loop starts.
        let deadline = Instant::now() + OPEN_TIMEOUT;
        while preview.handler.window.is_none() {
            if let Some(error) = preview.handler.error.take() {
                return Err(error);
            }
            if Instant::now() > deadline {
                return Err("the window did not open".into());
            }
            if let PumpStatus::Exit(_) =
                preview.event_loop.pump_app_events(Some(Duration::from_millis(10)), &mut preview.handler)
            {
                return Err("the window's event loop ended".into());
            }
        }
        Ok((preview, PreviewSink::new(&shared)))
    }

    /// Delivers the window's waiting events and follows its size, without blocking. `false` once
    /// the window is closed.
    pub fn pump(&mut self) -> bool {
        if !self.handler.closed
            && let PumpStatus::Exit(_) = self.event_loop.pump_app_events(Some(Duration::ZERO), &mut self.handler)
        {
            self.handler.close();
        }
        !self.handler.closed
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.handler.close();
    }
}
