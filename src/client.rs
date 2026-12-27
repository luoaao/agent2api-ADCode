//! Flowy AIPC / ADCode 这类「网页登录 + 后台服务」的 HTTP 客户端。
//!
//! ADCode 两个上游：
//! - `https://adcode.bluethenics.com`：业务 API（`/v1/ai/tagflow/*`、`/v1/ai/account/*`）
//! - Firebase Identity Toolkit `identitytoolkit.googleapis.com` / `securetoken.googleapis.com`：
//!   注册、登录、发送验证邮件、刷新 idToken。
//!
//! ⚠️ Cloudflare：不带 User-Agent 会 403 error code 1010（实测无 UA 403，Chrome/curl UA 200），
//! 所以所有请求统一带 `User-Agent: agent2api-adcode/0.1.0`。不带 Origin 也能直连成功
//! （实测只带 Bearer + UA 即 200，无需模拟网页 Origin）。

use agent2api_wasm_sdk::{http, json, Error, Result, Value};

use super::errors;

pub const API_V1: &str = "https://adcode.bluethenics.com/v1";
pub const IDENTITY_TOOLKIT: &str = "https://identitytoolkit.googleapis.com/v1/accounts";
pub const SECURE_TOKEN: &str = "https://securetoken.googleapis.com/v1/token";

/// 公开的 Firebase Web API Key（GitHub 开源仓库 `apps/desktop/src/adcode/backend.ts` 中自带，
/// 不是私密凭据；它只用于标识 Firebase 项目，真正的权限靠用户的 idToken）。
pub const FIREBASE_API_KEY: &str = "AIzaSyATZzX5Fw2HjR34VxB3UQWTmljprA5uXqE";
/// 统一 User-Agent，绕开 Cloudflare 无 UA 的 1010 拦截。
pub const USER_AGENT: &str = "agent2api-adcode/0.1.4";

fn base_headers(token: Option<&str>) -> Result<Value> {
    let mut headers = json!({
        "Accept": "application/json",
        "User-Agent": USER_AGENT
    });
    if let Some(token) = token.map(str::trim).filter(|token| !token.is_empty()) {
        if token
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
        {
            return Err(Error::http(400, "ADCode 登录令牌格式无效，请重新登录"));
        }
        headers["Authorization"] = json!(format!("Bearer {token}"));
    }
    Ok(headers)
}

/// 业务 API：带 Bearer idToken 的请求（也可不带，比如 config）。
pub fn request_json(
    method: &str,
    url: &str,
    token: Option<&str>,
    body: Option<&Value>,
    operation: &str,
    timeout_ms: u64,
) -> Result<Value> {
    let mut headers = base_headers(token)?;
    if body.is_some() {
        headers["Content-Type"] = json!("application/json");
    }
    let response = http::open_timeout(method, url, headers, body, timeout_ms)?;
    read_json(response, operation, 4 * 1024 * 1024)
}

pub fn get_json(token: Option<&str>, path: &str, operation: &str) -> Result<Value> {
    request_json(
        "GET",
        &format!("{API_V1}{path}"),
        token,
        None,
        operation,
        25_000,
    )
}

pub fn post_json(token: Option<&str>, path: &str, body: &Value, operation: &str) -> Result<Value> {
    request_json(
        "POST",
        &format!("{API_V1}{path}"),
        token,
        Some(body),
        operation,
        40_000,
    )
}

/// 对话请求头：对齐桌面端 Gateway 的整套 `x-adcode-*` 头（缺 `x-adcode-paid-credits`
/// 会让付费积分模型直接 402 `wallet-client-update`）。
pub fn chat_headers(token: &str) -> Result<Value> {
    let mut headers = base_headers(Some(token))?;
    headers["Accept"] = json!("text/event-stream, application/json");
    headers["x-adcode-ai-source"] = json!("agent");
    headers["x-adcode-paid-credits"] = json!("1");
    headers["x-adcode-ai-persona"] = json!("coding-assistant");
    Ok(headers)
}

/// 预检 Firebase 登录域名是否可达（GET 根路径，任何 HTTP 状态都算通；超时/连接失败算不通）。
/// 部分网络直连 identitytoolkit.googleapis.com 会超时，需要在登录窗口选代理。
pub fn probe_firebase() -> bool {
    match http::open_timeout(
        "GET",
        "https://identitytoolkit.googleapis.com/",
        json!({ "Accept": "application/json", "User-Agent": USER_AGENT }),
        None,
        5000,
    ) {
        Ok(response) => (100..600).contains(&response.status),
        Err(_) => false,
    }
}

pub fn read_json(response: http::Response, operation: &str, limit: usize) -> Result<Value> {
    let status = response.status;
    let bytes = response.bytes(limit)?;
    let payload: Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({ "message": String::from_utf8_lossy(&bytes).to_string() }));
    if !(200..300).contains(&status) {
        let mut error = errors::http_error(status, &payload);
        error.message = format!("{operation}失败：{}", error.message);
        return Err(error);
    }
    Ok(payload)
}

/// Firebase `accounts:<method>?key=...` 原始调用：返回 `(HTTP 状态, 响应 JSON)`，
/// 不把非 2xx 转成插件错误（登录流程要按 Firebase 错误码给出中文提示）。
pub fn identity_json(method: &str, payload: &Value, timeout_ms: u64) -> Result<(u16, Value)> {
    let url = format!("{IDENTITY_TOOLKIT}:{method}?key={FIREBASE_API_KEY}");
    let headers = json!({
        "Accept": "application/json",
        "Content-Type": "application/json",
        "User-Agent": USER_AGENT
    });
    let response = http::open_timeout("POST", &url, headers, Some(payload), timeout_ms)?;
    let status = response.status;
    let bytes = response.bytes(2 * 1024 * 1024)?;
    let payload: Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({ "message": String::from_utf8_lossy(&bytes).to_string() }));
    Ok((status, payload))
}

/// Firebase token 刷新（`application/x-www-form-urlencoded`）。
pub fn refresh_token_call(refresh_token: &str) -> Result<Value> {
    let url = format!("{SECURE_TOKEN}?key={FIREBASE_API_KEY}");
    let headers = json!({
        "Accept": "application/json",
        "Content-Type": "application/x-www-form-urlencoded",
        "User-Agent": USER_AGENT
    });
    let form = format!(
        "grant_type=refresh_token&refresh_token={}",
        super::util::form_encode(refresh_token)
    );
    let response = http::open_raw_timeout(
        "POST",
        &url,
        headers,
        Some(form.as_bytes()),
        25_000,
    )?;
    firebase_json(response, "刷新 ADCode 登录令牌")
}

/// Firebase 错误体是 `{"error":{"code":400,"message":"INVALID_LOGIN_CREDENTIALS"}}`，
/// 成功是裸字段（`idToken` / `localId` 等），都原样返回，交由上层判断。
fn firebase_json(response: http::Response, operation: &str) -> Result<Value> {
    let status = response.status;
    let bytes = response.bytes(2 * 1024 * 1024)?;
    let payload: Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({ "message": String::from_utf8_lossy(&bytes).to_string() }));
    if !(200..300).contains(&status) {
        let mut error = errors::http_error(status, &payload);
        error.message = format!("{operation}失败：{}", error.message);
        return Err(error);
    }
    Ok(payload)
}
