use serde_json::{json, Value};

pub(super) fn translate(req: &Value) -> Value {
    let mut input = Vec::new();
    for msg in req["messages"].as_array().into_iter().flatten() {
        let role = msg["role"].as_str().unwrap_or("user");
        let mut content = msg["content"].clone();
        if role == "tool" {
            let output = if let Some(parts) = content.as_array() {
                json!(parts
                    .iter()
                    .filter_map(|p| p["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n"))
            } else {
                content
            };
            input.push(json!({"type":"function_call_output","call_id":msg["tool_call_id"],"output":output}));
            continue;
        }
        if let Some(parts) = content.as_array_mut() {
            for block in parts.iter_mut() {
                match block["type"].as_str() {
                    Some("text") => block["type"] = json!("input_text"),
                    Some("image_url") => {
                        *block = json!({"type":"input_image","image_url":block["image_url"]["url"],"detail":block["image_url"]["detail"].as_str().unwrap_or("auto")})
                    }
                    _ => {}
                }
            }
            if role == "assistant" && parts.iter().all(|p| p["text"].is_string()) {
                content = Value::String(parts.iter().filter_map(|p| p["text"].as_str()).collect());
            }
        }
        if !content.is_null() && content != "" {
            let role = if role == "system" { "developer" } else { role };
            input.push(json!({"role":role,"content":content}));
        }
        if role == "assistant" {
            for tool in msg["tool_calls"].as_array().into_iter().flatten() {
                input.push(json!({"type":"function_call","call_id":tool["id"],
                    "name":tool["function"]["name"],"arguments":tool["function"]["arguments"]}));
            }
        }
    }
    let mut body = json!({"model":req["model"].as_str().unwrap_or("gpt-6.2-sol"),"input":input});
    for name in [
        "prompt_cache_key",
        "prompt_cache_options",
        "parallel_tool_calls",
    ] {
        if let Some(value) = req.get(name) {
            body[name] = value.clone();
        }
    }
    if let Some(effort) = req["reasoning_effort"].as_str() {
        body["reasoning"] = json!({"effort":effort});
    }
    let tools: Vec<_> = req["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|tool| tool["type"] == "function")
        .filter_map(|tool| {
            let mut f = tool["function"].as_object()?.clone();
            f.insert("type".into(), json!("function"));
            f.entry("parameters").or_insert(json!({"type":"object"}));
            Some(Value::Object(f))
        })
        .collect();
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
    }
    if let Some(choice) = req.get("tool_choice") {
        body["tool_choice"] = if choice["type"] == "function" {
            json!({"type":"function","name":choice["function"]["name"]})
        } else {
            choice.clone()
        };
    }
    body
}
