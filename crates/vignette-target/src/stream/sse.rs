//! Server-sent events: an incremental parser, and one connection's reader.

/// One dispatched SSE record: its event name, and its data lines joined with `\n`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SseRecord {
    /// The `event:` field; absent means `message`.
    pub event: Option<String>,
    /// The `data:` lines, joined with `\n`.
    pub data: String,
}

/// The SSE scanner the TypeScript client uses: lines end in `\r\n`, `\n` or `\r`; a trailing `\r`
/// waits for the next chunk in case it is half of `\r\n`; a blank line dispatches the record; `:`
/// lines are comments; several `data:` lines join with `\n`.
#[derive(Debug, Default)]
pub struct SseParser {
    buffer: String,
    /// How much of `buffer` is known to hold no line ending, so a long line arriving in many
    /// chunks is scanned once, not once per chunk.
    scanned: usize,
    event: Option<String>,
    data: Vec<String>,
}

impl SseParser {
    /// Feeds text and returns the records it completed.
    pub fn push(&mut self, text: &str) -> Vec<SseRecord> {
        self.buffer.push_str(text);
        let mut records = Vec::new();
        let mut start = 0;
        let bytes = self.buffer.as_bytes();
        let mut index = self.scanned;
        let mut lines = Vec::new();
        while index < bytes.len() {
            let byte = bytes[index];
            if byte != b'\n' && byte != b'\r' {
                index += 1;
                continue;
            }
            // A `\r` at the very end may be half of a `\r\n`: wait for more.
            if byte == b'\r' && index + 1 == bytes.len() {
                break;
            }
            lines.push(self.buffer[start..index].to_owned());
            if byte == b'\r' && bytes[index + 1] == b'\n' {
                index += 1;
            }
            index += 1;
            start = index;
        }
        self.buffer.drain(..start);
        self.scanned = index - start;
        for line in lines {
            if let Some(record) = self.line(&line) {
                records.push(record);
            }
        }
        records
    }

    fn line(&mut self, line: &str) -> Option<SseRecord> {
        if line.is_empty() {
            if self.data.is_empty() && self.event.is_none() {
                return None;
            }
            let record = SseRecord { event: self.event.take(), data: self.data.join("\n") };
            self.data.clear();
            return Some(record);
        }
        if line.starts_with(':') {
            return None;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "event" => self.event = Some(value.to_owned()),
            "data" => self.data.push(value.to_owned()),
            _ => {}
        }
        None
    }
}

/// Decodes UTF-8 arriving in chunks: a character split across chunks waits for its other bytes;
/// bytes that cannot be UTF-8 become U+FFFD, as `String::from_utf8_lossy` replaces them, so one bad
/// byte costs one character rather than stalling the stream.
#[cfg(any(feature = "sse", test))]
#[derive(Debug, Default)]
pub(crate) struct Utf8Decoder {
    pending: Vec<u8>,
}

#[cfg(any(feature = "sse", test))]
impl Utf8Decoder {
    /// Decodes `bytes` after what came before, holding back only an incomplete last character.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut text = String::with_capacity(self.pending.len());
        let mut rest = &self.pending[..];
        loop {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    text.push_str(valid);
                    rest = &[];
                    break;
                }
                Err(error) => {
                    let (valid, after) = rest.split_at(error.valid_up_to());
                    text.push_str(std::str::from_utf8(valid).unwrap_or_default());
                    match error.error_len() {
                        Some(invalid) => {
                            text.push(char::REPLACEMENT_CHARACTER);
                            rest = &after[invalid..];
                        }
                        // Truncated: the rest of the character is in the next chunk.
                        None => {
                            rest = after;
                            break;
                        }
                    }
                }
            }
        }
        let kept = rest.len();
        self.pending.drain(..self.pending.len() - kept);
        text
    }

    /// What an ended stream leaves: a truncated last character, as one U+FFFD.
    #[cfg(test)]
    pub(crate) fn finish(self) -> String {
        String::from_utf8_lossy(&self.pending).into_owned()
    }
}

/// Reads one SSE connection, sending each message on, until it ends or fails.
#[cfg(feature = "sse")]
pub(super) async fn follow(
    url: &str,
    sender: &tokio::sync::mpsc::Sender<Result<super::StreamMessage, super::StreamError>>,
) -> super::Ended {
    use futures_util::StreamExt;

    // No read timeout: a stream may be quiet for as long as the show does not change.
    crate::tls::install_default_provider();
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let response = match client.get(url).header("accept", "text/event-stream").send().await {
        Ok(response) => response,
        Err(error) => return super::Ended::Retry(error.to_string()),
    };
    if !response.status().is_success() {
        return super::Ended::Retry(format!("Stream request failed with HTTP {}.", response.status().as_u16()));
    }
    let mut body = response.bytes_stream();
    let mut parser = SseParser::default();
    let mut decoder = Utf8Decoder::default();
    while let Some(chunk) = body.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => return super::Ended::Retry(error.to_string()),
        };
        for record in parser.push(&decoder.push(&chunk)) {
            if let Some(message) = super::decode_sse_record(&record)
                && let Some(ended) = super::deliver(sender, message).await
            {
                return ended;
            }
        }
    }
    super::Ended::Retry("ended".into())
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// Splits `whole` at `cuts` (positions, in any order, clamped to its length).
    fn chunks<T: Clone>(whole: &[T], cuts: &[usize]) -> Vec<Vec<T>> {
        let mut cuts: Vec<usize> = cuts.iter().map(|cut| cut % (whole.len() + 1)).collect();
        cuts.sort_unstable();
        let mut parts = Vec::new();
        let mut start = 0;
        for cut in cuts.into_iter().chain([whole.len()]) {
            parts.push(whole[start..cut].to_vec());
            start = cut;
        }
        parts
    }

    /// SSE-shaped text: field names, separators and line endings, often.
    fn sse_text() -> impl Strategy<Value = String> {
        let piece = prop_oneof![
            Just("data:".to_owned()),
            Just("data: ".to_owned()),
            Just("event: update".to_owned()),
            Just(": comment".to_owned()),
            Just("id: 7".to_owned()),
            Just("\n".to_owned()),
            Just("\r".to_owned()),
            Just("\r\n".to_owned()),
            Just("\n\n".to_owned()),
            "[a-z{}\":, é😀]{0,6}",
        ];
        prop::collection::vec(piece, 0..40).prop_map(|pieces| pieces.concat())
    }

    proptest! {
        /// However the text is split into chunks, the parser yields the records it yields for the
        /// whole text at once.
        #[test]
        fn records_do_not_depend_on_chunking(text in sse_text(), cuts in prop::collection::vec(any::<usize>(), 0..12)) {
            let mut whole = SseParser::default();
            let expected = whole.push(&text);
            let characters: Vec<char> = text.chars().collect();
            let mut parser = SseParser::default();
            let mut records = Vec::new();
            for chunk in chunks(&characters, &cuts) {
                records.extend(parser.push(&chunk.into_iter().collect::<String>()));
            }
            prop_assert_eq!(records, expected);
        }

        /// Decoding chunk by chunk gives `from_utf8_lossy` of the whole, for any bytes and any split.
        #[test]
        fn utf8_decoding_matches_lossy_whole(bytes in prop::collection::vec(any::<u8>(), 0..64), cuts in prop::collection::vec(any::<usize>(), 0..8)) {
            let mut decoder = Utf8Decoder::default();
            let mut text = String::new();
            for chunk in chunks(&bytes, &cuts) {
                text.push_str(&decoder.push(&chunk));
            }
            text.push_str(&decoder.finish());
            prop_assert_eq!(text, String::from_utf8_lossy(&bytes).into_owned());
        }

        /// Valid UTF-8 text split anywhere, even inside a character, decodes to itself.
        #[test]
        fn utf8_decoding_keeps_valid_text(text in "\\PC{0,40}", cuts in prop::collection::vec(any::<usize>(), 0..8)) {
            let mut decoder = Utf8Decoder::default();
            let mut decoded = String::new();
            for chunk in chunks(text.as_bytes(), &cuts) {
                decoded.push_str(&decoder.push(&chunk));
            }
            prop_assert_eq!(decoded, text);
        }
    }

    /// One invalid byte used to stall the stream for good: everything after it was held back.
    #[test]
    fn an_invalid_byte_does_not_stall_the_stream() {
        let mut decoder = Utf8Decoder::default();
        let mut parser = SseParser::default();
        let mut records = parser.push(&decoder.push(b"data: \xff\n\n"));
        records.extend(parser.push(&decoder.push(b"event: update\ndata: {}\n\n")));
        assert_eq!(
            records,
            vec![
                SseRecord { event: None, data: "\u{fffd}".into() },
                SseRecord { event: Some("update".into()), data: "{}".into() },
            ]
        );
    }

    /// A long line arriving a byte at a time is scanned once, not once per chunk.
    #[test]
    fn a_long_line_in_small_chunks_parses_in_linear_time() {
        let mut parser = SseParser::default();
        let started = std::time::Instant::now();
        parser.push("data: ");
        for _ in 0..2_000_000 {
            parser.push("x");
        }
        let records = parser.push("\n\n");
        assert_eq!(records[0].data.len(), 2_000_000);
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "took {:?}", started.elapsed());
    }

    #[test]
    fn parses_records_across_chunks_and_line_endings() {
        let mut parser = SseParser::default();
        assert!(parser.push("event: update\r").is_empty());
        let records = parser.push("\ndata: {\"a\":\ndata: 1}\r\n\r\n: comment\n");
        assert_eq!(records, vec![SseRecord { event: Some("update".into()), data: "{\"a\":\n1}".into() }]);
        let records = parser.push("id: 1\nevent: setup\ndata: x\n\n");
        assert_eq!(records, vec![SseRecord { event: Some("setup".into()), data: "x".into() }]);
    }
}
