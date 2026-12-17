//! `bungee` CLI — macOS native realtime computer-use controller for AI coding agents.
//!
//! Stream separation:
//! - Structured result / requested output strictly on stdout
//! - Diagnostics and warnings strictly on stderr
//!
//! Exit codes:
//! - 0: completed cleanly
//! - 1: runtime / protocol / command failure
//! - 2: CLI argument or config validation error
//! - 3: preflight / permission / authentication error
//! - 4: session timeout or frame delivery stall
//! - 5: safety blocked or physical user takeover
//! - 6: incomplete session
//! - 130: interrupted by SIGINT

mod app;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use bungee_capture::mailbox::LatestFrameMailbox;
#[cfg(target_os = "macos")]
use bungee_capture::sck::{save_final_screenshot_png, SckCaptureConfig, SckCapturer};
use bungee_input::executor::{InputExecutor, InputMode};
#[cfg(target_os = "macos")]
use bungee_input::macos::{
    is_accessibility_trusted, is_screen_capture_trusted, is_screen_locked, list_displays,
    primary_display, CgSink, TakeoverMonitor,
};
use bungee_protocol::context::{build_session_context, compose_task_text};
use bungee_protocol::coords::{CoordMapper, DisplayGeometry, Region};
use bungee_protocol::trace::verify_trace_str;
use bungee_protocol::video::{compute_encoded_dimensions, validate_fps, DEFAULT_FPS};
use bungee_protocol::wire::{RawCommand, ReasoningEffort, SessionLimit, SignalingRequest};
use bungee_rtc::auth::{resolve_credentials, run_codex_login, JwtFreshness};
use bungee_rtc::peer::PreparedOffer;
use bungee_rtc::session::{run_session_detailed, SessionRunConfig, SessionSummary};
use bungee_rtc::signaling::{
    exchange_offer, probe_account, DEFAULT_BACKEND_URL, DEFAULT_SIGNALING_URL,
};
use bungee_rtc::RtcError;
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::watch;

const EXIT_OK: u8 = 0;
const EXIT_RUNTIME: u8 = 1;
const EXIT_CONFIG: u8 = 2;
const EXIT_PREFLIGHT: u8 = 3;
const EXIT_TIMEOUT: u8 = 4;
const EXIT_SAFETY: u8 = 5;
/// Session ended without a confirmed finish (idle with no hangup/reply).
const EXIT_INCOMPLETE: u8 = 6;
/// Session was interrupted by the user (SIGINT), conventional 128 + SIGINT.
const EXIT_INTERRUPTED: u8 = 130;

#[derive(Parser)]
#[command(
    name = "bungee",
    version,
    about = "macOS native realtime computer-use CLI with hardware H.264 and physical takeover safety"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Delegate to the running official Skydive app (no direct streaming session).
    App {
        #[command(subcommand)]
        action: app::Action,
    },
    /// Check macOS permissions, display geometry, H.264 encoder, and OAuth credentials.
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Inspect credential status or trigger interactive `codex login`.
    Auth {
        #[command(subcommand)]
        action: Option<AuthAction>,
        #[arg(long)]
        json: bool,
    },
    /// Probe backend readiness and plan/rate-limit status without starting a WebRTC session.
    Probe {
        #[arg(long, default_value = DEFAULT_BACKEND_URL)]
        backend_url: String,
        #[arg(long)]
        json: bool,
    },
    /// Run a single-shot realtime computer-use task.
    Run(RunArgs),
    /// Execute a single local JSON command without network connection.
    Exec {
        /// Command JSON object (e.g. `{"type":"computer.inspect"}`).
        command_json: String,
        #[arg(long)]
        live_input: bool,
        #[arg(long)]
        display: Option<u32>,
        #[arg(long)]
        json: bool,
    },
    /// Verify or replay commands from a saved JSONL trace offline.
    Replay {
        trace: PathBuf,
        #[arg(long)]
        verify_only: bool,
        #[arg(long)]
        live_input: bool,
        #[arg(long)]
        display: Option<u32>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum AuthAction {
    Status {
        #[arg(long)]
        json: bool,
    },
    Login {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq)]
enum CliMode {
    Observe,
    DryRun,
    Live,
}

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq)]
enum CliReasoning {
    None,
    Xlow,
    Low,
    Medium,
    High,
}

impl From<CliReasoning> for ReasoningEffort {
    fn from(v: CliReasoning) -> Self {
        match v {
            CliReasoning::None => ReasoningEffort::None,
            CliReasoning::Xlow => ReasoningEffort::Xlow,
            CliReasoning::Low => ReasoningEffort::Low,
            CliReasoning::Medium => ReasoningEffort::Medium,
            CliReasoning::High => ReasoningEffort::High,
        }
    }
}

/// Optional JSON session configuration file.
/// Uses `#[serde(deny_unknown_fields)]` and intentionally excludes `live_input` so config files
/// can never silently escalate input permissions.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionConfigFile {
    #[serde(default)]
    fps: Option<f64>,
    #[serde(default)]
    max_width: Option<u32>,
    #[serde(default)]
    reasoning: Option<ReasoningEffort>,
    #[serde(default)]
    timeout_secs: Option<u64>,
    #[serde(default)]
    context: Option<String>,
}

#[derive(Args)]
struct RunArgs {
    /// Task prompt handed to the realtime session.
    prompt: String,
    /// Safety mode: `observe` (default, no OS input; a connection check, the model does not answer questions), `dry-run` (streams video, blocks OS input), `live` (enables OS input).
    #[arg(long, value_enum, default_value_t = CliMode::Observe)]
    mode: CliMode,
    /// Shorthand alias for `--mode live`.
    #[arg(long)]
    live_input: bool,
    /// Target macOS CGDirectDisplayID (defaults to primary display).
    #[arg(long)]
    display: Option<u32>,
    /// Optional sub-region in logical points: `x,y,w,h`.
    #[arg(long, value_parser = parse_region)]
    region: Option<Region>,
    /// Video capture frame rate (1.0..=30.0).
    #[arg(long, default_value_t = DEFAULT_FPS, value_parser = parse_fps)]
    fps: f64,
    /// Maximum encoded video width in pixels (0 = solver max within H.264 L3.1).
    #[arg(long, default_value_t = 1280)]
    max_width: u32,
    /// Reasoning effort level.
    #[arg(long, value_enum, default_value_t = CliReasoning::Low)]
    reasoning: CliReasoning,
    /// Hard wall-clock session timeout in seconds (0 = unlimited).
    #[arg(long, default_value_t = 35)]
    timeout: u64,
    /// Extra instructions appended to session context.
    #[arg(long)]
    context: Option<String>,
    /// Optional strict JSON session config file.
    #[arg(long)]
    session_config: Option<PathBuf>,
    /// Print the assembled session context and exit before auth or network calls.
    #[arg(long)]
    print_context: bool,
    /// Save a PNG screenshot after session exit for visual verification.
    #[arg(long)]
    final_screenshot: Option<PathBuf>,
    /// Save a redacted 0o600 JSONL event trace.
    #[arg(long)]
    trace: Option<PathBuf>,
    /// Signaling endpoint URL.
    #[arg(long, default_value = DEFAULT_SIGNALING_URL)]
    signaling_url: String,
    /// Restrict ICE candidates to loopback only (for offline harness testing).
    #[arg(long)]
    loopback_only: bool,
    /// Emit structured JSON summary on stdout.
    #[arg(long)]
    json: bool,
}

fn parse_fps(s: &str) -> Result<f64, String> {
    let val: f64 = s.parse().map_err(|_| format!("invalid fps '{s}'"))?;
    validate_fps(val).map_err(|e| e.to_string())
}

fn parse_region(s: &str) -> Result<Region, String> {
    let parts: Vec<&str> = s.split(',').collect();
    if parts.len() != 4 {
        return Err("region must be `x,y,w,h`".into());
    }
    let nums: Vec<f64> = parts
        .iter()
        .map(|p| p.trim().parse::<f64>().map_err(|_| format!("invalid number '{p}'")))
        .collect::<Result<_, _>>()?;
    if nums.iter().any(|n| !n.is_finite()) || nums[2] <= 0.0 || nums[3] <= 0.0 {
        return Err("region width/height must be positive finite numbers".into());
    }
    Ok(Region { x: nums[0], y: nums[1], w: nums[2], h: nums[3] })
}

#[derive(Serialize)]
struct DoctorReport {
    /// Ready for `--mode observe` / `--mode dry-run` (no OS input needed).
    ok: bool,
    /// Ready for `--live-input` (also needs Accessibility for input injection and takeover).
    live_ready: bool,
    /// Human-readable next steps for every failed check.
    next: Vec<String>,
    screen_recording: bool,
    screen_locked: bool,
    accessibility: bool,
    videotoolbox_h264_l31: bool,
    auth_ok: bool,
    auth_detail: String,
    displays: Vec<DisplayDoctorEntry>,
}

#[derive(Serialize)]
struct DisplayDoctorEntry {
    id: u32,
    logical_w: u32,
    logical_h: u32,
    scale_factor: f64,
    encoded_1280: String,
    encoded_max_l31: String,
}

fn pick_display(display_id: Option<u32>) -> Result<DisplayGeometry, String> {
    #[cfg(target_os = "macos")]
    {
        let all = list_displays();
        match display_id {
            Some(id) => all
                .into_iter()
                .find(|d| d.id == id)
                .ok_or_else(|| format!("display {id} not found")),
            None => Ok(primary_display()),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = display_id;
        Err("bungee requires macOS".into())
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let code = match cli.command {
        Commands::App { action } => app::run(action),
        Commands::Doctor { json: as_json } => cmd_doctor(as_json).await,
        Commands::Auth { action, json: as_json } => {
            let sub_json = matches!(
                action,
                Some(AuthAction::Status { json: true }) | Some(AuthAction::Login { json: true })
            );
            cmd_auth(action, as_json || sub_json).await
        }
        Commands::Probe { backend_url, json: as_json } => cmd_probe(&backend_url, as_json).await,
        Commands::Run(args) => cmd_run(args).await,
        Commands::Exec { command_json, live_input, display, json: as_json } => {
            cmd_exec(&command_json, live_input, display, as_json).await
        }
        Commands::Replay { trace, verify_only, live_input, display, json: as_json } => {
            cmd_replay(&trace, verify_only, live_input, display, as_json).await
        }
    };
    ExitCode::from(code)
}

async fn cmd_doctor(as_json: bool) -> u8 {
    #[cfg(target_os = "macos")]
    let (screen_ok, screen_locked, ax_ok, displays_raw) = (
        is_screen_capture_trusted(),
        is_screen_locked(),
        is_accessibility_trusted(),
        list_displays(),
    );
    #[cfg(not(target_os = "macos"))]
    let (screen_ok, screen_locked, ax_ok, displays_raw): (bool, bool, bool, Vec<DisplayGeometry>) =
        (false, false, false, Vec::new());

    #[cfg(target_os = "macos")]
    let vt_ok = bungee_capture::videotoolbox::encode_synthetic_fiducial_sequence(64, 64, 10.0, 1)
        .ok()
        .and_then(|f| f.first().and_then(|fr| bungee_protocol::video::parse_annex_b_sps(&fr.annex_b)))
        .is_some_and(|sps| sps.is_baseline_l31());
    #[cfg(not(target_os = "macos"))]
    let vt_ok = false;

    let (auth_ok, auth_detail) = match resolve_credentials().await {
        Ok(c) => match c.freshness {
            JwtFreshness::Expired { seconds_remaining } => (
                false,
                format!("token expired ({seconds_remaining}s ago); run `bungee auth login`"),
            ),
            other => (true, format!("source={:?} freshness={other:?}", c.source)),
        },
        Err(e) => (false, e.to_string()),
    };

    let displays: Vec<DisplayDoctorEntry> = displays_raw
        .into_iter()
        .map(|d| {
            let w = d.logical_w.round().max(16.0) as u32;
            let h = d.logical_h.round().max(16.0) as u32;
            let (w1, h1) = compute_encoded_dimensions(w, h, 1280, DEFAULT_FPS).unwrap_or((16, 16));
            let (w2, h2) = compute_encoded_dimensions(w, h, 0, DEFAULT_FPS).unwrap_or((16, 16));
            DisplayDoctorEntry {
                id: d.id,
                logical_w: w,
                logical_h: h,
                scale_factor: d.scale_factor,
                encoded_1280: format!("{w1}x{h1}"),
                encoded_max_l31: format!("{w2}x{h2}"),
            }
        })
        .collect();

    let report = doctor_report(screen_ok, screen_locked, ax_ok, vt_ok, auth_ok, auth_detail, displays);
    print_doctor_report(&report, as_json);
    if report.ok { EXIT_OK } else { EXIT_PREFLIGHT }
}

fn doctor_report(
    screen_ok: bool,
    screen_locked: bool,
    ax_ok: bool,
    vt_ok: bool,
    auth_ok: bool,
    auth_detail: String,
    displays: Vec<DisplayDoctorEntry>,
) -> DoctorReport {
    let observe_ok = !screen_locked && screen_ok && vt_ok && auth_ok && !displays.is_empty();
    let live_ok = observe_ok && ax_ok;
    let mut next = Vec::new();
    if !screen_ok {
        next.push("For observe, dry-run and live, enable screen recording for the host app that launches bungee in System Settings > Privacy & Security > Screen & System Audio Recording.".to_string());
    }
    if screen_locked {
        next.push("The macOS screen is currently locked (CGSSessionScreenIsLocked=true); unlock the display before running live/observe sessions so ScreenCaptureKit captures the desktop instead of the lock screen.".to_string());
    }
    if !ax_ok {
        next.push("Only for --mode live or --live-input, enable the host app that launches bungee in System Settings > Privacy & Security > Accessibility. Observe and dry-run do not need this permission.".to_string());
    }
    if !screen_ok || !ax_ok {
        next.push("Use the actual host (e.g. Terminal or your IDE). Over SSH, check the remote Mac's SSH service (e.g. sshd), not your local Terminal. After changing permissions, fully quit and reopen the host app or reconnect over SSH, then rerun `bungee doctor --json` on the same Mac from the same host.".to_string());
    }
    if !vt_ok {
        next.push("The VideoToolbox H.264 encoder failed a test encode; reboot the Mac or check other apps holding the hardware encoder.".to_string());
    }
    if !auth_ok {
        next.push("Run `bungee auth login` (Codex login).".to_string());
    }
    if displays.is_empty() {
        next.push("No display found; unlock the screen and wake the display.".to_string());
    }
    DoctorReport {
        ok: observe_ok,
        live_ready: live_ok,
        next,
        screen_recording: screen_ok,
        screen_locked,
        accessibility: ax_ok,
        videotoolbox_h264_l31: vt_ok,
        auth_ok,
        auth_detail,
        displays,
    }
}

fn print_doctor_report(report: &DoctorReport, as_json: bool) {
    if as_json {
        println!("{}", serde_json::to_string_pretty(report).unwrap());
    } else {
        println!(
            "bungee doctor: {} (observe: {}, live-input: {})",
            if report.ok { "OK" } else { "FAILED" },
            report.ok,
            report.live_ready
        );
        println!("  screen_recording:      {}", report.screen_recording);
        println!("  screen_locked:         {}", report.screen_locked);
        println!("  accessibility:         {}", report.accessibility);
        println!("  videotoolbox_h264_l31: {}", report.videotoolbox_h264_l31);
        println!("  auth:                  {} ({})", report.auth_ok, report.auth_detail);
        for d in &report.displays {
            println!(
                "  display {}: {}x{} (@{:.1}x) -> default {} / max-L3.1 {}",
                d.id, d.logical_w, d.logical_h, d.scale_factor, d.encoded_1280, d.encoded_max_l31
            );
        }
        for n in &report.next {
            println!("  next: {n}");
        }
    }
}

async fn cmd_auth(action: Option<AuthAction>, as_json: bool) -> u8 {
    match action.unwrap_or(AuthAction::Status { json: false }) {
        AuthAction::Login { .. } => match run_codex_login().await {
            Ok(()) => {
                if as_json {
                    println!("{}", json!({ "status": "logged_in" }));
                } else {
                    println!("login succeeded");
                }
                EXIT_OK
            }
            Err(e) => {
                eprintln!("bungee auth login failed: {e}");
                EXIT_PREFLIGHT
            }
        },
        AuthAction::Status { .. } => match resolve_credentials().await {
            Ok(c) => {
                let expired = matches!(c.freshness, JwtFreshness::Expired { .. });
                if as_json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "ok": !expired,
                            "source": c.source,
                            "account_id": c.account_id,
                            "user_id": c.user_id,
                            "freshness": c.freshness,
                        }))
                        .unwrap()
                    );
                } else {
                    println!(
                        "auth: source={:?} account_id={:?} freshness={:?}",
                        c.source, c.account_id, c.freshness
                    );
                }
                if expired { EXIT_PREFLIGHT } else { EXIT_OK }
            }
            Err(e) => {
                run_fail(as_json, EXIT_PREFLIGHT, format!("bungee auth status failed: {e}"))
            }
        },
    }
}

async fn cmd_probe(backend_url: &str, as_json: bool) -> u8 {
    let creds = match resolve_credentials().await {
        Ok(c) => c,
        Err(e) => {
            return run_fail(as_json, EXIT_PREFLIGHT, format!("bungee probe auth error: {e}"));
        }
    };
    match probe_account(backend_url, &creds).await {
        Ok(summary) => {
            if as_json {
                println!("{}", serde_json::to_string_pretty(&summary).unwrap());
            } else {
                println!(
                    "probe ok: plan={:?} model={:?} rate_limit_reached={:?}",
                    summary.plan_type, summary.default_model, summary.rate_limit_reached
                );
            }
            EXIT_OK
        }
        Err(e) => {
            run_fail(as_json, EXIT_PREFLIGHT, format!("bungee probe failed: {e}"))
        }
    }
}

/// Prints the failure on stderr and, with `--json`, a structured object on stdout so callers
/// always get machine-readable output.
fn run_fail(as_json: bool, code: u8, msg: String) -> u8 {
    eprintln!("{msg}");
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({ "status": "failed", "error": msg, "exit_code": code }))
                .unwrap()
        );
    }
    code
}

async fn cmd_run(args: RunArgs) -> u8 {
    let mut fps = args.fps;
    let mut max_width = args.max_width;
    let mut reasoning: ReasoningEffort = args.reasoning.into();
    let mut timeout_secs = args.timeout;
    let mut extra_context = args.context.clone();

    if let Some(cfg_path) = &args.session_config {
        let raw = match std::fs::read_to_string(cfg_path) {
            Ok(s) => s,
            Err(e) => {
                return run_fail(args.json, EXIT_CONFIG, format!("failed to read session config {}: {e}", cfg_path.display()));
            }
        };
        let cfg: SessionConfigFile = match serde_json::from_str(&raw) {
            Ok(c) => c,
            Err(e) => {
                return run_fail(args.json, EXIT_CONFIG, format!("invalid session config {}: {e}", cfg_path.display()));
            }
        };
        if let Some(f) = cfg.fps {
            match validate_fps(f) {
                Ok(v) => fps = v,
                Err(e) => {
                    return run_fail(args.json, EXIT_CONFIG, format!("invalid fps in config: {e}"));
                }
            }
        }
        if let Some(mw) = cfg.max_width {
            max_width = mw;
        }
        if let Some(r) = cfg.reasoning {
            reasoning = r;
        }
        if let Some(t) = cfg.timeout_secs {
            timeout_secs = t;
        }
        if cfg.context.is_some() && extra_context.is_none() {
            extra_context = cfg.context;
        }
    }

    let mode = if args.live_input { InputMode::Live } else {
        match args.mode {
            CliMode::Observe => InputMode::ObserveOnly,
            CliMode::DryRun => InputMode::DryRun,
            CliMode::Live => InputMode::Live,
        }
    };
    let live_input = mode == InputMode::Live;

    let display = match pick_display(args.display) {
        Ok(d) => d,
        Err(e) => {
            return run_fail(args.json, EXIT_PREFLIGHT, format!("display error: {e}"));
        }
    };

    let src_w = args.region.map(|r| r.w.round().max(16.0) as u32).unwrap_or(display.logical_w.round() as u32);
    let src_h = args.region.map(|r| r.h.round().max(16.0) as u32).unwrap_or(display.logical_h.round() as u32);
    let (enc_w, enc_h) = match compute_encoded_dimensions(src_w, src_h, max_width, fps) {
        Ok(dims) => dims,
        Err(e) => {
            return run_fail(args.json, EXIT_CONFIG, format!("resolution solver error: {e}"));
        }
    };

    let context = build_session_context(enc_w, enc_h, live_input, extra_context.as_deref(), None);
    if args.print_context {
        println!("{context}");
        return EXIT_OK;
    }

    let creds = match resolve_credentials().await {
        Ok(c) => c,
        Err(e) => {
            return run_fail(args.json, EXIT_PREFLIGHT, format!("auth failed: {e}"));
        }
    };
    if matches!(creds.freshness, JwtFreshness::Expired { .. }) {
        return run_fail(args.json, EXIT_PREFLIGHT, format!("access token is expired; run `bungee auth login` first"));
    }

    // Fail-closed permission gate before starting live control.
    #[cfg(target_os = "macos")]
    if !is_screen_capture_trusted() {
        return run_fail(args.json, EXIT_PREFLIGHT, format!("Screen Recording permission is required (System Settings -> Privacy & Security -> Screen Recording)"));
    }
    #[cfg(target_os = "macos")]
    if is_screen_locked() {
        return run_fail(args.json, EXIT_PREFLIGHT, "Unlock the Mac before starting a screen session.".into());
    }

    let executor = match InputExecutor::new(mode, || {
        #[cfg(target_os = "macos")]
        {
            CgSink::new()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(bungee_input::InputError::Disabled)
        }
    }) {
        Ok(e) => Arc::new(e),
        Err(e) => {
            return run_fail(args.json, EXIT_PREFLIGHT, format!("input driver initialization failed: {e}"));
        }
    };

    #[cfg(target_os = "macos")]
    let _takeover_guard = if live_input {
        match TakeoverMonitor::start() {
            Ok(m) => Some(m),
            Err(e) => {
                return run_fail(args.json, EXIT_PREFLIGHT, format!("physical takeover monitor failed to start (fail-closed): {e}"));
            }
        }
    } else {
        None
    };

    let mailbox = LatestFrameMailbox::new();
    let (fatal_tx, fatal_rx) = watch::channel(None);

    #[cfg(target_os = "macos")]
    let capturer = match SckCapturer::start(
        SckCaptureConfig {
            display_id: args.display,
            region: args.region,
            max_width,
            fps,
            shows_cursor: true,
        },
        mailbox.clone(),
        fatal_tx,
    ) {
        Ok(c) => c,
        Err(e) => {
            return run_fail(args.json, EXIT_PREFLIGHT, format!("screen capture failed to start: {e}"));
        }
    };

    let offer = match PreparedOffer::create(args.loopback_only).await {
        Ok(o) => o,
        Err(e) => {
            return run_fail(args.json, EXIT_RUNTIME, format!("failed to prepare WebRTC offer: {e}"));
        }
    };

    let sig_req = match SignalingRequest::build(
        offer.sdp.clone(),
        context,
        reasoning,
        std::env::var_os("BUNGEE_DEBUG_PROMPT_BOOTSTRAP").map(|_| args.prompt.as_str()),
    ) {
        Ok(r) => r,
        Err(e) => {
            return run_fail(args.json, EXIT_CONFIG, format!("signaling request rejected: {e}"));
        }
    };

    let answer = match exchange_offer(&args.signaling_url, &creds, &sig_req).await {
        Ok(a) => a,
        Err(e) => {
            return run_fail(args.json, map_rtc_exit(&e), format!("signaling exchange failed: {e}"));
        }
    };

    let peer = match offer.connect(&answer.transport.sdp, mailbox.clone()) {
        Ok(p) => p,
        Err(e) => {
            return run_fail(args.json, EXIT_RUNTIME, format!("WebRTC connect failed: {e}"));
        }
    };

    let limit = if timeout_secs == 0 {
        SessionLimit::Unlimited
    } else {
        SessionLimit::Bounded(Duration::from_secs(timeout_secs))
    };

    #[cfg(target_os = "macos")]
    let mapper = CoordMapper {
        display: capturer.display,
        region: args.region,
        stream_w: capturer.encoded_width,
        stream_h: capturer.encoded_height,
    };
    #[cfg(not(target_os = "macos"))]
    let mapper = CoordMapper { display, region: args.region, stream_w: enc_w, stream_h: enc_h };

    let mut redact_secrets = vec![creds.access_token.expose().to_string()];
    if let Some(a) = &creds.account_id {
        redact_secrets.push(a.clone());
    }

    #[cfg(target_os = "macos")]
    let takeover_rx = _takeover_guard.as_ref().map(TakeoverMonitor::receiver);

    let run_res = run_session_detailed(
        peer,
        mailbox,
        executor,
        SessionRunConfig {
            limit,
            mapper,
            fps,
            trace_path: args.trace.clone(),
            redact_secrets,
            prompt: if std::env::var_os("BUNGEE_DEBUG_PROMPT_BOOTSTRAP").is_some() {
                None
            } else {
                Some(compose_task_text(&args.prompt, live_input))
            },
        },
        fatal_rx,
        #[cfg(target_os = "macos")]
        takeover_rx,
    )
    .await;

    #[cfg(target_os = "macos")]
    capturer.stop();

    match run_res {
        Ok((mut summary, err)) => {
            #[cfg(target_os = "macos")]
            if let Some(shot_path) = args.final_screenshot.as_ref().filter(|_| err.is_none()) {
                match save_final_screenshot_png(args.display, shot_path) {
                    Ok(()) => summary.final_screenshot = Some(shot_path.display().to_string()),
                    Err(e) => eprintln!("final screenshot failed: {e}"),
                }
            }
            let code = run_exit_code(&summary, err.as_ref());
            if args.json {
                let mut v = serde_json::to_value(&summary).unwrap();
                v["exit_code"] = json!(code);
                println!("{}", serde_json::to_string_pretty(&v).unwrap());
            } else {
                let text = if summary.reply_text.is_empty() {
                    summary.labels.last().cloned().unwrap_or_else(|| summary.exit_reason.clone())
                } else {
                    summary.reply_text.join("\n")
                };
                println!(
                    "bungee {}: {} (cmds {}/{} ok, {} failed, frames {}, {}ms)",
                    summary.status,
                    text,
                    summary.commands.succeeded,
                    summary.commands.ready,
                    summary.commands.failed,
                    summary.video.frames_sent,
                    summary.duration_ms
                );
            }
            if let Some(e) = &err {
                eprintln!("bungee run failed: {e}");
            } else if code != EXIT_OK {
                eprintln!("bungee run {}: {}", summary.status, summary.exit_reason);
            }
            code
        }
        Err(e) => {
            run_fail(args.json, map_rtc_exit(&e), format!("bungee run failed: {e}"))
        }
    }
}

/// Exit code for a finished session: errors keep their `map_rtc_exit` code, and only a
/// confirmed `completed` session exits 0.
fn run_exit_code(summary: &SessionSummary, err: Option<&RtcError>) -> u8 {
    if let Some(e) = err {
        return map_rtc_exit(e);
    }
    match summary.status.as_str() {
        "completed" => EXIT_OK,
        "interrupted" => EXIT_INTERRUPTED,
        "incomplete" => EXIT_INCOMPLETE,
        _ => EXIT_RUNTIME,
    }
}

async fn cmd_exec(command_json: &str, live_input: bool, display_id: Option<u32>, as_json: bool) -> u8 {
    let cmd: RawCommand = match serde_json::from_str(command_json) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("invalid command json: {e}");
            return EXIT_CONFIG;
        }
    };
    let display = match pick_display(display_id) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("display error: {e}");
            return EXIT_PREFLIGHT;
        }
    };
    let (enc_w, enc_h) = compute_encoded_dimensions(
        display.logical_w.round() as u32,
        display.logical_h.round() as u32,
        1280,
        DEFAULT_FPS,
    )
    .unwrap_or((1280, 720));
    let mapper = CoordMapper { display, region: None, stream_w: enc_w, stream_h: enc_h };
    let mode = if live_input { InputMode::Live } else { InputMode::DryRun };
    let exec = match InputExecutor::new(mode, || {
        #[cfg(target_os = "macos")]
        {
            CgSink::new()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(bungee_input::InputError::Disabled)
        }
    }) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("input init failed: {e}");
            return EXIT_PREFLIGHT;
        }
    };

    let res = exec.execute(cmd, mapper, Arc::new(AtomicBool::new(false))).await;
    let _ = exec.release_all().await;

    match res {
        Ok(outcome) => {
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "detail": outcome.detail,
                        "held_modifiers": outcome.held_modifiers,
                    }))
                    .unwrap()
                );
            } else {
                println!("ok: {}", outcome.detail.unwrap_or_else(|| "executed".into()));
            }
            EXIT_OK
        }
        Err(e) => {
            if as_json {
                println!("{}", json!({ "ok": false, "error": e.to_string() }));
            } else {
                eprintln!("exec failed: {e}");
            }
            EXIT_RUNTIME
        }
    }
}

async fn cmd_replay(
    trace_path: &PathBuf,
    verify_only: bool,
    live_input: bool,
    display_id: Option<u32>,
    as_json: bool,
) -> u8 {
    let raw = match std::fs::read_to_string(trace_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("failed to read trace {}: {e}", trace_path.display());
            return EXIT_CONFIG;
        }
    };
    let report = match verify_trace_str(&raw) {
        Ok(r) => r,
        Err(violations) => {
            if as_json {
                println!("{}", json!({ "ok": false, "violations": violations }));
            } else {
                eprintln!("trace verification failed:\n  {}", violations.join("\n  "));
            }
            return EXIT_RUNTIME;
        }
    };
    if verify_only || !live_input {
        if as_json {
            println!(
                "{}",
                json!({
                    "ok": true,
                    "mode": if verify_only { "verify_only" } else { "dry_run" },
                    "lines_parsed": report.lines_parsed,
                    "ready_commands": report.ready_commands,
                    "results_sent": report.results_sent,
                })
            );
        } else {
            println!(
                "trace ok: lines={} ready={} results={}",
                report.lines_parsed, report.ready_commands, report.results_sent
            );
        }
        return EXIT_OK;
    }

    let display = match pick_display(display_id) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("display error: {e}");
            return EXIT_PREFLIGHT;
        }
    };
    let (enc_w, enc_h) = compute_encoded_dimensions(
        display.logical_w.round() as u32,
        display.logical_h.round() as u32,
        1280,
        DEFAULT_FPS,
    )
    .unwrap_or((1280, 720));
    let mapper = CoordMapper { display, region: None, stream_w: enc_w, stream_h: enc_h };
    let exec = match InputExecutor::new(InputMode::Live, || {
        #[cfg(target_os = "macos")]
        {
            CgSink::new()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(bungee_input::InputError::Disabled)
        }
    }) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("input init failed: {e}");
            return EXIT_PREFLIGHT;
        }
    };

    let mut executed = 0u64;
    for line in raw.lines() {
        if let Ok(rec) = serde_json::from_str::<bungee_protocol::trace::TraceRecord>(line) {
            if rec.dir == bungee_protocol::trace::TraceDir::In {
                if let Ok(bungee_protocol::wire::ServerEvent::ComputerCommands { updates, .. }) =
                    serde_json::from_value(rec.payload)
                {
                    for u in updates {
                        if u.op == bungee_protocol::wire::CommandOp::Ready {
                            if let Some(cmd) = u.command {
                                let _ = exec.execute(cmd, mapper, Arc::new(AtomicBool::new(false))).await;
                                executed += 1;
                            }
                        }
                    }
                }
            }
        }
    }
    let _ = exec.release_all().await;
    if as_json {
        println!("{}", json!({ "ok": true, "replayed": executed }));
    } else {
        println!("replayed {executed} commands");
    }
    EXIT_OK
}

fn map_rtc_exit(err: &RtcError) -> u8 {
    match err {
        RtcError::Auth(_) | RtcError::InvalidUrl(_) => EXIT_PREFLIGHT,
        RtcError::Timeout | RtcError::FrameStall => EXIT_TIMEOUT,
        RtcError::SafetyBlocked(_) | RtcError::UserTakeover(_) => EXIT_SAFETY,
        RtcError::SignalingHttp { status: 401 | 403, .. } => EXIT_PREFLIGHT,
        _ => EXIT_RUNTIME,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary_with(status: &str, exit_reason: &str) -> SessionSummary {
        SessionSummary {
            status: status.into(),
            exit_reason: exit_reason.into(),
            error: None,
            session_id: None,
            reply_text: vec![],
            labels: vec![],
            commands: Default::default(),
            video: Default::default(),
            duration_ms: 0,
            final_screenshot: None,
            trace_path: None,
        }
    }

    #[test]
    fn run_exit_code_only_zero_for_confirmed_completion() {
        assert_eq!(run_exit_code(&summary_with("completed", "model_hangup"), None), EXIT_OK);
        assert_eq!(run_exit_code(&summary_with("interrupted", "sigint"), None), EXIT_INTERRUPTED);
        assert_eq!(run_exit_code(&summary_with("incomplete", "idle"), None), EXIT_INCOMPLETE);
        let e = RtcError::CommandsFailed("3 of 3".into());
        assert_eq!(run_exit_code(&summary_with("failed", "idle"), Some(&e)), EXIT_RUNTIME);
        let e = RtcError::UserTakeover("x".into());
        assert_eq!(run_exit_code(&summary_with("failed", "user_takeover"), Some(&e)), EXIT_SAFETY);
    }

    #[test]
    fn doctor_permission_guidance_matches_missing_permissions_and_readiness() {
        for (screen, ax, locked, ok, live) in [
            (false, false, false, false, false),
            (false, true, false, false, false),
            (true, false, false, true, false),
            (true, true, false, true, true),
            (true, true, true, false, false),
        ] {
            let display = DisplayDoctorEntry {
                id: 1,
                logical_w: 1280,
                logical_h: 720,
                scale_factor: 1.0,
                encoded_1280: "1280x720".into(),
                encoded_max_l31: "1280x720".into(),
            };
            let report = doctor_report(screen, locked, ax, true, true, "valid".into(), vec![display]);
            let value = serde_json::to_value(&report).unwrap();
            assert_eq!(value["ok"], ok);
            assert_eq!(value["live_ready"], live);
            assert_eq!(value["screen_recording"], screen);
            assert_eq!(value["accessibility"], ax);
            let next = report.next.join("\n");
            assert_eq!(next.is_empty(), screen && ax && !locked);
            assert_eq!(next.contains("unlock the display"), locked);
            assert_eq!(value["screen_locked"], locked);
            assert_eq!(next.contains("Privacy & Security > Screen & System Audio Recording"), !screen);
            assert_eq!(next.contains("observe, dry-run and live"), !screen);
            assert_eq!(next.contains("Privacy & Security > Accessibility"), !ax);
            assert_eq!(next.contains("Only for --mode live or --live-input"), !ax);
            if !screen || !ax {
                assert!(next.contains("sshd") && next.contains("not your local Terminal"));
                assert!(next.contains("quit and reopen") && next.contains("same host"));
                assert_eq!(next.matches("bungee doctor --json").count(), 1);
            }
        }
    }

    #[test]
    fn session_config_forbids_live_input_escalation() {
        let bad = r#"{"fps": 10.0, "live_input": true}"#;
        assert!(serde_json::from_str::<SessionConfigFile>(bad).is_err());
        let ok = r#"{"fps": 12.0, "max_width": 1280, "reasoning": "low", "timeout_secs": 30}"#;
        let parsed: SessionConfigFile = serde_json::from_str(ok).unwrap();
        assert_eq!(parsed.fps, Some(12.0));
    }

    #[test]
    fn cli_parsers_reject_invalid_fps_and_regions() {
        assert!(parse_fps("10").is_ok());
        assert!(parse_fps("0").is_err());
        assert!(parse_fps("31").is_err());
        assert!(parse_region("0,0,800,600").is_ok());
        assert!(parse_region("0,0,0,600").is_err());
        assert!(parse_region("0,0,800").is_err());
    }
}
