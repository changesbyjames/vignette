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

/// What a process plugin's source can be rendered as: every built-in kind, and the inputs `live`
/// (a stream played live) and `file` (a local media file), which no show places.
pub fn inputs() -> Vec<Arc<dyn SourcePlugin>> {
    let mut inputs = builtins();
    inputs.push(Arc::new(media::LivePlugin));
    inputs.push(Arc::new(media::FilePlugin));
    inputs
}

/// `#rrggbb` or `#rrggbbaa` as straight-alpha RGBA bytes.
pub(crate) fn parse_hex_color(value: &str) -> Option<[u8; 4]> {
    let hex = value.strip_prefix('#')?;
    // Hex digits only: `from_str_radix` would also take a `+` sign.
    if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let byte = |index: usize| u8::from_str_radix(hex.get(index..index + 2)?, 16).ok();
    match hex.len() {
        6 => Some([byte(0)?, byte(2)?, byte(4)?, 255]),
        8 => Some([byte(0)?, byte(2)?, byte(4)?, byte(6)?]),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// The schema's rule: `^#[0-9a-f]{6}(?:[0-9a-f]{2})?$`, any case.
    fn schema_accepts(value: &str) -> bool {
        value
            .strip_prefix('#')
            .is_some_and(|hex| (hex.len() == 6 || hex.len() == 8) && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
    }

    proptest! {
        /// The colour parser accepts exactly what the schema does, and reads each pair as a byte.
        #[test]
        fn colors_parse_as_the_schema_allows(value in prop_oneof!["#[0-9a-fA-F+ -]{5,9}", "\\PC{0,10}"]) {
            let parsed = parse_hex_color(&value);
            prop_assert_eq!(parsed.is_some(), schema_accepts(&value), "{:?} parsed as {:?}", value, parsed);
            if let Some(rgba) = parsed {
                let hex = &value[1..];
                for (index, byte) in rgba.iter().enumerate().take(hex.len() / 2) {
                    prop_assert_eq!(*byte, u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).expect("hex"));
                }
            }
        }
    }
}
