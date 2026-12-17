//! Strict credential resolution ladder (env -> Codex auth.json -> read-only codex app-server)
//! and signature-free JWT expiry inspection.

use std::env;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use bungee_protocol::redact::{sanitize_account_id, SecretString};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::RtcError;

pub const DEFAULT_EXPIRY_LEEWAY_SECS: i64 = 300;
const MAX_JWT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSource {
    Env,
    AuthFile,
    CodexAppServer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JwtFreshness {
    Valid { seconds_remaining: i64 },
    NearExpiry { seconds_remaining: i64 },
    Expired { seconds_remaining: i64 },
    NonJwt,
    MissingExpiry,
    Malformed,
}

#[derive(Clone)]
pub struct Credentials {
    pub access_token: SecretString,
    pub account_id: Option<String>,
    pub user_id: Option<String>,
    pub source: CredentialSource,
    pub freshness: JwtFreshness,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("access_token", &"[REDACTED]")
            .field("account_id", &self.account_id)
            .field("user_id", &self.user_id)
            .field("source", &self.source)
            .field("freshness", &self.freshness)
            .finish()
    }
}

/// Inspects JWT structure and `exp` claim without verifying the cryptographic signature.
pub fn classify_jwt_freshness(token: &str, now_unix: i64, leeway_secs: i64) -> JwtFreshness {
    if token.len() > MAX_JWT_BYTES {
        return JwtFreshness::Malformed;
    }
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return JwtFreshness::NonJwt;
    }
    let Ok(hdr_bytes) = URL_SAFE_NO_PAD.decode(parts[0]) else {
        return JwtFreshness::Malformed;
    };
    let Ok(pay_bytes) = URL_SAFE_NO_PAD.decode(parts[1]) else {
        return JwtFreshness::Malformed;
    };
    if URL_SAFE_NO_PAD.decode(parts[2]).is_err() {
        return JwtFreshness::Malformed;
    }
    let Ok(hdr) = serde_json::from_slice::<Value>(&hdr_bytes) else {
        return JwtFreshness::Malformed;
    };
    let Ok(pay) = serde_json::from_slice::<Value>(&pay_bytes) else {
        return JwtFreshness::Malformed;
    };
    if !hdr.is_object() || !pay.is_object() {
        return JwtFreshness::Malformed;
    }
    let Some(exp_val) = pay.get("exp") else {
        return JwtFreshness::MissingExpiry;
    };
    let exp = if let Some(i) = exp_val.as_i64() {
        i
    } else if let Some(u) = exp_val.as_u64() {
        u.min(i64::MAX as u64) as i64
    } else if let Some(f) = exp_val.as_f64() {
        if f.is_finite() {
            f.floor() as i64
        } else {
            return JwtFreshness::Malformed;
        }
    } else {
        return JwtFreshness::Malformed;
    };

    let rem = exp.saturating_sub(now_unix);
    if rem <= 0 {
        JwtFreshness::Expired { seconds_remaining: rem }
    } else if rem <= leeway_secs {
        JwtFreshness::NearExpiry { seconds_remaining: rem }
    } else {
        JwtFreshness::Valid { seconds_remaining: rem }
    }
}

fn decode_jwt_payload(token: &str) -> Option<Value> {
    if token.len() > MAX_JWT_BYTES {
        return None;
    }
    let mut parts = token.split('.');
    let _hdr = parts.next()?;
    let pay = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(pay).ok()?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    if val.is_object() {
        Some(val)
    } else {
        None
    }
}

fn extract_claim_account_id(token: &str, known_secrets: &[&str]) -> Option<String> {
    let pay = decode_jwt_payload(token)?;
    let candidates = [
        pay.pointer("/https:~1~1api.openai.com~1auth/chatgpt_account_id"),
        pay.get("chatgpt_account_id"),
    ];
    for cand in candidates.into_iter().flatten() {
        if let Some(s) = cand.as_str().and_then(|raw| sanitize_account_id(raw, known_secrets)) {
            return Some(s);
        }
    }
    None
}

fn extract_claim_user_id(token: &str) -> Option<String> {
    let pay = decode_jwt_payload(token)?;
    if let Some(uid) =
        pay.pointer("/https:~1~1api.openai.com~1auth/chatgpt_user_id").and_then(Value::as_str)
    {
        if !uid.trim().is_empty() {
            return Some(uid.trim().to_string());
        }
    }
    if let Some(sub) = pay.get("sub").and_then(Value::as_str) {
        if !sub.trim().is_empty() {
            return Some(sub.trim().to_string());
        }
    }
    if let Some(email) = pay.get("email").and_then(Value::as_str) {
        if !email.trim().is_empty() {
            return Some(format!("email:{}", email.trim().to_ascii_lowercase()));
        }
    }
    None
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn codex_auth_path() -> Option<PathBuf> {
    if let Ok(codex_home) = env::var("CODEX_HOME") {
        let trimmed = codex_home.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("auth.json"));
        }
    }
    env::var("HOME").ok().map(|h| PathBuf::from(h).join(".codex").join("auth.json"))
}

/// Parses a Codex `auth.json` file strictly (fails fast on malformed JSON or `auth_mode == "apikey"`).
pub fn parse_auth_json(path: &Path) -> Result<Credentials, RtcError> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| RtcError::Auth(format!("could not read {}: {e}", path.display())))?;
    let val: Value = serde_json::from_str(&raw)
        .map_err(|e| RtcError::Auth(format!("malformed auth.json at {}: {e}", path.display())))?;

    if val.get("auth_mode").and_then(Value::as_str) == Some("apikey") {
        return Err(RtcError::Auth(
            "auth_mode is 'apikey'; ChatGPT OAuth login is required (run `codex login`)".into(),
        ));
    }

    let access_token = val
        .pointer("/tokens/access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            RtcError::Auth(format!("missing tokens.access_token in {}", path.display()))
        })?;

    let id_token = val.pointer("/tokens/id_token").and_then(Value::as_str).unwrap_or("");
    let refresh_token = val.pointer("/tokens/refresh_token").and_then(Value::as_str).unwrap_or("");
    let secrets = [access_token, id_token, refresh_token];

    let account_id = val
        .pointer("/tokens/account_id")
        .and_then(Value::as_str)
        .and_then(|c| sanitize_account_id(c, &secrets))
        .or_else(|| extract_claim_account_id(id_token, &secrets))
        .or_else(|| extract_claim_account_id(access_token, &secrets));

    let user_id = extract_claim_user_id(id_token).or_else(|| extract_claim_user_id(access_token));
    let freshness = classify_jwt_freshness(access_token, now_unix_secs(), DEFAULT_EXPIRY_LEEWAY_SECS);

    Ok(Credentials {
        access_token: SecretString::new(access_token),
        account_id,
        user_id,
        source: CredentialSource::AuthFile,
        freshness,
    })
}

/// Resolves credentials in strict precedence:
/// 1. `BUNGEE_ACCESS_TOKEN` env (blank -> fail immediately without fallback)
/// 2. `$CODEX_HOME/auth.json` or `$HOME/.codex/auth.json` (malformed -> fail fast)
/// 3. Read-only `codex app-server` JSON-RPC fallback (`refreshToken: false`)
pub async fn resolve_credentials() -> Result<Credentials, RtcError> {
    if let Ok(env_tok) = env::var("BUNGEE_ACCESS_TOKEN") {
        let trimmed = env_tok.trim();
        if trimmed.is_empty() {
            return Err(RtcError::Auth(
                "BUNGEE_ACCESS_TOKEN is set but blank; refusing silent fallback".into(),
            ));
        }
        let secrets = [trimmed];
        let account_id = env::var("BUNGEE_ACCOUNT_ID")
            .ok()
            .and_then(|a| sanitize_account_id(&a, &secrets))
            .or_else(|| extract_claim_account_id(trimmed, &secrets));
        let user_id = extract_claim_user_id(trimmed);
        let freshness = classify_jwt_freshness(trimmed, now_unix_secs(), DEFAULT_EXPIRY_LEEWAY_SECS);
        return Ok(Credentials {
            access_token: SecretString::new(trimmed),
            account_id,
            user_id,
            source: CredentialSource::Env,
            freshness,
        });
    }

    if let Some(path) = codex_auth_path() {
        if path.exists() {
            return parse_auth_json(&path);
        }
    }

    resolve_via_codex_app_server().await
}

pub fn discover_codex_binary() -> Option<PathBuf> {
    if let Ok(explicit) = env::var("CODEX_CLI_PATH") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            let cand = dir.join("codex");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let home = env::var("HOME").unwrap_or_default();
    let static_candidates = [
        format!("{home}/.local/bin/codex"),
        format!("{home}/.cargo/bin/codex"),
        "/opt/homebrew/bin/codex".into(),
        "/usr/local/bin/codex".into(),
        "/Applications/ChatGPT.app/Contents/Resources/codex-cli/bin/codex".into(),
        "/Applications/Codex.app/Contents/Resources/codex".into(),
    ];
    static_candidates.into_iter().map(PathBuf::from).find(|p| p.is_file())
}

/// Read-only `codex app-server` JSON-RPC 3+1 fallback (`refreshToken: false`).
/// Spawns child with `env_clear()` + minimal allowlist so env tokens never leak.
async fn resolve_via_codex_app_server() -> Result<Credentials, RtcError> {
    let bin = discover_codex_binary().ok_or_else(|| {
        RtcError::Auth(
            "no credentials found in BUNGEE_ACCESS_TOKEN or auth.json, and `codex` binary was not found"
                .into(),
        )
    })?;

    let mut cmd = Command::new(&bin);
    cmd.arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .env_clear();

    for key in ["PATH", "HOME", "CODEX_HOME", "USER", "TMPDIR", "LANG"] {
        if let Ok(val) = env::var(key) {
            cmd.env(key, val);
        }
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| RtcError::Auth(format!("failed to spawn {}: {e}", bin.display())))?;
    let mut stdin = child.stdin.take().ok_or_else(|| RtcError::Auth("missing child stdin".into()))?;
    let stdout = child.stdout.take().ok_or_else(|| RtcError::Auth("missing child stdout".into()))?;
    let mut lines = BufReader::new(stdout).lines();

    let budget = Duration::from_secs(5);
    let res = tokio::time::timeout(budget, async {
        send_rpc(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "clientInfo": { "name": "bungee", "version": env!("CARGO_PKG_VERSION") },
                    "capabilities": {}
                }
            }),
        )
        .await?;
        let _ = read_rpc_response(&mut lines, 1).await?;

        send_rpc(&mut stdin, &json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }))
            .await?;

        send_rpc(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "account/read",
                "params": { "refreshToken": false }
            }),
        )
        .await?;
        let acct_resp = read_rpc_response(&mut lines, 2).await?;
        let (mut tok, mut acct) = extract_rpc_creds(&acct_resp);

        if tok.is_none() {
            send_rpc(
                &mut stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "getAuthStatus",
                    "params": { "includeToken": true, "refreshToken": false }
                }),
            )
            .await?;
            if let Ok(status_resp) = read_rpc_response(&mut lines, 3).await {
                let (t2, a2) = extract_rpc_creds(&status_resp);
                if tok.is_none() {
                    tok = t2;
                }
                if acct.is_none() {
                    acct = a2;
                }
            }
        }

        let Some(raw_tok) = tok else {
            return Err(RtcError::Auth(
                "codex app-server did not return an OAuth access token (run `codex login`)".into(),
            ));
        };
        let secrets = [raw_tok.as_str()];
        let account_id = acct
            .as_deref()
            .and_then(|c| sanitize_account_id(c, &secrets))
            .or_else(|| extract_claim_account_id(&raw_tok, &secrets));
        let user_id = extract_claim_user_id(&raw_tok);
        let freshness =
            classify_jwt_freshness(&raw_tok, now_unix_secs(), DEFAULT_EXPIRY_LEEWAY_SECS);
        Ok(Credentials {
            access_token: SecretString::new(raw_tok),
            account_id,
            user_id,
            source: CredentialSource::CodexAppServer,
            freshness,
        })
    })
    .await;

    let _ = child.kill().await;
    res.map_err(|_| RtcError::Auth("codex app-server timed out after 5s".into()))?
}

async fn send_rpc(stdin: &mut tokio::process::ChildStdin, v: &Value) -> Result<(), RtcError> {
    let mut line = serde_json::to_string(v).map_err(|e| RtcError::Auth(e.to_string()))?;
    line.push('\n');
    stdin.write_all(line.as_bytes()).await?;
    stdin.flush().await?;
    Ok(())
}

async fn read_rpc_response(
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    want_id: u64,
) -> Result<Value, RtcError> {
    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if v.get("id").and_then(Value::as_u64) == Some(want_id) {
            return Ok(v.get("result").cloned().unwrap_or(Value::Null));
        }
    }
    Err(RtcError::Auth("codex app-server closed stdout before responding".into()))
}

fn extract_rpc_creds(v: &Value) -> (Option<String>, Option<String>) {
    let tok_ptrs = [
        "/tokens/access_token",
        "/tokens/accessToken",
        "/accessToken",
        "/access_token",
        "/account/accessToken",
        "/account/access_token",
    ];
    let acct_ptrs = [
        "/tokens/account_id",
        "/tokens/accountId",
        "/accountId",
        "/account_id",
        "/chatgptAccountId",
        "/account/accountId",
        "/account/account_id",
        "/account/chatgptAccountId",
        "/workspaceRouting/chatgptAccountId",
    ];
    let tok = tok_ptrs
        .iter()
        .find_map(|p| v.pointer(p).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()))
        .map(String::from);
    let acct = acct_ptrs
        .iter()
        .find_map(|p| v.pointer(p).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()))
        .map(String::from);
    (tok, acct)
}

pub async fn run_codex_login() -> Result<(), RtcError> {
    let bin = discover_codex_binary()
        .ok_or_else(|| RtcError::Auth("`codex` binary not found; install Codex CLI first".into()))?;
    let status = Command::new(&bin)
        .arg("login")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .await?;
    if !status.success() {
        return Err(RtcError::Auth(format!("`codex login` exited with {status}")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_jwt(payload: Value) -> String {
        let h = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
        let p = URL_SAFE_NO_PAD.encode(payload.to_string());
        let s = URL_SAFE_NO_PAD.encode("signature");
        format!("{h}.{p}.{s}")
    }

    #[test]
    fn classifies_jwt_freshness_without_signature_verification() {
        let now = 1_800_000_000;
        let valid = fake_jwt(json!({ "exp": now + 900 }));
        let near = fake_jwt(json!({ "exp": now + 120 }));
        let expired = fake_jwt(json!({ "exp": now - 5 }));
        let missing = fake_jwt(json!({ "sub": "u1" }));

        assert_eq!(
            classify_jwt_freshness(&valid, now, 300),
            JwtFreshness::Valid { seconds_remaining: 900 }
        );
        assert_eq!(
            classify_jwt_freshness(&near, now, 300),
            JwtFreshness::NearExpiry { seconds_remaining: 120 }
        );
        assert_eq!(
            classify_jwt_freshness(&expired, now, 300),
            JwtFreshness::Expired { seconds_remaining: -5 }
        );
        assert_eq!(classify_jwt_freshness(&missing, now, 300), JwtFreshness::MissingExpiry);
        assert_eq!(classify_jwt_freshness("opaque_token", now, 300), JwtFreshness::NonJwt);
    }

    #[test]
    fn parses_auth_json_and_rejects_apikey_mode() {
        let dir = std::env::temp_dir().join(format!("bungee-auth-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let apikey_file = dir.join("apikey.json");
        std::fs::write(&apikey_file, r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-123"}"#)
            .unwrap();
        assert!(parse_auth_json(&apikey_file).is_err());

        let tok = fake_jwt(json!({
            "exp": now_unix_secs() + 3600,
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_ok_1",
                "chatgpt_user_id": "user_42"
            }
        }));
        let ok_file = dir.join("ok.json");
        std::fs::write(
            &ok_file,
            json!({
                "auth_mode": "chatgpt",
                "tokens": { "access_token": tok, "extra_unknown_field": true }
            })
            .to_string(),
        )
        .unwrap();
        let creds = parse_auth_json(&ok_file).unwrap();
        assert_eq!(creds.account_id.as_deref(), Some("acct_ok_1"));
        assert_eq!(creds.user_id.as_deref(), Some("user_42"));
        assert!(!format!("{creds:?}").contains(creds.access_token.expose()));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
