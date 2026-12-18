use serde_json::{json, Value};

/// OpenAI counts both reads and writes *inside* input, Anthropic reports
/// disjoint buckets. Keep absent or invalid counters distinct from zero.
#[derive(Default, Debug)]
pub(super) struct Tokens {
    pub input: u64,
    pub output: u64,
    pub total: u64,
    pub read: Option<u64>,
    pub written: Option<u64>,
    pub reasoning: u64,
}

impl Tokens {
    pub fn parse(raw: Option<&Value>) -> Self {
        let Some(u) = raw else { return Self::default() };
        let input = u["input_tokens"]
            .as_u64()
            .or_else(|| u["prompt_tokens"].as_u64());
        let output = u["output_tokens"]
            .as_u64()
            .or_else(|| u["completion_tokens"].as_u64())
            .unwrap_or(0);
        let details = u
            .get("input_tokens_details")
            .or_else(|| u.get("prompt_tokens_details"));
        let read = details
            .and_then(|v| v["cached_tokens"].as_u64())
            .filter(|n| input.is_some_and(|i| *n <= i));
        let written = details
            .and_then(|v| v["cache_write_tokens"].as_u64())
            .filter(|n| input.is_some_and(|i| *n <= i - read.unwrap_or(0)));
        let input = input.unwrap_or(0);
        Self {
            input,
            output,
            read,
            written,
            total: u["total_tokens"]
                .as_u64()
                .unwrap_or_else(|| input.saturating_add(output)),
            reasoning: u["output_tokens_details"]["reasoning_tokens"]
                .as_u64()
                .or_else(|| u["completion_tokens_details"]["reasoning_tokens"].as_u64())
                .unwrap_or(0),
        }
    }

    pub fn anthropic(&self) -> Value {
        let mut value = json!({
            "input_tokens": self.input - self.read.unwrap_or(0) - self.written.unwrap_or(0),
            "output_tokens": self.output,
        });
        if let Some(n) = self.read {
            value["cache_read_input_tokens"] = json!(n);
        }
        if let Some(n) = self.written {
            value["cache_creation_input_tokens"] = json!(n);
        }
        value
    }
}

pub(super) fn extract_chat_usage(raw: Option<&Value>) -> Value {
    let Some(u) = raw.filter(|v| v.is_object()) else {
        return Value::Null;
    };
    let t = Tokens::parse(raw);
    let mut result =
        json!({"prompt_tokens":t.input,"completion_tokens":t.output,"total_tokens":t.total});
    if let Some(details) = u
        .get("input_tokens_details")
        .or_else(|| u.get("prompt_tokens_details"))
        .and_then(Value::as_object)
    {
        let mut details = details.clone();
        if t.read.is_none() {
            details.remove("cached_tokens");
        }
        if t.written.is_none() {
            details.remove("cache_write_tokens");
            details.remove("cache_write_tokens_details");
        }
        result["prompt_tokens_details"] = Value::Object(details);
    }
    if let Some(details) = u
        .get("output_tokens_details")
        .or_else(|| u.get("completion_tokens_details"))
    {
        result["completion_tokens_details"] = details.clone();
    }
    result
}
