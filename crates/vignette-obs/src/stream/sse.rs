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
        let mut index = 0;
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

/// Reads one SSE connection, sending each message on, until it ends or fails.
#[cfg(feature = "sse")]
pub(super) async fn follow(
    url: &str,
    sender: &tokio::sync::mpsc::Sender<Result<super::StreamMessage, super::StreamError>>,
) -> super::Ended {
    use futures_util::StreamExt;

    let client = reqwest::Client::new();
    let response = match client.get(url).header("accept", "text/event-stream").send().await {
        Ok(response) => response,
        Err(error) => return super::Ended::Retry(error.to_string()),
    };
    if !response.status().is_success() {
        return super::Ended::Retry(format!("Stream request failed with HTTP {}.", response.status().as_u16()));
    }
    let mut body = response.bytes_stream();
    let mut parser = SseParser::default();
    let mut pending = Vec::new();
    while let Some(chunk) = body.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => return super::Ended::Retry(error.to_string()),
        };
        // UTF-8 may split across chunks: decode only the complete prefix.
        pending.extend_from_slice(&chunk);
        let valid = match std::str::from_utf8(&pending) {
            Ok(text) => text.len(),
            Err(error) => error.valid_up_to(),
        };
        let text = String::from_utf8_lossy(&pending[..valid]).into_owned();
        pending.drain(..valid);
        for record in parser.push(&text) {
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
    use super::*;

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
