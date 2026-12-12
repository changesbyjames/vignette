//! `browser`, `frame` and `text`: pages in Chromium. A browser source is its URL; a frame source
//! is its frame page, which follows the stream for its params; a text source is the page every
//! runtime shows text with, written to a file and updated in place on every change.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use vignette_target::BoxFuture;
use vignette_target::stream::{Size, Source};
use vignette_target::text_page::{TextPage, TextProps, page_html};

use crate::pipeline::frame_rate;
use crate::plugin::{PluginError, Readiness, SourceContext, SourceHandle, SourcePlugin, Updated, props};
use crate::web::{Page, PageOptions};

/// Opens and keeps one page: closed while hidden when the source asks for that.
struct PageSource {
    context: SourceContext,
    url: String,
    size: Size,
    shutdown_when_hidden: bool,
    shown: bool,
    page: Option<Page>,
}

impl PageSource {
    fn open(context: SourceContext, url: String, size: Size, shutdown_when_hidden: bool) -> Result<Self, PluginError> {
        let mut source = Self { context, url, size, shutdown_when_hidden, shown: true, page: None };
        source.ensure_open()?;
        Ok(source)
    }

    fn ensure_open(&mut self) -> Result<(), PluginError> {
        if self.page.is_some() {
            return Ok(());
        }
        let web = self.context.web().ok_or_else(|| {
            PluginError::new("WEB_UNAVAILABLE: Chromium is not running; run vignette-native from its app bundle.")
        })?;
        let (width, height) = viewport(&self.size);
        let page = web.open(PageOptions {
            url: self.url.clone(),
            width,
            height,
            frame_rate: frame_rate(self.context.canvas()).round() as u32,
            video: self.context.video().clone(),
            audio: self.context.audio().clone(),
        });
        if !self.shown {
            page.set_visible(false);
        }
        self.page = Some(page);
        Ok(())
    }

    fn close(&mut self) {
        self.page = None;
        self.context.video().clear();
        self.context.audio().clear();
    }

    fn navigate(&mut self, url: String) {
        if url != self.url {
            if let Some(page) = &self.page {
                if !self.shown {
                    // Never flash the old document if shown before the new one has painted.
                    self.context.video().clear();
                }
                page.navigate(&url);
            }
            self.url = url;
        }
    }

    fn resize(&mut self, size: &Size) -> bool {
        let resized = viewport(size) != viewport(&self.size);
        self.size = size.clone();
        if resized && let Some(page) = &self.page {
            let (width, height) = viewport(size);
            page.resize(width, height);
        }
        resized
    }

    fn shown(&mut self, shown: bool) {
        let changed = self.shown != shown;
        self.shown = shown;
        if self.shutdown_when_hidden && !shown {
            self.close();
        } else if let Some(page) = &self.page {
            if changed {
                page.set_visible(shown);
            }
        } else if let Err(error) = self.ensure_open() {
            tracing::warn!("source '{}': {error}", self.context.id());
        }
    }
}

/// A page's viewport in whole pixels, as browsers and obs-browser round it.
fn viewport(size: &Size) -> (u32, u32) {
    let round = |value: f64| (value + 0.5).floor().max(1.0) as u32;
    (round(size.width), round(size.height))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BrowserProps {
    url: String,
    #[serde(default)]
    shutdown_when_hidden: bool,
}

/// The built-in `browser` plugin.
pub(crate) struct BrowserPlugin;

struct BrowserHandle(PageSource);

impl SourcePlugin for BrowserPlugin {
    fn kind(&self) -> &str {
        "browser"
    }

    fn create(
        &self,
        source: Source,
        context: SourceContext,
    ) -> BoxFuture<'_, Result<Box<dyn SourceHandle>, PluginError>> {
        Box::pin(async move {
            let browser: BrowserProps = props(&source)?;
            let page = PageSource::open(context, browser.url, source.size.clone(), browser.shutdown_when_hidden)?;
            Ok(Box::new(BrowserHandle(page)) as Box<dyn SourceHandle>)
        })
    }
}

impl SourceHandle for BrowserHandle {
    fn readiness(&self) -> Readiness {
        Readiness::Drawn
    }

    fn update(&mut self, source: Source) -> BoxFuture<'_, Result<Updated, PluginError>> {
        Box::pin(async move {
            let browser: BrowserProps = props(&source)?;
            self.0.shutdown_when_hidden = browser.shutdown_when_hidden;
            self.0.navigate(browser.url);
            self.0.resize(&source.size);
            let shown = self.0.shown;
            self.0.shown(shown);
            Ok(Updated::Applied)
        })
    }

    fn shown(&mut self, shown: bool) {
        self.0.shown(shown);
    }
}

#[derive(Deserialize)]
struct FrameProps {
    frame: String,
    build: Option<String>,
}

/// The built-in `frame` plugin.
pub(crate) struct FramePlugin;

struct FrameHandle(PageSource);

impl SourcePlugin for FramePlugin {
    fn kind(&self) -> &str {
        "frame"
    }

    fn create(
        &self,
        source: Source,
        context: SourceContext,
    ) -> BoxFuture<'_, Result<Box<dyn SourceHandle>, PluginError>> {
        Box::pin(async move {
            let frame: FrameProps = props(&source)?;
            let url = context.frame_url(&frame.frame, frame.build.as_deref())?;
            Ok(Box::new(FrameHandle(PageSource::open(context, url, source.size.clone(), false)?))
                as Box<dyn SourceHandle>)
        })
    }
}

impl SourceHandle for FrameHandle {
    fn readiness(&self) -> Readiness {
        Readiness::Drawn
    }

    fn update(&mut self, source: Source) -> BoxFuture<'_, Result<Updated, PluginError>> {
        Box::pin(async move {
            // Params reach the page through the stream; only the frame, its build and the size
            // change the page.
            let frame: FrameProps = props(&source)?;
            let url = self.0.context.frame_url(&frame.frame, frame.build.as_deref())?;
            self.0.navigate(url);
            self.0.resize(&source.size);
            Ok(Updated::Applied)
        })
    }
}

/// The built-in `text` plugin.
pub(crate) struct TextPlugin;

struct TextHandle {
    page: PageSource,
    file: PathBuf,
    name: String,
}

/// Writes the page and returns its HTML.
async fn write_text_page(
    context: &SourceContext,
    text: &TextProps,
    file: &Path,
    name: &str,
) -> Result<String, PluginError> {
    let font = text.font.as_deref().map(|font| context.resolve_asset(font)).transpose()?;
    let html = page_html(&TextPage::render(text, font.as_deref()).map_err(PluginError::new)?, name);
    if let Some(parent) = file.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|error| PluginError::new(error.to_string()))?;
    }
    // Replaced in one step, so a page re-reading it never finds half of it.
    let mut draft = file.as_os_str().to_owned();
    draft.push(".tmp");
    tokio::fs::write(&draft, &html).await.map_err(|error| PluginError::new(error.to_string()))?;
    tokio::fs::rename(&draft, file).await.map_err(|error| PluginError::new(error.to_string()))?;
    Ok(html)
}

impl SourcePlugin for TextPlugin {
    fn kind(&self) -> &str {
        "text"
    }

    fn create(
        &self,
        source: Source,
        context: SourceContext,
    ) -> BoxFuture<'_, Result<Box<dyn SourceHandle>, PluginError>> {
        Box::pin(async move {
            let text: TextProps = props(&source)?;
            let file = context.source_file(".html");
            let name = file.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
            write_text_page(&context, &text, &file, &name).await?;
            let url = format!("file://{}", file.display());
            let page = PageSource::open(context, url, source.size.clone(), false)?;
            Ok(Box::new(TextHandle { page, file, name }) as Box<dyn SourceHandle>)
        })
    }
}

impl SourceHandle for TextHandle {
    fn readiness(&self) -> Readiness {
        Readiness::Drawn
    }

    fn update(&mut self, source: Source) -> BoxFuture<'_, Result<Updated, PluginError>> {
        Box::pin(async move {
            let text: TextProps = props(&source)?;
            let html = write_text_page(&self.page.context, &text, &self.file, &self.name).await?;
            self.page.resize(&source.size);
            // The page's own re-read fetches its file, which Chromium refuses for `file:` URLs
            // (obs-browser serves local files over its own scheme), so hand it the new file: the
            // same elements copied over in place, as its re-read does.
            if let Some(page) = &self.page.page {
                let html = serde_json::Value::from(html);
                page.run_script(&format!(
                    "(() => {{ const file = new DOMParser().parseFromString({html}, \"text/html\"); \
                     copy(file, \"face\"); copy(file, \"box\", \"style\"); copy(file, \"text\", \"style\"); \
                     copy(file, \"text\"); }})();"
                ));
            }
            Ok(Updated::Applied)
        })
    }
}
