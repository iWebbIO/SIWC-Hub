use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub(super) fn model_name<'a>(requested: &'a str, available: &[&'a str]) -> &'a str {
    if !requested.starts_with("claude-") && !matches!(requested, "sonnet" | "opus" | "haiku") {
        return requested;
    }
    ["gpt-6.2-sol", "gpt-6.3-astra", "gpt-6.1-sol"]
        .into_iter()
        .find(|name| available.contains(name))
        .or_else(|| available.first().copied())
        .unwrap_or("gpt-6.2-sol")
}

fn image(block: &Value) -> Result<Value, &'static str> {
    let source = &block["source"];
    let url = match source["type"].as_str() {
        Some("base64") => format!(
            "data:{};base64,{}",
            source["media_type"].as_str().ok_or("Missing image type")?,
            source["data"].as_str().ok_or("Missing image data")?
        ),
        Some("url") => source["url"]
            .as_str()
            .ok_or("Missing image URL")?
            .to_owned(),
        _ => return Err("Unsupported image source"),
    };
    Ok(json!({"type":"input_image","image_url":url}))
}

fn tool_result(block: &Value) -> Result<Value, &'static str> {
    let mut parts = Vec::new();
    if block["is_error"] == true {
        parts.push(json!({"type":"input_text","text":"Tool returned an error:"}));
    }
    match &block["content"] {
        Value::String(text) if parts.is_empty() => return Ok(json!(text)),
        Value::String(text) => parts.push(json!({"type":"input_text","text":text})),
        Value::Array(items) => {
            for item in items {
                parts.push(match item["type"].as_str() {
                    Some("text") => json!({"type":"input_text","text":item["text"]}),
                    Some("image") => image(item)?,
                    Some("tool_reference") => json!({"type":"input_text","text":item["tool_name"]}),
                    _ => return Err("Unsupported tool_result content"),
                });
            }
        }
        Value::Null => (),
        _ => return Err("Invalid tool_result content"),
    }
    if parts.iter().all(|p| p["type"] == "input_text") {
        return Ok(json!(parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")));
    }
    Ok(Value::Array(parts))
}

fn append(input: &mut Vec<Value>, role: &str, content: &Value) -> Result<(), &'static str> {
    let role = match role {
        "system" | "developer" => "developer",
        "user" | "assistant" => role,
        _ => return Err("Invalid message role"),
    };
    let single;
    let blocks = if let Some(text) = content.as_str() {
        single = vec![json!({"type":"text","text":text})];
        &single
    } else {
        content
            .as_array()
            .ok_or("Expected text or content blocks")?
    };
    let mut parts = Vec::new();
    let flush = |parts: &mut Vec<Value>, input: &mut Vec<Value>| {
        if !parts.is_empty() {
            let parts = std::mem::take(parts);
            let content = if role == "assistant" {
                // We have the text, not a stored Responses output item ID.
                Value::String(parts.iter().filter_map(|p| p["text"].as_str()).collect())
            } else {
                Value::Array(parts)
            };
            input.push(json!({"role":role,"content":content}));
        }
    };
    for block in blocks {
        match block["type"].as_str() {
            Some("text") => {
                let text = block["text"].as_str().ok_or("Missing text")?;
                if !text.is_empty() {
                    let mut part = json!({"type":"input_text","text":text});
                    if role != "assistant" && block["cache_control"]["type"] == "ephemeral" {
                        part["prompt_cache_breakpoint"] = json!({"mode":"explicit"});
                    }
                    parts.push(part);
                }
            }
            Some("image") if role == "user" => parts.push(image(block)?),
            Some("tool_use") if role == "assistant" => {
                flush(&mut parts, input);
                input.push(json!({"type":"function_call","call_id":block["id"].as_str().ok_or("Missing tool ID")?,
                    "name":block["name"].as_str().ok_or("Missing tool name")?,
                    "arguments":block["input"].to_string()}));
            }
            Some("tool_result") if role == "user" => {
                flush(&mut parts, input);
                input.push(json!({"type":"function_call_output","call_id":block["tool_use_id"].as_str().ok_or("Missing tool_use_id")?,
                    "output":tool_result(block)?}));
            }
            Some("thinking" | "redacted_thinking") if role == "assistant" => (),
            _ => return Err("Unsupported Messages content block"),
        }
    }
    flush(&mut parts, input);
    Ok(())
}

pub(super) fn translate(
    req: &Value,
    model: &str,
    session: Option<&str>,
) -> Result<Value, &'static str> {
    let mut input = Vec::new();
    if let Some(system) = req.get("system").filter(|s| !s.is_null()) {
        append(&mut input, "developer", system)?;
    }
    let messages = req["messages"]
        .as_array()
        .filter(|a| !a.is_empty())
        .ok_or("Expected a nonempty messages array")?;
    for msg in messages {
        append(
            &mut input,
            msg["role"].as_str().ok_or("Missing message role")?,
            &msg["content"],
        )?;
    }
    if input.is_empty() {
        return Err("Expected messages with content");
    }
    let mut body = json!({"model":model,"input":input});
    // Keep implicit caching in addition to explicit text boundaries. The
    // providers' TTLs don't correspond, so retain the upstream default;
    // never forward raw session headers or Claude's private user metadata.
    if let Some(key) = req["prompt_cache_key"].as_str() {
        body["prompt_cache_key"] = json!(key);
    } else if let Some(session) = session.filter(|s| !s.trim().is_empty()) {
        body["prompt_cache_key"] = json!(format!("{:x}", Sha256::digest(session.as_bytes())));
    }
    let mut tools = Vec::new();
    for tool in req["tools"].as_array().into_iter().flatten() {
        let Some(schema) = tool.get("input_schema") else {
            return Err("Anthropic server tools are unavailable. Use client-side tools.");
        };
        tools.push(json!({"type":"function","name":tool["name"].as_str().ok_or("Missing tool name")?,
            "description":tool["description"].as_str().unwrap_or(""),"parameters":schema,"strict":false}));
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
    }
    let choice = &req["tool_choice"];
    if let Some(kind) = choice["type"].as_str() {
        body["tool_choice"] = match kind {
            "none" | "auto" => json!(kind),
            "any" => json!("required"),
            "tool" => {
                json!({"type":"function","name":choice["name"].as_str().ok_or("Missing tool choice name")?})
            }
            _ => return Err("Unsupported tool choice"),
        };
    }
    if choice["disable_parallel_tool_use"] == true {
        body["parallel_tool_calls"] = json!(false);
    }
    if let Some(effort) = req["output_config"]["effort"].as_str() {
        body["reasoning"] = json!({"effort":match effort {"max"|"xhigh"=>"high","low"|"medium"|"high"=>effort,_=>"medium"}});
    }
    if let Some(schema) = req["output_config"]["format"].get("schema") {
        body["text"] = json!({"format":{"type":"json_schema","name":"result","schema":schema}});
    }
    Ok(body)
}

/// Older models don't support explicit cache breakpoints. In implicit mode
/// one of four writes is reserved for the last eligible message.
pub(super) fn limit_breakpoints(body: &mut Value) {
    let model = body["model"].as_str().unwrap_or_default();
    let mut remaining = if model.starts_with("gpt-6") || model.starts_with("gpt-5.6") {
        3
    } else {
        0
    };
    for item in body["input"].as_array_mut().into_iter().flatten() {
        let Some(content) = item.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for part in content {
            if let Some(fields) = part
                .as_object_mut()
                .filter(|m| m.contains_key("prompt_cache_breakpoint"))
            {
                if remaining == 0 {
                    fields.remove("prompt_cache_breakpoint");
                } else {
                    remaining -= 1;
                }
            }
        }
    }
}
