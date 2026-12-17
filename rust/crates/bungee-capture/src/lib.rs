//! Screen capture, hardware H.264 Constrained Baseline Level 3.1 encoding,
//! capacity-1 drop-oldest mailbox, and client-side freshness gating.

pub mod mailbox;
#[cfg(target_os = "macos")]
pub mod sck;
#[cfg(target_os = "macos")]
pub mod videotoolbox;

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use thiserror::Error;

/// Capture timestamps carried intact across every pipeline boundary (capture -> encode -> RTP).
#[derive(Debug, Clone, Copy)]
pub struct FrameTimestamps {
    pub captured_mono: Instant,
    pub captured_ntp_ms: u64,
}

impl FrameTimestamps {
    pub fn now() -> Self {
        let ntp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        Self { captured_mono: Instant::now(), captured_ntp_ms: ntp_ms }
    }
}

/// An Annex-B H.264 access unit with in-band SPS/PPS on every IDR and preserved capture timestamps.
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub annex_b: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub is_keyframe: bool,
    pub timestamps: FrameTimestamps,
}

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("screen recording permission denied or ScreenCaptureKit unavailable: {0}")]
    ScreenCapture(String),
    #[error("VideoToolbox H.264 encoder error (OSStatus {status}): {context}")]
    VideoToolbox { status: i32, context: &'static str },
    #[error("invalid capture configuration: {0}")]
    Config(String),
    #[error("display {0} not found")]
    DisplayNotFound(u32),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
