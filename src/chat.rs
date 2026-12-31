//! ADCode 对话转发：`POST /v1/ai/tagflow/chat/completions`（Bearer idToken，OpenAI 兼容 SSE）。
//!
//! 上游校验很严（服务端 `tagflow.ts` 的 `chatBody`）：
//! - 请求体只允许 `model, messages, tools, tool_choice, stream, stream_options,
//!   max_tokens, max_completion_tokens, reasoning_effort`，多一个字段就 400 `bad-request`；
//! - `messages` 只接受 role=system/user/assistant/tool，content 必须是 string
//!   （assistant 带 tool_calls 时可为 null）；数组形式只允许纯 text parts（合并成字符串）；
//!   图片 part（image_url/image）一律 400 `images-not-supported`；
//! - `developer` 角色、`function` 角色、`max_tokens=0`、`max_tokens` 与
//!   `max_completion_tokens` 同时出现都会 400；
//! - `tagflow-code-flash-1` 只接受 `reasoning_effort` = none/low/high/max（medium/xhigh/minimal
//!   会以 `stream-interrupted` 中断），这里按模型映射档位。
//!
//! 插件职责：白名单清洗请求体、合并 text parts、拒绝图片、强制 `stream:true` +
//! `stream_options.include_usage:true`、带桌面端那套 `x-adcode-*` 头、原样转发 SSE
//! （含 `reasoning_content` 与 `tool_calls`）、把 chunk 的 `model` 改回请求名。

use agent2api_wasm_sdk::{self as sdk, http, json, sse::SseDecoder, Error, Result, Value};

use super::{account, client, errors, models};

const CHAT_TIMEOUT_MS: u64 = 300_000;

/// 上游允许的请求体键（白名单，其余一律丢弃）。
const ALLOWED_BODY_KEYS: &[&str] = &[
    "model",
    "messages",
    "tools",
    "tool_choice",
    "stream",
    "stream_options",
    "max_tokens",
    "max_completion_tokens",
    "reasoning_effort",
];

/// 支持 reasoning_effort 透传的模型（实测接受 none/low/medium/high/xhigh/max 中至少标准档位）。
/// 未列出的模型不透传 reasoning_effort，避免上游 400/中断。
fn effort_supported(model: &str) -> bool {
    matches!(
        model,
        "tagflow-code-flash-1"
            | "tagflow-code-27b"
            | "gpt-6-luna"
            | "xpl-deepseek-v4.1-flash"
            | "xpl-deepseek-v4.1-flash-1017"
    )
}

/// 把请求的推理档位映射成该模型实际接受的取值；None 表示不传。
pub fn map_effort(model: &str, level: &str) -> Option<&'static str> {
    let level = level.trim().to_ascii_lowercase();
    if level.is_empty() || !effort_supported(model) {
        return None;
    }
    // flash-1 只接受 none/low/high/max，其余档位映射到最近的可接受档位。
    if model == "tagflow-code-flash-1" {
        return match level.as_str() {
            "none" => Some("none"),
            "low" | "minimal" => Some("low"),
            "medium" | "high" => Some("high"),
            "xhigh" | "max" => Some("max"),
            _ => None,
        };
    }
    match level.as_str() {
        "none" => Some("none"),
        "minimal" | "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        "xhigh" => Some("xhigh"),
        "max" => Some("max"),
        _ => None,
    }
}

/// 把 content 统一成字符串；数组只允许纯 text parts；含图片/未知 part 报 400。
fn content_text(content: &Value, role: &str) -> Result<Option<String>> {
    match content {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text.clone())),
        Value::Array(parts) => {
            let mut out = String::new();
            for part in parts {
                let kind = part["type"].as_str().unwrap_or("");
                match kind {
                    "text" | "input_text" | "output_text" => {
                        let text = part["text"]
                            .as_str()
                            .ok_or_else(|| Error::http(400, "ADCode 文本内容块缺少 text 字段"))?;
                        out.push_str(text);
                    }
                    "image_url" | "image" | "input_image" => {
                        return Err(Error::http(
                            400,
                            "ADCode 的 Included AI 不支持图片输入（images-not-supported），请去掉图片后重试",
                        )
                        .with_code("adcode_images_not_supported"));
                    }
                    other => {
                        return Err(Error::http(
                            400,
                            format!("ADCode 不支持消息内容类型 {other:?}（仅支持文本）"),
                        ));
                    }
                }
            }
            let _ = role;
            Ok(Some(out))
        }
        _ => Err(Error::http(400, "ADCode 消息 content 必须是字符串或文本块数组")),
    }
}

fn sanitize_tools(tools: &Value) -> Result<Value> {
    let Some(rows) = tools.as_array() else {
        return Err(Error::http(400, "ADCode 请求的 tools 必须是数组"));
    };
    if rows.is_empty() {
        return Ok(json!([]));
    }
    if rows.len() > 100 {
        return Err(Error::http(400, "ADCode 工具数量超过上限（最多 100 个）"));
    }
    let mut out = Vec::with_capacity(rows.len());
    for tool in rows {
        if tool["type"].as_str() != Some("function") || !tool["function"].is_object() {
            return Err(Error::http(
                400,
                "ADCode 只支持标准 function 工具（type=function + function.name/parameters）",
            ));
        }
        let function = &tool["function"];
        let name = function["name"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| Error::http(400, "ADCode 工具缺少 function.name"))?;
        let mut clean = serde_json::Map::new();
        clean.insert("name".to_string(), json!(name));
        if let Some(description) = function.get("description").filter(|v| !v.is_null()) {
            clean.insert("description".to_string(), description.clone());
        }
        if let Some(parameters) = function.get("parameters").filter(|v| !v.is_null()) {
            clean.insert("parameters".to_string(), parameters.clone());
        }
        if let Some(strict) = function.get("strict").filter(|v| v.is_boolean()) {
            clean.insert("strict".to_string(), strict.clone());
        }
        out.push(json!({ "type": "function", "function": Value::Object(clean) }));
    }
    Ok(Value::Array(out))
}

fn sanitize_tool_choice(choice: &Value) -> Result<Value> {
    match choice {
        Value::String(text) if matches!(text.as_str(), "auto" | "none" | "required") => {
            Ok(json!(text))
        }
        Value::Object(_) if choice["type"] == "function" => {
            let name = choice
                .pointer("/function/name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .ok_or_else(|| Error::http(400, "ADCode tool_choice 缺少 function.name"))?;
            Ok(json!({ "type": "function", "function": { "name": name } }))
        }
        _ => Err(Error::http(
            400,
            "ADCode 只支持 auto/none/required 或指定 function 的 tool_choice",
        )),
    }
}

fn sanitize_messages(messages: &Value) -> Result<Vec<Value>> {
    let rows = messages
        .as_array()
        .filter(|rows| !rows.is_empty())
        .ok_or_else(|| Error::http(400, "ADCode 请求缺少 messages"))?;
    if rows.len() > 4000 {
        return Err(Error::http(
            413,
            format!("ADCode 一次最多读取 4000 条消息（当前 {} 条），请压缩历史", rows.len()),
        ));
    }
    let mut out = Vec::with_capacity(rows.len());
    for message in rows {
        if !message.is_object() {
            return Err(Error::http(400, "ADCode 消息必须是对象"));
        }
        let raw_role = message["role"].as_str().unwrap_or("").trim();
        // developer → system（上游只认 system/user/assistant/tool）。
        let role = match raw_role {
            "system" | "user" | "assistant" | "tool" => raw_role,
            "developer" => "system",
            "function" => "tool",
            other => {
                return Err(Error::http(
                    400,
                    format!("ADCode 不支持消息角色 {other:?}"),
                ));
            }
        };
        let content = content_text(&message["content"], role)?;
        let has_tool_calls = message["tool_calls"]
            .as_array()
            .is_some_and(|calls| !calls.is_empty());
        let mut clean = serde_json::Map::new();
        clean.insert("role".to_string(), json!(role));
        match role {
            "assistant" => {
                match content {
                    Some(text) => {
                        clean.insert("content".to_string(), json!(text));
                    }
                    None if has_tool_calls => {
                        clean.insert("content".to_string(), Value::Null);
                    }
                    None => {
                        clean.insert("content".to_string(), json!(""));
                    }
                }
                if has_tool_calls {
                    let mut calls = Vec::new();
                    for (index, call) in message["tool_calls"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .enumerate()
                    {
                        let id = call["id"].as_str().unwrap_or("").to_string();
                        let name = call
                            .pointer("/function/name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let arguments = match &call["function"]["arguments"] {
                            Value::String(text) => text.clone(),
                            Value::Null => "{}".to_string(),
                            other => other.to_string(),
                        };
                        calls.push(json!({
                            "id": id,
                            "type": "function",
                            "function": { "name": name, "arguments": arguments }
                        }));
                        let _ = index;
                    }
                    clean.insert("tool_calls".to_string(), Value::Array(calls));
                }
                if let Some(reasoning) = message
                    .get("reasoning_content")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                {
                    clean.insert("reasoning_content".to_string(), json!(reasoning));
                }
            }
            "tool" => {
                let text = content.unwrap_or_default();
                clean.insert("content".to_string(), json!(text));
                if let Some(id) = message["tool_call_id"].as_str().filter(|id| !id.is_empty()) {
                    clean.insert("tool_call_id".to_string(), json!(id));
                }
                if let Some(name) = message["name"].as_str().filter(|name| !name.is_empty()) {
                    clean.insert("name".to_string(), json!(name));
                }
            }
            _ => {
                clean.insert("content".to_string(), json!(content.unwrap_or_default()));
            }
        }
        out.push(Value::Object(clean));
    }
    Ok(out)
}

/// 清洗请求体，返回 `(上游 body, 请求的模型名)`。
pub fn build_body(mut params: Value) -> Result<(Value, String)> {
    let reasoning_level = params["reasoning"].as_str().unwrap_or("").to_string();
    let wire_model = params["wire_model"]
        .as_str()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_string);
    let body = sdk::take_body(&mut params).unwrap_or(Value::Null);
    drop(params);
    if !body.is_object() {
        return Err(Error::http(400, "ADCode 请求体必须是 JSON 对象"));
    }
    let requested = wire_model
        .or_else(|| body["model"].as_str().map(str::to_string))
        .filter(|model| !model.trim().is_empty())
        .ok_or_else(|| Error::http(400, "ADCode 请求缺少模型"))?;
    let upstream_model = models::upstream_id(&requested);
    if upstream_model.is_empty() || upstream_model.len() > 256 || upstream_model.chars().any(char::is_control) {
        return Err(Error::http(400, "ADCode 模型名称无效"));
    }

    let mut out = serde_json::Map::new();
    // 只保留白名单键；model 用去别名后的上游 id。
    for key in ALLOWED_BODY_KEYS {
        if let Some(value) = body.get(*key).filter(|value| !value.is_null()) {
            out.insert((*key).to_string(), value.clone());
        }
    }
    out.insert("model".to_string(), json!(upstream_model));

    let messages = sanitize_messages(body.get("messages").unwrap_or(&Value::Null))?;
    out.insert("messages".to_string(), Value::Array(messages));

    if let Some(tools) = out.get("tools").cloned() {
        let clean = sanitize_tools(&tools)?;
        if clean.as_array().is_some_and(|rows| rows.is_empty()) {
            out.remove("tools");
            out.remove("tool_choice");
        } else {
            out.insert("tools".to_string(), clean);
            if let Some(choice) = out.get("tool_choice").cloned() {
                let clean_choice = sanitize_tool_choice(&choice)?;
                out.insert("tool_choice".to_string(), clean_choice);
            }
        }
    } else {
        out.remove("tool_choice");
    }

    // 只保留一个输出上限字段，且必须为正数（0/负数上游会 400）。
    let max_tokens = out
        .get("max_tokens")
        .or_else(|| out.get("max_completion_tokens"))
        .and_then(Value::as_u64)
        .filter(|value| *value > 0);
    out.remove("max_tokens");
    out.remove("max_completion_tokens");
    if let Some(max_tokens) = max_tokens {
        out.insert("max_tokens".to_string(), json!(max_tokens));
    }

    // reasoning_effort：客户端 body 里的优先，否则用宿主给的 reasoning 档位；按模型映射。
    let requested_effort = out
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            if reasoning_level.trim().is_empty() {
                None
            } else {
                Some(reasoning_level.clone())
            }
        });
    out.remove("reasoning_effort");
    if let Some(effort) = requested_effort {
        if let Some(mapped) = map_effort(&upstream_model, &effort) {
            out.insert("reasoning_effort".to_string(), json!(mapped));
        }
    }

    out.insert("stream".to_string(), json!(true));
    out.insert("stream_options".to_string(), json!({ "include_usage": true }));

    Ok((Value::Object(out), requested))
}

#[derive(Default)]
struct Output {
    pending: Vec<String>,
    pending_bytes: usize,
    started: bool,
    meaningful: bool,
    complete: bool,
    requested_model: String,
}

fn chunk_is_meaningful(value: &Value) -> bool {
    let Some(choices) = value["choices"].as_array() else {
        return false;
    };
    choices.iter().any(|choice| {
        let delta = &choice["delta"];
        ["content", "reasoning_content", "reasoning"]
            .iter()
            .any(|key| delta[*key].as_str().is_some_and(|text| !text.is_empty()))
            || delta["tool_calls"].as_array().is_some_and(|calls| !calls.is_empty())
            || delta["function_call"].is_object()
            || choice["finish_reason"].as_str().is_some()
    })
}

fn chunk_error(value: &Value) -> Option<Error> {
    if value["error"].is_object() {
        return Some(errors::http_error(502, value));
    }
    for choice in value["choices"].as_array().into_iter().flatten() {
        if choice.get("error").is_some_and(|error| !error.is_null()) {
            return Some(errors::http_error(502, &json!({ "error": choice["error"] })));
        }
        if matches!(choice["finish_reason"].as_str(), Some("content_filter" | "safety")) {
            return Some(errors::http_error(403, &json!({ "message": "content_filter" })));
        }
    }
    None
}

fn rewrite_model(value: &mut Value, requested_model: &str) {
    if !requested_model.is_empty() && value["model"].is_string() {
        value["model"] = json!(requested_model);
    }
}

impl Output {
    fn start(&mut self) -> Result<()> {
        if !self.started {
            sdk::stream_head(200)?;
            self.started = true;
        }
        for data in self.pending.drain(..) {
            sdk::stream_bytes(format!("data: {data}\n\n").as_bytes())?;
        }
        self.pending_bytes = 0;
        Ok(())
    }

    fn event(&mut self, data: &str) -> Result<()> {
        if self.complete {
            return Ok(());
        }
        if data.contains('\n') {
            let parts: Vec<&str> = data
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect();
            if parts.len() > 1 {
                for part in parts {
                    self.event(part)?;
                    if self.complete {
                        break;
                    }
                }
                return Ok(());
            }
        }
        if data.trim() == "[DONE]" {
            if !self.meaningful {
                return Err(Error::http(502, "ADCode 未返回有效内容或结束原因"));
            }
            self.start()?;
            sdk::stream_bytes(b"data: [DONE]\n\n")?;
            self.complete = true;
            return Ok(());
        }
        let mut value: Value = serde_json::from_str(data)
            .map_err(|_| Error::http(502, "ADCode 流式事件不是有效 JSON"))?;
        if let Some(error) = chunk_error(&value) {
            return Err(error);
        }
        if !value["choices"].is_array() {
            return Err(Error::http(502, "ADCode 流式事件缺少 choices"));
        }
        self.meaningful |= chunk_is_meaningful(&value);
        rewrite_model(&mut value, &self.requested_model);
        let text = value.to_string();
        if self.started {
            sdk::stream_bytes(format!("data: {text}\n\n").as_bytes())?;
        } else {
            self.pending_bytes = self.pending_bytes.saturating_add(text.len());
            if (self.pending_bytes > 64 * 1024 || self.pending.len() >= 128) && !self.meaningful {
                return Err(Error::http(502, "ADCode 流中未出现有效内容，前置事件超过限制"));
            }
            self.pending.push(text);
            if self.meaningful {
                self.start()?;
            }
        }
        Ok(())
    }

    fn consume(&mut self, mut response: http::Response) -> Result<()> {
        let content_type = response.headers["content-type"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase();
        if content_type.contains("application/json") {
            let bytes = response.bytes(4 * 1024 * 1024)?;
            let mut value: Value = serde_json::from_slice(&bytes)
                .map_err(|_| Error::http(502, "ADCode 未返回有效的模型响应"))?;
            if value["error"].is_object() {
                return Err(errors::http_error(502, &value));
            }
            let choices = value["choices"]
                .as_array()
                .ok_or_else(|| Error::http(502, "ADCode 模型响应缺少 choices"))?;
            let mut deltas = Vec::with_capacity(choices.len());
            for (index, choice) in choices.iter().enumerate() {
                if !choice.is_object() {
                    return Err(Error::http(502, "ADCode 模型响应格式无效"));
                }
                let mut delta = if choice["message"].is_object() {
                    choice["message"].clone()
                } else if choice["delta"].is_object() {
                    choice["delta"].clone()
                } else {
                    return Err(Error::http(502, "ADCode 模型响应缺少 message/delta"));
                };
                if let Some(calls) = delta["tool_calls"].as_array_mut() {
                    for (call_index, call) in calls.iter_mut().enumerate() {
                        if call.is_object() {
                            call["index"] = json!(call_index);
                        }
                    }
                }
                let mut next = choice.clone();
                next["delta"] = delta;
                if next["index"].is_null() {
                    next["index"] = json!(index);
                }
                if let Some(object) = next.as_object_mut() {
                    object.remove("message");
                }
                deltas.push(next);
            }
            value["object"] = json!("chat.completion.chunk");
            value["choices"] = json!(deltas);
            rewrite_model(&mut value, &self.requested_model);
            let text = value.to_string();
            self.meaningful = true;
            if self.started {
                sdk::stream_bytes(format!("data: {text}\n\n").as_bytes())?;
            } else {
                self.pending.push(text);
                self.start()?;
            }
            return self.event("[DONE]");
        }
        if content_type.contains("text/html") {
            return Err(Error::http(502, "ADCode 返回了网页而不是模型回答"));
        }
        let mut decoder = SseDecoder::default();
        while let Some(bytes) = response.read()? {
            for data in decoder.push(&bytes)? {
                self.event(&data)?;
            }
            if self.complete {
                return Ok(());
            }
        }
        for data in decoder.push(b"\n\n")? {
            self.event(&data)?;
        }
        if self.complete {
            Ok(())
        } else {
            Err(Error::http(502, "ADCode 上游流提前中断，未收到完整结束标记"))
        }
    }
}

/// 取当前账号的 idToken；快过期且能续期时先续一次，避免对话中途 401。
fn fresh_token() -> Result<String> {
    let record = sdk::account()?;
    let secret = record["secret"].clone();
    let token = account::token(&secret)?;
    let exp = account::expires_of(&secret);
    let near = exp > 0 && exp.saturating_sub(60_000) <= sdk::now();
    if near && !account::refresh_token(&secret).is_empty() {
        if let Ok(fresh) = account::refresh() {
            return Ok(fresh);
        }
    }
    Ok(token)
}

pub fn forward(params: Value) -> Result<()> {
    let (body, requested_model) = build_body(params)?;
    let token = fresh_token()?;
    let mut headers = client::chat_headers(&token)?;
    headers["Content-Type"] = json!("application/json");
    let response = http::open_timeout(
        "POST",
        &format!("{}/ai/tagflow/chat/completions", client::API_V1),
        headers,
        Some(&body),
        CHAT_TIMEOUT_MS,
    )?;
    if !(200..300).contains(&response.status) {
        let status = response.status;
        let retry_after = response
            .headers
            .get("retry-after")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                response
                    .headers_raw
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
                    .map(|(_, v)| v.clone())
            });
        let bytes = response.bytes(1024 * 1024)?;
        let mut error = errors::from_bytes_retry(status, retry_after.as_deref(), &bytes);
        error.message = error.message.replace(&token, "[凭据已隐藏]");
        return Err(error);
    }
    let mut output = Output {
        requested_model,
        ..Output::default()
    };
    match output.consume(response) {
        Ok(()) => Ok(()),
        Err(mut error) => {
            error.message = error.message.replace(&token, "[凭据已隐藏]");
            if output.started {
                sdk::stream_event(&errors::event(&error))?;
            }
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_params(body: Value) -> Value {
        json!({ "body": body, "reasoning": "" })
    }

    #[test]
    fn drops_unknown_fields_and_forces_stream() {
        let params = base_params(json!({
            "model": "adcode-tagflow-code-flash-1",
            "messages": [{ "role": "user", "content": "hi" }],
            "temperature": 0.2,
            "top_p": 0.9,
            "stream": false,
            "max_tokens": 128
        }));
        let (body, requested) = build_body(params).unwrap();
        assert_eq!(requested, "adcode-tagflow-code-flash-1");
        assert_eq!(body["model"], "tagflow-code-flash-1");
        assert!(body.get("temperature").is_none());
        assert!(body.get("top_p").is_none());
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"]["include_usage"], true);
        assert_eq!(body["max_tokens"], 128);
    }

    #[test]
    fn flattens_text_parts_and_rejects_images() {
        let params = base_params(json!({
            "model": "tagflow-code-flash-1",
            "messages": [{ "role": "user", "content": [{ "type": "text", "text": "a" }, { "type": "text", "text": "b" }] }]
        }));
        let (body, _) = build_body(params).unwrap();
        assert_eq!(body["messages"][0]["content"], "ab");

        let params = base_params(json!({
            "model": "tagflow-code-flash-1",
            "messages": [{ "role": "user", "content": [{ "type": "image_url", "image_url": { "url": "data:image/png;base64,AA" } }] }]
        }));
        let error = build_body(params).unwrap_err();
        assert_eq!(error.status, Some(400));
        assert!(error.message.contains("图片"));
    }

    #[test]
    fn maps_developer_role_and_keeps_tool_history() {
        let params = base_params(json!({
            "model": "tagflow-code-flash-1",
            "messages": [
                { "role": "developer", "content": "be brief" },
                { "role": "user", "content": "hi" },
                { "role": "assistant", "content": null, "tool_calls": [
                    { "id": "c1", "type": "function", "function": { "name": "f", "arguments": "{}" } }
                ], "extra_field": 1 },
                { "role": "tool", "tool_call_id": "c1", "content": "ok", "name": "f" }
            ],
            "tools": [{ "type": "function", "function": { "name": "f", "description": "d", "parameters": { "type": "object" }, "strict": true, "unknown": 1 } }],
            "tool_choice": { "type": "function", "function": { "name": "f" } }
        }));
        let (body, _) = build_body(params).unwrap();
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][2]["content"], Value::Null);
        assert_eq!(body["messages"][2]["tool_calls"][0]["function"]["name"], "f");
        assert!(body["messages"][2].get("extra_field").is_none());
        assert_eq!(body["messages"][3]["tool_call_id"], "c1");
        assert_eq!(body["tools"][0]["function"]["name"], "f");
        assert!(body["tools"][0]["function"].get("unknown").is_none());
        assert_eq!(body["tool_choice"]["function"]["name"], "f");
    }

    #[test]
    fn single_output_limit_and_positive() {
        let params = base_params(json!({
            "model": "tagflow-code-flash-1",
            "messages": [{ "role": "user", "content": "hi" }],
            "max_tokens": 10,
            "max_completion_tokens": 20
        }));
        let (body, _) = build_body(params).unwrap();
        assert_eq!(body["max_tokens"], 10);
        assert!(body.get("max_completion_tokens").is_none());

        let params = base_params(json!({
            "model": "tagflow-code-flash-1",
            "messages": [{ "role": "user", "content": "hi" }],
            "max_tokens": 0
        }));
        let (body, _) = build_body(params).unwrap();
        assert!(body.get("max_tokens").is_none());
    }

    #[test]
    fn maps_reasoning_effort_per_model() {
        // flash-1 只接受 none/low/high/max。
        assert_eq!(map_effort("tagflow-code-flash-1", "medium"), Some("high"));
        assert_eq!(map_effort("tagflow-code-flash-1", "xhigh"), Some("max"));
        assert_eq!(map_effort("tagflow-code-flash-1", "minimal"), Some("low"));
        assert_eq!(map_effort("tagflow-code-flash-1", "low"), Some("low"));
        assert_eq!(map_effort("tagflow-code-27b", "medium"), Some("medium"));
        assert_eq!(map_effort("tagflow-code-27b", "minimal"), Some("low"));
        assert_eq!(map_effort("gpt-6-luna", "minimal"), Some("low"));
        assert_eq!(map_effort("tagflow-code-27b", "xhigh"), Some("xhigh"));
        assert_eq!(map_effort("unknown-model", "high"), None);
        assert_eq!(map_effort("tagflow-code-flash-1", ""), None);

        let params = json!({
            "body": { "model": "tagflow-code-flash-1", "messages": [{ "role": "user", "content": "hi" }], "reasoning_effort": "medium" },
            "reasoning": "high"
        });
        let (body, _) = build_body(params).unwrap();
        assert_eq!(body["reasoning_effort"], "high");
    }

    #[test]
    fn rewrites_upstream_model_to_request_name() {
        let mut chunk = json!({
            "model": "deepseek-flash-latest",
            "choices": [{ "delta": { "content": "你好" }, "index": 0 }]
        });
        rewrite_model(&mut chunk, "adcode-xpl-deepseek-v4.1-flash");
        assert_eq!(chunk["model"], "adcode-xpl-deepseek-v4.1-flash");
    }

    #[test]
    fn detects_error_chunk_and_keepalive_is_ignored() {
        assert!(chunk_error(&json!({ "error": { "code": "stream-interrupted", "message": "boom" } })).is_some());
        assert!(chunk_error(&json!({
            "choices": [{ "delta": {}, "finish_reason": "content_filter", "index": 0 }]
        }))
        .is_some());
        assert!(chunk_error(&json!({
            "choices": [{ "delta": { "content": "ok" }, "finish_reason": null, "index": 0 }]
        }))
        .is_none());
        // 上游会发 `: keepalive` 注释行；SseDecoder 应忽略它（不产出事件）。
        let mut decoder = SseDecoder::default();
        let events = decoder.push(b": keepalive\n\ndata: {\"choices\":[]}\n\n").unwrap();
        assert_eq!(events, vec!["{\"choices\":[]}".to_string()]);
    }
}
