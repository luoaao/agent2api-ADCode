//! 通用小工具：JWT 载荷解析（idToken/access_token 都带 exp / email / user_id）。

use serde_json::Value;

/// 解析 JWT 的 payload（中间段 base64url JSON）。
pub fn jwt_claims(token: &str) -> Option<Value> {
    use base64::Engine;
    let payload = token.split('.').nth(1)?;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let data = engine
        .decode(payload)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload))
        .ok()?;
    serde_json::from_slice(&data).ok()
}

/// 解析 JWT 载荷里的 exp（秒）并换算成毫秒；解析不出返回 None。
pub fn jwt_exp_ms(token: &str) -> Option<i64> {
    jwt_claims(token)?
        .get("exp")?
        .as_i64()
        .map(|exp| exp.saturating_mul(1000))
}

/// `application/x-www-form-urlencoded` 编码（只保留 unreserved 字符）。
pub fn form_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_bad_jwt() {
        assert_eq!(jwt_exp_ms("not-a-jwt"), None);
        assert_eq!(jwt_claims("not-a-jwt"), None);
    }

    #[test]
    fn form_encodes_reserved_bytes() {
        assert_eq!(form_encode("a-b_c.d~e"), "a-b_c.d~e");
        assert_eq!(form_encode("x y&z=1"), "x%20y%26z%3D1");
    }
}
