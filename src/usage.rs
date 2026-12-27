//! ADCode 用量：`GET /v1/ai/tagflow/usage`（Bearer idToken）。
//!
//! 回包要点：
//! - `credits.session` / `credits.weekly`：免费积分窗口（5 小时窗口 2200 分 / 每周 22000 分），
//!   各带 `limit/used/held/remaining/resetsAt`；所有免费模型共用。
//! - `tokens.free`：付费模型走的每周免费 token（1,540,000），带 `limit/used/held/remaining/resetsAt`。
//! - `wallet.availableMicros`：美元钱包余额（免费账号为 0，单位微美元）。
//! - `usage` / `today`：当日请求数与 token 计数。
//!
//! 进度条只读 `windows`（key/label/group/window/remainingPercent/unit/view），
//! `quotaSources` 给限制器用，记得带 `remainingPercent`。

use agent2api_wasm_sdk::{self as sdk, json, Result, Value};

use super::{account, client};

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_i64().map(|n| n as f64))
        .filter(|n| n.is_finite())
}

fn percent(remaining: f64, limit: f64) -> f64 {
    if limit <= 0.0 {
        return 0.0;
    }
    (remaining / limit * 100.0).clamp(0.0, 100.0)
}

/// 取一个窗口视图（credits.session 形态）。
fn window_parts(view: &Value) -> Option<(f64, f64, f64, f64, Option<i64>)> {
    let limit = number(&view["limit"])?;
    let remaining = number(&view["remaining"]).unwrap_or(0.0).max(0.0);
    let used = number(&view["used"]).unwrap_or((limit - remaining).max(0.0));
    let held = number(&view["held"]).unwrap_or(0.0).max(0.0);
    let resets_at = view["resetsAt"].as_i64().filter(|at| *at > 0);
    Some((limit, remaining, used, held, resets_at))
}

fn window(
    key: &str,
    label: &str,
    group: &str,
    kind: &str,
    limit: f64,
    remaining: f64,
    used: f64,
    unit: &str,
    resets_at: Option<i64>,
) -> Value {
    let remaining_percent = percent(remaining, limit);
    let mut value = json!({
        "key": key,
        "name": label,
        "label": label,
        "window": kind,
        "group": group,
        "remaining": remaining,
        "limit": limit,
        "used": used,
        "remainingPercent": remaining_percent,
        "usedPercent": 100.0 - remaining_percent,
        "unit": unit,
        "unlimited": false,
        "view": format!("剩余 {remaining_percent:.0}%")
    });
    if let Some(at) = resets_at {
        value["resetsAt"] = json!(at);
    }
    if remaining <= 0.0 {
        value["exhausted"] = json!(true);
    }
    value
}

pub fn query() -> Result<Value> {
    let record = sdk::account()?;
    let secret = record["secret"].clone();
    let token = account::token(&secret)?;
    let payload = client::get_json(Some(&token), "/ai/tagflow/usage", "额度用量查询")?;

    let mut windows: Vec<Value> = Vec::new();
    let mut quota_sources: Vec<Value> = Vec::new();
    let mut wallets: Vec<Value> = Vec::new();
    let mut credits: Vec<Value> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    let credits_view = &payload["credits"];
    let plan = &credits_view["plan"];
    let session_hours = plan["sessionHours"].as_f64().unwrap_or(5.0);
    if let Some((limit, remaining, used, held, resets_at)) = window_parts(&credits_view["session"]) {
        windows.push(window(
            "session",
            &format!("{session_hours:.0} 小时积分窗口"),
            "ADCode 免费积分",
            "5h",
            limit,
            remaining,
            used,
            "积分",
            resets_at,
        ));
        quota_sources.push(json!({
            "id": "session", "label": "ADCode 免费积分（5 小时窗口）", "provider": "adcode",
            "unit": "积分", "remaining": remaining, "total": limit, "used": used,
            "remainingPercent": percent(remaining, limit), "unlimited": false,
            "resetsAt": resets_at
        }));
        credits.push(json!({
            "key": "session", "name": "5 小时窗口剩余积分", "balance": remaining, "limit": limit,
            "used": used, "held": held, "unit": "积分", "snapshot": true
        }));
    }
    if let Some((limit, remaining, used, _held, resets_at)) = window_parts(&credits_view["weekly"]) {
        windows.push(window(
            "weekly",
            "每周积分窗口",
            "ADCode 免费积分",
            "weekly",
            limit,
            remaining,
            used,
            "积分",
            resets_at,
        ));
        quota_sources.push(json!({
            "id": "weekly", "label": "ADCode 免费积分（每周窗口）", "provider": "adcode",
            "unit": "积分", "remaining": remaining, "total": limit, "used": used,
            "remainingPercent": percent(remaining, limit), "unlimited": false,
            "resetsAt": resets_at
        }));
    }
    if let Some((limit, remaining, used, _held, resets_at)) = window_parts(&payload["tokens"]["free"]) {
        windows.push(window(
            "free-tokens",
            "付费模型每周免费 token",
            "ADCode 免费 token",
            "weekly",
            limit,
            remaining,
            used,
            "tokens",
            resets_at,
        ));
        quota_sources.push(json!({
            "id": "free-tokens", "label": "ADCode 付费模型每周免费 token", "provider": "adcode",
            "unit": "tokens", "remaining": remaining, "total": limit, "used": used,
            "remainingPercent": percent(remaining, limit), "unlimited": false,
            "resetsAt": resets_at
        }));
    }

    // 当日用量（只作读数，不当配额）。
    let today = &payload["today"];
    let today_requests = number(&today["requests"]).unwrap_or(0.0);
    let today_input = number(&today["inputTokens"]).unwrap_or(0.0);
    let today_output = number(&today["outputTokens"]).unwrap_or(0.0);
    if today_requests > 0.0 || today_input > 0.0 || today_output > 0.0 {
        credits.push(json!({
            "key": "today", "name": "今日用量",
            "balance": today_input + today_output, "unit": "tokens", "snapshot": true,
            "detail": format!("今日 {today_requests:.0} 次请求，输入 {today_input:.0} / 输出 {today_output:.0} tokens")
        }));
    }

    // 美元钱包（免费账号 0；有余额的用户能看到）。
    let wallet_micros = number(&payload["wallet"]["availableMicros"]).unwrap_or(0.0).max(0.0);
    let wallet_usd = wallet_micros / 1_000_000.0;
    if wallet_usd > 0.0 {
        wallets.push(json!({
            "type": "balance", "displayName": "美元钱包余额", "balance": wallet_usd,
            "unit": "USD", "snapshot": true
        }));
        credits.push(json!({
            "key": "wallet", "name": "美元钱包余额", "balance": wallet_usd, "unit": "USD", "snapshot": true
        }));
    }

    if payload["blocked"] == true {
        warnings.push("ADCode 账号当前被限制使用 Included AI（blocked=true）".to_string());
    }
    let primary = windows
        .first()
        .map(|w| number(&w["remaining"]).unwrap_or(0.0))
        .unwrap_or(0.0);

    Ok(json!({
        "available": primary,
        "unit": "积分",
        "windows": windows,
        "credits": credits,
        "quotaSources": quota_sources,
        "wallets": wallets,
        "warnings": warnings,
        "raw": payload
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_percent_and_window_shape() {
        let view = json!({ "limit": 2200.0, "used": 0.01, "held": 0.0, "remaining": 2199.99, "resetsAt": 1798321734959i64 });
        let (limit, remaining, used, held, resets) = window_parts(&view).unwrap();
        assert_eq!(limit, 2200.0);
        assert!((remaining - 2199.99).abs() < 1e-6);
        assert!((used - 0.01).abs() < 1e-6);
        assert_eq!(held, 0.0);
        assert_eq!(resets, Some(1_798_321_734_959));
        assert!((percent(remaining, limit) - 99.9995).abs() < 1e-3);
    }

    #[test]
    fn window_marks_exhausted_at_zero() {
        let w = window("session", "L", "G", "5h", 100.0, 0.0, 100.0, "积分", None);
        assert_eq!(w["exhausted"], true);
        assert_eq!(w["remainingPercent"], 0.0);
        assert_eq!(w["view"], "剩余 0%");
        assert!(w.get("resetsAt").is_none());
    }

    #[test]
    fn window_parts_requires_limit() {
        assert!(window_parts(&json!({ "remaining": 5 })).is_none());
        assert!(window_parts(&Value::Null).is_none());
    }
}
