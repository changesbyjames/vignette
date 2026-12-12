//! A stream's bytes, in arbitrary chunks: the SSE parser never panics, yields the same records
//! however the text is chunked, and every record decodes or is rejected without panicking.
#![no_main]

use libfuzzer_sys::fuzz_target;
use vignette_target::stream::{SseParser, decode_sse_record};

fuzz_target!(|data: &[u8]| {
    let Some((&cuts, body)) = data.split_first() else { return };
    let text = String::from_utf8_lossy(body);
    let mut whole = SseParser::default();
    let expected = whole.push(&text);

    // Chunks of sizes taken from the first byte's bits, cycling.
    let characters: Vec<char> = text.chars().collect();
    let mut parser = SseParser::default();
    let mut records = Vec::new();
    let mut start = 0;
    let mut step = 0u32;
    while start < characters.len() {
        let size = 1 + ((u32::from(cuts).rotate_left(step) & 0x1f) as usize);
        let end = (start + size).min(characters.len());
        records.extend(parser.push(&characters[start..end].iter().collect::<String>()));
        start = end;
        step += 3;
    }
    assert_eq!(records, expected);
    for record in &records {
        let _ = decode_sse_record(record);
    }
});
