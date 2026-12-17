//! Decoupled session runner: executes `computer.commands` batches while video frames
//! continue streaming concurrently, enforces freshness per command, deduplicates `command_id`s,
//! handles safety/user-takeover cancellation with reverse release, and writes `0o600` JSONL traces.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bungee_capture::mailbox::{FreshnessGate, LatestFrameMailbox};
use bungee_input::executor::InputExecutor;
#[cfg(target_os = "macos")]
use bungee_input::macos::TakeoverReason;
use bungee_protocol::coords::CoordMapper;
use bungee_protocol::redact::redact_str;
use bungee_protocol::trace::{TraceDir, TraceRecord};
use bungee_protocol::wire::{
    parse_server_event, serialize_client_event, ClientEvent, CommandKind, CommandOp,
    CommandWireResult, ServerEvent, SessionLimit,
};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::peer::PeerHandle;
use crate::RtcError;

const STARTUP_GATE_TIMEOUT: Duration = Duration::from_secs(15);
/// Wait this long after `session.created` before sending the task, so the first video frames
/// reach the server before the model starts looking.
const PROMPT_DELAY: Duration = Duration::from_millis(700);
/// End the session when the model has been quiet this long after its last command.
#[cfg(not(test))]
const IDLE_AFTER_ACTIVITY: Duration = Duration::from_secs(8);
#[cfg(test)]
const IDLE_AFTER_ACTIVITY: Duration = Duration::from_millis(300);
const MAX_STREAMING_STREAK: usize = 256;

/// Idle window, overridable with `BUNGEE_IDLE_SECS` (1..=600) for diagnosis.
fn idle_after_activity() -> Duration {
    std::env::var("BUNGEE_IDLE_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|n| (1..=600).contains(n))
        .map(Duration::from_secs)
        .unwrap_or(IDLE_AFTER_ACTIVITY)
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CommandStats {
    pub ready: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub skipped: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct VideoStats {
    pub frames_sent: u64,
    pub frames_dropped: u64,
    pub last_frame_age_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionSummary {
    /// `completed`, `incomplete` (idle without a confirmed finish), `interrupted` (SIGINT) or `failed`.
    pub status: String,
    pub exit_reason: String,
    /// Human-readable failure reason; set when `status == "failed"`.
    pub error: Option<String>,
    pub session_id: Option<String>,
    pub reply_text: Vec<String>,
    pub labels: Vec<String>,
    pub commands: CommandStats,
    pub video: VideoStats,
    pub duration_ms: u64,
    pub final_screenshot: Option<String>,
    pub trace_path: Option<String>,
}

pub struct SessionRunConfig {
    pub limit: SessionLimit,
    pub mapper: CoordMapper,
    pub fps: f64,
    pub trace_path: Option<PathBuf>,
    pub redact_secrets: Vec<String>,
    /// Task text sent as `input.text.append` over the DataChannel after `session.created`.
    pub prompt: Option<String>,
}

struct TraceWriter {
    file: File,
    start: Instant,
    secrets: Vec<String>,
}

impl TraceWriter {
    fn open(path: &PathBuf, start: Instant, secrets: Vec<String>) -> Result<Self, RtcError> {
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        Ok(Self { file, start, secrets })
    }

    fn write(&mut self, dir: TraceDir, payload: Value) {
        let rec = TraceRecord {
            ts_ms: self.start.elapsed().as_millis() as u64,
            dir,
            payload,
        };
        if let Ok(mut line) = serde_json::to_string(&rec) {
            let refs: Vec<&str> = self.secrets.iter().map(String::as_str).collect();
            if !refs.is_empty() {
                line = redact_str(&line, &refs);
            }
            let _ = writeln!(self.file, "{line}");
        }
    }
}

/// Shared limit helper used uniformly across all event loops (eliminates ambiguous `Option<Duration>`).
pub async fn wait_limit(deadline: Option<Instant>) {
    match deadline {
        Some(dl) => tokio::time::sleep(dl.saturating_duration_since(Instant::now())).await,
        None => std::future::pending::<()>().await,
    }
}

pub async fn run_session(
    peer: PeerHandle,
    mailbox: LatestFrameMailbox,
    executor: Arc<InputExecutor>,
    cfg: SessionRunConfig,
    fatal_capture_rx: watch::Receiver<Option<String>>,
    #[cfg(target_os = "macos")] takeover_rx: Option<watch::Receiver<Option<TakeoverReason>>>,
) -> Result<SessionSummary, RtcError> {
    let (summary, err) = run_session_detailed(
        peer,
        mailbox,
        executor,
        cfg,
        fatal_capture_rx,
        #[cfg(target_os = "macos")]
        takeover_rx,
    )
    .await?;
    match err {
        Some(e) => Err(e),
        None => Ok(summary),
    }
}

/// Like [`run_session`], but a failed session still returns its summary (command counts, video
/// stats, labels, trace path) next to the error so callers can keep the aggregates in `--json`.
pub async fn run_session_detailed(
    mut peer: PeerHandle,
    mailbox: LatestFrameMailbox,
    executor: Arc<InputExecutor>,
    cfg: SessionRunConfig,
    mut fatal_capture_rx: watch::Receiver<Option<String>>,
    #[cfg(target_os = "macos")] mut takeover_rx: Option<watch::Receiver<Option<TakeoverReason>>>,
) -> Result<(SessionSummary, Option<RtcError>), RtcError> {
    let start = Instant::now();
    let deadline = cfg.limit.deadline_from(start);
    let freshness = FreshnessGate::new(cfg.fps, mailbox.last_delivered_rx());

    let mut trace = match &cfg.trace_path {
        Some(p) => Some(TraceWriter::open(p, start, cfg.redact_secrets.clone())?),
        None => None,
    };

    let mut session_id: Option<String> = None;
    let mut ready = false;
    let mut seen_commands: HashSet<String> = HashSet::new();
    let mut streaming_streak = 0usize;
    let mut stats = CommandStats::default();
    let mut reply_text: Vec<String> = Vec::new();
    let mut labels: Vec<String> = Vec::new();
    let mut exit_reason = String::new();
    let mut terminal_err: Option<RtcError> = None;

    let startup_deadline = tokio::time::Instant::now() + STARTUP_GATE_TIMEOUT;
    let mut prompt_pending = cfg.prompt.clone().filter(|p| !p.trim().is_empty());
    let mut prompt_at: Option<tokio::time::Instant> = None;
    let mut last_activity: Option<tokio::time::Instant> = None;

    loop {
        let takeover_fut = async {
            #[cfg(target_os = "macos")]
            if let Some(rx) = &mut takeover_rx {
                loop {
                    if let Some(r) = *rx.borrow() {
                        return r;
                    }
                    if rx.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            }
            std::future::pending().await
        };

        let capture_fatal_fut = async {
            loop {
                if let Some(msg) = fatal_capture_rx.borrow().clone() {
                    return msg;
                }
                if fatal_capture_rx.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        };

        let startup_fut = async {
            if ready {
                std::future::pending::<()>().await
            } else {
                tokio::time::sleep_until(startup_deadline).await
            }
        };

        let prompt_fut = async {
            match (prompt_at, prompt_pending.is_some()) {
                (Some(at), true) => tokio::time::sleep_until(at).await,
                _ => std::future::pending::<()>().await,
            }
        };
        let idle_window = idle_after_activity();
        let idle_fut = async {
            match last_activity {
                Some(t) => tokio::time::sleep_until(t + idle_window).await,
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            biased;
            _ = tokio::signal::ctrl_c() => {
                exit_reason = "sigint".into();
                break;
            }
            _ = prompt_fut => {
                if let Some(text) = prompt_pending.take() {
                    let ev = ClientEvent::input_text(text);
                    let raw_out = serialize_client_event(&ev)
                        .map_err(|e| RtcError::Protocol(e.to_string()))?;
                    if let Some(t) = &mut trace {
                        if let Ok(v) = serde_json::from_str::<Value>(&raw_out) {
                            t.write(TraceDir::Out, v);
                        }
                    }
                    if let Err(e) = peer.send_text(raw_out).await {
                        let _ = executor.release_all().await;
                        exit_reason = "send_failed".into();
                        terminal_err = Some(e);
                        break;
                    }
                }
                continue;
            }
            _ = idle_fut => {
                exit_reason = "idle".into();
                break;
            }
            Some(diag) = peer.diag_rx.recv() => {
                if let Some(t) = &mut trace {
                    t.write(TraceDir::Local, diag);
                }
                continue;
            }
            reason = takeover_fut => {
                let _ = executor.release_all().await;
                #[cfg(target_os = "macos")]
                let label = format!("{reason:?}");
                #[cfg(not(target_os = "macos"))]
                let label = "takeover".to_string();
                exit_reason = "user_takeover".into();
                terminal_err = Some(RtcError::UserTakeover(label));
                break;
            }
            fatal_msg = capture_fatal_fut => {
                let _ = executor.release_all().await;
                exit_reason = "capture_failed".into();
                terminal_err = Some(RtcError::FrameStall);
                if let Some(t) = &mut trace {
                    t.write(TraceDir::Failure, json!({ "message": fatal_msg }));
                }
                break;
            }
            _ = wait_limit(deadline) => {
                let _ = executor.release_all().await;
                exit_reason = "timeout".into();
                terminal_err = Some(RtcError::Timeout);
                break;
            }
            _ = startup_fut => {
                exit_reason = "startup_timeout".into();
                terminal_err = Some(RtcError::Timeout);
                break;
            }
            maybe_raw = peer.dc_rx.recv() => {
                let Some(raw) = maybe_raw else {
                    // The server never sent session.closed or a hangup: not a normal completion.
                    let _ = executor.release_all().await;
                    exit_reason = "datachannel_closed".into();
                    terminal_err = Some(RtcError::Transport(
                        "datachannel closed before the session finished".into(),
                    ));
                    break;
                };
                if let Some(t) = &mut trace {
                    if let Ok(v) = serde_json::from_slice::<Value>(&raw) {
                        t.write(TraceDir::In, v);
                    }
                }
                let ev = match parse_server_event(&raw) {
                    Ok(ev) => ev,
                    Err(e) => {
                        let _ = executor.release_all().await;
                        exit_reason = "protocol_error".into();
                        terminal_err = Some(RtcError::Protocol(e.to_string()));
                        break;
                    }
                };

                match ev {
                    ServerEvent::SessionCreated { session } => {
                        ready = true;
                        session_id = session.map(|s| s.id);
                        if prompt_at.is_none() {
                            prompt_at = Some(tokio::time::Instant::now() + PROMPT_DELAY);
                        }
                    }
                    ServerEvent::SessionClosed { reason, message } => {
                        let _ = executor.release_all().await;
                        let is_err = ServerEvent::is_error_close_reason(reason.as_deref());
                        exit_reason = reason.unwrap_or_else(|| "server_closed".into());
                        if is_err {
                            terminal_err = Some(RtcError::Protocol(
                                message.unwrap_or_else(|| format!("session closed: {exit_reason}")),
                            ));
                        }
                        break;
                    }
                    ServerEvent::Error { code, message } => {
                        let _ = executor.release_all().await;
                        let detail = format!(
                            "{}: {}",
                            code.unwrap_or_else(|| "error".into()),
                            message.unwrap_or_default()
                        );
                        exit_reason = "server_error".into();
                        terminal_err = Some(RtcError::Protocol(detail));
                        break;
                    }
                    ServerEvent::SafetyFinished { outcome, blocked, explanation, .. } => {
                        if ServerEvent::is_safety_disallowed(outcome, blocked) {
                            let _ = executor.release_all().await;
                            let msg = explanation.unwrap_or_else(|| format!("{outcome:?}"));
                            exit_reason = "safety_blocked".into();
                            terminal_err = Some(RtcError::SafetyBlocked(msg));
                            break;
                        }
                    }
                    ServerEvent::LabelUpdated { title, text, label } => {
                        let picked = [title, text, label]
                            .into_iter()
                            .flatten()
                            .find(|s| !s.trim().is_empty());
                        if let Some(l) = picked {
                            labels.push(l);
                        }
                    }
                    ServerEvent::ComputerCommands { updates, .. } => {
                        if !ready {
                            let _ = executor.release_all().await;
                            exit_reason = "protocol_error".into();
                            terminal_err = Some(RtcError::Protocol(
                                "received computer.commands before session.created".into(),
                            ));
                            break;
                        }

                        let mut batch_results: Vec<CommandWireResult> = Vec::new();
                        let mut batch_had_ready = false;
                        let mut should_hangup = false;
                        let mut batch_aborted = false;
                        let mut held_modifiers: Vec<String> = Vec::new();

                        for upd in updates {
                            match upd.op {
                                CommandOp::Begin | CommandOp::Delta => continue,
                                CommandOp::Cancelled => {
                                    let _ = executor.release_all().await;
                                    continue;
                                }
                                CommandOp::Other => continue,
                                CommandOp::Ready => {}
                            }
                            batch_had_ready = true;
                            if upd.command_id.trim().is_empty() {
                                continue;
                            }
                            if !seen_commands.insert(upd.command_id.clone()) {
                                continue;
                            }
                            stats.ready += 1;

                            let Some(cmd) = upd.command else {
                                stats.failed += 1;
                                batch_results.push(CommandWireResult::new(
                                    upd.command_id,
                                    start,
                                    false,
                                ));
                                continue;
                            };

                            let kind = cmd.parsed_kind();

                            // Capture assistant reply text from `computer.ink` (`tool == "text1"`).
                            if matches!(kind, CommandKind::Ink) {
                                if cmd.tool.as_deref() == Some("text1") {
                                    if let Some(txt) = cmd.text.as_deref().filter(|s| !s.is_empty()) {
                                        reply_text.push(txt.to_string());
                                    }
                                    stats.succeeded += 1;
                                    batch_results.push(CommandWireResult::new(
                                        upd.command_id,
                                        start,
                                        true,
                                    ));
                                    continue;
                                }
                                stats.failed += 1;
                                if let Some(t) = &mut trace {
                                    t.write(
                                        TraceDir::Failure,
                                        json!({ "command_id": upd.command_id, "message": "overlay ink drawing is not enabled" }),
                                    );
                                }
                                batch_results.push(CommandWireResult::new(
                                    upd.command_id,
                                    start,
                                    false,
                                ));
                                continue;
                            }

                            // Overlay drawing: nothing is drawn, but any text is the model's commentary.
                            if matches!(kind, CommandKind::Draw) {
                                if let Some(txt) = cmd.text.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                                    labels.push(txt.to_string());
                                }
                                stats.succeeded += 1;
                                batch_results.push(CommandWireResult::new(upd.command_id, start, true));
                                continue;
                            }

                            // Per-command freshness check (exempts release/hangup/stop/confirm.cancel).
                            if let Err(stale_msg) = freshness.check(&kind) {
                                stats.failed += 1;
                                if let Some(t) = &mut trace {
                                    t.write(
                                        TraceDir::Failure,
                                        json!({ "command_id": upd.command_id, "message": stale_msg }),
                                    );
                                }
                                batch_results.push(CommandWireResult::new(
                                    upd.command_id,
                                    start,
                                    false,
                                ));
                                continue;
                            }

                            // Handle cancellable sleep/wait directly without blocking the video pump.
                            if matches!(kind, CommandKind::Sleep | CommandKind::Wait) {
                                let default_ms =
                                    if matches!(kind, CommandKind::Sleep) { 100 } else { 250 };
                                let dur = cmd.sleep_duration(default_ms);
                                let sleep_takeover = async {
                                    #[cfg(target_os = "macos")]
                                    if let Some(rx) = &mut takeover_rx {
                                        loop {
                                            if let Some(r) = *rx.borrow() {
                                                return r;
                                            }
                                            if rx.changed().await.is_err() {
                                                std::future::pending::<()>().await;
                                            }
                                        }
                                    }
                                    std::future::pending().await
                                };
                                let sleep_capture_fatal = async {
                                    loop {
                                        if let Some(msg) = fatal_capture_rx.borrow().clone() {
                                            return msg;
                                        }
                                        if fatal_capture_rx.changed().await.is_err() {
                                            std::future::pending::<()>().await;
                                        }
                                    }
                                };
                                tokio::select! {
                                    biased;
                                    _ = tokio::signal::ctrl_c() => {
                                        let _ = executor.release_all().await;
                                        exit_reason = "sigint".into();
                                        batch_aborted = true;
                                        break;
                                    }
                                    reason = sleep_takeover => {
                                        let _ = executor.release_all().await;
                                        #[cfg(target_os = "macos")]
                                        let label = format!("{reason:?}");
                                        #[cfg(not(target_os = "macos"))]
                                        let label = "takeover".to_string();
                                        exit_reason = "user_takeover".into();
                                        terminal_err = Some(RtcError::UserTakeover(label));
                                        batch_aborted = true;
                                        break;
                                    }
                                    fatal_msg = sleep_capture_fatal => {
                                        let _ = executor.release_all().await;
                                        exit_reason = "capture_failed".into();
                                        terminal_err = Some(RtcError::FrameStall);
                                        if let Some(t) = &mut trace {
                                            t.write(TraceDir::Failure, json!({ "message": fatal_msg }));
                                        }
                                        batch_aborted = true;
                                        break;
                                    }
                                    _ = wait_limit(deadline) => {
                                        let _ = executor.release_all().await;
                                        exit_reason = "timeout".into();
                                        terminal_err = Some(RtcError::Timeout);
                                        batch_aborted = true;
                                        break;
                                    }
                                    _ = tokio::time::sleep(dur) => {
                                        stats.succeeded += 1;
                                        batch_results.push(CommandWireResult::new(
                                            upd.command_id,
                                            start,
                                            true,
                                        ));
                                    }
                                }
                                continue;
                            }

                            let cancel_flag = Arc::new(AtomicBool::new(false));
                            match executor.execute(cmd, cfg.mapper, cancel_flag).await {
                                Ok(outcome) => {
                                    held_modifiers = outcome.held_modifiers;
                                    stats.succeeded += 1;
                                    batch_results.push(CommandWireResult::new(
                                        upd.command_id,
                                        start,
                                        true,
                                    ));
                                    if kind.is_terminal() {
                                        should_hangup = true;
                                    }
                                }
                                Err(err) => {
                                    stats.failed += 1;
                                    if let Some(t) = &mut trace {
                                        t.write(
                                            TraceDir::Failure,
                                            json!({
                                                "command_id": upd.command_id,
                                                "message": err.to_string(),
                                            }),
                                        );
                                    }
                                    batch_results.push(CommandWireResult::new(
                                        upd.command_id,
                                        start,
                                        false,
                                    ));
                                }
                            }
                        }

                        if batch_aborted {
                            break;
                        }

                        if batch_had_ready {
                            streaming_streak = 0;
                        } else {
                            streaming_streak += 1;
                            if streaming_streak > MAX_STREAMING_STREAK {
                                let _ = executor.release_all().await;
                                exit_reason = "streaming_overload".into();
                                terminal_err = Some(RtcError::Protocol(
                                    "exceeded 256 consecutive non-ready streaming batches".into(),
                                ));
                                break;
                            }
                        }

                        if let Some(ev_out) =
                            ClientEvent::command_results(batch_results, held_modifiers)
                        {
                            let raw_out = serialize_client_event(&ev_out)
                                .map_err(|e| RtcError::Protocol(e.to_string()))?;
                            if let Some(t) = &mut trace {
                                if let Ok(v) = serde_json::from_str::<Value>(&raw_out) {
                                    t.write(TraceDir::Out, v);
                                }
                            }
                            if let Err(e) = peer.send_text(raw_out).await {
                                let _ = executor.release_all().await;
                                exit_reason = "send_failed".into();
                                terminal_err = Some(e);
                                break;
                            }
                        }

                        // Idle is measured from the end of batch handling so time spent inside
                        // `sleep`/`wait` commands is not counted as model silence.
                        last_activity = Some(tokio::time::Instant::now());

                        if should_hangup {
                            let _ = executor.release_all().await;
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            exit_reason = "model_hangup".into();
                            break;
                        }
                    }
                    ServerEvent::InputAccepted { .. }
                    | ServerEvent::SafetyStarted { .. }
                    | ServerEvent::TelemetryFrame { .. }
                    | ServerEvent::Unknown => {}
                }
            }
        }
    }

    // Fixed teardown order: release input -> close WebRTC peer -> finalize trace.
    let _ = executor.release_all().await;
    peer.close().await;

    let exit_reason = if exit_reason.is_empty() { "completed".into() } else { exit_reason };
    let vc = mailbox.counters();
    // A successful terminal command must not hide earlier failed inputs.
    if terminal_err.is_none() && exit_reason != "sigint" && stats.failed != 0 {
        terminal_err = Some(RtcError::CommandsFailed(format!(
            "{} of {} commands failed", stats.failed, stats.ready
        )));
    }
    let status = if terminal_err.is_some() {
        "failed"
    } else if exit_reason == "sigint" {
        "interrupted"
    } else if exit_reason == "idle" {
        // Commentary or a partial reply is not a completion signal.
        "incomplete"
    } else {
        "completed"
    };
    let summary = SessionSummary {
        status: status.into(),
        error: terminal_err.as_ref().map(|e| e.to_string()),
        exit_reason: exit_reason.clone(),
        session_id,
        reply_text,
        labels,
        commands: stats,
        video: VideoStats {
            frames_sent: vc.frames_sent,
            frames_dropped: vc.frames_dropped,
            last_frame_age_ms: mailbox.last_frame_age_ms(),
        },
        duration_ms: start.elapsed().as_millis() as u64,
        final_screenshot: None,
        trace_path: cfg.trace_path.map(|p| p.display().to_string()),
    };

    if let Some(t) = &mut trace {
        t.write(
            TraceDir::End,
            json!({
                "reason": exit_reason,
                "frames_sent": summary.video.frames_sent,
                "frames_dropped": summary.video.frames_dropped,
                "last_frame_age_ms": summary.video.last_frame_age_ms,
                "commands_ready": summary.commands.ready,
                "commands_succeeded": summary.commands.succeeded,
                "commands_failed": summary.commands.failed,
            }),
        );
    }

    Ok((summary, terminal_err))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;
    use crate::peer::{LoopbackMockServer, PreparedOffer};
    use bungee_capture::videotoolbox::encode_synthetic_fiducial_sequence;
    use bungee_input::executor::InputMode;
    use bungee_input::Recorder;
    use bungee_protocol::coords::DisplayGeometry;
    use bungee_protocol::trace::verify_trace_str;

    fn test_mapper() -> CoordMapper {
        CoordMapper {
            display: DisplayGeometry {
                id: 1,
                origin_x: 0.0,
                origin_y: 0.0,
                logical_w: 3840.0,
                logical_h: 1080.0,
                scale_factor: 2.0,
            },
            region: None,
            stream_w: 320,
            stream_h: 180,
        }
    }

    /// Regression test proving video frames continue streaming over WebRTC RTP WHILE a
    /// `computer.sleep(450ms)` + `computer.click` + `computer.hangup` batch executes,
    /// AND proving the generated 0o600 JSONL trace passes all trace invariants.
    #[tokio::test]
    async fn frame_pump_never_stalls_during_command_batch_and_trace_verifies() {
        let mailbox = LatestFrameMailbox::new();
        let offer = PreparedOffer::create(true).await.unwrap();
        let greeting = r#"{"type":"session.created","session":{"id":"sess_e2e"}}"#.to_string();
        let server = LoopbackMockServer::start_for_offer(&offer.sdp, greeting).await.unwrap();
        let peer = offer.connect(&server.answer_sdp, mailbox.clone()).unwrap();

        let frames = encode_synthetic_fiducial_sequence(320, 180, 10.0, 2).unwrap();
        let mb_bg = mailbox.clone();
        let stop_feed = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_feed);
        let feeder = tokio::spawn(async move {
            let mut idx = 0usize;
            while !stop_bg.load(Ordering::Acquire) {
                let mut f = frames[idx % frames.len()].clone();
                f.timestamps = bungee_capture::FrameTimestamps::now();
                mb_bg.push(f);
                idx += 1;
                tokio::time::sleep(Duration::from_millis(70)).await;
            }
        });

        let srv_tx = server.server_tx.clone();
        let frames_counter = Arc::clone(&server.video_frames_rx);
        let script = tokio::spawn(async move {
            // Wait for initial frame delivery so freshness gate is green.
            for _ in 0..50 {
                if frames_counter.load(Ordering::SeqCst) >= 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            let before = frames_counter.load(Ordering::SeqCst);
            let batch = json!({
                "type": "computer.commands",
                "updates": [
                    { "command_id": "c_part", "op": "begin" },
                    { "command_id": "c_sleep", "op": "ready", "command": { "type": "computer.sleep", "ms": 400 } },
                    { "command_id": "c_click", "op": "ready", "command": { "type": "computer.click", "x": 160, "y": 90 } },
                    { "command_id": "c_click", "op": "ready", "command": { "type": "computer.click", "x": 160, "y": 90 } },
                    { "command_id": "c_ink", "op": "ready", "command": { "type": "computer.ink", "tool": "text1", "text": "Done!" } },
                    { "command_id": "c_end", "op": "ready", "command": { "type": "computer.hangup" } }
                ]
            })
            .to_string();
            let _ = srv_tx.send(batch).await;
            before
        });

        let trace_path =
            std::env::temp_dir().join(format!("bungee-e2e-{}.jsonl", uuid::Uuid::new_v4()));
        let exec = Arc::new(InputExecutor::new(InputMode::Live, || Ok(Recorder::default())).unwrap());
        let (_fatal_tx, fatal_rx) = watch::channel(None);

        let summary = run_session(
            peer,
            mailbox.clone(),
            exec,
            SessionRunConfig {
                limit: SessionLimit::Bounded(Duration::from_secs(10)),
                mapper: test_mapper(),
                fps: 10.0,
                trace_path: Some(trace_path.clone()),
                redact_secrets: vec!["SECRET_TOKEN".into()],
                prompt: None,
            },
            fatal_rx,
            #[cfg(target_os = "macos")]
            None,
        )
        .await
        .unwrap();

        stop_feed.store(true, Ordering::Release);
        let _ = feeder.await;
        let frames_before_batch = script.await.unwrap();
        let frames_after_batch = server.video_frames_rx.load(Ordering::SeqCst);
        server.stop().await;

        assert_eq!(summary.exit_reason, "model_hangup");
        assert_eq!(summary.reply_text, vec!["Done!"]);
        // Duplicate `c_click` was deduplicated -> 4 unique ready commands executed!
        assert_eq!(summary.commands.ready, 4);
        assert_eq!(summary.commands.succeeded, 4);
        // Video kept pumping DURING the 400ms sleep + click batch!
        assert!(
            frames_after_batch > frames_before_batch,
            "expected video frames during batch: before={frames_before_batch}, after={frames_after_batch}"
        );

        let raw_trace = std::fs::read_to_string(&trace_path).unwrap();
        let report = verify_trace_str(&raw_trace).unwrap();
        assert_eq!(report.ready_commands, 4);
        assert_eq!(report.results_sent, 4);
        let _ = std::fs::remove_file(&trace_path);
    }

    /// Runs a session against the loopback server, sending `batch` once after `session.created`.
    /// Returns the session result and the time between sending the batch and the session end.
    async fn run_with_batch(
        batch: Value,
        feed_frames: bool,
    ) -> (Result<SessionSummary, RtcError>, Duration) {
        let mailbox = LatestFrameMailbox::new();
        let offer = PreparedOffer::create(true).await.unwrap();
        let greeting = r#"{"type":"session.created","session":{"id":"sess_t"}}"#.to_string();
        let server = LoopbackMockServer::start_for_offer(&offer.sdp, greeting).await.unwrap();
        let peer = offer.connect(&server.answer_sdp, mailbox.clone()).unwrap();

        let stop_feed = Arc::new(AtomicBool::new(false));
        let feeder = if feed_frames {
            let frames = encode_synthetic_fiducial_sequence(320, 180, 10.0, 2).unwrap();
            let mb_bg = mailbox.clone();
            let stop_bg = Arc::clone(&stop_feed);
            Some(tokio::spawn(async move {
                let mut idx = 0usize;
                while !stop_bg.load(Ordering::Acquire) {
                    let mut f = frames[idx % frames.len()].clone();
                    f.timestamps = bungee_capture::FrameTimestamps::now();
                    mb_bg.push(f);
                    idx += 1;
                    tokio::time::sleep(Duration::from_millis(70)).await;
                }
            }))
        } else {
            None
        };

        let srv_tx = server.server_tx.clone();
        let frames_counter = Arc::clone(&server.video_frames_rx);
        let script = tokio::spawn(async move {
            if feed_frames {
                for _ in 0..50 {
                    if frames_counter.load(Ordering::SeqCst) >= 1 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
            } else {
                tokio::time::sleep(Duration::from_millis(1200)).await;
            }
            let sent_at = Instant::now();
            let _ = srv_tx.send(batch.to_string()).await;
            sent_at
        });

        let exec = Arc::new(InputExecutor::new(InputMode::Live, || Ok(Recorder::default())).unwrap());
        let (_fatal_tx, fatal_rx) = watch::channel(None);
        let res = run_session(
            peer,
            mailbox,
            exec,
            SessionRunConfig {
                limit: SessionLimit::Bounded(Duration::from_secs(15)),
                mapper: test_mapper(),
                fps: 10.0,
                trace_path: None,
                redact_secrets: vec![],
                prompt: None,
            },
            fatal_rx,
            #[cfg(target_os = "macos")]
            None,
        )
        .await;
        let elapsed = script.await.unwrap().elapsed();
        stop_feed.store(true, Ordering::Release);
        if let Some(f) = feeder {
            let _ = f.await;
        }
        server.stop().await;
        (res, elapsed)
    }

    /// Past observation: every command failed (stale/no frames), the model went quiet, and the
    /// run was reported as a successful "completed".
    #[tokio::test]
    async fn idle_after_only_failed_commands_is_a_failure() {
        let batch = json!({
            "type": "computer.commands",
            "updates": [
                { "command_id": "f1", "op": "ready", "command": { "type": "computer.click", "x": 10, "y": 10 } },
                { "command_id": "f2", "op": "ready", "command": { "type": "computer.click", "x": 20, "y": 20 } },
                { "command_id": "f3", "op": "ready", "command": { "type": "computer.click", "x": 30, "y": 30 } }
            ]
        });
        let (res, _) = run_with_batch(batch, false).await;
        let err = res.expect_err("all commands failed then idle must not be Ok/completed");
        assert!(matches!(err, RtcError::CommandsFailed(ref m) if m.contains("3 of 3")), "{err}");
    }

    #[tokio::test]
    async fn hangup_does_not_mask_failed_input() {
        let batch = json!({"type":"computer.commands", "updates":[
            {"command_id":"bad", "op":"ready", "command":{"type":"computer.click", "x":20, "y":20}},
            {"command_id":"end", "op":"ready", "command":{"type":"computer.hangup"}}
        ]});
        let (res, _) = run_with_batch(batch, false).await;
        assert!(matches!(res, Err(RtcError::CommandsFailed(_))));
    }

    /// Past observation: a long `sleep` was counted inside the idle window, so the session ended
    /// as "idle" right after the sleep instead of waiting for the model to speak again.
    #[tokio::test]
    async fn sleep_time_does_not_count_toward_idle() {
        let batch = json!({
            "type": "computer.commands",
            "updates": [
                { "command_id": "s1", "op": "ready", "command": { "type": "computer.sleep", "ms": 700 } },
                { "command_id": "s2", "op": "ready", "command": { "type": "computer.ink", "tool": "text1", "text": "ok" } }
            ]
        });
        let (res, elapsed) = run_with_batch(batch, true).await;
        let summary = res.unwrap();
        assert_eq!(summary.exit_reason, "idle");
        assert_eq!(summary.status, "incomplete");
        assert_eq!(summary.commands.succeeded, 2);
        // sleep (700ms) + a full idle window (300ms) must have elapsed.
        assert!(elapsed >= Duration::from_millis(950), "idle fired too early: {elapsed:?}");
    }

    #[tokio::test]
    async fn rejects_commands_before_session_created() {
        let mailbox = LatestFrameMailbox::new();
        let offer = PreparedOffer::create(true).await.unwrap();
        // Send computer.commands immediately WITHOUT session.created!
        let early_cmd = json!({
            "type": "computer.commands",
            "updates": [{ "command_id": "premature", "op": "ready", "command": { "type": "computer.hangup" } }]
        })
        .to_string();
        let server = LoopbackMockServer::start_for_offer(&offer.sdp, early_cmd).await.unwrap();
        let peer = offer.connect(&server.answer_sdp, mailbox.clone()).unwrap();

        let exec = Arc::new(InputExecutor::new(InputMode::Live, || Ok(Recorder::default())).unwrap());
        let (_fatal_tx, fatal_rx) = watch::channel(None);

        let err = run_session(
            peer,
            mailbox,
            exec,
            SessionRunConfig {
                limit: SessionLimit::Bounded(Duration::from_secs(5)),
                mapper: test_mapper(),
                fps: 10.0,
                trace_path: None,
                redact_secrets: vec![],
                prompt: None,
            },
            fatal_rx,
            #[cfg(target_os = "macos")]
            None,
        )
        .await
        .unwrap_err();
        server.stop().await;
        assert!(matches!(err, RtcError::Protocol(ref m) if m.contains("before session.created")));
    }

    #[tokio::test]
    async fn safety_blocked_cancels_and_exits_with_safety_error() {
        let mailbox = LatestFrameMailbox::new();
        let offer = PreparedOffer::create(true).await.unwrap();
        let greeting = r#"{"type":"session.created","session":{"id":"sess_safe"}}"#.to_string();
        let server = LoopbackMockServer::start_for_offer(&offer.sdp, greeting).await.unwrap();
        let peer = offer.connect(&server.answer_sdp, mailbox.clone()).unwrap();

        let tx = server.server_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let _ = tx
                .send(
                    json!({
                        "type": "computer.safety.finished",
                        "outcome": "blocked",
                        "explanation": "restricted action"
                    })
                    .to_string(),
                )
                .await;
        });

        let exec = Arc::new(InputExecutor::new(InputMode::Live, || Ok(Recorder::default())).unwrap());
        let (_fatal_tx, fatal_rx) = watch::channel(None);

        let err = run_session(
            peer,
            mailbox,
            exec,
            SessionRunConfig {
                limit: SessionLimit::Bounded(Duration::from_secs(5)),
                mapper: test_mapper(),
                fps: 10.0,
                trace_path: None,
                redact_secrets: vec![],
                prompt: None,
            },
            fatal_rx,
            #[cfg(target_os = "macos")]
            None,
        )
        .await
        .unwrap_err();
        server.stop().await;
        assert!(matches!(err, RtcError::SafetyBlocked(ref m) if m.contains("restricted")));
    }
}
