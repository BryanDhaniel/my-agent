//! Minimal Server-Sent Events reader over a reqwest response body.

use futures::stream::{BoxStream, StreamExt};

#[derive(Debug, Clone, PartialEq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

/// Parse one blank-line-delimited block. Returns `None` for blocks with no
/// data (comments, keep-alives).
fn parse_block(block: &str) -> Option<SseEvent> {
    let mut event = None;
    let mut data: Vec<&str> = Vec::new();
    for line in block.lines() {
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => event = Some(value.to_string()),
            "data" => data.push(value),
            _ => {} // comment (empty field), id, retry
        }
    }
    (!data.is_empty()).then(|| SseEvent {
        event,
        data: data.join("\n"),
    })
}

/// Split a growing buffer into complete blocks, leaving the unfinished tail.
fn drain_blocks(buffer: &mut String) -> Vec<SseEvent> {
    let mut out = Vec::new();
    while let Some(end) = buffer.find("\n\n") {
        let block: String = buffer.drain(..end + 2).collect();
        out.extend(parse_block(&block));
    }
    out
}

pub fn events(response: reqwest::Response) -> BoxStream<'static, anyhow::Result<SseEvent>> {
    let mut body = response.bytes_stream();
    async_stream::stream! {
        let mut buffer = String::new();
        let mut pending: Vec<u8> = Vec::new();
        while let Some(chunk) = body.next().await {
            let chunk = match chunk {
                Ok(c) => c,
                Err(e) => { yield Err(e.into()); return; }
            };
            pending.extend_from_slice(&chunk);
            // Only decode up to the last complete UTF-8 sequence.
            let valid = match std::str::from_utf8(&pending) {
                Ok(s) => s.len(),
                Err(e) => e.valid_up_to(),
            };
            let text = std::str::from_utf8(&pending[..valid]).expect("validated above");
            // JSON payloads escape their newlines, so raw CRs are framing only.
            buffer.push_str(&text.replace('\r', ""));
            pending.drain(..valid);
            for event in drain_blocks(&mut buffer) {
                yield Ok(event);
            }
        }
        buffer.push_str("\n\n");
        for event in drain_blocks(&mut buffer) {
            yield Ok(event);
        }
    }
    .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_events_across_partial_buffers() {
        let mut buf =
            String::from("event: ping\ndata: {\"a\":1}\n\n: comment\n\ndata: line1\ndata: li");
        let first = drain_blocks(&mut buf);
        assert_eq!(
            first,
            vec![SseEvent {
                event: Some("ping".into()),
                data: "{\"a\":1}".into()
            }]
        );
        buf.push_str("ne2\n\n");
        assert_eq!(
            drain_blocks(&mut buf),
            vec![SseEvent {
                event: None,
                data: "line1\nline2".into()
            }]
        );
        assert!(buf.is_empty());
    }
}
