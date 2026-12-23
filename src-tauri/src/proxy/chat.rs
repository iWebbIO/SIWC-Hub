use serde_json::{json, Value};

/// Stands in for a part that would reach the upstream malformed.
fn note(what: &str) -> Value {
    json!({"type":"input_text","text":format!("[SIWC Hub could not forward {what}]")})
}

fn file(file: &Value) -> Value {
    // A file_id belongs to the caller's own API account, not to the pool.
    let Some(data) = file["file_data"].as_str() else {
        return note("a file without inline data");
    };
    let data = if data.starts_with("data:") {
        data.to_owned()
    } else {
        format!("data:application/pdf;base64,{data}")
    };
    json!({"type":"input_file","file_data":data,
        "filename":file["filename"].as_str().unwrap_or("document.pdf")})
}

fn convert(block: &mut Value, role: &str) {
    // Assistant history is replayed as text only.
    let media = role != "assistant";
    match block["type"].as_str() {
        Some("text") => block["type"] = json!("input_text"),
        Some("input_text") => {}
        Some("refusal") => *block = json!({"type":"input_text","text":block["refusal"]}),
        Some("image_url") if media => {
            let image = &block["image_url"];
            *block = json!({"type":"input_image",
                "image_url":image["url"].as_str().or_else(|| image.as_str()),
                "detail":image["detail"].as_str().unwrap_or("auto")})
        }
        Some("file") if media => *block = file(&block["file"]),
        Some("input_image" | "input_file") if media => {}
        kind => *block = note(&format!("a {} part", kind.unwrap_or("untyped"))),
    }
}

pub(super) fn translate(req: &Value) -> Value {
    let mut input = Vec::new();
    // Legacy function calls have no ID, so pair each result with its call by order.
    let mut legacy_calls = 0;
    let mut pending = None;
    for msg in req["messages"].as_array().into_iter().flatten() {
        let role = msg["role"].as_str().unwrap_or("user");
        let mut content = msg["content"].clone();
        if let Some(parts) = content.as_array_mut() {
            for block in parts.iter_mut() {
                convert(block, role);
            }
        }
        let call_id = match role {
            "tool" => Some(msg["tool_call_id"].clone()),
            "function" => pending.take(),
            _ => None,
        };
        if let Some(call_id) = call_id {
            if let Some(parts) = content.as_array() {
                if parts.iter().all(|p| p["type"] == "input_text") {
                    content = json!(parts
                        .iter()
                        .filter_map(|p| p["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n"));
                }
            } else if content.is_null() {
                content = json!("");
            }
            input.push(json!({"type":"function_call_output","call_id":call_id,"output":content}));
            continue;
        }
        // A function result with no call before it can only be passed on as text.
        let role = if role == "function" { "user" } else { role };
        if let Some(parts) = content.as_array() {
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
            if let Some(call) = msg["function_call"].as_object() {
                legacy_calls += 1;
                let id = json!(format!("call_legacy_{legacy_calls}"));
                input.push(json!({"type":"function_call","call_id":id,
                    "name":call.get("name"),"arguments":call.get("arguments")}));
                pending = Some(id);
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
    let format = &req["response_format"];
    match format["type"].as_str() {
        Some("json_object") => body["text"] = json!({"format":{"type":"json_object"}}),
        Some("json_schema") => {
            let schema = &format["json_schema"];
            let mut out = json!({"type":"json_schema",
                "name":schema["name"].as_str().unwrap_or("result"),
                "schema":schema["schema"],"strict":schema["strict"] == true});
            if let Some(description) = schema["description"].as_str() {
                out["description"] = json!(description);
            }
            body["text"] = json!({"format":out});
        }
        _ => {}
    }
    let legacy = req["functions"]
        .as_array()
        .filter(|_| req["tools"].is_null());
    let tools: Vec<_> = req["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|tool| tool["type"] == "function")
        .map(|tool| &tool["function"])
        .chain(legacy.into_iter().flatten())
        .filter_map(|function| {
            let mut f = function.as_object()?.clone();
            f.insert("type".into(), json!("function"));
            f.entry("parameters").or_insert(json!({"type":"object"}));
            // Chat defaults to non-strict, Responses to strict.
            if f.get("strict").is_none_or(Value::is_null) {
                f.insert("strict".into(), json!(false));
            }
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
    } else if let Some(choice) = req.get("function_call").filter(|c| !c.is_null()) {
        body["tool_choice"] = if choice.is_object() {
            json!({"type":"function","name":choice["name"]})
        } else {
            choice.clone()
        };
    }
    if legacy.is_some() {
        // The legacy protocol has room for one call per turn.
        body["parallel_tool_calls"] = json!(false);
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_format_becomes_text_format() {
        let body = translate(&json!({"response_format":{"type":"json_schema",
            "json_schema":{"name":"r","schema":{"type":"object"}}}}));
        assert_eq!(
            body["text"]["format"],
            json!({"type":"json_schema","name":"r","schema":{"type":"object"},"strict":false})
        );
        let body = translate(&json!({"response_format":{"type":"json_object"},"max_tokens":5}));
        assert_eq!(body["text"]["format"]["type"], "json_object");
        assert!(body.get("max_tokens").is_none());
    }

    #[test]
    fn tools_stay_non_strict_unless_asked() {
        let body = translate(&json!({"tools":[
            {"type":"function","function":{"name":"a"}},
            {"type":"function","function":{"name":"b","strict":true}}
        ]}));
        assert_eq!(body["tools"][0]["strict"], false);
        assert_eq!(body["tools"][1]["strict"], true);
    }

    #[test]
    fn legacy_functions_are_mapped() {
        let body = translate(
            &json!({"functions":[{"name":"f"}],"function_call":{"name":"f"},
            "messages":[
                {"role":"assistant","content":null,"function_call":{"name":"f","arguments":"{}"}},
                {"role":"function","name":"f","content":"done"}
            ]}),
        );
        assert_eq!(body["tools"][0]["name"], "f");
        assert_eq!(body["tool_choice"], json!({"type":"function","name":"f"}));
        assert_eq!(body["parallel_tool_calls"], false);
        assert_eq!(body["input"][0]["type"], "function_call");
        assert_eq!(body["input"][1]["type"], "function_call_output");
        assert_eq!(body["input"][0]["call_id"], body["input"][1]["call_id"]);
    }

    #[test]
    fn other_parts_are_never_forwarded_raw() {
        let body = translate(&json!({"messages":[{"role":"user","content":[
            {"type":"input_audio","input_audio":{"data":"x","format":"wav"}},
            {"type":"file","file":{"filename":"a.pdf","file_data":"data:application/pdf;base64,QQ=="}},
            {"type":"file","file":{"file_id":"file-1"}}
        ]}]}));
        let parts = &body["input"][0]["content"];
        assert_eq!(parts[0]["type"], "input_text");
        assert_eq!(parts[1]["type"], "input_file");
        assert_eq!(parts[1]["filename"], "a.pdf");
        assert_eq!(parts[2]["type"], "input_text");
    }
}
