//! ADCode 登录的可信 flow 限定状态；无全局缓存，取消写墓碑，CAS 阻止迟到回包复活流程。

use agent2api_wasm_sdk::{
    self as sdk, json,
    state::{Scope, Snapshot},
    Error, Result, Value,
};

const KEY: &str = "adcode-login";
pub const TTL: i64 = 600_000;

pub fn flow(params: &Value) -> Result<&str> {
    params["flow"]
        .as_str()
        .filter(|value| {
            value.len() <= 256
                && !value.chars().any(char::is_control)
                && value.starts_with("login_")
        })
        .ok_or_else(|| {
            Error::http(400, "主程序未提供可信 ADCode 登录流程").with_code("login_flow_required")
        })
}

pub fn load() -> Result<Snapshot> {
    let state = sdk::state::get(Scope::Login, KEY, 1)?;
    if !state.compatible {
        return Err(Error::http(409, "ADCode 登录状态版本已变化，请重新发起"));
    }
    Ok(state)
}

fn alive(state: &Value) -> bool {
    !state.is_null()
        && !matches!(state["phase"].as_str(), Some("done" | "cancelled"))
        && state["deadline"]
            .as_i64()
            .is_some_and(|at| at > sdk::now())
}

/// 发起新流程：只允许在旧流程不存在 / 已结束 / 已过期时覆盖。
pub fn save_start(previous: &Snapshot, value: Value) -> Result<()> {
    if alive(&previous.value) {
        return Err(Error::http(409, "ADCode 登录流程已存在，请重新发起"));
    }
    if !sdk::state::compare_exchange(Scope::Login, KEY, 1, previous.revision, value, TTL)? {
        return Err(Error::http(409, "ADCode 登录状态已变化，请重新发起"));
    }
    Ok(())
}

/// 推进当前步骤：要求旧流程仍存活且未过期。
pub fn save_next(previous: &Snapshot, value: Value) -> Result<()> {
    if previous.value["deadline"]
        .as_i64()
        .is_some_and(|at| at <= sdk::now())
    {
        let _ = sdk::state::compare_exchange(
            Scope::Login,
            KEY,
            1,
            previous.revision,
            json!({ "phase": "cancelled" }),
            TTL,
        );
        return Err(Error::http(409, "ADCode 登录已过期，未保存迟到结果"));
    }
    if !sdk::state::compare_exchange(Scope::Login, KEY, 1, previous.revision, value, TTL)? {
        return Err(Error::http(409, "ADCode 登录状态已变化，未覆盖新的步骤"));
    }
    Ok(())
}

/// 结束流程（done / failed）：写终态，保留 deadline 供 poll 判断过期。
pub fn finish(previous: &Snapshot, value: Value) -> Result<()> {
    let _ = sdk::state::compare_exchange(Scope::Login, KEY, 1, previous.revision, value, TTL)?;
    Ok(())
}

pub fn nonce() -> Result<String> {
    let value = sdk::host("random.bytes", json!({ "length": 16 }))?;
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(value.as_str().unwrap_or(""))
        .map_err(|_| Error::http(502, "主程序随机数返回格式异常"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub fn live(state: &Snapshot) -> Result<()> {
    if !alive(&state.value) {
        return Err(Error::http(409, "ADCode 登录已结束或过期，请重新发起"));
    }
    Ok(())
}

pub fn cancel() -> Result<Value> {
    for _ in 0..3 {
        let previous = load()?;
        if sdk::state::compare_exchange(
            Scope::Login,
            KEY,
            1,
            previous.revision,
            json!({ "phase": "cancelled" }),
            TTL,
        )? {
            return Ok(Value::Null);
        }
    }
    Err(Error::http(409, "ADCode 登录状态仍在变化，请稍后取消"))
}
