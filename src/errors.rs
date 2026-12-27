//! ADCode 错误分类。上游错误体是 `{"error":{"code","message","retryable","resetsAt"}}`。
//!
//! - 401 / `missing-token` / `bad-token` / `account-deleted` → token_expired（重新登录）
//! - 403 `verify-account` → fatal（邮箱未验证，不是账号失效，提示先验证邮箱）
//! - 429（daily-limit/session-limit/weekly-limit/rate-limit）或 402 → quota_limited
//! - 413 / 400 / 404 → fatal
//! - 剩余一律 fatal（含 `unavailable`、`model-unavailable`）

use agent2api_wasm_sdk::{json, Error, Value};

pub fn message(body: &Value) -> String {
    if let Some(error) = body.get("error") {
        if let Some(raw) = error
            .as_str()
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
        {
            return raw.chars().take(3000).collect();
        }
        for key in ["message", "msg", "Message"] {
            if let Some(raw) = error[key]
                .as_str()
                .map(str::trim)
                .filter(|raw| !raw.is_empty())
            {
                return raw.chars().take(3000).collect();
            }
        }
    }
    for key in ["message", "msg", "Message"] {
        if let Some(raw) = body[key]
            .as_str()
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
        {
            return raw.chars().take(3000).collect();
        }
    }
    "上游错误".to_string()
}

fn raw_code(body: &Value) -> Option<&Value> {
    body.get("error")
        .and_then(|error| error.get("code"))
        .or_else(|| body.get("code"))
}

pub fn code_of(body: &Value) -> Option<String> {
    raw_code(body).and_then(|code| {
        code.as_str()
            .map(str::to_string)
            .or_else(|| code.as_i64().map(|number| number.to_string()))
    })
}

/// 取 `error.resetsAt`（毫秒时间戳）；也接受秒级数字与字符串。
fn reset_at_of(body: &Value) -> Option<i64> {
    for key in ["resetsAt", "resetAt", "reset_at", "resetTime"] {
        let value = body
            .get("error")
            .and_then(|error| error.get(key))
            .or_else(|| body.get(key));
        let Some(value) = value else { continue };
        let number = match value {
            Value::Number(number) => number.as_i64().or_else(|| {
                number
                    .as_f64()
                    .filter(|n| n.is_finite() && *n > 0.0)
                    .map(|n| n as i64)
            }),
            Value::String(text) => text.trim().parse::<i64>().ok(),
            _ => None,
        };
        let Some(number) = number.filter(|n| *n > 0) else {
            continue;
        };
        return Some(if number < 10_000_000_000 {
            number.saturating_mul(1000)
        } else {
            number
        });
    }
    None
}

pub fn classify(status: u16, body: &Value) -> Value {
    let raw = message(body);
    let code = code_of(body);
    let lower = format!(
        "{} {}",
        raw.to_ascii_lowercase(),
        code.clone().unwrap_or_default().to_ascii_lowercase()
    );
    let base = format!("上游返回 {status}: {raw}");
    let reset = reset_at_of(body);
    let (kind, message, reset_at): (&str, String, Option<i64>) = if status == 401
        || matches!(
            code.as_deref(),
            Some("missing-token" | "bad-token" | "account-deleted")
        )
    {
        (
            "token_expired",
            format!("{base}；ADCode 登录已失效，请重新登录"),
            None,
        )
    } else if status == 403 && code.as_deref() == Some("verify-account") {
        (
            "fatal",
            format!("{base}；ADCode 账号邮箱未验证：请打开邮箱里的 ADCode 验证链接（或重新登录发送验证邮件）"),
            None,
        )
    } else if status == 403 && code.as_deref() == Some("account-banned") {
        ("fatal", format!("{base}；ADCode 账号已被封禁"), None)
    } else if status == 429
        || matches!(
            code.as_deref(),
            Some("daily-limit" | "session-limit" | "weekly-limit" | "rate-limit")
        )
    {
        ("quota_limited", base, reset)
    } else if status == 402
        || matches!(
            code.as_deref(),
            Some("wallet-balance" | "credit-near-empty" | "wallet-client-update")
        )
    {
        ("quota_limited", base, reset)
    } else if lower.contains("content policy")
        || lower.contains("content filter")
        || lower.contains("content blocked")
        || lower.contains("violat")
    {
        (
            "content_blocked",
            format!("{base}；内容被上游策略拒绝，不是账号问题"),
            None,
        )
    } else {
        ("fatal", base, None)
    };
    json!({
        "kind": kind,
        "status": status,
        "message": message,
        "upstream_code": code,
        "reset_at": reset_at
    })
}

pub fn http_error(status: u16, body: &Value) -> Error {
    let status = if (400..600).contains(&status) {
        status
    } else {
        502
    };
    let class = classify(status, body);
    let mut error = Error::http(
        status,
        class["message"].as_str().unwrap_or("ADCode 上游错误"),
    )
    .with_code("adcode_upstream")
    .with_reset(class["reset_at"].as_i64());
    match class["kind"].as_str() {
        Some("token_expired") => {
            error.status = Some(401);
            error.code = Some("adcode_token_expired".to_string());
        }
        Some("quota_limited") => {
            error.status = Some(429);
            error.code = Some("adcode_quota_limited".to_string());
        }
        Some("content_blocked") => {
            error.code = Some("adcode_content_blocked".to_string());
        }
        _ => {}
    }
    error
}

pub fn from_bytes(status: u16, bytes: &[u8]) -> Error {
    let body = serde_json::from_slice(bytes)
        .unwrap_or_else(|_| json!({ "message": String::from_utf8_lossy(bytes) }));
    http_error(status, &body)
}

pub fn event(error: &Error) -> Value {
    json!({
        "error": {
            "message": error.message,
            "status": error.status.unwrap_or(502),
            "type": "upstream_error",
            "code": error.code,
            "reset_at": error.reset_at
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_verify_account_as_fatal() {
        let body = json!({"error": {"code": "verify-account", "message": "Free AI needs a verified email."}});
        let class = classify(403, &body);
        assert_eq!(class["kind"], "fatal");
        assert!(class["message"].as_str().unwrap().contains("邮箱未验证"));
    }

    #[test]
    fn classifies_daily_limit_with_reset() {
        let body = json!({"error": {"code": "daily-limit", "message": "used up", "resetsAt": 1798391719304i64}});
        let class = classify(429, &body);
        assert_eq!(class["kind"], "quota_limited");
        assert_eq!(class["reset_at"], 1_798_391_719_304i64);
        let error = http_error(429, &body);
        assert_eq!(error.code.as_deref(), Some("adcode_quota_limited"));
    }

    #[test]
    fn classifies_bad_token_as_token_expired() {
        let body = json!({"error": {"code": "bad-token", "message": "Sign in to use included AI."}});
        let class = classify(401, &body);
        assert_eq!(class["kind"], "token_expired");
        assert_eq!(class["upstream_code"], "bad-token");
    }
}
