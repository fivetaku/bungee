//! Secret wrapper, recursive JSON redaction (keys & values), and account ID sanitization.

use std::fmt;

use serde_json::Value;
use zeroize::Zeroize;

/// Holds a secret token in memory, zeroized on drop and redacted in Debug/Display.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Redacts explicit secrets and common bearer/JWT/API-key token shapes from arbitrary text.
pub fn redact_str(input: &str, secrets: &[&str]) -> String {
    let mut out = input.to_string();
    for secret in secrets {
        if secret.len() >= 6 {
            out = out.replace(secret, "[REDACTED]");
        }
    }

    // Mask Bearer tokens.
    let mut result = String::with_capacity(out.len());
    let mut rest = out.as_str();
    while let Some(idx) = rest.to_ascii_lowercase().find("bearer ") {
        result.push_str(&rest[..idx + 7]);
        let after = &rest[idx + 7..];
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | '}' | ']'))
            .unwrap_or(after.len());
        if end > 0 {
            result.push_str("[REDACTED]");
        }
        rest = &after[end..];
    }
    result.push_str(rest);

    // Mask JWT-like three-segment tokens (`eyJ... . ... . ...`).
    redact_jwt_like(&result)
}

fn redact_jwt_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if s[i..].starts_with("eyJ") {
            let start = i;
            let mut dots = 0;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_' | b'.'))
            {
                if bytes[i] == b'.' {
                    dots += 1;
                }
                i += 1;
            }
            if dots == 2 && i - start >= 24 {
                out.push_str("[REDACTED_JWT]");
            } else {
                out.push_str(&s[start..i]);
            }
        } else {
            let ch = s[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Recursively redacts BOTH object keys and string values in a JSON tree so escaped
/// sequences cannot bypass string-level redaction.
pub fn redact_json_value(val: &mut Value, secrets: &[&str]) {
    match val {
        Value::String(s) => {
            *s = redact_str(s, secrets);
        }
        Value::Array(arr) => {
            for item in arr {
                redact_json_value(item, secrets);
            }
        }
        Value::Object(map) => {
            let old = std::mem::take(map);
            for (k, mut v) in old {
                let red_k = redact_str(&k, secrets);
                let kl = red_k.to_ascii_lowercase();
                if kl.contains("token")
                    || kl.contains("secret")
                    || kl.contains("authorization")
                    || kl.contains("cookie")
                    || kl.contains("password")
                {
                    v = Value::String("[REDACTED]".into());
                } else {
                    redact_json_value(&mut v, secrets);
                }
                map.insert(red_k, v);
            }
        }
        _ => {}
    }
}

/// Rejects candidate account IDs that look like secrets, JWTs, or contain known tokens.
pub fn sanitize_account_id(candidate: &str, known_secrets: &[&str]) -> Option<String> {
    let trimmed = candidate.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return None;
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    for prefix in ["bearer ", "sk-", "sk_", "rt_", "rt-", "sess-", "sess_", "eyj"] {
        if lower.starts_with(prefix) {
            return None;
        }
    }
    if trimmed.split('.').count() == 3 && trimmed.len() > 24 {
        return None;
    }
    for secret in known_secrets {
        if secret.len() >= 6 && (trimmed.contains(secret) || secret.contains(trimmed)) {
            return None;
        }
    }
    Some(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn secret_string_is_always_masked() {
        let s = SecretString::new("super-secret-value-123");
        assert_eq!(format!("{s}"), "[REDACTED]");
        assert_eq!(format!("{s:?}"), "[REDACTED]");
    }

    #[test]
    fn json_redaction_scrubs_keys_and_values() {
        let mut v = json!({
            "error": "Authorization: Bearer tok_1234567890 failed",
            "tok_1234567890": "nested",
            "access_token": "raw_value"
        });
        redact_json_value(&mut v, &["tok_1234567890"]);
        let s = v.to_string();
        assert!(!s.contains("tok_1234567890"));
        assert!(!s.contains("raw_value"));
    }

    #[test]
    fn account_id_sanitization_rejects_tokens() {
        assert_eq!(sanitize_account_id("acct-1234", &["tok_abc123"]), Some("acct-1234".into()));
        assert_eq!(sanitize_account_id("sk-live-123456", &[]), None);
        assert_eq!(sanitize_account_id("eyJhbGciOi.eyJzdWIiOi.sig123456789", &[]), None);
        assert_eq!(sanitize_account_id("tok_abc123", &["tok_abc123"]), None);
    }
}
