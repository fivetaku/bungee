//! Auth resolution, hardened signaling, str0m WebRTC transport, and decoupled session runner.

pub mod auth;
pub mod peer;
pub mod session;
pub mod signaling;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum RtcError {
    #[error("authentication error: {0}")]
    Auth(String),
    #[error("invalid endpoint URL: {0}")]
    InvalidUrl(String),
    #[error("signaling HTTP error ({status}): {detail}")]
    SignalingHttp { status: u16, detail: String },
    #[error("signaling error: {0}")]
    Signaling(String),
    #[error("WebRTC transport error: {0}")]
    Transport(String),
    #[error("protocol violation: {0}")]
    Protocol(String),
    #[error("session timed out")]
    Timeout,
    #[error("frame delivery stalled")]
    FrameStall,
    #[error("safety blocked: {0}")]
    SafetyBlocked(String),
    #[error("user takeover: {0}")]
    UserTakeover(String),
    #[error("commands failed: {0}")]
    CommandsFailed(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
