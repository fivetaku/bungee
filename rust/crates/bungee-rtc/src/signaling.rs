//! Hardened HTTP signaling and account probe client:
//! - HTTPS globally; plain HTTP only for literal loopback (`localhost`, `127.0.0.1`, `::1`)
//!   with `.no_proxy()` and DNS loopback pinning
//! - `redirect(Policy::none())` so bearer tokens never leak across 3xx redirects
//! - Streaming error body cap at 64 KiB + recursive JSON redaction

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use bungee_protocol::redact::{redact_json_value, redact_str};
use bungee_protocol::wire::{SignalingRequest, SignalingResponse};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use reqwest::redirect::Policy;
use serde::Serialize;
use serde_json::Value;
use url::{Host, Url};

use crate::auth::Credentials;
use crate::RtcError;

pub const DEFAULT_SIGNALING_URL: &str = "https://chatgpt.com/realtime/sd";
pub const DEFAULT_BACKEND_URL: &str = "https://chatgpt.com";
pub const CLIENT_USER_AGENT: &str = "Skydive/1.0 (macOS) SkydiveEvents/1";
pub const CLIENT_VERSION_HEADER: &str = "26.1213.1002518";
pub const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const SIGNALING_TIMEOUT: Duration = Duration::from_secs(20);
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Serialize)]
pub struct ProbeSummary {
    pub primary_url: Option<String>,
    pub default_model: Option<String>,
    pub plan_type: Option<String>,
    pub rate_limit_reached: Option<bool>,
}

/// Validates and normalizes an endpoint URL. Allows `https://` anywhere; allows plain `http://`
/// strictly for literal `localhost`, `127.0.0.1`, or `[::1]` (rejecting `0.0.0.0`,
/// IPv4-mapped IPv6, embedded userinfo, and query/fragment on base URLs).
pub fn validate_endpoint_url(raw: &str) -> Result<(Url, bool), RtcError> {
    let normalized = raw
        .trim()
        .replace("https+skydive-v1://", "https://")
        .replace("http+skydive-v1://", "http://");
    let url = Url::parse(&normalized)
        .map_err(|e| RtcError::InvalidUrl(format!("invalid URL '{raw}': {e}")))?;

    if !url.username().is_empty() || url.password().is_some() {
        return Err(RtcError::InvalidUrl("embedded credentials are forbidden".into()));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(RtcError::InvalidUrl("query/fragment not allowed on endpoint URL".into()));
    }

    let is_loopback = match url.host() {
        Some(Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip == Ipv4Addr::LOCALHOST,
        Some(Host::Ipv6(ip)) => ip == Ipv6Addr::LOCALHOST,
        None => return Err(RtcError::InvalidUrl("URL missing host".into())),
    };

    match url.scheme() {
        "https" => Ok((url, is_loopback)),
        "http" if is_loopback => Ok((url, true)),
        "http" => Err(RtcError::InvalidUrl(
            "plain http:// is only allowed for literal loopback (localhost, 127.0.0.1, ::1)".into(),
        )),
        other => Err(RtcError::InvalidUrl(format!("unsupported scheme '{other}'"))),
    }
}

fn build_client(is_loopback: bool, timeout: Duration) -> Result<reqwest::Client, RtcError> {
    let mut builder = reqwest::Client::builder()
        .redirect(Policy::none())
        .timeout(timeout);
    if is_loopback {
        builder = builder.no_proxy().resolve_to_addrs(
            "localhost",
            &[
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
            ],
        );
    }
    builder.build().map_err(|e| RtcError::Signaling(format!("http client init failed: {e}")))
}

fn build_headers(creds: &Credentials, json_body: bool) -> Result<HeaderMap, RtcError> {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    if json_body {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    headers.insert(USER_AGENT, HeaderValue::from_static(CLIENT_USER_AGENT));
    headers.insert(
        HeaderName::from_static("oai-client-version"),
        HeaderValue::from_static(CLIENT_VERSION_HEADER),
    );

    let mut auth_val = HeaderValue::from_str(&format!("Bearer {}", creds.access_token.expose()))
        .map_err(|_| RtcError::Auth("invalid characters in access token".into()))?;
    auth_val.set_sensitive(true);
    headers.insert(AUTHORIZATION, auth_val);

    if let Some(acct) = creds.account_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(val) = HeaderValue::from_str(acct) {
            headers.insert(HeaderName::from_static("chatgpt-account-id"), val);
        }
    }
    Ok(headers)
}

async fn read_redacted_error_body(
    mut resp: reqwest::Response,
    secrets: &[&str],
) -> String {
    let mut buf = Vec::new();
    let mut truncated = false;
    while let Ok(Some(chunk)) = resp.chunk().await {
        let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(buf.len());
        if chunk.len() > remaining {
            buf.extend_from_slice(&chunk[..remaining]);
            truncated = true;
            break;
        }
        buf.extend_from_slice(&chunk);
    }
    if buf.is_empty() {
        return "(empty response body)".into();
    }
    if let Ok(mut json_val) = serde_json::from_slice::<Value>(&buf) {
        redact_json_value(&mut json_val, secrets);
        let mut s = json_val.to_string();
        if truncated {
            s.push_str("...(truncated)");
        }
        return s;
    }
    let text = String::from_utf8_lossy(&buf);
    let scrubbed = redact_str(&text, secrets);
    let clipped: String = scrubbed.chars().take(200).collect();
    if truncated || scrubbed.chars().count() > 200 {
        format!("{clipped}...(truncated)")
    } else {
        clipped
    }
}

/// Posts SDP offer + session bootstrap to signaling endpoint (single-shot, non-idempotent).
pub async fn exchange_offer(
    endpoint: &str,
    creds: &Credentials,
    req: &SignalingRequest,
) -> Result<SignalingResponse, RtcError> {
    let (url, is_loopback) = validate_endpoint_url(endpoint)?;
    let client = build_client(is_loopback, SIGNALING_TIMEOUT)?;
    let headers = build_headers(creds, true)?;
    let secrets: Vec<&str> = [Some(creds.access_token.expose()), creds.account_id.as_deref()]
        .into_iter()
        .flatten()
        .collect();

    // Diagnostic: replace only the `session` object (transport, incl. dcid, is kept).
    let body: serde_json::Value = match std::env::var("BUNGEE_DEBUG_SESSION_JSON") {
        Ok(raw) => {
            let session: serde_json::Value = serde_json::from_str(&raw)
                .map_err(|e| RtcError::Protocol(format!("BUNGEE_DEBUG_SESSION_JSON: {e}")))?;
            let transport = serde_json::to_value(&req.transport)
                .map_err(|e| RtcError::Protocol(e.to_string()))?;
            serde_json::json!({ "session": session, "transport": transport })
        }
        Err(_) => serde_json::to_value(req).map_err(|e| RtcError::Protocol(e.to_string()))?,
    };
    let resp = client
        .post(url)
        .headers(headers)
        .json(&body)
        .send()
        .await
        .map_err(|e| RtcError::Signaling(redact_str(&e.to_string(), &secrets)))?;

    let status = resp.status();
    if status.is_redirection() {
        return Err(RtcError::SignalingHttp {
            status: status.as_u16(),
            detail: "redirect blocked to protect bearer token".into(),
        });
    }
    if !status.is_success() {
        let detail = read_redacted_error_body(resp, &secrets).await;
        return Err(RtcError::SignalingHttp { status: status.as_u16(), detail });
    }

    let answer: SignalingResponse = resp
        .json()
        .await
        .map_err(|e| RtcError::Signaling(format!("invalid signaling answer json: {e}")))?;
    if answer.transport.sdp.trim().is_empty() {
        return Err(RtcError::Signaling("signaling answer contained empty SDP".into()));
    }
    Ok(answer)
}

/// Probes account readiness and plan/usage status against the backend endpoints.
pub async fn probe_account(
    backend_base: &str,
    creds: &Credentials,
) -> Result<ProbeSummary, RtcError> {
    let (base, is_loopback) = validate_endpoint_url(backend_base)?;
    let client = build_client(is_loopback, PROBE_TIMEOUT)?;
    let secrets: Vec<&str> = [Some(creds.access_token.expose()), creds.account_id.as_deref()]
        .into_iter()
        .flatten()
        .collect();

    let primary_endpoint = base
        .join("/backend-api/tbo/primary")
        .map_err(|e| RtcError::InvalidUrl(e.to_string()))?;
    let mut h1 = build_headers(creds, false)?;
    h1.insert(HeaderName::from_static("x-openai-product-sku"), HeaderValue::from_static("skydive"));
    let r1 = client
        .get(primary_endpoint)
        .headers(h1)
        .send()
        .await
        .map_err(|e| RtcError::Signaling(redact_str(&e.to_string(), &secrets)))?;
    if !r1.status().is_success() {
        let st = r1.status().as_u16();
        let detail = read_redacted_error_body(r1, &secrets).await;
        return Err(RtcError::SignalingHttp { status: st, detail });
    }
    let v1: Value = r1.json().await.unwrap_or(Value::Null);

    let usage_endpoint = base
        .join("/backend-api/wham/usage")
        .map_err(|e| RtcError::InvalidUrl(e.to_string()))?;
    let r2 = client
        .get(usage_endpoint)
        .headers(build_headers(creds, false)?)
        .send()
        .await
        .map_err(|e| RtcError::Signaling(redact_str(&e.to_string(), &secrets)))?;
    if !r2.status().is_success() {
        let st = r2.status().as_u16();
        let detail = read_redacted_error_body(r2, &secrets).await;
        return Err(RtcError::SignalingHttp { status: st, detail });
    }
    let v2: Value = r2.json().await.unwrap_or(Value::Null);

    Ok(ProbeSummary {
        primary_url: v1
            .get("url")
            .or_else(|| v1.get("signaling_url"))
            .or_else(|| v1.pointer("/engine/url"))
            .and_then(Value::as_str)
            .map(String::from),
        default_model: v1
            .get("default_model")
            .or_else(|| v1.get("model"))
            .and_then(Value::as_str)
            .map(String::from),
        plan_type: v2.get("plan_type").and_then(Value::as_str).map(String::from),
        rate_limit_reached: v2
            .pointer("/rate_limit/limit_reached")
            .or_else(|| v2.get("rate_limit_reached"))
            .and_then(Value::as_bool),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{CredentialSource, JwtFreshness};
    use bungee_protocol::redact::SecretString;
    use bungee_protocol::wire::ReasoningEffort;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn url_validator_blocks_non_loopback_http_and_0_0_0_0() {
        assert!(validate_endpoint_url("https://chatgpt.com/realtime/sd").is_ok());
        assert!(validate_endpoint_url("http://127.0.0.1:8080/realtime/sd").is_ok());
        assert!(validate_endpoint_url("http://localhost:8080/realtime/sd").is_ok());
        assert!(validate_endpoint_url("http://example.com/realtime/sd").is_err());
        assert!(validate_endpoint_url("http://0.0.0.0:8080/realtime/sd").is_err());
        assert!(validate_endpoint_url("https://user:pass@chatgpt.com/realtime/sd").is_err());
    }

    #[tokio::test]
    async fn blocks_redirect_and_redacts_oversized_error_body() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            // Request 1: 302 redirect trap
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/evil\r\nContent-Length: 0\r\n\r\n")
                .await;

            // Request 2: 401 with >64KiB body echoing secret
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = sock.read(&mut buf).await;
            let big = format!("Bearer SECRET_CANARY_999 {}", "x".repeat(80_000));
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\n\r\n{}",
                big.len(),
                big
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let creds = Credentials {
            access_token: SecretString::new("SECRET_CANARY_999"),
            account_id: Some("acct_test".into()),
            user_id: None,
            source: CredentialSource::Env,
            freshness: JwtFreshness::NonJwt,
        };
        let req =
            SignalingRequest::build("v=0\r\n".into(), "ctx".into(), ReasoningEffort::Low, None)
                .unwrap();
        let url = format!("http://127.0.0.1:{}/realtime/sd", addr.port());

        let err1 = exchange_offer(&url, &creds, &req).await.unwrap_err();
        assert!(matches!(err1, RtcError::SignalingHttp { status: 302, .. }));

        let err2 = exchange_offer(&url, &creds, &req).await.unwrap_err();
        let msg = err2.to_string();
        assert!(!msg.contains("SECRET_CANARY_999"));
        assert!(msg.contains("truncated"));

        srv.await.unwrap();
    }
}
