//! ADCode 登录（窗口内完成，不跳网页）：
//!
//! 1. phase=credentials：填邮箱 + 密码 → Firebase `accounts:signInWithPassword`；
//!    账号不存在（`EMAIL_NOT_FOUND` / `INVALID_LOGIN_CREDENTIALS`）时自动 `accounts:signUp` 注册；
//! 2. phase=verify：`GET /v1/ai/account/verification` 看是否已验证；未验证就
//!    `POST /v1/ai/account/verification` 发验证邮件（`adcode@bluethenics.com`，常落 Junk），
//!    等用户点邮件里的验证链接；`poll` 每隔几秒自动查一次状态，用户也可点「继续」立即复查。
//!
//! 密码只经过当前调用栈与 Firebase 请求，不进入公开结果；idToken/refreshToken 只存在
//! Login scope 的临时状态里，验证通过后写进账号 secret。

use agent2api_wasm_sdk::{
    self as sdk, json,
    login::{Field, Interaction},
    Error, Result, Value,
};

use super::{account, client, login_state as state};

const POLL_INTERVAL_MS: i64 = 4000;
const CHECK_GAP_MS: i64 = 4000;
const MAX_ATTEMPTS: u64 = 6;

fn field(key: &str, label: &str, secret: bool) -> Field {
    Field {
        key: key.into(),
        label: label.into(),
        kind: "text".into(),
        secret,
        optional: false,
        options: Vec::new(),
    }
}

fn interaction(value: &Value) -> Interaction {
    let phase = value["phase"].as_str().unwrap_or("credentials");
    let step = value["step"].as_str().unwrap_or("").to_string();
    let retry = value["message"].as_str().filter(|text| !text.is_empty());
    if phase == "verify" {
        let email = value["email"].as_str().unwrap_or("你的邮箱");
        let base = format!(
            "ADCode 要求先验证邮箱才能用免费 AI。验证邮件已发到 {email}（发件人 adcode@bluethenics.com，标题 Verify your email for ADCode，常进垃圾邮件/Junk）。打开邮件里的验证链接后，点「继续」或等几秒自动完成。"
        );
        let message = match retry {
            Some(text) => format!("{text}\n{base}"),
            None => base,
        };
        Interaction {
            id: step,
            title: "验证 ADCode 邮箱".into(),
            message,
            fields: Vec::new(),
            captcha: None,
        }
    } else {
        let base = "填写 ADCode（Firebase 账号）的邮箱和密码。账号不存在会自动注册；新账号下一步需要点邮件里的验证链接（常进垃圾邮件/Junk）。这台网关直连不了 Firebase 登录域名，请先在左侧「网络」里选一个可用代理再提交。密码不会被保存。";
        let message = match retry {
            Some(text) => format!("{text}\n{base}"),
            None => base.to_string(),
        };
        Interaction {
            id: step,
            title: "登录 / 注册 ADCode".into(),
            message,
            fields: vec![
                field("email", "邮箱", false),
                field("password", "密码（至少 6 位）", true),
            ],
            captcha: None,
        }
    }
}

pub fn methods(locale: &str) -> Value {
    let english = locale.starts_with("en");
    let password_label = if english { "Email + password sign-in" } else { "邮箱密码登录 / 注册" };
    let token_label = if english { "Paste idToken" } else { "粘贴 idToken" };
    let password_instr = if english {
        "Enter your ADCode (Firebase) email and password. A missing account is registered automatically; new accounts must open the verification link sent to the email. Firebase sign-in domains are unreachable from this gateway without a proxy: pick a working proxy under Network on the left before submitting."
    } else {
        "填 ADCode（Firebase）账号的邮箱和密码。账号不存在会自动注册；新账号要打开邮箱里的 ADCode 验证链接（常进垃圾邮件）。这台网关直连不了 Firebase 登录域名：提交前请先在左侧「网络」里选一个可用代理。密码不会被保存。"
    };
    let token_instr = if english {
        "Paste an ADCode idToken (eyJ...). Optional: paste the Firebase refreshToken so the plugin can renew it automatically."
    } else {
        "粘贴 ADCode 的 idToken（eyJ...）。可选再填 Firebase refreshToken（能自动续期）；只填 idToken 约 1 小时后需重新登录。"
    };
    json!({
        "methods": [
            {
                "methodIndex": 0,
                "type": "oauth",
                "label": password_label,
                "prompts": [],
                "browserMode": "none",
                "manualCallback": false,
                "callbackInput": "url",
                "embeddedOnly": false,
                "validatesCallback": false,
                "instructions": password_instr
            },
            {
                "methodIndex": 1,
                "type": "api",
                "label": token_label,
                "prompts": [
                    { "key": "idToken", "type": "text", "label": "idToken", "secret": true, "placeholder": "eyJ..." },
                    { "key": "refreshToken", "type": "text", "label": "refreshToken（可选）", "secret": true, "optional": true },
                    { "key": "name", "type": "text", "label": "备注名", "optional": true }
                ],
                "instructions": token_instr
            }
        ]
    })
}

fn valid_email(raw: &str) -> Option<String> {
    let email = raw.trim();
    if email.len() < 5 || email.len() > 254 || email.chars().any(char::is_control) {
        return None;
    }
    let (local, domain) = email.split_once('@')?;
    if local.is_empty()
        || domain.is_empty()
        || !domain.contains('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
    {
        return None;
    }
    if email.contains(char::is_whitespace) {
        return None;
    }
    Some(email.to_string())
}

fn firebase_message(payload: &Value) -> String {
    payload["error"]["message"]
        .as_str()
        .or_else(|| payload["message"].as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase()
}

/// 宿主 HTTP 超时的统一提示：Firebase 域名在本机直连不通，必须在登录窗口「网络」里选代理，
/// 或给网关设一个能出去的默认代理。
fn transport_hint(message: &str) -> String {
    let lower = message.to_ascii_lowercase();
    if lower.contains("期限") || lower.contains("timeout") || lower.contains("超时") {
        "连接 Firebase 超时：这台网关直连不了 Firebase 登录域名（identitytoolkit/securetoken），登录前请在窗口的「网络」里选一个可用代理，账号后续也沿用该代理。".to_string()
    } else {
        format!("ADCode 登录请求失败：{message}（若提示网络错误，请在窗口「网络」里选代理）")
    }
}

fn firebase_reason(payload: &Value) -> String {
    payload["error"]["message"]
        .as_str()
        .or_else(|| payload["message"].as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

enum Auth {
    Success {
        id_token: String,
        refresh_token: String,
        email: String,
    },
    InvalidCredentials,
    Failure(String),
}

fn token_fields(payload: &Value) -> Option<(String, String)> {
    let id_token = payload["idToken"].as_str().map(str::trim).filter(|v| !v.is_empty())?.to_string();
    let refresh_token = payload["refreshToken"].as_str().map(str::trim).unwrap_or("").to_string();
    Some((id_token, refresh_token))
}

fn authenticate(email: &str, password: &str) -> Auth {
    match client::identity_json(
        "signInWithPassword",
        &json!({ "email": email, "password": password, "returnSecureToken": true }),
        30_000,
    ) {
        Ok((status, payload)) if (200..300).contains(&status) => {
            if let Some((id_token, refresh_token)) = token_fields(&payload) {
                return Auth::Success { id_token, refresh_token, email: email.to_string() };
            }
            Auth::Failure("Firebase 登录响应缺少 idToken".into())
        }
        Ok((_status, payload)) => {
            let code = firebase_message(&payload);
            if matches!(code.as_str(), "EMAIL_NOT_FOUND" | "INVALID_LOGIN_CREDENTIALS") {
                // 可能是新用户：尝试注册。
                return match client::identity_json(
                    "signUp",
                    &json!({ "email": email, "password": password, "returnSecureToken": true }),
                    30_000,
                ) {
                    Ok((status, payload)) if (200..300).contains(&status) => {
                        if let Some((id_token, refresh_token)) = token_fields(&payload) {
                            Auth::Success { id_token, refresh_token, email: email.to_string() }
                        } else {
                            Auth::Failure("Firebase 注册响应缺少 idToken".into())
                        }
                    }
                    Ok((_status, payload)) => {
                        let code = firebase_message(&payload);
                        match code.as_str() {
                            "EMAIL_EXISTS" => Auth::InvalidCredentials,
                            "WEAK_PASSWORD" => {
                                Auth::Failure("密码太弱：Firebase 要求至少 6 位".into())
                            }
                            "INVALID_EMAIL" => Auth::Failure("邮箱格式无效".into()),
                            "TOO_MANY_ATTEMPTS_TRY_LATER" => {
                                Auth::Failure("尝试次数过多，Firebase 暂时限制，请稍后再试".into())
                            }
                            "OPERATION_NOT_ALLOWED" => {
                                Auth::Failure("ADCode 的 Firebase 项目未开启邮箱密码注册".into())
                            }
                            _ => Auth::Failure(format!(
                                "ADCode 注册失败：{}",
                                firebase_reason(&payload)
                            )),
                        }
                    }
                    Err(error) => Auth::Failure(transport_hint(&error.message)),
                };
            }
            match code.as_str() {
                "INVALID_EMAIL" => Auth::Failure("邮箱格式无效".into()),
                "USER_DISABLED" => Auth::Failure("ADCode 账号已被禁用".into()),
                "TOO_MANY_ATTEMPTS_TRY_LATER" => {
                    Auth::Failure("尝试次数过多，Firebase 暂时限制，请稍后再试".into())
                }
                "OPERATION_NOT_ALLOWED" => {
                    Auth::Failure("ADCode 的 Firebase 项目未开启邮箱密码登录".into())
                }
                _ => Auth::Failure(format!("ADCode 登录失败：{}", firebase_reason(&payload))),
            }
        }
        Err(error) => Auth::Failure(transport_hint(&error.message)),
    }
}

/// GET /v1/ai/account/verification → Some(true/false)；401 返回错误。
fn verification_status(id_token: &str) -> Result<bool> {
    let payload = client::get_json(Some(id_token), "/ai/account/verification", "查询 ADCode 邮箱验证状态")
        .map_err(|mut error| {
            if error.status == Some(401) {
                error.message = "ADCode 登录令牌无效或已过期，请重新登录".to_string();
                error.code = Some("adcode_token_expired".to_string());
            } else if error.status.is_none() {
                // 宿主网络层错误（超时等）
                error.message = transport_hint(&error.message);
            }
            error
        })?;
    Ok(payload["verified"].as_bool().unwrap_or(false))
}

/// POST /v1/ai/account/verification：发验证邮件；返回 (是否已可继续, 给用户看的提示)。
fn send_verification(id_token: &str, email: &str) -> (bool, Option<String>) {
    match client::post_json(
        Some(id_token),
        "/ai/account/verification",
        &json!({}),
        "发送 ADCode 验证邮件",
    ) {
        Ok(payload) => {
            if payload["verified"].as_bool() == Some(true) {
                return (true, None);
            }
            let sent = payload["sent"].as_bool().unwrap_or(false);
            if sent {
                return (
                    false,
                    Some(format!(
                        "验证邮件已发送到 {email}，请打开邮件里的验证链接。"
                    )),
                );
            }
            let message = payload["message"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| "ADCode 暂未发送验证邮件".to_string());
            (false, Some(format!("ADCode 提示：{message}")))
        }
        Err(error) => {
            let code = error.code.as_deref().unwrap_or("");
            if code == "disposable-email" {
                return (
                    false,
                    Some("ADCode 不接受一次性/临时邮箱域名：请换 Outlook 或自己的域名邮箱注册".into()),
                );
            }
            if code == "too-many-accounts" {
                return (
                    false,
                    Some("同一网络注册/验证的账号过多，ADCode 暂时拒绝；请稍后再试".into()),
                );
            }
            if code == "verify-rate-limited" || error.status == Some(429) {
                return (false, Some(error.message.clone()));
            }
            if error.status == Some(401) {
                return (false, Some("ADCode 登录令牌已失效，请重新发起登录".into()));
            }
            if error.status.is_none() {
                return (false, Some(format!("发送验证邮件失败：{}", transport_hint(&error.message))));
            }
            (false, Some(format!("发送验证邮件失败：{}", error.message)))
        }
    }
}

fn finish_verified(previous: &sdk::state::Snapshot, value: &Value) -> Result<Value> {
    let email = value["email"].as_str().unwrap_or("");
    let id_token = value["idToken"].as_str().unwrap_or("");
    let refresh_token = value["refreshToken"].as_str().unwrap_or("");
    let secret = account::build_secret(id_token, refresh_token, email, "", Some(true));
    let normalized = json!({
        "identity": account::identity(&secret)?,
        "public": account::view(&secret),
        "secret": secret,
        "desktop": false
    });
    let done = json!({ "phase": "done", "deadline": value["deadline"], "account": normalized.clone() });
    state::finish(previous, done)?;
    Ok(sdk::login::done(normalized))
}

fn failed(previous: &sdk::state::Snapshot, message: &str) -> Result<Value> {
    let deadline = previous.value["deadline"].as_i64().unwrap_or(0);
    let _ = state::finish(previous, json!({ "phase": "failed", "deadline": deadline }));
    Ok(json!({ "state": "failed", "message": message }))
}

pub fn start(params: &Value) -> Result<Value> {
    let flow = state::flow(params)?;
    if params["method"]
        .as_str()
        .is_some_and(|method| !matches!(method, "browser" | "form" | "web"))
    {
        return Err(Error::http(400, "ADCode 登录方式无效"));
    }
    if params["payload"]["methodIndex"]
        .as_u64()
        .is_some_and(|index| index != 0)
    {
        return Err(Error::http(400, "ADCode 请选择邮箱密码登录；粘贴 idToken 请走表单入口"));
    }
    let previous = state::load()?;
    let value = json!({
        "phase": "credentials",
        "step": state::nonce()?,
        "deadline": sdk::now().saturating_add(state::TTL),
        "attempts": 0
    });
    state::save_start(&previous, value.clone())?;
    let mut started = sdk::login::start(flow, interaction(&value));
    started["poll_interval_ms"] = json!(POLL_INTERVAL_MS);
    started["login_ui"] = json!({
        "browserMode": "none",
        "manualCallback": false,
        "callbackInput": "url",
        "cookieCapture": null,
        "captureCallback": false
    });
    Ok(started)
}

pub fn submit(params: &Value) -> Result<Value> {
    state::flow(params)?;
    let previous = state::load()?;
    state::live(&previous)?;
    if previous.value["step"] != params["interaction"] {
        return Err(Error::http(409, "ADCode 登录步骤已变化，请重新读取"));
    }
    match previous.value["phase"].as_str() {
        Some("credentials") => submit_credentials(params, &previous),
        Some("verify") => submit_verify(&previous),
        _ => Err(Error::http(409, "当前 ADCode 登录步骤不接受手工提交")),
    }
}

fn submit_credentials(params: &Value, previous: &sdk::state::Snapshot) -> Result<Value> {
    let attempts = previous.value["attempts"].as_u64().unwrap_or(0);
    if attempts >= MAX_ATTEMPTS {
        return failed(previous, "ADCode 登录尝试过多，请重新发起");
    }
    let email = valid_email(params["inputs"]["email"].as_str().unwrap_or(""))
        .ok_or_else(|| Error::http(400, "请填写有效的邮箱地址"))?;
    let password = params["inputs"]["password"].as_str().unwrap_or("");
    if password.is_empty() || password.len() > 256 {
        return Err(Error::http(400, "请填写 ADCode 账号密码"));
    }
    if password.len() < 6 {
        return retry(previous, attempts + 1, "密码至少 6 位（Firebase 要求）");
    }
    // 预检 Firebase 是否可达：不可达（未选代理/直连超时）时不要卡 30 秒再报错，
    // 立刻把「去网络里选代理」的提示显示在表单上。
    if !client::probe_firebase() {
        return retry(
            previous,
            attempts,
            "这台网关直连不了 Firebase 登录域名（identitytoolkit/securetoken）。请在窗口左侧「网络」里选一个可用代理后重新提交；账号后续也会沿用该代理。",
        );
    }
    match authenticate(&email, password) {
        Auth::Success { id_token, refresh_token, email } => {
            // 看邮箱是否已验证。
            match verification_status(&id_token) {
                Ok(true) => {
                    let next = json!({
                        "phase": "verify",
                        "step": state::nonce()?,
                        "deadline": previous.value["deadline"],
                        "email": email,
                        "idToken": id_token,
                        "refreshToken": refresh_token,
                        "lastCheck": sdk::now()
                    });
                    // 已通过：直接结束。
                    finish_verified(previous, &next)
                }
                Ok(false) => {
                    let (ok, message) = send_verification(&id_token, &email);
                    let next = json!({
                        "phase": "verify",
                        "step": state::nonce()?,
                        "deadline": previous.value["deadline"],
                        "email": email,
                        "idToken": id_token,
                        "refreshToken": refresh_token,
                        "lastCheck": sdk::now(),
                        "message": message.unwrap_or_default()
                    });
                    if ok {
                        finish_verified(previous, &next)
                    } else {
                        state::save_next(previous, next.clone())?;
                        Ok(sdk::login::pending(Some(interaction(&next))))
                    }
                }
                Err(error) => retry(
                    previous,
                    attempts + 1,
                    &format!("查询邮箱验证状态失败：{}", error.message),
                ),
            }
        }
        Auth::InvalidCredentials => retry(previous, attempts + 1, "邮箱或密码错误（ADCode/Firebase 账号）"),
        Auth::Failure(message) => retry(previous, attempts + 1, &message),
    }
}

fn retry(previous: &sdk::state::Snapshot, attempts: u64, message: &str) -> Result<Value> {
    if attempts >= MAX_ATTEMPTS {
        return failed(previous, "ADCode 登录尝试过多，请重新发起");
    }
    let mut next = previous.value.clone();
    next["attempts"] = json!(attempts);
    next["message"] = json!(message);
    state::save_next(previous, next.clone())?;
    Ok(sdk::login::pending(Some(interaction(&next))))
}

fn submit_verify(previous: &sdk::state::Snapshot) -> Result<Value> {
    let id_token = previous.value["idToken"].as_str().unwrap_or("").to_string();
    let email = previous.value["email"].as_str().unwrap_or("").to_string();
    if id_token.is_empty() {
        return failed(previous, "ADCode 登录流程已失效，请重新发起");
    }
    match verification_status(&id_token) {
        Ok(true) => finish_verified(previous, &previous.value),
        Ok(false) => {
            // 用户点「继续」说明可能没收到/没点：再试一次发信（受上游 60s 冷却保护）。
            let (ok, message) = send_verification(&id_token, &email);
            let mut next = previous.value.clone();
            next["lastCheck"] = json!(sdk::now());
            next["message"] = json!(message.unwrap_or_default());
            if ok {
                return finish_verified(previous, &next);
            }
            state::save_next(previous, next.clone())?;
            Ok(sdk::login::pending(Some(interaction(&next))))
        }
        Err(error) => {
            if error.status == Some(401) {
                return failed(previous, "ADCode 登录令牌已失效，请重新发起登录");
            }
            retry(previous, 0, &format!("查询邮箱验证状态失败：{}", error.message))
        }
    }
}

pub fn poll(params: &Value) -> Result<Value> {
    state::flow(params)?;
    let value = state::load()?;
    if value.value["phase"] == "done" {
        if value.value["deadline"].as_i64().unwrap_or(0) <= sdk::now() {
            return Ok(json!({ "state": "failed", "message": "ADCode 登录已过期，请重新发起" }));
        }
        return Ok(sdk::login::done(value.value["account"].clone()));
    }
    if state::live(&value).is_err() {
        return Ok(json!({ "state": "failed", "message": "ADCode 登录已取消或过期，请重新发起" }));
    }
    if value.value["phase"] != "verify" {
        return Ok(sdk::login::pending(Some(interaction(&value.value))));
    }
    // verify 阶段：节流后自动查一次验证状态（用户点完邮件链接会自动完成）。
    let last = value.value["lastCheck"].as_i64().unwrap_or(0);
    if sdk::now().saturating_sub(last) < CHECK_GAP_MS {
        return Ok(sdk::login::pending(Some(interaction(&value.value))));
    }
    let id_token = value.value["idToken"].as_str().unwrap_or("").to_string();
    if id_token.is_empty() {
        return failed(&value, "ADCode 登录流程已失效，请重新发起");
    }
    match verification_status(&id_token) {
        Ok(true) => finish_verified(&value, &value.value),
        Ok(false) => {
            let mut next = value.value.clone();
            next["lastCheck"] = json!(sdk::now());
            let _ = state::save_next(&value, next.clone());
            Ok(sdk::login::pending(Some(interaction(&next))))
        }
        Err(error) if error.status == Some(401) => {
            failed(&value, "ADCode 登录令牌已失效，请重新发起登录")
        }
        Err(_) => {
            // 网络抖动：保持 pending，下次 poll 再查。
            let mut next = value.value.clone();
            next["lastCheck"] = json!(sdk::now());
            let _ = state::save_next(&value, next.clone());
            Ok(sdk::login::pending(Some(interaction(&next))))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_email() {
        assert_eq!(
            valid_email("  user@example.com "),
            Some("user@example.com".into())
        );
        assert!(valid_email("not-an-email").is_none());
        assert!(valid_email("a@b").is_none());
        assert!(valid_email("a b@c.com").is_none());
    }

    #[test]
    fn reads_firebase_error_message() {
        let payload = json!({ "error": { "code": 400, "message": "INVALID_LOGIN_CREDENTIALS" } });
        assert_eq!(firebase_message(&payload), "INVALID_LOGIN_CREDENTIALS");
        assert_eq!(firebase_reason(&payload), "INVALID_LOGIN_CREDENTIALS");
        assert_eq!(firebase_message(&json!({})), "");
    }

    #[test]
    fn token_fields_require_id_token() {
        let ok = json!({ "idToken": "a.b.c", "refreshToken": "rt" });
        assert_eq!(token_fields(&ok), Some(("a.b.c".into(), "rt".into())));
        let only = json!({ "idToken": "a.b.c" });
        assert_eq!(token_fields(&only), Some(("a.b.c".into(), "".into())));
        assert!(token_fields(&json!({ "refreshToken": "rt" })).is_none());
        assert!(token_fields(&json!({ "idToken": "  " })).is_none());
    }
}
