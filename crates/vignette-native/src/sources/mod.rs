//! The built-in source plugins.

mod color;
mod image;
mod media;
#[cfg(feature = "web")]
mod pages;

use std::sync::Arc;

use crate::plugin::SourcePlugin;

/// Every built-in plugin.
pub fn builtins() -> Vec<Arc<dyn SourcePlugin>> {
    #[allow(unused_mut)]
    let mut plugins: Vec<Arc<dyn SourcePlugin>> = vec![
        Arc::new(color::ColorPlugin),
        Arc::new(image::ImagePlugin),
        Arc::new(media::MediaPlugin { kind: "video", with_video: true }),
        Arc::new(media::MediaPlugin { kind: "audio", with_video: false }),
    ];
    #[cfg(feature = "web")]
    plugins.extend([
        Arc::new(pages::BrowserPlugin) as Arc<dyn SourcePlugin>,
        Arc::new(pages::FramePlugin),
        Arc::new(pages::TextPlugin),
    ]);
    plugins
}

/// `#rrggbb` or `#rrggbbaa` as straight-alpha RGBA bytes.
pub(crate) fn parse_hex_color(value: &str) -> Option<[u8; 4]> {
    let hex = value.strip_prefix('#')?;
    let byte = |index: usize| u8::from_str_radix(hex.get(index..index + 2)?, 16).ok();
    match hex.len() {
        6 => Some([byte(0)?, byte(2)?, byte(4)?, 255]),
        8 => Some([byte(0)?, byte(2)?, byte(4)?, byte(6)?]),
        _ => None,
    }
}
