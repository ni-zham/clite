//! Incremental server-sent-event parsing (mirrors `http.parse_sse`).
//!
//! Bytes arrive in arbitrary pieces: a frame, a line, even a UTF-8 character can be split
//! across network reads. Lines are cut on `\n` bytes only, so a multi-byte character is never
//! split by the decoder.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: String,
    pub data: String,
}

#[derive(Debug, Default)]
pub struct SseParser {
    buf: Vec<u8>,
    event: String,
    data: Vec<String>,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed bytes; returns the events completed by them.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        // What is held was looked through before: a long line comes in many pieces.
        let mut from = self.buf.len();
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        let mut start = 0;
        while let Some(pos) = self.buf[from..].iter().position(|b| *b == b'\n') {
            let end = from + pos;
            let line = String::from_utf8_lossy(&self.buf[start..end]).into_owned();
            self.line(&line, &mut out);
            start = end + 1;
            from = start;
        }
        self.buf.drain(..start);
        out
    }

    /// The stream ended: flush what is left.
    pub fn finish(&mut self) -> Vec<SseEvent> {
        let mut out = Vec::new();
        if !self.buf.is_empty() {
            let line = String::from_utf8_lossy(&std::mem::take(&mut self.buf)).into_owned();
            self.line(&line, &mut out);
        }
        if !self.data.is_empty() {
            out.push(self.take());
        }
        out
    }

    fn take(&mut self) -> SseEvent {
        let event = std::mem::take(&mut self.event);
        SseEvent {
            event: if event.is_empty() { "message".to_string() } else { event },
            data: std::mem::take(&mut self.data).join("\n"),
        }
    }

    fn line(&mut self, raw: &str, out: &mut Vec<SseEvent>) {
        let line = raw.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            if !self.data.is_empty() {
                out.push(self.take());
            }
            self.event.clear();
        } else if line.starts_with(':') {
            // comment / keep-alive
        } else if let Some(rest) = line.strip_prefix("event:") {
            self.event = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("data:") {
            self.data.push(rest.trim_start_matches(' ').to_string());
        }
    }
}

/// Parse a whole recorded stream (tests, non-streaming fallbacks).
pub fn parse_all(text: &str) -> Vec<SseEvent> {
    let mut p = SseParser::new();
    let mut out = p.push(text.as_bytes());
    out.extend(p.finish());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_comments_and_multiline_data() {
        let events = parse_all(
            ": keep-alive\n\nevent: ping\ndata: {\"a\":1}\n\ndata: one\ndata: two\r\n\r\ndata: tail",
        );
        assert_eq!(
            events,
            vec![
                SseEvent { event: "ping".into(), data: "{\"a\":1}".into() },
                SseEvent { event: "message".into(), data: "one\ntwo".into() },
                SseEvent { event: "message".into(), data: "tail".into() },
            ]
        );
    }

    #[test]
    fn split_anywhere_including_inside_a_character() {
        let text = "data: hi \u{1F600} there\n\ndata: [DONE]\n\n".as_bytes();
        for cut in 0..text.len() {
            let mut p = SseParser::new();
            let mut events = p.push(&text[..cut]);
            events.extend(p.push(&text[cut..]));
            events.extend(p.finish());
            let data: Vec<&str> = events.iter().map(|e| e.data.as_str()).collect();
            assert_eq!(data, vec!["hi \u{1F600} there", "[DONE]"], "cut at {cut}");
        }
    }
}
