//! The page every runtime shows a `text` source with: byte for byte the TypeScript runtime's
//! (`core/sources/text.ts` and `obs/sources/text.ts`), so OBS keeps showing pages either runtime
//! wrote, and Chromium shows the same text a browser target does.
//!
//! The page re-reads its own file on load, on every resize, and on a [`REREAD_EVENT`] naming it,
//! so a runtime changes the text by rewriting the file, without a reload.

use std::path::Path;

use base64::Engine as _;
use serde::Deserialize;

/// The DOM event that tells a text page to re-read its file; its `detail.page` is the page's name.
pub const REREAD_EVENT: &str = "vignette-text";

/// A number as JavaScript's `String(number)` spells it: `64`, `1.1`, `-0.5`.
fn js_number_string(value: f64) -> String {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 1e21 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

/// A `text` source's props.
#[derive(Deserialize, Clone, Debug)]
pub struct TextProps {
    /// The text.
    pub text: String,
    /// The `font` asset's name.
    pub font: Option<String>,
    /// Its style.
    pub style: TextStyle,
}

/// A `text` source's style (`TextStyleSchema`).
#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
#[allow(missing_docs)]
pub struct TextStyle {
    pub font_family: Option<String>,
    pub font_size: f64,
    pub font_weight: Option<serde_json::Value>,
    pub font_style: Option<String>,
    pub color: String,
    pub line_height: Option<f64>,
    pub letter_spacing: Option<f64>,
    pub text_align: Option<String>,
    pub text_wrap: Option<String>,
    pub text_transform: Option<String>,
    pub text_shadow: Option<String>,
    pub vertical_align: Option<String>,
    pub max_lines: Option<f64>,
}

/// Everything a text page shows: the `@font-face` rule, the box and text CSS, and the text.
#[derive(Debug, Clone)]
pub struct TextPage {
    face: String,
    r#box: String,
    style: String,
    text: String,
}

impl TextPage {
    /// The page for `props`, with `font`, the `font` asset's file, embedded.
    pub fn render(props: &TextProps, font: Option<&Path>) -> Result<Self, String> {
        let family = props.font.as_deref().map(text_font_family);
        let face = match (font, &family) {
            (Some(file), Some(family)) => font_face_css(family, &font_data_url(file)?),
            _ => String::new(),
        };
        let (box_css, text_css) = text_css(props, family.as_deref());
        Ok(Self { face, r#box: css_text(&box_css), style: css_text(&text_css), text: props.text.clone() })
    }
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
fn font_data_url(file: &Path) -> Result<String, String> {
    let extension = file.extension().map(|extension| extension.to_string_lossy().to_lowercase()).unwrap_or_default();
    let mime = match extension.as_str() {
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        _ => "application/octet-stream",
    };
    let bytes = std::fs::read(file).map_err(|error| format!("{}: {error}", file.display()))?;
    Ok(format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)))
}

/// The page, and a script that keeps it showing its file (`pageHtml` in `obs/sources/text.ts`).
pub fn page_html(page: &TextPage, name: &str) -> String {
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
