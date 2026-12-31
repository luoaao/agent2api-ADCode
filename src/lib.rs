//! ADCode（adcode.bluethenics.com，Bluethenics 的免费 AI 编辑器）提供商插件。
//!
//! 凭证是 Firebase 邮箱密码登录拿到的 idToken（1 小时）+ refreshToken（可续期）。
//! - 登录：窗口内填邮箱+密码（`login.interaction.v1`），不存在自动注册；新账号需打开邮箱里的
//!   ADCode 验证链接（`adcode@bluethenics.com`，常落 Junk），`poll` 自动复查状态；
//!   也支持粘贴 idToken（+ 可选 refreshToken）。
//! - 对话：`POST /v1/ai/tagflow/chat/completions`（OpenAI 兼容 SSE，原生 function tools，
//!   含 `reasoning_content`），请求体按上游严格白名单清洗。
//! - 模型目录：`GET /v1/ai/tagflow/config`（过滤掉美元钱包计费模型）。
//! - 用量：`GET /v1/ai/tagflow/usage`（5 小时/每周免费积分窗口 + 付费模型每周免费 token）。
//! - 续期：`securetoken.googleapis.com/v1/token`，refreshToken 会轮换并 CAS 写回。

mod account;
mod chat;
mod client;
mod errors;
mod login;
mod login_state;
mod models;
mod usage;
mod util;

use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};

sdk::export_provider!(handle);

fn metadata() -> Value {
    use sdk::error_rules::{attach, class};
    let meta = json!({
        "id": "adcode",
        "label": "ADCode",
        "order": 247,
        "capabilities": {
            "chat": true,
            "stateful": false,
            "refresh": true,
            "model_refresh": true,
            "usage": true,
            "checkin": false,
            "claims": false,
            "web_login": false,
            "sse_model_rewrite": true,
            "sse_strip_newline_chunks": false,
            "anonymous_default_session": false,
            "system_proxy_when_unset": false,
            "refresh_uses_account": true,
            "supports_default_model": true,
            "env_credentials": false
        },
        "login_methods": [
            {
                "kind": "browser",
                "button": "邮箱密码登录 / 注册",
                "hint": "填 ADCode（Firebase）邮箱和密码，账号不存在会自动注册；新账号需打开邮箱里的验证链接（常进垃圾邮件）。",
                "fields": [
                    { "key": "email", "type": "text", "label": "邮箱", "required": true, "placeholder": "you@example.com" },
                    { "key": "password", "type": "text", "label": "密码", "required": true, "secret": true }
                ]
            },
            {
                "kind": "token",
                "label": "粘贴 idToken",
                "placeholder": "eyJ...",
                "extra_fields": [
                    { "key": "refreshToken", "label": "refreshToken（可选，能自动续期）", "optional": true, "secret": true }
                ]
            }
        ],
        "account_features": {
            "usage": true,
            "credit_detail": false,
            "identifier": ["userId"],
            "expiry": ["expiresAt"],
            "long_lived": false
        },
        "default_models": []
    });
    attach(
        meta,
        vec![
            class("auth", &[401], &["adcode_token_expired", "adcode_refresh_expired"]),
            class("balance", &[402], &["adcode_balance"]),
            class("rate_limit", &[429], &["adcode_rate_limited"]),
            class("content", &[], &["adcode_content_blocked"]),
        ],
        vec![],
    )
}

fn handle(method: &str, params: Value) -> Result<Value> {
    if params
        .get("provider")
        .is_some_and(|provider| provider != "adcode")
    {
        return Err(errors::http_error(400, &json!({ "message": "provider 不匹配" })));
    }
    match method {
        "init" => Ok(json!([metadata()])),
        "ping" => Ok(json!(true)),
        "provider.info" => Ok(metadata()),
        "provider.manifest" => Ok(metadata()),
        "settings.schema" => Ok(Value::Null),
        "admin.action" if params["action"] == "auth.methods" => Ok(login::methods(
            params["payload"]["locale"].as_str().unwrap_or("zh-CN"),
        )),
        "login.start" => login::start(&params),
        "login.submit" => login::submit(&params),
        "login.poll" => login::poll(&params),
        "login.cancel" => {
            login_state::flow(&params)?;
            login_state::cancel()
        }
        "account.normalize" => account::normalize(&params),
        "account.view" => Ok(account::view(&params["secret"])),
        "account.identity" => Ok(json!(account::identity(&params["secret"])?)),
        "token.ensure" => Ok(json!(account::ensure()?)),
        "token.refresh" => Ok(json!(account::refresh()?)),
        "token.expiring" => Ok(json!(account::expiring(&params)?)),
        "models.list" => models::list(&params),
        "models.refresh" => models::refresh(&params),
        "usage.query" => usage::query(),
        "conversation" => {
            chat::forward(params.clone())?;
            Ok(Value::Null)
        }
        "images.capabilities" => Ok(json!({ "generation": false, "editing": false })),
        "classify" => Ok(errors::classify(
            params["status"]
                .as_u64()
                .and_then(|value| u16::try_from(value).ok())
                .unwrap_or(502),
            &params["body"],
        )),
        "is_error_response" => Ok(json!(
            params["status"].as_u64().unwrap_or(200) >= 400
                || params["body"]
                    .get("error")
                    .is_some_and(|value| !value.is_null())
        )),
        "error.policy" => Ok(Value::Null),
        "retry.decision" => Ok(json!({ "action": "default" })),
        "retry_advice" => Ok(Value::Null),
        "cooldown_models" => Ok(json!({ "models": [] })),
        "refusal_markers" => Ok(json!({ "finishes": ["content_filter"], "markers": [] })),
        "reasoning_patch" => Ok(json!({
            "action": "skip",
            "reason": "ADCode 插件在对话体里按模型映射 reasoning_effort（flash-1 只接受 none/low/high/max）"
        })),
        _ => Err(Error::unsupported()),
    }
}
