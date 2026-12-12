//! Chromium, through CEF: offscreen pages whose paints become a source's pictures (shared
//! textures imported into wgpu, or pixels) and whose sound goes to its mixer channel.
//!
//! CEF lives on the main thread. [`start`] loads and initializes it there; [`Chromium::run`] then
//! pumps its message loop, and carries out what [`WebHost`] handles, from any thread, ask of it.
//! CEF's files sit beside the executable, as `vignette-native-bundle` lays them out: on macOS the
//! app bundle's framework and helper apps; elsewhere `libcef` and its resources, and
//! `vignette-native-helper`, in the executable's directory.
#![allow(unsafe_code)]

#[cfg(target_os = "macos")]
mod damage;

use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::Duration;

use cef::{
    App, AudioHandler, AudioParameters, Browser, BrowserSettings, Client, CommandLine, ImplApp, ImplAudioHandler,
    ImplBrowser, ImplBrowserHost, ImplClient, ImplCommandLine, ImplFrame, ImplLifeSpanHandler, ImplLoadHandler,
    ImplRenderHandler, LifeSpanHandler, LoadHandler, PaintElementType, RenderHandler, ScreenInfo, WindowInfo, WrapApp,
    WrapAudioHandler, WrapClient, WrapLifeSpanHandler, WrapLoadHandler, WrapRenderHandler, wrap_app,
    wrap_audio_handler, wrap_client, wrap_life_span_handler, wrap_load_handler, wrap_render_handler,
};

use cef::rc::Rc as _;

use crate::audio::AudioOutput;
use crate::gpu::Gpu;
use crate::video::{CpuFrame, PixelFormat, VideoFrame, VideoOutput};

/// How often the main thread pumps CEF and reads commands.
pub const PUMP_INTERVAL: Duration = Duration::from_millis(4);

/// Why Chromium is not available.
#[derive(Debug, thiserror::Error)]
pub enum WebError {
    /// CEF's files are not beside the executable: run the bundled runtime.
    #[error("Chromium is not available: {0} not found (run vignette-native as vignette-native-bundle lays it out)")]
    NotBundled(PathBuf),
    /// CEF failed to start.
    #[error("Chromium failed to start: {0}")]
    Failed(String),
}

/// What to open.
#[derive(Debug, Clone)]
pub struct PageOptions {
    /// The URL.
    pub url: String,
    /// The viewport, in CSS pixels.
    pub width: u32,
    /// The viewport, in CSS pixels.
    pub height: u32,
    /// Paints per second.
    pub frame_rate: u32,
    /// Where its pictures go.
    pub video: VideoOutput,
    /// Where its sound goes.
    pub audio: AudioOutput,
}

enum Command {
    Open(u64, PageOptions, Arc<AtomicBool>),
    Navigate(u64, String),
    Resize(u64, u32, u32),
    Visible(u64, bool),
    Script(u64, String),
    Close(u64),
    Shutdown,
}

/// A handle on Chromium, usable from any thread. Cloning shares it.
#[derive(Debug, Clone)]
pub struct WebHost {
    commands: Sender<Command>,
    waiting: Arc<AtomicBool>,
    next: Arc<AtomicU64>,
}

impl WebHost {
    fn send(&self, command: Command) {
        if self.commands.send(command).is_ok() {
            self.waiting.store(true, Ordering::Release);
        }
    }

    /// Opens a page; it closes when the returned [`Page`] is dropped.
    pub fn open(&self, options: PageOptions) -> Page {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let retired = Arc::new(AtomicBool::new(false));
        self.send(Command::Open(id, options, Arc::clone(&retired)));
        Page { id, host: self.clone(), retired }
    }

    /// Closes every page and ends [`Chromium::run`].
    pub fn shutdown(&self) {
        self.send(Command::Shutdown);
    }
}

/// One open page.
#[derive(Debug)]
pub struct Page {
    id: u64,
    host: WebHost,
    retired: Arc<AtomicBool>,
}

impl Page {
    /// Loads another URL.
    pub fn navigate(&self, url: &str) {
        self.host.send(Command::Navigate(self.id, url.to_owned()));
    }

    /// Changes the viewport.
    pub fn resize(&self, width: u32, height: u32) {
        self.host.send(Command::Resize(self.id, width, height));
    }

    /// Pauses painting without navigating away or losing the page's state.
    pub(crate) fn set_visible(&self, visible: bool) {
        self.host.send(Command::Visible(self.id, visible));
    }

    /// Runs JavaScript in the page's main frame.
    pub fn run_script(&self, code: &str) {
        self.host.send(Command::Script(self.id, code.to_owned()));
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        // A busy CEF pump may not have returned to its command reader yet.
        self.retired.store(true, Ordering::Release);
        self.host.send(Command::Close(self.id));
    }
}

/// Chromium, initialized on the main thread, waiting to [run](Self::run) there.
pub struct Chromium {
    commands: Receiver<Command>,
    waiting: Arc<AtomicBool>,
    gpu: Gpu,
    pages: HashMap<u64, Open>,
    open_count: Rc<Cell<usize>>,
    shutting_down: bool,
}

/// Loads and initializes CEF. Call it on the main thread, first thing.
pub fn start(gpu: Gpu, dir: &Path) -> Result<(WebHost, Chromium), WebError> {
    #[cfg(target_os = "macos")]
    let bundle = Bundle::locate()?;
    #[cfg(target_os = "macos")]
    bundle.load_framework()?;
    let _ = cef::api_hash(cef::sys::CEF_API_VERSION_LAST, 0);
    let args = cef::args::Args::new();
    let mut app = AppBuilder::build();
    let code = cef::execute_process(Some(args.as_main_args()), Some(&mut app), std::ptr::null_mut());
    if code >= 0 {
        // Run as a CEF subprocess: it has done its work.
        std::process::exit(code);
    }
    let cache = dir.join("chromium");
    let mut settings = cef::Settings {
        no_sandbox: 1,
        windowless_rendering_enabled: 1,
        external_message_pump: 1,
        root_cache_path: cache.to_string_lossy().as_ref().into(),
        log_severity: cef::LogSeverity::WARNING,
        background_color: 0,
        // The runtime handles SIGINT and SIGTERM itself.
        disable_signal_handlers: 1,
        ..Default::default()
    };
    // Chromium's other processes run the helper, so they never reach the command line's parser.
    #[cfg(target_os = "macos")]
    let helper = bundle.helper()?;
    #[cfg(not(target_os = "macos"))]
    let helper = helper_path()?;
    settings.browser_subprocess_path = helper.to_string_lossy().as_ref().into();
    #[cfg(target_os = "macos")]
    {
        // CEF otherwise takes the outermost `.app` in the executable's path as the main bundle and
        // looks for its framework there, which fails a CHECK in `cef_initialize` when this bundle
        // sits inside another app's. It passes both on to its other processes.
        settings.main_bundle_path = bundle.app.to_string_lossy().as_ref().into();
        settings.framework_dir_path = bundle.framework.to_string_lossy().as_ref().into();
    }
    if cef::initialize(Some(args.as_main_args()), Some(&settings), Some(&mut app), std::ptr::null_mut()) != 1 {
        return Err(WebError::Failed("CefInitialize returned false".into()));
    }
    let (commands, receiver) = std::sync::mpsc::channel();
    let waiting = Arc::new(AtomicBool::new(false));
    Ok((
        WebHost { commands, waiting: Arc::clone(&waiting), next: Arc::new(AtomicU64::new(1)) },
        Chromium {
            commands: receiver,
            waiting,
            gpu,
            pages: HashMap::new(),
            open_count: Rc::new(Cell::new(0)),
            shutting_down: false,
        },
    ))
}

/// The helper Chromium runs its other processes with: `vignette-native-helper` beside the
/// executable. (On macOS, [`Bundle::helper`].)
#[cfg(not(target_os = "macos"))]
fn helper_path() -> Result<PathBuf, WebError> {
    let exe = std::env::current_exe().map_err(|error| WebError::Failed(error.to_string()))?;
    let helper = exe.with_file_name(format!("vignette-native-helper{}", std::env::consts::EXE_SUFFIX));
    if helper.is_file() { Ok(helper) } else { Err(WebError::NotBundled(helper)) }
}

/// The app bundle this executable runs from, `<app>/Contents/MacOS/<executable>`, and CEF's
/// framework in it.
#[cfg(target_os = "macos")]
struct Bundle {
    app: PathBuf,
    framework: PathBuf,
}

#[cfg(target_os = "macos")]
impl Bundle {
    fn locate() -> Result<Self, WebError> {
        let exe = std::env::current_exe()
            .and_then(|exe| exe.canonicalize())
            .map_err(|error| WebError::Failed(error.to_string()))?;
        let app = exe.ancestors().nth(3).unwrap_or(Path::new("/")).to_path_buf();
        let framework = app.join("Contents/Frameworks/Chromium Embedded Framework.framework");
        if !framework.is_dir() {
            return Err(WebError::NotBundled(framework));
        }
        Ok(Self { app, framework })
    }

    fn load_framework(&self) -> Result<(), WebError> {
        let library = self.framework.join("Chromium Embedded Framework");
        use std::os::unix::ffi::OsStrExt as _;
        let path = std::ffi::CString::new(library.as_os_str().as_bytes())
            .map_err(|error| WebError::Failed(error.to_string()))?;
        // SAFETY: a NUL-terminated path that outlives the call.
        if cef::load_library(Some(unsafe { &*path.as_ptr().cast() })) != 1 {
            return Err(WebError::Failed(format!("could not load {}", library.display())));
        }
        Ok(())
    }

    /// The bundle's base helper app, named for the bundle's main executable (CEF would otherwise
    /// name it for this one, which differs for the other executables in the bundle); Chromium
    /// finds its GPU, renderer and other variants beside it.
    fn helper(&self) -> Result<PathBuf, WebError> {
        let frameworks = self.app.join("Contents/Frameworks");
        let helper = std::fs::read_dir(&frameworks).ok().and_then(|entries| {
            entries.flatten().find_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                let stem = name.strip_suffix(" Helper.app")?;
                Some(entry.path().join("Contents/MacOS").join(format!("{stem} Helper")))
            })
        });
        helper.filter(|helper| helper.is_file()).ok_or(WebError::NotBundled(frameworks.join("<name> Helper.app")))
    }
}

/// CEF may keep delivering paints for a hidden page playing audio. The render and load
/// callbacks run on the UI thread together with the commands below.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Painting {
    Visible,
    Hidden,
    /// Capture the new document once, replacing the old picture before the next reveal.
    Refresh,
    Closed,
}

struct Open {
    browser: Browser,
    deferred: Rc<Cell<bool>>,
    painting: Rc<Cell<Painting>>,
    size: Rc<Cell<(i32, i32)>>,
}

impl Chromium {
    /// Pumps CEF and serves commands until [`WebHost::shutdown`], then closes every page and
    /// shuts CEF down.
    pub fn run(mut self) {
        while self.step() {
            std::thread::sleep(PUMP_INTERVAL);
        }
        self.finish();
    }

    /// One turn: pumps CEF once and carries out every waiting command. `false` once shut down and
    /// every page has closed; then call [`finish`](Self::finish). For hosts that run their own
    /// main-thread loop, such as the preview's.
    pub fn step(&mut self) -> bool {
        cef::do_message_loop_work();
        // Clear before draining, so a command arriving during the drain can wake the next pump.
        let interrupted = self.waiting.swap(false, Ordering::AcqRel);
        loop {
            match self.commands.try_recv() {
                Ok(Command::Open(id, options, retired)) if !self.shutting_down && !retired.load(Ordering::Acquire) => {
                    if let Some(open) = self.open(&options, retired) {
                        self.pages.insert(id, open);
                    }
                }
                Ok(Command::Open(..)) => {}
                Ok(Command::Navigate(id, url)) => {
                    if let Some(frame) = self.pages.get(&id).and_then(|open| open.browser.main_frame()) {
                        frame.load_url(Some(&url.as_str().into()));
                    }
                }
                Ok(Command::Resize(id, width, height)) => {
                    if let Some(open) = self.pages.get(&id) {
                        open.size.set((width as i32, height as i32));
                        if let Some(host) = open.browser.host() {
                            host.was_resized();
                        }
                    }
                }
                Ok(Command::Visible(id, visible)) => {
                    if let Some(open) = self.pages.get(&id)
                        && let Some(host) = open.browser.host()
                    {
                        open.painting.set(if visible { Painting::Visible } else { Painting::Hidden });
                        host.was_hidden(i32::from(!visible));
                        if visible {
                            // A static page may have changed while Chromium was not painting it.
                            host.invalidate(PaintElementType::default());
                        }
                    }
                }
                Ok(Command::Script(id, code)) => {
                    if let Some(frame) = self.pages.get(&id).and_then(|open| open.browser.main_frame()) {
                        frame.execute_java_script(Some(&code.as_str().into()), None, 0);
                    }
                }
                Ok(Command::Close(id)) => {
                    if let Some(open) = self.pages.remove(&id)
                        && let Some(host) = open.browser.host()
                    {
                        open.painting.set(Painting::Closed);
                        host.close_browser(1);
                    }
                }
                Ok(Command::Shutdown) | Err(TryRecvError::Disconnected) => {
                    if !self.shutting_down {
                        self.shutting_down = true;
                        for (_, open) in self.pages.drain() {
                            open.painting.set(Painting::Closed);
                            if let Some(host) = open.browser.host() {
                                host.close_browser(1);
                            }
                        }
                    }
                    break;
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        if interrupted {
            // A skipped frame might have been the only paint for a static page.
            for open in self.pages.values() {
                if open.deferred.replace(false)
                    && open.painting.get() != Painting::Hidden
                    && let Some(host) = open.browser.host()
                {
                    host.invalidate(PaintElementType::default());
                }
            }
        }
        !(self.shutting_down && self.open_count.get() == 0)
    }

    /// Lets the closed pages' last tasks run, then shuts CEF down.
    pub fn finish(self) {
        for _ in 0..50 {
            cef::do_message_loop_work();
            std::thread::sleep(PUMP_INTERVAL);
        }
        cef::shutdown();
    }

    fn open(&self, options: &PageOptions, retired: Arc<AtomicBool>) -> Option<Open> {
        let open_count = &self.open_count;
        let size = Rc::new(Cell::new((options.width.max(1) as i32, options.height.max(1) as i32)));
        let painting = Rc::new(Cell::new(Painting::Visible));
        let load = LoadHandlerBuilder::new(Rc::clone(&painting));
        let deferred = Rc::new(Cell::new(false));
        let render = RenderHandlerBuilder::build(Paint {
            #[cfg(target_os = "macos")]
            previous: Rc::default(),
            waiting: Arc::clone(&self.waiting),
            deferred: Rc::clone(&deferred),
            retired: Arc::clone(&retired),
            painting: Rc::clone(&painting),
            size: Rc::clone(&size),
            video: options.video.clone(),
            gpu: self.gpu.clone(),
        });
        let audio = AudioHandlerBuilder::build(Sound {
            retired,
            audio: options.audio.clone(),
            channels: Rc::new(Cell::new(2)),
            rate: Rc::new(Cell::new(crate::audio::SAMPLE_RATE)),
        });
        let life = LifeSpanHandlerBuilder::build(Life { open_count: Rc::clone(open_count) });
        let mut client = ClientBuilder::build(render, audio, life, load);
        let window = WindowInfo { windowless_rendering_enabled: 1, shared_texture_enabled: 1, ..Default::default() };
        let settings = BrowserSettings {
            windowless_frame_rate: options.frame_rate.clamp(1, 60) as i32,
            background_color: 0,
            ..Default::default()
        };
        let browser = cef::browser_host_create_browser_sync(
            Some(&window),
            Some(&mut client),
            Some(&options.url.as_str().into()),
            Some(&settings),
            None,
            None,
        )?;
        open_count.set(open_count.get() + 1);
        Some(Open { browser, size, painting, deferred })
    }
}

wrap_app! {
    struct AppBuilder;

    impl App {
        fn on_before_command_line_processing(
            &self,
            _process_type: Option<&cef::CefStringUtf16>,
            command_line: Option<&mut CommandLine>,
        ) {
            let Some(command_line) = command_line else { return };
            for switch in [
                "no-startup-window",
                "noerrdialogs",
                "hide-crash-restore-bubble",
                "use-mock-keychain",
                "hide-scrollbars",
                "disable-background-timer-throttling",
                "disable-renderer-backgrounding",
                "disable-backgrounding-occluded-windows",
            ] {
                command_line.append_switch(Some(&switch.into()));
            }
            // With no display, Chromium renders through its headless platform; pages are
            // offscreen either way.
            #[cfg(target_os = "linux")]
            if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
                command_line.append_switch_with_value(Some(&"ozone-platform".into()), Some(&"headless".into()));
            }
            // One renderer process per site, not per page: every text page is a `file:` page and every
            // frame page comes from the composer, so a show with many of them shares a process or two
            // (100 text sources: 0.9 GB rather than 12 GB; 32 same-site animated pages: 0.8 GB rather
            // than 4.7 GB, still painting every frame). Pages of different sites stay apart.
            command_line.append_switch(Some(&"process-per-site".into()));
            // Pages play media without a click, as OBS's browser source lets them.
            command_line.append_switch_with_value(
                Some(&"autoplay-policy".into()),
                Some(&"no-user-gesture-required".into()),
            );
        }
    }
}

impl AppBuilder {
    fn build() -> App {
        Self::new()
    }
}

wrap_load_handler! {
    struct LoadHandlerBuilder {
        painting: Rc<Cell<Painting>>,
    }

    impl LoadHandler {
        fn on_loading_state_change(
            &self,
            browser: Option<&mut Browser>,
            is_loading: ::std::os::raw::c_int,
            _can_go_back: ::std::os::raw::c_int,
            _can_go_forward: ::std::os::raw::c_int,
        ) {
            // A hidden page can finish its first load or navigate while suspended. Let its
            // layout run and wait for one new picture before going back to sleep.
            if is_loading == 0 && self.painting.get() == Painting::Hidden
                && let Some(host) = browser.and_then(|browser| browser.host())
            {
                self.painting.set(Painting::Refresh);
                host.was_hidden(0);
            }
        }
    }
}

#[derive(Clone)]
struct Paint {
    #[cfg(target_os = "macos")]
    previous: Rc<Cell<Option<damage::Previous>>>,
    waiting: Arc<AtomicBool>,
    retired: Arc<AtomicBool>,
    deferred: Rc<Cell<bool>>,
    painting: Rc<Cell<Painting>>,
    size: Rc<Cell<(i32, i32)>>,
    video: VideoOutput,
    gpu: Gpu,
}

impl Paint {
    fn enabled(&self) -> bool {
        if self.retired.load(Ordering::Acquire) || !matches!(self.painting.get(), Painting::Visible | Painting::Refresh)
        {
            return false;
        }
        // Import waits for the GPU before returning CEF's surface. Under load a continuous
        // stream of such waits can prevent do_message_loop_work from ever returning.
        if self.waiting.load(Ordering::Acquire) {
            self.deferred.set(true);
            return false;
        }
        true
    }

    fn publish(&self, browser: Option<&mut Browser>, texture: wgpu::Texture, _info: &cef::AcceleratedPaintInfo) {
        #[cfg(target_os = "macos")]
        if _info.extra.has_capture_counter != 0 {
            self.previous
                .set(Some(damage::Previous { texture: texture.clone(), counter: _info.extra.capture_counter }));
        }
        self.present(browser, VideoFrame::Texture { texture, premultiplied: true });
    }

    fn present(&self, browser: Option<&mut Browser>, frame: VideoFrame) {
        if self.retired.load(Ordering::Acquire) {
            return;
        }
        self.video.present(frame);
        if self.painting.get() == Painting::Refresh
            && let Some(host) = browser.and_then(|browser| browser.host())
        {
            self.painting.set(Painting::Hidden);
            host.was_hidden(1);
        }
    }
}

wrap_render_handler! {
    struct RenderHandlerBuilder {
        paint: Paint,
    }

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut cef::Rect>) {
            if let Some(rect) = rect {
                let (width, height) = self.paint.size.get();
                rect.x = 0;
                rect.y = 0;
                rect.width = width;
                rect.height = height;
            }
        }

        fn screen_info(&self, _browser: Option<&mut Browser>, screen_info: Option<&mut ScreenInfo>) -> ::std::os::raw::c_int {
            let Some(screen_info) = screen_info else { return 0 };
            screen_info.device_scale_factor = 1.0;
            1
        }

        fn on_accelerated_paint(
            &self,
            browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[cef::Rect]>,
            info: Option<&cef::AcceleratedPaintInfo>,
        ) {
            if type_ != PaintElementType::default() {
                return;
            }
            // Taking the previous frame invalidates it on any skipped or failed paint.
            #[cfg(target_os = "macos")]
            let previous = self.paint.previous.take();
            let Some(info) = info else { return };
            if !self.paint.enabled() {
                return;
            }
            #[cfg(target_os = "macos")]
            if let Some(frame) = previous
                // SAFETY: the surface belongs to this callback, which has not returned.
                && unsafe { frame.update(info, _dirty_rects, &self.paint.gpu.queue) }
            {
                self.paint.publish(browser, frame.texture, info);
                return;
            }
            let handle = cef::osr_texture_import::SharedTextureHandle::new(info);
            // SAFETY: called inside CEF's paint callback with its current frame; the device is the
            // runtime's (Metal, Direct3D 12 or Vulkan), on the GPU CEF renders with.
            match unsafe { handle.import_texture(&self.paint.gpu.device, &self.paint.gpu.queue) } {
                Ok(texture) => self.paint.publish(browser, texture, info),
                Err(error) => tracing::warn!("importing a page's paint: {error}"),
            }
        }

        fn on_paint(
            &self,
            browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[cef::Rect]>,
            buffer: *const u8,
            width: ::std::os::raw::c_int,
            height: ::std::os::raw::c_int,
        ) {
            if type_ != PaintElementType::default() {
                return;
            }
            #[cfg(target_os = "macos")]
            self.paint.previous.set(None);
            if !self.paint.enabled() || buffer.is_null() || width <= 0 || height <= 0 {
                return;
            }
            let length = width as usize * height as usize * 4;
            // SAFETY: CEF passes a `width` × `height` BGRA buffer valid for the callback.
            let pixels = unsafe { std::slice::from_raw_parts(buffer, length) }.to_vec();
            self.paint.present(browser, VideoFrame::Cpu(CpuFrame {
                width: width as u32,
                height: height as u32,
                format: PixelFormat::Bgra8,
                stride: width as u32 * 4,
                data: pixels,
                premultiplied: true,
            }));
        }
    }
}

impl RenderHandlerBuilder {
    fn build(paint: Paint) -> RenderHandler {
        Self::new(paint)
    }
}

#[derive(Clone)]
struct Sound {
    retired: Arc<AtomicBool>,
    audio: AudioOutput,
    channels: Rc<Cell<usize>>,
    rate: Rc<Cell<u32>>,
}

wrap_audio_handler! {
    struct AudioHandlerBuilder {
        sound: Sound,
    }

    impl AudioHandler {
        fn audio_parameters(&self, _browser: Option<&mut Browser>, params: Option<&mut AudioParameters>) -> ::std::os::raw::c_int {
            let Some(params) = params else { return 0 };
            params.channel_layout = cef::ChannelLayout::LAYOUT_STEREO;
            params.sample_rate = crate::audio::SAMPLE_RATE as i32;
            params.frames_per_buffer = crate::audio::BLOCK_FRAMES as i32;
            1
        }

        fn on_audio_stream_started(&self, _browser: Option<&mut Browser>, params: Option<&AudioParameters>, channels: ::std::os::raw::c_int) {
            self.sound.channels.set(channels.max(1) as usize);
            if let Some(params) = params {
                self.sound.rate.set(params.sample_rate.max(1) as u32);
            }
        }

        fn on_audio_stream_packet(&self, _browser: Option<&mut Browser>, data: *mut *const f32, frames: ::std::os::raw::c_int, _pts: i64) {
            if self.sound.retired.load(Ordering::Acquire) || data.is_null() || frames <= 0 {
                return;
            }
            let channels = self.sound.channels.get();
            // SAFETY: CEF passes `channels` planes of `frames` samples each, valid for the call.
            let planes: Vec<&[f32]> = (0..channels)
                .map(|channel| unsafe { std::slice::from_raw_parts(*data.add(channel), frames as usize) })
                .collect();
            self.sound.audio.push_planar(&planes, self.sound.rate.get());
        }
    }
}

impl AudioHandlerBuilder {
    fn build(sound: Sound) -> AudioHandler {
        Self::new(sound)
    }
}

#[derive(Clone)]
struct Life {
    open_count: Rc<Cell<usize>>,
}

wrap_life_span_handler! {
    struct LifeSpanHandlerBuilder {
        life: Life,
    }

    impl LifeSpanHandler {
        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            self.life.open_count.set(self.life.open_count.get().saturating_sub(1));
        }
    }
}

impl LifeSpanHandlerBuilder {
    fn build(life: Life) -> LifeSpanHandler {
        Self::new(life)
    }
}

wrap_client! {
    struct ClientBuilder {
        render_handler: RenderHandler,
        audio_handler: AudioHandler,
        life_span_handler: LifeSpanHandler,
        load_handler: LoadHandler,
    }

    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> {
            Some(self.render_handler.clone())
        }

        fn audio_handler(&self) -> Option<AudioHandler> {
            Some(self.audio_handler.clone())
        }

        fn load_handler(&self) -> Option<LoadHandler> {
            Some(self.load_handler.clone())
        }

        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(self.life_span_handler.clone())
        }
    }
}

impl ClientBuilder {
    fn build(render: RenderHandler, audio: AudioHandler, life: LifeSpanHandler, load: LoadHandler) -> Client {
        Self::new(render, audio, life, load)
    }
}
