//! Pure protocol, geometry, H.264 Level 3.1 solver, secret redaction, and trace verification.

pub mod context;
pub mod coords;
pub mod redact;
pub mod trace;
pub mod video;
pub mod wire;

use thiserror::Error;

#[derive(Debug, Error, PartialEq)]
pub enum ProtocolError {
    #[error("invalid fps {0}: must be finite and within 1.0..=30.0")]
    InvalidFps(f64),
    #[error("invalid source dimensions {0}x{1}")]
    InvalidDimensions(u32, u32),
    #[error("non-finite coordinate or delta")]
    NonFiniteCoordinate,
    #[error("target point ({0:.1}, {1:.1}) is outside active bounds")]
    OutOfBounds(f64, f64),
    #[error("wire payload exceeds cap ({size} > {cap} bytes)")]
    PayloadTooLarge { size: usize, cap: usize },
    #[error("invalid json: {0}")]
    Json(String),
}
