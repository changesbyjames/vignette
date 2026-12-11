//! `<Text>` as a `browser_source` of a local HTML page the plugin writes, with the `font` asset
//! embedded. The page is byte-for-byte the TypeScript runtime's (`obs/sources/text.ts` and
//! `core/sources/text.ts`): OBS keeps showing pages either runtime wrote.
//!
//! The file is the only state. A change rewrites it, and the open page re-reads it, so the page
//! never reloads. The page re-reads on load, on every resize, and when obs-browser's `emit_event`
//! tells it to. A change of size sends no event: OBS's resize of the input makes the page re-read.

use std::path::{Path, PathBuf};
use std::time::Duration;

use vignette_target::text_page::{REREAD_EVENT, TextPage, TextProps, page_html};

use crate::json::JsonObject;
use crate::plugin::{BoxFuture, ObsHandle, ObsInput, ObsSourcePlugin, PluginContext, PluginError, Updated, props};
use crate::stream::{Size, Source};

use super::{js_round, local_page_input};

/// How often, and how many times, a refused replacement of the page file is tried again.
const REPLACE_RETRY: Duration = Duration::from_millis(20);
const REPLACE_ATTEMPTS: u32 = 100;

/// The built-in `text` plugin.
pub struct TextPlugin;

impl ObsSourcePlugin for TextPlugin {
    fn kind(&self) -> &str {
        "text"
    }

    fn create(&self, source: Source, context: PluginContext) -> BoxFuture<'_, Result<Box<dyn ObsHandle>, PluginError>> {
        Box::pin(async move {
            let text: TextProps = props(&source)?;
            let file = context.source_file(&source.id, ".html").await?;
            // Every text page hears every event; the name picks out this page's.
            let name = file.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
            write_page(&file, &page_html(&render_page(&text, &context).await?, &name)).await?;
            Ok(Box::new(TextHandle { file, name, size: source.size.clone(), source_id: source.id.clone(), context })
                as Box<dyn ObsHandle>)
        })
    }
}

struct TextHandle {
    file: PathBuf,
    name: String,
    size: Size,
    source_id: String,
    context: PluginContext,
}

impl ObsHandle for TextHandle {
    fn input(&self) -> ObsInput {
        local_page_input(&self.file.to_string_lossy(), &self.size)
    }

    fn update(&mut self, source: Source) -> BoxFuture<'_, Result<Updated, PluginError>> {
        Box::pin(async move {
            let text: TextProps = props(&source)?;
            let resized = !same_viewport(&self.size, &source.size);
            self.size = source.size.clone();
            write_page(&self.file, &page_html(&render_page(&text, &self.context).await?, &self.name)).await?;
            if resized {
                return Ok(Updated::Applied);
            }
            let mut event = JsonObject::new();
            event.insert("vendorName".into(), "obs-browser".into());
            event.insert("requestType".into(), "emit_event".into());
            event.insert(
                "requestData".into(),
                serde_json::json!({ "event_name": REREAD_EVENT, "event_data": { "page": self.name } }),
            );
            if self.context.request(&self.source_id, "CallVendorRequest", event).await.is_err() {
                // Disconnected, this fails too; the runtime reloads text pages once OBS reconnects.
                let mut refresh = JsonObject::new();
                refresh.insert("propertyName".into(), "refreshnocache".into());
                let _ = self.context.request(&self.source_id, "PressInputPropertiesButton", refresh).await;
            }
            Ok(Updated::Applied)
        })
    }
}

/// Whether two sizes are the same `browser_source` viewport, which is in whole pixels.
fn same_viewport(a: &Size, b: &Size) -> bool {
    js_round(a.width) == js_round(b.width) && js_round(a.height) == js_round(b.height)
}

/// Replaces the page file in one step, so a page loading or re-reading it never finds half of it.
/// Windows refuses to replace a file while OBS reads it, so a refused replacement is retried.
async fn write_page(file: &Path, html: &str) -> Result<(), PluginError> {
    let mut draft = file.as_os_str().to_owned();
    draft.push(".tmp");
    let draft = PathBuf::from(draft);
    tokio::fs::write(&draft, html).await.map_err(|error| PluginError::new(error.to_string()))?;
    let mut attempt = 1;
    loop {
        match tokio::fs::rename(&draft, file).await {
            Ok(()) => return Ok(()),
            Err(error) if attempt == REPLACE_ATTEMPTS => return Err(PluginError::new(error.to_string())),
            Err(_) => {
                attempt += 1;
                tokio::time::sleep(REPLACE_RETRY).await;
            }
        }
    }
}

async fn render_page(props: &TextProps, context: &PluginContext) -> Result<TextPage, PluginError> {
    let font = match &props.font {
        Some(font) => Some(context.resolve_asset(font).await?),
        None => None,
    };
    TextPage::render(props, font.as_deref()).map_err(PluginError::new)
}
