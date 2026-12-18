use serde_json::Value;

/// Delimit on bytes, not decoded chunks: a read can split a code point or CRLF.
#[derive(Default)]
pub(super) struct SseDecoder {
    line: Vec<u8>,
    data: Vec<u8>,
    kind: String,
    cr: bool,
    pub invalid: bool,
}

impl SseDecoder {
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Value> {
        let mut events = Vec::new();
        for &byte in chunk {
            if self.cr && byte == b'\n' {
                self.cr = false;
                continue;
            }
            self.cr = byte == b'\r';
            if !self.cr && byte != b'\n' {
                if self.data.len() + self.line.len() >= 64 * 1024 * 1024 {
                    self.invalid = true;
                    break;
                }
                self.line.push(byte);
                continue;
            }
            if self.line.is_empty() {
                if !self.data.is_empty() && self.data != b"[DONE]" {
                    match serde_json::from_slice::<Value>(&self.data) {
                        Ok(mut event) if event.is_object() => {
                            if event.get("type").is_none() && !self.kind.is_empty() {
                                event["type"] = Value::String(std::mem::take(&mut self.kind));
                            }
                            events.push(event);
                        }
                        _ => {
                            self.invalid = true;
                            break;
                        }
                    }
                }
                self.data.clear();
                self.kind.clear();
            } else if let Some(data) = self.line.strip_prefix(b"data:") {
                if !self.data.is_empty() {
                    self.data.push(b'\n');
                }
                self.data
                    .extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
            } else if let Some(kind) = self.line.strip_prefix(b"event:") {
                self.kind = String::from_utf8_lossy(kind).trim().to_string();
            }
            self.line.clear();
        }
        events
    }
}
