//! ADCode 模型目录：`GET /v1/ai/tagflow/config`（免鉴权，但插件仍带统一 UA 过 Cloudflare）。
//!
//! 回包 `{available, defaultModel, models:[{id,name,providerName,contextWindow,maxOutput,
//! creditRate,paid,subscriptionRequired,billing?}], requiresVerifiedAccount, credits, paid}`。
//! - `billing == "wallet"` 的模型走美元钱包（免费账号余额 0，必然 402 `wallet-balance`），
//!   一律过滤掉，避免用户在面板里选到永远失败的模型。
//! - 其余模型（`paid:false` 免费模型 + `paid:true` 但走每日免费积分/token 的模型）保留。

use agent2api_wasm_sdk::{self as sdk, json, Result, Value};

use super::client;

const TTL_MS: i64 = 10 * 60 * 1000;

fn empty() -> Value {
    json!({ "models": [], "meta": { "remote": false, "refreshed_at": 0 } })
}

fn cached() -> Result<Value> {
    let value = sdk::catalog::cached()?;
    if value["models"].is_array() && value["meta"].is_object() {
        if value["models"]
            .as_array()
            .is_some_and(|models| !models.is_empty())
        {
            return Ok(value);
        }
    }
    Ok(empty())
}

pub fn list(params: &Value) -> Result<Value> {
    if params["account"].as_str().unwrap_or("").is_empty() {
        return Ok(empty());
    }
    cached()
}

fn outcome(mut list: Value, refreshed: bool, message: Option<String>) -> Value {
    list["refreshed"] = json!(refreshed);
    list["count"] = json!(list["models"].as_array().map(Vec::len).unwrap_or(0));
    if let Some(message) = message {
        list["message"] = json!(message);
    }
    list
}

fn number(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|v| u64::try_from(v).ok()))
        .filter(|value| *value > 0)
}

/// 把上游 config 的 models 转成网关目录项；跳过 wallet 计费模型与缺失 id 的行。
pub fn to_models(payload: &Value) -> (Vec<Value>, Vec<String>) {
    let default_id = payload["defaultModel"].as_str().unwrap_or("");
    let mut models: Vec<Value> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let Some(rows) = payload["models"].as_array() else {
        return (models, skipped);
    };
    for row in rows {
        let Some(id) = row["id"].as_str().map(str::trim).filter(|id| !id.is_empty()) else {
            continue;
        };
        if models
            .iter()
            .any(|model: &Value| model["id"].as_str() == Some(id))
        {
            continue;
        }
        if row["enabled"] == false {
            continue;
        }
        // 美元钱包模型：免费账号余额 0 必然 402，不上架。
        if row["billing"].as_str() == Some("wallet") {
            skipped.push(id.to_string());
            continue;
        }
        let name = row["name"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(id);
        let context = number(&row["contextWindow"]).unwrap_or(128_000);
        let output = number(&row["maxOutput"]).unwrap_or(16_384);
        let mut model = json!({
            "id": id,
            "name": name,
            "kind": "chat",
            "supportsToolCall": true,
            "toolCallEmulated": false,
            "supportsReasoning": true,
            "supportsImages": false,
            "maxInputTokens": context,
            "maxOutputTokens": output,
            "isDefault": !default_id.is_empty() && default_id == id,
            "catalogSource": "adcode_config"
        });
        // 推理档位：实测 flash-1 只接受 none/low/high/max，其余模型接受标准档位；
        // 声明出来面板才能选，插件在 chat.rs 里按模型映射。
        if id == "tagflow-code-flash-1" {
            model["reasoningEffortLevels"] = json!(["none", "low", "high", "max"]);
        } else if id == "tagflow-code-27b"
            || id == "gpt-6-luna"
            || id.starts_with("xpl-deepseek")
        {
            model["reasoningEffortLevels"] = json!(["none", "low", "medium", "high", "xhigh", "max"]);
        }
        models.push(model);
    }
    if !models.iter().any(|model| model["isDefault"] == true) {
        if let Some(first) = models.first_mut() {
            first["isDefault"] = json!(true);
        }
    }
    (models, skipped)
}

pub fn refresh(params: &Value) -> Result<Value> {
    if params["account"].as_str().unwrap_or("").is_empty() {
        return Ok(outcome(empty(), false, None));
    }
    let previous = cached()?;
    if params["force"].as_bool() != Some(true) {
        let age = sdk::now().saturating_sub(
            previous["meta"]["refreshed_at"].as_i64().unwrap_or(0),
        );
        if previous["meta"]["remote"] == true && (0..TTL_MS).contains(&age) {
            return Ok(outcome(previous, false, None));
        }
    }
    let payload = match client::get_json(None, "/ai/tagflow/config", "模型目录查询") {
        Ok(payload) => payload,
        Err(error) => return Ok(outcome(previous, false, Some(error.message))),
    };
    if payload["available"] == false {
        return Ok(outcome(
            previous,
            false,
            Some("ADCode 上游当前不可用（available=false），保留现有清单".to_string()),
        ));
    }
    let (models, skipped) = to_models(&payload);
    if models.is_empty() {
        return Ok(outcome(
            previous,
            false,
            Some("ADCode 模型目录为空，保留现有清单".to_string()),
        ));
    }
    let refreshed = sdk::catalog::refreshed(models);
    if refreshed.to_string().len() > 256 * 1024 {
        return Ok(outcome(
            previous,
            false,
            Some("ADCode 模型目录超过宿主限额，保留现有清单".to_string()),
        ));
    }
    let message = if skipped.is_empty() {
        None
    } else {
        Some(format!(
            "已隐藏 {} 个美元钱包计费模型（免费账号无余额）：{}",
            skipped.len(),
            skipped.join("、")
        ))
    };
    Ok(outcome(refreshed, true, message))
}

/// 把客户端请求的模型名还原成上游模型 id（去掉 `adcode-` 专属别名前缀）。
pub fn upstream_id(requested: &str) -> String {
    let trimmed = requested.trim();
    trimmed
        .strip_prefix("adcode-")
        .filter(|rest| !rest.is_empty())
        .unwrap_or(trimmed)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Value {
        json!({
            "available": true,
            "defaultModel": "tagflow-code-flash-1",
            "models": [
                { "id": "tagflow-code-27b", "name": "Tagflow Code 27B", "contextWindow": 262144, "maxOutput": 50000, "creditRate": 0, "paid": false },
                { "id": "tagflow-code-flash-1", "name": "Tagflow Code Flash 1", "contextWindow": 1000000, "maxOutput": 50000, "creditRate": 0, "paid": false },
                { "id": "gpt-6-luna", "name": "GPT 6 luna", "contextWindow": 1050000, "maxOutput": 50000, "creditRate": 0.5, "paid": true },
                { "id": "paid-deepseek-flash", "name": "DeepSeek (Direct) · Paid credits", "contextWindow": 1048576, "maxOutput": 8192, "creditRate": 1.2, "paid": true, "billing": "wallet" },
                { "id": "claude-opus-5.5", "name": "Claude Opus 5.5 · Paid credits", "contextWindow": 1000000, "maxOutput": 50000, "creditRate": 20, "paid": true, "billing": "wallet" }
            ]
        })
    }

    #[test]
    fn filters_wallet_models_and_maps_fields() {
        let (models, skipped) = to_models(&sample());
        assert_eq!(models.len(), 3);
        assert_eq!(skipped, vec!["paid-deepseek-flash", "claude-opus-5.5"]);
        assert_eq!(models[0]["id"], "tagflow-code-27b");
        assert_eq!(models[0]["supportsToolCall"], true);
        assert_eq!(models[0]["supportsImages"], false);
        assert_eq!(models[0]["supportsReasoning"], true);
        assert_eq!(models[0]["maxInputTokens"], 262144);
        assert_eq!(models[0]["maxOutputTokens"], 50000);
        assert_eq!(models[0]["isDefault"], false);
        let flash = models.iter().find(|m| m["id"] == "tagflow-code-flash-1").unwrap();
        assert_eq!(flash["isDefault"], true);
        assert_eq!(flash["maxInputTokens"], 1000000);
    }

    #[test]
    fn defaults_to_first_when_default_missing() {
        let payload = json!({
            "models": [{ "id": "a", "name": "A" }, { "id": "b", "name": "B" }]
        });
        let (models, _) = to_models(&payload);
        assert_eq!(models[0]["isDefault"], true);
        assert_eq!(models[1]["isDefault"], false);
    }

    #[test]
    fn strips_adcode_alias_prefix() {
        assert_eq!(upstream_id("adcode-gpt-6-luna"), "gpt-6-luna");
        assert_eq!(upstream_id("gpt-6-luna"), "gpt-6-luna");
        assert_eq!(upstream_id("adcode-"), "adcode-");
    }
}
