//! A `text` source's props, as JSON: the page renders without panicking, and the text cannot
//! close its element or open another: no `<` from the text reaches the page.
#![no_main]

use libfuzzer_sys::fuzz_target;
use vignette_target::text_page::{TextPage, TextProps, page_html};

fuzz_target!(|data: &[u8]| {
    let Ok(props) = serde_json::from_slice::<TextProps>(data) else { return };
    let Ok(page) = TextPage::render(&props, None) else { return };
    let html = page_html(&page, "page");
    let start = html.find("<p id=\"text\"").expect("the text element");
    let body = &html[start..];
    let open = body.find('>').expect("its start tag ends");
    let close = body.find("</p>").expect("it closes");
    assert!(open < close);
    assert!(!body[open + 1..close].contains('<'), "the text opened a tag");
});
