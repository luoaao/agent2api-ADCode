//! ADCode 账号：Firebase 邮箱密码登录拿到的 idToken（1 小时有效）+ refreshToken（可续期）。
//!
//! 续期走 `securetoken.googleapis.com/v1/token`（`grant_type=refresh_token`），refreshToken
//! 会轮换，所以每次续期都要把新的 idToken + refreshToken 通过 `account.update` CAS 写回。
//! 值只落在 secret 里（宿主按 `secret:true` 处理），从不回显明文。

use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};

use super::{client, util};

pub fn text(value: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| {
            value
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
        })
        .unwrap_or("")
        .to_string()
}

/// 从用户输入里提取 idToken（兼容直接粘贴、`Authorization: Bearer xxx`、JSON 的 token 字段）。
pub fn token_from_payload(payload: &Value) -> String {
    let mut raw = text(
        payload,
        &["idToken", "id_token", "accessToken", "access_token", "token", "jwt", "bearer"],
    );
    while raw
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer "))
    {
        raw = raw[7..].trim().to_string();
    }
    raw.trim().trim_matches('"').to_string()
}

pub fn valid_token(raw: &str) -> Option<String> {
    let token = raw.trim();
    if token.is_empty()
        || token.len() > 8192
        || !token.is_ascii()
        || token
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        return None;
    }
    Some(token.to_string())
}

pub fn token(secret: &Value) -> Result<String> {
    let raw = token_from_payload(secret);
    if raw.is_empty() {
        return Err(Error::http(401, "ADCode 账号缺少登录令牌，请重新登录"));
    }
    valid_token(&raw).ok_or_else(|| {
        Error::http(400, "ADCode 登录令牌格式无效，请重新登录（不要粘贴 API Key）")
    })
}

fn token_tail(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    chars[chars.len().saturating_sub(6)..].iter().collect()
}

/// idToken 里的 exp（秒→毫秒）；解析不出返回 0。
pub fn expires_of(secret: &Value) -> i64 {
    let explicit = secret["expiresAt"].as_i64().unwrap_or(0);
    if explicit > 0 {
        return explicit;
    }
    util::jwt_exp_ms(&token_from_payload(secret)).unwrap_or(0)
}

pub fn refresh_token(secret: &Value) -> String {
    text(secret, &["refreshToken", "refresh_token"])
}

pub fn user_id(secret: &Value) -> String {
    let id = text(secret, &["userId", "uid", "localId"]);
    if !id.is_empty() {
        return id;
    }
    util::jwt_claims(&token_from_payload(secret))
        .and_then(|claims| {
            claims["user_id"]
                .as_str()
                .or_else(|| claims["sub"].as_str())
                .map(str::to_string)
        })
        .unwrap_or_default()
}

/// 登录成功后的 secret 结构；`email` / `userId` 缺失时从 idToken 载荷补。
pub fn build_secret(
    id_token: &str,
    refresh_token: &str,
    email: &str,
    name_hint: &str,
    verified: Option<bool>,
) -> Value {
    let claims = util::jwt_claims(id_token).unwrap_or(Value::Null);
    let local_id = claims["user_id"]
        .as_str()
        .or_else(|| claims["sub"].as_str())
        .unwrap_or("")
        .to_string();
    let claim_email = claims["email"].as_str().unwrap_or("");
    let email = if email.trim().is_empty() {
        claim_email.to_string()
    } else {
        email.trim().to_string()
    };
    let mut name = name_hint.trim().to_string();
    if name.is_empty() || name.contains(id_token) {
        name = if !email.is_empty() {
            email.clone()
        } else if !local_id.is_empty() {
            format!("ADCode {}", local_id.chars().take(8).collect::<String>())
        } else {
            format!("ADCode {}", token_tail(id_token))
        };
    }
    let expires = util::jwt_exp_ms(id_token).unwrap_or(0);
    let mut secret = json!({
        "idToken": id_token,
        "refreshToken": refresh_token,
        "userId": local_id,
        "email": email,
        "expiresAt": expires,
        "name": name
    });
    if let Some(verified) = verified {
        secret["verified"] = json!(verified);
    }
    secret
}

pub fn view(secret: &Value) -> Value {
    let token = token_from_payload(secret);
    let user_id = user_id(secret);
    let name = text(secret, &["name"]);
    let name = if name.is_empty() || name.contains(&token) {
        format!("ADCode {}", token_tail(&token))
    } else {
        name
    };
    let can_refresh = !refresh_token(secret).is_empty();
    let mut view = json!({
        "name": name,
        "uid": user_id,
        "userId": user_id,
        "tokenTail": token_tail(&token),
        "hasAccessToken": !token.is_empty(),
        "hasSession": !token.is_empty(),
        "hasApiKey": false,
        "hasRefreshToken": can_refresh,
        "canRefresh": can_refresh
    });
    if let Some(email) = secret["email"].as_str().filter(|value| !value.is_empty()) {
        view["email"] = json!(email);
    }
    if let Some(verified) = secret["verified"].as_bool() {
        view["emailVerified"] = json!(verified);
    }
    let expires = expires_of(secret);
    if expires > 0 {
        view["expiresAt"] = json!(expires);
    }
    view
}

pub fn identity(secret: &Value) -> Result<String> {
    let id = {
        let user_id = user_id(secret);
        if user_id.is_empty() {
            token_tail(&token(secret)?)
        } else {
            user_id
        }
    };
    Ok(format!("adcode-{id}"))
}

fn account_result(secret: Value) -> Result<Value> {
    Ok(json!({
        "identity": identity(&secret)?,
        "public": view(&secret),
        "secret": secret,
        "desktop": false
    }))
}

/// `GET /v1/ai/account/verification` 既校验 idToken 有效性，又拿到 verified/email。
pub fn check_verification(id_token: &str) -> Result<Value> {
    client::get_json(Some(id_token), "/ai/account/verification", "校验 ADCode 登录态")
        .map_err(|mut error| {
            if error.status == Some(401) {
                error.message = "ADCode 登录令牌无效或已过期，请重新登录".to_string();
            }
            error
        })
}

fn verified_of(payload: &Value) -> Option<bool> {
    payload["verified"].as_bool()
}

fn email_of(payload: &Value) -> String {
    payload["email"].as_str().unwrap_or("").trim().to_string()
}

pub fn ensure() -> Result<String> {
    let record = sdk::account()?;
    token(&record["secret"])
}

pub fn expiring(params: &Value) -> Result<bool> {
    let secret = sdk::account()?["secret"].clone();
    let token = token_from_payload(&secret);
    if token.is_empty() || refresh_token(&secret).is_empty() {
        return Ok(false);
    }
    let lead = sdk::expiring_lead(params, 300_000);
    let exp = expires_of(&secret);
    Ok(exp > 0 && exp.saturating_sub(lead) <= sdk::now())
}

/// 用 refreshToken 换新 idToken（并回写轮换后的 refreshToken）。
pub fn refresh() -> Result<String> {
    let before = sdk::account()?;
    let _lock = sdk::AccountLock::acquire()?;
    let current = sdk::account()?;
    if current["secret"] != before["secret"] {
        return token(&current["secret"]);
    }
    let secret = current["secret"].clone();
    let refresh_token = refresh_token(&secret);
    if refresh_token.is_empty() {
        return Err(Error::http(
            401,
            "ADCode 账号没有续期令牌（refreshToken），请重新登录",
        )
        .with_code("adcode_refresh_expired"));
    }
    let fresh = client::refresh_token_call(&refresh_token).map_err(|mut error| {
        let lower = error.message.to_ascii_lowercase();
        if error.status == Some(400 | 401 | 403)
            || lower.contains("invalid_refresh_token")
            || lower.contains("token_expired")
            || lower.contains("user_disabled")
        {
            error.status = Some(401);
            error.code = Some("adcode_refresh_expired".to_string());
            error.message = "ADCode 续期令牌已失效，请重新登录".to_string();
        }
        error
    })?;
    let id_token = fresh["id_token"]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| Error::http(502, "ADCode 续期响应缺少 id_token"))?
        .to_string();
    let rotated = fresh["refresh_token"]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| refresh_token.clone());
    let fresh_uid = fresh["user_id"].as_str().unwrap_or("").trim().to_string();
    let old_uid = user_id(&secret);
    if !fresh_uid.is_empty() && !old_uid.is_empty() && fresh_uid != old_uid {
        return Err(Error::http(409, "ADCode 续期返回了不同的账号身份，未覆盖原账号"));
    }
    let mut next = secret.clone();
    next["idToken"] = json!(id_token);
    next["refreshToken"] = json!(rotated);
    next["expiresAt"] = json!(util::jwt_exp_ms(&id_token).unwrap_or(0));
    let result = sdk::host(
        "account.update",
        json!({ "expect": secret, "secret": next, "public": view(&next) }),
    )?;
    drop(_lock);
    if result["updated"] == true {
        Ok(id_token)
    } else {
        // 并发刷新时以最新落盘的凭据为准。
        let latest = sdk::account()?;
        token(&latest["secret"])
    }
}

/// 用 idToken（可带 refreshToken）构造完整账号并做在线校验。
pub fn from_token(
    raw_token: &str,
    refresh_token: &str,
    name_hint: &str,
) -> Result<Value> {
    let id_token = valid_token(raw_token)
        .ok_or_else(|| Error::http(400, "ADCode 登录令牌格式无效，请重新登录"))?;
    let refresh_token = refresh_token.trim().to_string();
    // 有 refreshToken 时先换一次：顺便确认 refreshToken 可用，并拿到最新 idToken。
    let (id_token, refresh_token) = if refresh_token.is_empty() {
        (id_token, String::new())
    } else {
        let fresh = client::refresh_token_call(&refresh_token).map_err(|mut error| {
            if error.status == Some(400 | 401 | 403) {
                error.status = Some(401);
                error.code = Some("adcode_refresh_expired".to_string());
                error.message = "ADCode 续期令牌（refreshToken）无效，请重新登录".to_string();
            }
            error
        })?;
        let fresh_id = fresh["id_token"]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| Error::http(502, "ADCode 续期响应缺少 id_token"))?
            .to_string();
        let rotated = fresh["refresh_token"]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or(refresh_token);
        (fresh_id, rotated)
    };
    let verification = check_verification(&id_token)?;
    let email = email_of(&verification);
    let verified = verified_of(&verification);
    let mut secret = build_secret(&id_token, &refresh_token, &email, name_hint, verified);
    if let Some(verified) = verified {
        secret["verified"] = json!(verified);
    }
    account_result(secret)
}

pub fn normalize(params: &Value) -> Result<Value> {
    let source = &params["source"];
    let name_hint = text(params, &["name"]);
    match source["kind"].as_str() {
        Some("manual") => {
            let payload = &source["payload"];
            if let Some(index) = payload.get("methodIndex").and_then(Value::as_u64) {
                if index != 0 && index != 1 {
                    return Err(Error::http(400, "ADCode 登录方式已变化，请重新选择"));
                }
            }
            let inputs = payload
                .get("inputs")
                .filter(|value| value.is_object())
                .unwrap_or(payload);
            let raw_token = token_from_payload(inputs);
            if !raw_token.is_empty() {
                let refresh = text(inputs, &["refreshToken", "refresh_token"]);
                return from_token(&raw_token, &refresh, &text(inputs, &["name"]));
            }
            Err(Error::http(
                400,
                "ADCode 请使用邮箱密码登录（窗口内完成），或粘贴 idToken（可带 refreshToken）",
            ))
        }
        Some("file_text") => {
            let raw = source["content"].as_str().unwrap_or("").trim();
            if raw.is_empty() {
                return Err(Error::http(400, "ADCode 凭据为空"));
            }
            if raw.starts_with('{') {
                let value: Value = serde_json::from_str(raw)
                    .map_err(|_| Error::http(400, "ADCode 凭据 JSON 解析失败"))?;
                let token = token_from_payload(&value);
                if token.is_empty() {
                    return Err(Error::http(400, "ADCode 凭据 JSON 缺少 idToken"));
                }
                let refresh = text(&value, &["refreshToken", "refresh_token"]);
                return from_token(&token, &refresh, &name_hint);
            }
            from_token(raw, "", &name_hint)
        }
        Some("file_base64") => Err(Error::http(
            400,
            "ADCode 不支持二进制文件导入，请粘贴 idToken 或使用邮箱密码登录",
        )),
        Some("desktop") => Err(Error::http(
            400,
            "ADCode 不支持导入桌面端登录态，请使用邮箱密码登录或粘贴 idToken",
        )),
        _ => Err(Error::http(
            400,
            "ADCode 请使用邮箱密码登录，或粘贴 idToken",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_jwt(claims: Value) -> String {
        use base64::Engine;
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        format!(
            "{}.{}.sig",
            engine.encode(b"{\"alg\":\"RS256\"}"),
            engine.encode(claims.to_string())
        )
    }

    #[test]
    fn parses_bearer_and_tail() {
        assert_eq!(
            token_from_payload(&json!({ "idToken": "Bearer abc.def.ghi" })),
            "abc.def.ghi"
        );
        assert_eq!(token_tail("abcdef123456"), "123456");
    }

    #[test]
    fn rejects_bad_token() {
        assert!(token(&json!({ "idToken": "a b" })).is_err());
        assert!(token(&json!({})).is_err());
        assert!(valid_token("eyJhbGciOiJSUzI1NiJ9.eyJleHAiOjE3OTgzMTE5NzJ9.sig").is_some());
    }

    #[test]
    fn builds_secret_from_claims() {
        let id = fake_jwt(json!({
            "user_id": "uid-123",
            "email": "a@b.com",
            "exp": 1798311972i64
        }));
        let secret = build_secret(&id, "rt", "", "", Some(true));
        assert_eq!(secret["userId"], "uid-123");
        assert_eq!(secret["email"], "a@b.com");
        assert_eq!(secret["expiresAt"], 1_798_311_972_000i64);
        assert_eq!(secret["verified"], true);
        assert_eq!(secret["name"], "a@b.com");
        assert_eq!(identity(&secret).unwrap(), "adcode-uid-123");
    }

    #[test]
    fn expiring_uses_jwt_exp_and_requires_refresh_token() {
        let id = fake_jwt(json!({ "user_id": "u1", "exp": 1_798_311_972i64 }));
        let with_rt = json!({ "idToken": id, "refreshToken": "rt" });
        let without_rt = json!({ "idToken": id });
        assert_eq!(expires_of(&with_rt), 1_798_311_972_000i64);
        assert!(!refresh_token(&with_rt).is_empty());
        assert!(refresh_token(&without_rt).is_empty());
        // 提前量 5 分钟：exp 已过（或距今不足 5 分钟）时判定该续期。
        let exp = expires_of(&with_rt);
        assert!(exp.saturating_sub(300_000) <= exp);
        assert_eq!(expires_of(&json!({ "idToken": "not-a-jwt" })), 0);
    }
}
