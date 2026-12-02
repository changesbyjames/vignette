//! `<Text>` as a `browser_source` of a local HTML page the plugin writes, with the `font` asset
//! embedded. The page is byte-for-byte the TypeScript runtime's (`obs/sources/text.ts` and
//! `core/sources/text.ts`): OBS keeps showing pages either runtime wrote.
//!
//! The file is the only state. A change rewrites it, and the open page re-reads it, so the page
//! never reloads. The page re-reads on load, on every resize, and when obs-browser's `emit_event`
//! tells it to. A change of size sends no event: OBS's resize of the input makes the page re-read.

use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine as _;
use serde::Deserialize;

use crate::json::{JsonObject, js_number_string};
use crate::plugin::{BoxFuture, ObsHandle, ObsInput, ObsSourcePlugin, PluginContext, PluginError, Updated, props};
use crate::stream::{Size, Source};

use super::{js_round, local_page_input};

/// The DOM event that tells a text page to re-read its file.
const REREAD_EVENT: &str = "vignette-text";
/// How often, and how many times, a refused replacement of the page file is tried again.
const REPLACE_RETRY: Duration = Duration::from_millis(20);
const REPLACE_ATTEMPTS: u32 = 100;

/// The built-in `text` plugin.
pub struct TextPlugin;

#[derive(Deserialize, Clone)]
struct TextProps {
    text: String,
    font: Option<String>,
    style: TextStyle,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct TextStyle {
    font_family: Option<String>,
    font_size: f64,
    font_weight: Option<serde_json::Value>,
    font_style: Option<String>,
    color: String,
    line_height: Option<f64>,
    letter_spacing: Option<f64>,
    text_align: Option<String>,
    text_wrap: Option<String>,
    text_transform: Option<String>,
    text_shadow: Option<String>,
    vertical_align: Option<String>,
    max_lines: Option<f64>,
}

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

/// Everything a text page shows: the `@font-face` rule, the box and text CSS, and the text.
struct TextPage {
    face: String,
    r#box: String,
    style: String,
    text: String,
}

async fn render_page(props: &TextProps, context: &PluginContext) -> Result<TextPage, PluginError> {
    let family = props.font.as_deref().map(text_font_family);
    let face = match (&props.font, &family) {
        (Some(font), Some(family)) => font_face_css(family, &font_data_url(&context.resolve_asset(font).await?)?),
        _ => String::new(),
    };
    let (box_css, text_css) = text_css(props, family.as_deref());
    Ok(TextPage { face, r#box: css_text(&box_css), style: css_text(&text_css), text: props.text.clone() })
}

type Declarations = Vec<(&'static str, String)>;

/// The CSS every target sets a text with (`textCss` in `core/sources/text.ts`).
fn text_css(props: &TextProps, family: Option<&str>) -> (Declarations, Declarations) {
    let style = &props.style;
    let families: Vec<String> = family
        .map(css_string)
        .into_iter()
        .chain(std::iter::once(style.font_family.clone().unwrap_or_else(|| "sans-serif".into())))
        .collect();
    let mut text: Declarations = vec![
        ("width", "100%".into()),
        ("margin", "0".into()),
        ("font-family", families.join(", ")),
        ("font-size", format!("{}px", js_number_string(style.font_size))),
        ("color", style.color.clone()),
        ("white-space", "pre-line".into()),
        ("overflow-wrap", "break-word".into()),
    ];
    let optional: [(&'static str, Option<String>); 8] = [
        ("font-weight", style.font_weight.as_ref().map(plain)),
        ("font-style", style.font_style.clone()),
        ("line-height", style.line_height.map(js_number_string)),
        ("letter-spacing", style.letter_spacing.map(|value| format!("{}px", js_number_string(value)))),
        ("text-align", style.text_align.clone()),
        ("text-wrap", style.text_wrap.clone()),
        ("text-transform", style.text_transform.clone()),
        ("text-shadow", style.text_shadow.clone()),
    ];
    text.extend(optional.into_iter().filter_map(|(property, value)| value.map(|value| (property, value))));
    if let Some(lines) = style.max_lines {
        text.extend([
            ("display", "-webkit-box".into()),
            ("-webkit-box-orient", "vertical".into()),
            ("-webkit-line-clamp", js_number_string(lines)),
            ("overflow", "hidden".into()),
        ]);
    }
    let justify = match style.vertical_align.as_deref() {
        Some("middle") => "center",
        Some("bottom") => "flex-end",
        _ => "flex-start",
    };
    let box_css: Declarations = vec![
        ("box-sizing", "border-box".into()),
        ("width", "100%".into()),
        ("height", "100%".into()),
        ("overflow", "hidden".into()),
        ("display", "flex".into()),
        ("flex-direction", "column".into()),
        ("justify-content", justify.into()),
    ];
    (box_css, text)
}

/// `String(value)` for a font weight: a number or `normal`/`bold`.
fn plain(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Number(number) => js_number_string(number.as_f64().unwrap_or_default()),
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// The `@font-face` family a target registers the `font` asset under.
fn text_font_family(font: &str) -> String {
    let safe: String =
        font.chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-') { character } else { '-' }
            })
            .collect();
    format!("vignette-font-{safe}")
}

/// An `@font-face` rule for `family` loading `url`.
fn font_face_css(family: &str, url: &str) -> String {
    format!("@font-face {{ font-family: {}; src: url({}); font-display: block; }}", css_string(family), css_string(url))
}

/// Declarations as a `style` attribute.
fn css_text(declarations: &Declarations) -> String {
    declarations.iter().map(|(property, value)| format!("{property}: {value};")).collect::<Vec<_>>().join(" ")
}

/// A CSS string literal.
fn css_string(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The font file as a `data:` URL; a page in a file may not load other files.
fn font_data_url(file: &Path) -> Result<String, PluginError> {
    let extension = file.extension().map(|extension| extension.to_string_lossy().to_lowercase()).unwrap_or_default();
    let mime = match extension.as_str() {
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        _ => "application/octet-stream",
    };
    let bytes = std::fs::read(file).map_err(|error| PluginError::new(error.to_string()))?;
    Ok(format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)))
}

/// The page, and a script that keeps it showing its file (`pageHtml` in `obs/sources/text.ts`).
fn page_html(page: &TextPage, name: &str) -> String {
    let name_json = serde_json::to_string(name).unwrap_or_default();
    let event_json = serde_json::to_string(REREAD_EVENT).unwrap_or_default();
    let script = format!(
        r#"
const name = {name_json};
let reads = 0;
let shown = 0;
function copy(file, id, attribute) {{
  const from = file.getElementById(id);
  const to = document.getElementById(id);
  if (attribute === undefined) {{
    if (to.textContent !== from.textContent) to.textContent = from.textContent;
  }} else if (to.getAttribute(attribute) !== from.getAttribute(attribute)) {{
    to.setAttribute(attribute, from.getAttribute(attribute));
  }}
}}
async function reread() {{
  reads += 1;
  const read = reads;
  try {{
    const response = await fetch(location.href, {{ cache: "no-store" }});
    const file = new DOMParser().parseFromString(await response.text(), "text/html");
    if (shown > read) return;
    shown = read;
    copy(file, "face");
    copy(file, "box", "style");
    copy(file, "text", "style");
    copy(file, "text");
  }} catch {{}}
}}
window.addEventListener({event_json}, (event) => {{
  if (event.detail && event.detail.page === name) reread();
}});
window.addEventListener("resize", reread);
reread();"#
    );
    [
        "<!doctype html>".to_owned(),
        "<html><head><meta charset=\"utf-8\">".to_owned(),
        "<style>html, body { margin: 0; height: 100%; background: transparent; }</style>".to_owned(),
        format!("<style id=\"face\">{}</style>", escape_style(&page.face)),
        "</head><body>".to_owned(),
        format!("<div id=\"box\" style=\"{}\">", escape_attribute(&page.r#box)),
        format!("<p id=\"text\" style=\"{}\">{}</p>", escape_attribute(&page.style), escape_text(&page.text)),
        format!("</div><script>{}</script></body></html>", script.replace('<', "\\u003c")),
    ]
    .concat()
}

fn escape_text(value: &str) -> String {
    value.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn escape_attribute(value: &str) -> String {
    escape_text(value).replace('"', "&quot;")
}

/// Keeps a style element's content from closing it.
fn escape_style(value: &str) -> String {
    value.replace('<', "\\3c ")
}
