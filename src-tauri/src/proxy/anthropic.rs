use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub(super) fn model_name<'a>(requested: &'a str, available: &[&'a str]) -> &'a str {
    if !requested.starts_with("claude-") && !matches!(requested, "sonnet" | "opus" | "haiku") {
        return requested;
    }
    // Haiku carries Claude Code's background chores: spend the least on them.
    let cheap: &[&str] = if requested.contains("haiku") {
        &["gpt-6-luna", "gpt-5.6-luna"]
    } else {
        &[]
    };
    cheap
        .iter()
        .copied()
        .chain(["gpt-6.2-sol", "gpt-6.3-astra", "gpt-6.1-sol"])
        .find(|name| available.contains(name))
        .or_else(|| available.first().copied())
        .unwrap_or("gpt-6.2-sol")
}

/// Stands in for content that cannot be forwarded. Claude Code replays the whole
/// history each turn, so refusing one old block would fail every later request.
fn note(what: &str) -> Value {
    json!({"type":"input_text","text":format!("[SIWC Hub could not forward {what}]")})
}

fn document(block: &Value) -> Result<Value, &'static str> {
    let source = &block["source"];
    let title = block["title"].as_str().filter(|t| !t.is_empty());
    let text = match (source["type"].as_str(), source["media_type"].as_str()) {
        (Some("base64"), Some("application/pdf")) => {
            let data = source["data"].as_str().ok_or("Missing document data")?;
            let mut filename = title.unwrap_or("document").to_owned();
            if !filename.to_ascii_lowercase().ends_with(".pdf") {
                filename.push_str(".pdf");
            }
            return Ok(json!({"type":"input_file","filename":filename,
                "file_data":format!("data:application/pdf;base64,{data}")}));
        }
        (Some("text"), _) => source["data"]
            .as_str()
            .ok_or("Missing document data")?
            .to_owned(),
        (Some("content"), _) => match &source["content"] {
            Value::String(text) => text.clone(),
            parts => parts
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| p["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        },
        _ => return Ok(note("a document with an unsupported source")),
    };
    let text = match title {
        Some(title) => format!("{title}\n{text}"),
        None => text,
    };
    Ok(json!({"type":"input_text","text":text}))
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
        Some(_) => return Ok(note("an image with an unsupported source")),
        None => return Err("Missing image source"),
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
                    Some("document") => document(item)?,
                    Some("tool_reference") => json!({"type":"input_text","text":item["tool_name"]}),
                    Some(kind) => note(&format!("a {kind} block")),
                    None => return Err("Invalid tool_result content"),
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
                    // Anthropic cache_control isn't a Responses breakpoint. SIWC can
                    // reject explicit markers even on GPT-6 models. Keep the prefix
                    // intact and let the upstream choose implicit cache boundaries.
                    parts.push(json!({"type":"input_text","text":text}));
                }
            }
            Some("image") if role == "user" => parts.push(image(block)?),
            Some("document") if role == "user" => parts.push(document(block)?),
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
            // A misplaced call or result would break their pairing upstream.
            Some("tool_use" | "tool_result") | None => {
                return Err("Unsupported Messages content block")
            }
            Some(kind) => parts.push(note(&format!("a {kind} block"))),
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
    // Never forward raw session headers or Claude's private user metadata.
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
        // Capped at "high": higher levels spend noticeably more quota.
        let effort = match effort {
            "max" | "xhigh" => "high",
            "low" | "medium" | "high" => effort,
            _ => "medium",
        };
        body["reasoning"] = json!({"effort":effort});
    }
    if let Some(schema) = req["output_config"]["format"].get("schema") {
        body["text"] = json!({"format":{"type":"json_schema","name":"result","schema":schema}});
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(messages: Value) -> Value {
        translate(&json!({"messages":messages}), "gpt-6.2-sol", None).unwrap()
    }

    #[test]
    fn documents_become_files_and_text() {
        let pdf = json!({"type":"document","title":"spec",
            "source":{"type":"base64","media_type":"application/pdf","data":"QUJD"}});
        let text = json!({"type":"document",
            "source":{"type":"text","media_type":"text/plain","data":"plain"}});
        let body = run(json!([
            {"role":"user","content":[pdf, text]},
            {"role":"assistant","content":[{"type":"tool_use","id":"a","name":"Read","input":{}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"a","content":[pdf]}]}
        ]));
        let file = json!({"type":"input_file","filename":"spec.pdf",
            "file_data":"data:application/pdf;base64,QUJD"});
        assert_eq!(body["input"][0]["content"][0], file);
        assert_eq!(body["input"][0]["content"][1]["text"], "plain");
        assert_eq!(body["input"][2]["output"][0], file);
    }

    #[test]
    fn unknown_history_blocks_become_notes() {
        let body = run(json!([
            {"role":"assistant","content":[{"type":"server_tool_use","id":"s"}]},
            {"role":"user","content":[{"type":"container_upload"},
                {"type":"image","source":{"type":"file","file_id":"f"}}]}
        ]));
        assert!(body["input"][0]["content"]
            .as_str()
            .unwrap()
            .contains("server_tool_use"));
        assert_eq!(body["input"][1]["content"][0]["type"], "input_text");
        assert_eq!(body["input"][1]["content"][1]["type"], "input_text");
        let misplaced = json!({"messages":[{"role":"user","content":[{"type":"tool_use"}]}]});
        assert!(translate(&misplaced, "m", None).is_err());
    }

    #[test]
    fn haiku_goes_to_the_cheapest_model() {
        let all = ["gpt-6.2-sol", "gpt-5.6-luna", "gpt-6-luna"];
        assert_eq!(model_name("claude-haiku-4-5", &all), "gpt-6-luna");
        assert_eq!(model_name("haiku", &all[..2]), "gpt-5.6-luna");
        assert_eq!(model_name("haiku", &all[..1]), "gpt-6.2-sol");
        assert_eq!(model_name("claude-opus-5", &all), "gpt-6.2-sol");
        assert_eq!(model_name("gpt-test", &all), "gpt-test");
    }

    #[test]
    fn efforts_above_high_are_capped() {
        for effort in ["xhigh", "max"] {
            let req = json!({"output_config":{"effort":effort},
                "messages":[{"role":"user","content":"hi"}]});
            let body = translate(&req, "m", None).unwrap();
            assert_eq!(body["reasoning"]["effort"], "high");
        }
    }
}
