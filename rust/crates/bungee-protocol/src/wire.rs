//! Wire schemas for HTTP signaling and DataChannel JSON events.
//!
//! Enforces strict wire contracts:
//! - Outbound `computer.command.results` carries ONLY `{command_id, timestamp, status, code?}` +
//!   `held_modifiers`. Error strings stay strictly local.
//! - Inbound/outbound DataChannel messages are capped at 64 KiB.
//! - Session time limits use explicit `SessionLimit` rather than ambiguous `Option<Duration>`.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::ProtocolError;

pub const MAX_EVENT_BYTES: usize = 65_536;
pub const MAX_SESSION_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_OFFER_BYTES: usize = 10 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionLimit {
    Bounded(Duration),
    Unlimited,
}

impl SessionLimit {
    pub fn deadline_from(self, start: Instant) -> Option<Instant> {
        match self {
            SessionLimit::Bounded(d) => Some(start + d),
            SessionLimit::Unlimited => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Xlow,
    Low,
    Medium,
    High,
}

impl Default for ReasoningEffort {
    fn default() -> Self {
        Self::Low
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignalingRequest {
    pub session: SessionBootstrap,
    pub transport: TransportOffer,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionBootstrap {
    #[serde(rename = "type")]
    pub kind: String,
    pub computer: ComputerCapabilities,
    pub context: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<Vec<InputMessage>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComputerCapabilities {
    pub platform: String,
    pub command_extensions: Vec<String>,
    pub reasoning_effort: ReasoningEffort,
    pub timing: TimingCapabilities,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimingCapabilities {
    pub sleep_mode: String,
    pub client_monotonic: bool,
    pub client_action_freshness: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InputMessage {
    #[serde(rename = "type")]
    pub kind: String,
    pub role: String,
    pub content: Vec<InputContent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InputContent {
    #[serde(rename = "type")]
    pub kind: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransportOffer {
    #[serde(rename = "type")]
    pub kind: String,
    pub dcid: u16,
    pub sdp: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SignalingResponse {
    #[serde(default)]
    pub session: Option<SessionRef>,
    pub transport: TransportAnswer,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SessionRef {
    pub id: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TransportAnswer {
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    pub sdp: String,
}

impl SignalingRequest {
    pub fn build(
        sdp: String,
        context: String,
        reasoning_effort: ReasoningEffort,
        initial_prompt: Option<&str>,
    ) -> Result<Self, ProtocolError> {
        let input = initial_prompt
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|text| {
                vec![InputMessage {
                    kind: "message".into(),
                    role: "user".into(),
                    content: vec![InputContent { kind: "input_text".into(), text: text.into() }],
                }]
            });
        let req = SignalingRequest {
            session: SessionBootstrap {
                kind: "skydive".into(),
                computer: ComputerCapabilities {
                    platform: "macos".into(),
                    command_extensions: vec!["hangup".into()],
                    reasoning_effort,
                    timing: TimingCapabilities {
                        sleep_mode: "relative".into(),
                        client_monotonic: true,
                        client_action_freshness: true,
                    },
                },
                context,
                input,
            },
            transport: TransportOffer { kind: "webrtc".into(), dcid: 0, sdp },
        };

        let session_len =
            serde_json::to_vec(&req.session).map_err(|e| ProtocolError::Json(e.to_string()))?.len();
        if session_len > MAX_SESSION_BYTES {
            return Err(ProtocolError::PayloadTooLarge {
                size: session_len,
                cap: MAX_SESSION_BYTES,
            });
        }
        let total_len =
            serde_json::to_vec(&req).map_err(|e| ProtocolError::Json(e.to_string()))?.len();
        if total_len > MAX_OFFER_BYTES {
            return Err(ProtocolError::PayloadTooLarge { size: total_len, cap: MAX_OFFER_BYTES });
        }
        Ok(req)
    }
}

pub fn new_event_id() -> String {
    format!("evt_{}", Uuid::new_v4().simple())
}

/// Minimal wire result item. Intentionally omits error/output/timing fields so local
/// diagnostics can never leak onto the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandWireResult {
    pub command_id: String,
    pub timestamp: u64,
    pub status: WireResultStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WireResultStatus {
    Succeeded,
    Failed,
}

impl CommandWireResult {
    /// Constructs a minimal wire result. Notice there is no error-text parameter by design.
    pub fn new(command_id: impl Into<String>, session_start: Instant, succeeded: bool) -> Self {
        let timestamp = session_start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
        Self::with_timestamp(command_id, timestamp, succeeded)
    }

    pub fn with_timestamp(command_id: impl Into<String>, timestamp: u64, succeeded: bool) -> Self {
        CommandWireResult {
            command_id: command_id.into(),
            timestamp,
            status: if succeeded { WireResultStatus::Succeeded } else { WireResultStatus::Failed },
            code: if succeeded { None } else { Some("execution_failed") },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type")]
pub enum ClientEvent {
    #[serde(rename = "input.text.append")]
    InputTextAppend { event_id: String, text: String },
    #[serde(rename = "computer.command.results")]
    CommandResults {
        event_id: String,
        results: Vec<CommandWireResult>,
        held_modifiers: Vec<String>,
    },
    #[serde(rename = "annotations.clear")]
    AnnotationsClear { event_id: String },
    #[serde(rename = "audio_clear")]
    AudioClear { event_id: String },
}

impl ClientEvent {
    pub fn input_text(text: impl Into<String>) -> Self {
        ClientEvent::InputTextAppend { event_id: new_event_id(), text: text.into() }
    }

    /// Returns `None` if `results` is empty (never emit an empty batch ack).
    pub fn command_results(
        results: Vec<CommandWireResult>,
        held_modifiers: Vec<String>,
    ) -> Option<Self> {
        if results.is_empty() {
            return None;
        }
        Some(ClientEvent::CommandResults {
            event_id: new_event_id(),
            results,
            held_modifiers,
        })
    }
}

pub fn serialize_client_event(ev: &ClientEvent) -> Result<String, ProtocolError> {
    let raw = serde_json::to_string(ev).map_err(|e| ProtocolError::Json(e.to_string()))?;
    if raw.len() > MAX_EVENT_BYTES {
        return Err(ProtocolError::PayloadTooLarge { size: raw.len(), cap: MAX_EVENT_BYTES });
    }
    Ok(raw)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandOp {
    Begin,
    Delta,
    Ready,
    Cancelled,
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum AxisValue {
    Bare(f64),
    Object {
        #[serde(default)]
        absolute: Option<f64>,
        #[serde(default)]
        relative: Option<f64>,
    },
}

impl AxisValue {
    /// Resolves to `(value, is_relative)`.
    pub fn resolve(&self) -> Option<(f64, bool)> {
        match self {
            AxisValue::Bare(v) => Some((*v, false)),
            AxisValue::Object { absolute: Some(v), .. } => Some((*v, false)),
            AxisValue::Object { relative: Some(v), .. } => Some((*v, true)),
            AxisValue::Object { absolute: None, relative: None } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct PointArg {
    pub x: AxisValue,
    pub y: AxisValue,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandKind {
    Move,
    Click,
    Drag,
    Scroll,
    Press,
    Hold,
    Release,
    Hotkey,
    Text,
    Sleep,
    Wait,
    Stop,
    Hangup,
    Confirm,
    ConfirmCancel,
    Inspect,
    Ink,
    AnnotationsClear,
    /// Overlay drawing (`box`, `rect`, `line`, `fill`, `label`, `clear`). We draw nothing on
    /// screen but keep any `text` as the model's commentary and acknowledge success.
    Draw,
    Other(String),
}

impl CommandKind {
    pub fn parse(raw: &str) -> Self {
        let stripped = raw.strip_prefix("computer.").unwrap_or(raw);
        match stripped {
            "move" => Self::Move,
            "click" => Self::Click,
            "drag" => Self::Drag,
            "scroll" => Self::Scroll,
            "press" => Self::Press,
            "hold" => Self::Hold,
            "release" => Self::Release,
            "hotkey" => Self::Hotkey,
            "text" => Self::Text,
            "sleep" => Self::Sleep,
            "wait" => Self::Wait,
            "stop" => Self::Stop,
            "hangup" => Self::Hangup,
            "confirm" => Self::Confirm,
            "confirm.cancel" => Self::ConfirmCancel,
            "inspect" => Self::Inspect,
            "ink" => Self::Ink,
            "annotations.clear" => Self::AnnotationsClear,
            "box" | "rect" | "line" | "fill" | "label" | "clear" => Self::Draw,
            other => Self::Other(other.to_string()),
        }
    }

    /// Commands that must still run when screen capture is stale so held inputs or
    /// terminal requests are never stranded.
    pub fn is_freshness_exempt(&self) -> bool {
        // Sleep/Wait inject no input, so a stale frame cannot make them act on the wrong target.
        matches!(
            self,
            Self::Release
                | Self::Hangup
                | Self::Stop
                | Self::ConfirmCancel
                | Self::Sleep
                | Self::Wait
                | Self::Draw
        )
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Stop | Self::Hangup)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RawCommand {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub x: Option<AxisValue>,
    #[serde(default)]
    pub y: Option<AxisValue>,
    #[serde(default)]
    pub from: Option<PointArg>,
    #[serde(default)]
    pub to: Option<PointArg>,
    #[serde(default)]
    pub button: Option<String>,
    #[serde(default, alias = "clicks", deserialize_with = "lenient_u8")]
    pub count: Option<u8>,
    #[serde(default, alias = "delta_x")]
    pub dx: Option<f64>,
    #[serde(default, alias = "delta_y")]
    pub dy: Option<f64>,
    #[serde(default, alias = "character")]
    pub key: Option<String>,
    #[serde(default)]
    pub keys: Option<Vec<String>>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub ms: Option<f64>,
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default)]
    pub seconds: Option<f64>,
    #[serde(default)]
    pub title: Option<String>,
}

impl RawCommand {
    pub fn parsed_kind(&self) -> CommandKind {
        CommandKind::parse(&self.kind)
    }

    /// Extracts sleep/wait duration clamped to `0.0..=MAX_SLEEP_SECS` seconds. The server asks
    /// for real waits (observed `ms: 10000.0`); acknowledging early would mislead the model.
    /// The session deadline still bounds every sleep.
    pub fn sleep_duration(&self, default_ms: u64) -> Duration {
        let secs = if let Some(ms) = self.ms {
            ms / 1000.0
        } else if let Some(s) = self.seconds {
            s
        } else if let Some(d) = self.duration {
            d
        } else {
            (default_ms as f64) / 1000.0
        };
        let clamped = if secs.is_finite() { secs.clamp(0.0, MAX_SLEEP_SECS) } else { 0.1 };
        Duration::from_secs_f64(clamped)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CommandUpdate {
    #[serde(default, alias = "id")]
    pub command_id: String,
    pub op: CommandOp,
    #[serde(default)]
    pub command: Option<RawCommand>,
    #[serde(default, deserialize_with = "lenient_u64")]
    pub input_video_capture_ntp_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SafetyOutcome {
    Allowed,
    Blocked,
    Cancelled,
    Unavailable,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type")]
pub enum ServerEvent {
    #[serde(rename = "session.created")]
    SessionCreated {
        #[serde(default)]
        session: Option<SessionRef>,
    },
    #[serde(rename = "session.closed")]
    SessionClosed {
        #[serde(default)]
        reason: Option<String>,
        #[serde(default)]
        message: Option<String>,
    },
    #[serde(rename = "error")]
    Error {
        #[serde(default)]
        code: Option<String>,
        #[serde(default)]
        message: Option<String>,
    },
    #[serde(rename = "input.accepted")]
    InputAccepted {
        #[serde(default)]
        client_event_id: Option<String>,
        #[serde(default)]
        submission_id: Option<String>,
    },
    #[serde(rename = "computer.commands")]
    ComputerCommands {
        #[serde(default, deserialize_with = "lenient_u64")]
        batch_seq: Option<u64>,
        #[serde(default)]
        updates: Vec<CommandUpdate>,
    },
    #[serde(rename = "computer.label.updated")]
    LabelUpdated {
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        label: Option<String>,
    },
    #[serde(rename = "computer.safety.started")]
    SafetyStarted {
        #[serde(default)]
        check_id: Option<String>,
    },
    #[serde(rename = "computer.safety.finished")]
    SafetyFinished {
        #[serde(default)]
        check_id: Option<String>,
        #[serde(default)]
        outcome: Option<SafetyOutcome>,
        #[serde(default)]
        blocked: Option<bool>,
        #[serde(default)]
        explanation: Option<String>,
    },
    #[serde(rename = "telemetry.frame")]
    TelemetryFrame {
        #[serde(default, deserialize_with = "lenient_u64")]
        input_video_capture_ntp_ms: Option<u64>,
    },
    #[serde(other)]
    Unknown,
}

impl ServerEvent {
    /// Checks whether a `SafetyFinished` event disallows continuing execution.
    pub fn is_safety_disallowed(outcome: Option<SafetyOutcome>, blocked: Option<bool>) -> bool {
        if blocked == Some(true) {
            return true;
        }
        match outcome {
            Some(SafetyOutcome::Allowed) => false,
            Some(_) => true,
            None => false,
        }
    }

    pub fn is_error_close_reason(reason: Option<&str>) -> bool {
        matches!(reason, Some(r) if r == "protocol_error" || r.ends_with("_error"))
    }
}

pub fn parse_server_event(raw: &[u8]) -> Result<ServerEvent, ProtocolError> {
    if raw.len() > MAX_EVENT_BYTES {
        return Err(ProtocolError::PayloadTooLarge { size: raw.len(), cap: MAX_EVENT_BYTES });
    }
    // Check that it's a valid JSON object first.
    let val: Value =
        serde_json::from_slice(raw).map_err(|e| ProtocolError::Json(e.to_string()))?;
    serde_json::from_value(val).map_err(|e| ProtocolError::Json(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wire_result_contains_only_minimal_allowed_keys() {
        let ok = CommandWireResult::with_timestamp("cmd_1", 1024, true);
        let fail = CommandWireResult::with_timestamp("cmd_2", 2048, false);
        let ev = ClientEvent::command_results(vec![ok, fail], vec!["shift".into()]).unwrap();
        let mut parsed: Value = serde_json::from_str(&serialize_client_event(&ev).unwrap()).unwrap();

        let obj = parsed.as_object_mut().unwrap();
        let event_id = obj.remove("event_id").unwrap();
        assert!(event_id.as_str().unwrap().starts_with("evt_"));

        assert_eq!(
            parsed,
            json!({
                "type": "computer.command.results",
                "results": [
                    { "command_id": "cmd_1", "timestamp": 1024, "status": "succeeded" },
                    { "command_id": "cmd_2", "timestamp": 2048, "status": "failed", "code": "execution_failed" }
                ],
                "held_modifiers": ["shift"]
            })
        );
    }

    #[test]
    fn empty_results_returns_none() {
        assert!(ClientEvent::command_results(vec![], vec![]).is_none());
    }

    #[test]
    fn parses_prefixed_and_bare_command_kinds() {
        assert_eq!(CommandKind::parse("computer.click"), CommandKind::Click);
        assert_eq!(CommandKind::parse("click"), CommandKind::Click);
        assert_eq!(CommandKind::parse("computer.hangup"), CommandKind::Hangup);
        assert!(CommandKind::Release.is_freshness_exempt());
        assert!(!CommandKind::Click.is_freshness_exempt());
    }

    #[test]
    fn rejects_oversized_server_event_and_tolerates_unknown_type() {
        let huge = vec![b' '; MAX_EVENT_BYTES + 1];
        assert!(matches!(
            parse_server_event(&huge),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));
        let unk = parse_server_event(br#"{"type":"future.event","x":1}"#).unwrap();
        assert!(matches!(unk, ServerEvent::Unknown));
    }
}

/// Upper bound for a single `computer.sleep` / `computer.wait`.
pub const MAX_SLEEP_SECS: f64 = 10.0;

fn lenient_u8<'de, D>(de: D) -> Result<Option<u8>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v: Option<f64> = Option::deserialize(de)?;
    Ok(v.filter(|n| n.is_finite() && *n >= 0.0).map(|n| n.round().min(255.0) as u8))
}

/// The server encodes some integer fields as JSON floats (e.g. `10000.0`).
/// Accept any non-negative finite number and truncate to `u64`.
fn lenient_u64<'de, D>(de: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v: Option<f64> = Option::deserialize(de)?;
    Ok(v.filter(|n| n.is_finite() && *n >= 0.0).map(|n| n as u64))
}

#[cfg(test)]
mod float_wire_tests {
    use super::*;

    #[test]
    fn server_float_sleep_and_ntp_parse() {
        let raw = r#"{"batch_seq":1,"event_id":"e","type":"computer.commands","updates":[{"command":{"ms":10000.0,"type":"computer.sleep"},"command_id":"c1","input_video_capture_ntp_ms":4006378339538,"op":"ready"}]}"#;
        let ev: ServerEvent = serde_json::from_str(raw).expect("float ms must parse");
        match ev {
            ServerEvent::ComputerCommands { updates, .. } => {
                let cmd = updates[0].command.as_ref().unwrap();
                assert_eq!(cmd.ms, Some(10000.0));
                assert_eq!(updates[0].input_video_capture_ntp_ms, Some(4006378339538));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn float_click_count_parses_and_sleep_is_not_truncated_to_two_seconds() {
        let raw = r#"{"type":"computer.click","count":2.0}"#;
        let cmd: RawCommand = serde_json::from_str(raw).expect("float count must parse");
        assert_eq!(cmd.count, Some(2));
        let sleep: RawCommand = serde_json::from_str(r#"{"type":"computer.sleep","ms":10000.0}"#).unwrap();
        assert_eq!(sleep.sleep_duration(100), std::time::Duration::from_secs(10));
        assert!(CommandKind::Sleep.is_freshness_exempt());
        assert!(CommandKind::Wait.is_freshness_exempt());
    }
}
