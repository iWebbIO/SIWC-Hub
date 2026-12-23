use super::*;
use std::collections::HashSet;
use uuid::Uuid;

/// Stream text as it arrives. Function arguments can be interleaved across
/// parallel calls, so publish each complete tool block at output_item.done.
pub(super) struct Output {
    native: bool,
    messages: bool,
    stream: bool,
    include_usage: bool,
    id: String,
    model: String,
    created: i64,
    started: bool,
    text_open: bool,
    index: usize,
    text_indices: HashSet<usize>,
    calls: HashSet<String>,
    blocks: Vec<Value>,
    buffer: String,
    invalid_call: bool,
    pub legacy_functions: bool,
}

impl Output {
    pub fn new(endpoint: &str, model: String, stream: bool, include_usage: bool) -> Self {
        let messages = endpoint == MESSAGES;
        let prefix = if messages { "msg_" } else { "chatcmpl-" };
        Self {
            native: endpoint == RESPONSES,
            messages,
            stream,
            include_usage,
            id: format!("{prefix}{}", Uuid::new_v4().simple()),
            model,
            created: Utc::now().timestamp(),
            started: false,
            text_open: false,
            index: 0,
            text_indices: HashSet::new(),
            calls: HashSet::new(),
            blocks: vec![],
            buffer: String::new(),
            invalid_call: false,
            legacy_functions: false,
        }
    }
    pub fn take(&mut self) -> bytes::Bytes {
        std::mem::take(&mut self.buffer).into()
    }

    fn emit(&mut self, v: Value) {
        if let Some(kind) = v["type"].as_str() {
            self.buffer.push_str(&format!("event: {kind}\n"));
        }
        self.buffer.push_str(&format!("data: {v}\n\n"));
    }
    fn chat(&mut self, choices: Value, usage: Value) {
        let mut chunk = json!({"id":self.id,"object":"chat.completion.chunk","created":self.created,
            "model":self.model,"choices":choices});
        if !usage.is_null() || self.include_usage {
            chunk["usage"] = usage;
        }
        self.emit(chunk);
    }
    fn delta(&mut self, delta: Value) {
        self.chat(
            json!([{"index":0,"delta":delta,"finish_reason":null}]),
            Value::Null,
        );
    }
    fn start(&mut self) {
        if !self.stream || self.started {
            return;
        }
        self.started = true;
        if self.messages {
            self.emit(json!({"type":"message_start","message":{
                "id":self.id,"model":self.model,"type":"message","role":"assistant","content":[],
                "stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":0,"output_tokens":0}
            }}));
        } else {
            self.delta(json!({"role":"assistant"}));
        }
    }
    fn close_text(&mut self) {
        if self.text_open {
            self.emit(json!({"type":"content_block_stop","index":self.index}));
            self.index += 1;
            self.text_open = false;
        }
    }
    fn text(&mut self, s: &str, index: usize) {
        if s.is_empty() {
            return;
        }
        self.text_indices.insert(index);
        if !self.stream {
            if let Some(Value::String(text)) =
                self.blocks.last_mut().and_then(|v| v.get_mut("text"))
            {
                text.push_str(s);
            } else {
                self.blocks.push(json!({"type":"text","text":s}));
            }
            return;
        }
        self.start();
        if self.messages {
            if !self.text_open {
                self.emit(json!({"type":"content_block_start","index":self.index,"content_block":{"type":"text","text":""}}));
                self.text_open = true;
            }
            self.emit(json!({"type":"content_block_delta","index":self.index,"delta":{"type":"text_delta","text":s}}));
        } else {
            self.delta(json!({"content":s}));
        }
    }
    fn item(&mut self, item: &Value, index: usize) {
        match item["type"].as_str() {
            Some("message") if !self.text_indices.contains(&index) => {
                for part in item["content"].as_array().into_iter().flatten() {
                    if let Some(s) = part["text"].as_str().or_else(|| part["refusal"].as_str()) {
                        self.text(s, index);
                    }
                }
            }
            Some("function_call") => {
                let (Some(id), Some(name), Some(args)) = (
                    item["call_id"].as_str(),
                    item["name"].as_str(),
                    item["arguments"].as_str(),
                ) else {
                    self.invalid_call = true;
                    return;
                };
                let tool_index = self.calls.len();
                if !self.calls.insert(id.to_owned()) {
                    return;
                }
                self.start();
                if self.messages {
                    let Ok(input) = serde_json::from_str::<Value>(args) else {
                        self.invalid_call = true;
                        return;
                    };
                    if !input.is_object() {
                        self.invalid_call = true;
                        return;
                    }
                    if !self.stream {
                        self.blocks
                            .push(json!({"type":"tool_use","id":id,"name":name,"input":input}));
                        return;
                    }
                    self.close_text();
                    self.emit(json!({"type":"content_block_start","index":self.index,
                        "content_block":{"type":"tool_use","id":id,"name":name,"input":{}}}));
                    self.emit(json!({"type":"content_block_delta","index":self.index,
                        "delta":{"type":"input_json_delta","partial_json":args}}));
                    self.emit(json!({"type":"content_block_stop","index":self.index}));
                    self.index += 1;
                } else {
                    let mut call = json!({"id":id,"type":"function","function":{"name":name,"arguments":args}});
                    if self.stream && self.legacy_functions {
                        self.delta(json!({"function_call":{"name":name,"arguments":args}}));
                    } else if self.stream {
                        call["index"] = json!(tool_index);
                        self.delta(json!({"tool_calls":[call]}));
                    } else {
                        self.blocks.push(call);
                    }
                }
            }
            _ => {}
        }
    }
    pub fn event(&mut self, event: &Value) {
        if self.native {
            return;
        }
        let index = event["output_index"].as_u64().unwrap_or_default() as usize;
        match event["type"].as_str() {
            Some("response.created") => self.start(),
            Some("response.output_text.delta" | "response.refusal.delta") => {
                if let Some(s) = event["delta"].as_str() {
                    self.text(s, index);
                }
            }
            Some("response.output_item.done") => self.item(&event["item"], index),
            _ => {}
        }
    }
    pub fn finish(&mut self, response: &Value, incomplete: bool) -> Response {
        if self.native {
            return if self.stream {
                ().into_response()
            } else {
                Json(response).into_response()
            };
        }
        for (i, item) in response["output"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            self.item(item, i);
        }
        if self.invalid_call && !incomplete {
            return self.fail(
                StatusCode::BAD_GATEWAY,
                "invalid_tool_call",
                "Invalid upstream tool arguments.",
            );
        }
        self.start();
        self.close_text();
        let raw = response.get("usage");
        if self.messages {
            let reason = if incomplete {
                "max_tokens"
            } else if !self.calls.is_empty() {
                "tool_use"
            } else {
                "end_turn"
            };
            let usage = Tokens::parse(raw).anthropic();
            if !self.stream {
                return Json(
                    json!({"id":self.id,"type":"message","role":"assistant","model":self.model,
                    "content":self.blocks,"stop_reason":reason,"stop_sequence":null,"usage":usage}),
                )
                .into_response();
            }
            self.emit(json!({"type":"message_delta","delta":{"stop_reason":reason,"stop_sequence":null},"usage":usage}));
            self.emit(json!({"type":"message_stop"}));
        } else {
            let reason = if incomplete {
                "length"
            } else if !self.calls.is_empty() && self.legacy_functions {
                "function_call"
            } else if !self.calls.is_empty() {
                "tool_calls"
            } else {
                "stop"
            };
            let usage = extract_chat_usage(raw);
            if !self.stream {
                let content: String = self
                    .blocks
                    .iter()
                    .filter_map(|v| v["text"].as_str())
                    .collect();
                let mut msg = json!({"role":"assistant","content":content});
                if !self.calls.is_empty() {
                    if content.is_empty() {
                        msg["content"] = Value::Null;
                    }
                    self.blocks.retain(|b| b["type"] == "function");
                    if self.legacy_functions {
                        msg["function_call"] = self.blocks[0]["function"].take();
                    } else {
                        msg["tool_calls"] = Value::Array(std::mem::take(&mut self.blocks));
                    }
                }
                return Json(json!({"id":self.id,"object":"chat.completion","created":self.created,"model":self.model,
                    "choices":[{"index":0,"message":msg,"finish_reason":reason}],"usage":usage})).into_response();
            }
            let choices = json!([{"index":0,"delta":{},"finish_reason":reason}]);
            if self.include_usage {
                self.chat(choices, Value::Null);
                self.chat(json!([]), usage);
            } else {
                self.chat(choices, usage);
            }
            self.buffer.push_str("data: [DONE]\n\n");
        }
        ().into_response()
    }
    pub fn fail(&mut self, status: StatusCode, code: &str, msg: &str) -> Response {
        let mut value = error_body(self.messages, status, code, msg);
        if self.stream {
            if self.native {
                value = json!({"type":"error","code":code,"message":msg});
            }
            self.emit(value);
            return ().into_response();
        }
        (status, Json(value)).into_response()
    }
}
