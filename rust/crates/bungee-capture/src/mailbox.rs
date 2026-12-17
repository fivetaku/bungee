//! Capacity-1 drop-oldest frame mailbox and client-side frame freshness gate.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bungee_protocol::video::validate_fps;
use bungee_protocol::wire::CommandKind;
use tokio::sync::{watch, Notify};

use crate::EncodedFrame;

/// Single-slot overwrite mailbox that ALWAYS retains the freshest encoded frame.
/// Dropping an unsent older frame increments `frames_dropped` rather than silently discarding new frames.
#[derive(Clone)]
pub struct LatestFrameMailbox {
    inner: Arc<MailboxInner>,
}

struct MailboxInner {
    slot: Mutex<Option<EncodedFrame>>,
    notify: Notify,
    frames_pushed: AtomicU64,
    frames_dropped: AtomicU64,
    frames_sent: AtomicU64,
    keyframe_requested: AtomicBool,
    last_delivered: watch::Sender<Option<Instant>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoCounters {
    pub frames_pushed: u64,
    pub frames_dropped: u64,
    pub frames_sent: u64,
}

impl LatestFrameMailbox {
    pub fn new() -> Self {
        let (last_delivered, _) = watch::channel(None);
        Self {
            inner: Arc::new(MailboxInner {
                slot: Mutex::new(None),
                notify: Notify::new(),
                frames_pushed: AtomicU64::new(0),
                frames_dropped: AtomicU64::new(0),
                frames_sent: AtomicU64::new(0),
                keyframe_requested: AtomicBool::new(false),
                last_delivered,
            }),
        }
    }

    /// Overwrites the slot with `frame`. If an older unsent frame was waiting, drops it
    /// and increments `frames_dropped`.
    /// Stores the newest frame. Dropping an unsent frame breaks the H.264 reference chain, so
    /// any drop requests a fresh IDR; an unsent keyframe is never replaced by a delta frame.
    pub fn push(&self, frame: EncodedFrame) {
        self.inner.frames_pushed.fetch_add(1, Ordering::Relaxed);
        let dropped = {
            let mut guard = self.inner.slot.lock().unwrap();
            match guard.as_ref() {
                Some(old) if old.is_keyframe && !frame.is_keyframe => true,
                Some(_) => {
                    *guard = Some(frame);
                    true
                }
                None => {
                    *guard = Some(frame);
                    false
                }
            }
        };
        if dropped {
            self.inner.frames_dropped.fetch_add(1, Ordering::Relaxed);
            self.request_keyframe();
        }
        self.inner.notify.notify_one();
    }

    /// Asks the encoder to emit an IDR on its next frame (connect, PLI/FIR, or dropped frame).
    pub fn request_keyframe(&self) {
        self.inner.keyframe_requested.store(true, Ordering::Release);
    }

    /// Consumes a pending keyframe request (called by the capture/encode side).
    pub fn take_keyframe_request(&self) -> bool {
        self.inner.keyframe_requested.swap(false, Ordering::AcqRel)
    }

    /// Waits asynchronously until a fresh frame is available and takes it.
    pub async fn take(&self) -> EncodedFrame {
        loop {
            let notified = self.inner.notify.notified();
            if let Some(frame) = self.inner.slot.lock().unwrap().take() {
                return frame;
            }
            notified.await;
        }
    }

    /// Records that a frame was handed off to the WebRTC track.
    pub fn mark_delivered(&self, captured_mono: Instant) {
        self.inner.frames_sent.fetch_add(1, Ordering::Relaxed);
        self.inner.last_delivered.send_replace(Some(captured_mono));
    }

    /// Immediately invalidates freshness (called on capture failure so stale frames fail closed).
    pub fn invalidate_freshness(&self) {
        self.inner.last_delivered.send_replace(None);
    }

    pub fn last_delivered_rx(&self) -> watch::Receiver<Option<Instant>> {
        self.inner.last_delivered.subscribe()
    }

    pub fn last_frame_age_ms(&self) -> Option<u64> {
        (*self.inner.last_delivered.borrow()).map(|t| t.elapsed().as_millis() as u64)
    }

    pub fn counters(&self) -> VideoCounters {
        VideoCounters {
            frames_pushed: self.inner.frames_pushed.load(Ordering::Relaxed),
            frames_dropped: self.inner.frames_dropped.load(Ordering::Relaxed),
            frames_sent: self.inner.frames_sent.load(Ordering::Relaxed),
        }
    }
}

impl Default for LatestFrameMailbox {
    fn default() -> Self {
        Self::new()
    }
}

/// Client-side freshness gate enforced per command before pointer/keyboard injection.
#[derive(Clone)]
pub struct FreshnessGate {
    max_age: Duration,
    last_delivered: watch::Receiver<Option<Instant>>,
}

impl FreshnessGate {
    pub fn new(fps: f64, last_delivered: watch::Receiver<Option<Instant>>) -> Self {
        let valid_fps = validate_fps(fps).unwrap_or(10.0);
        let secs = (2.0 / valid_fps).max(2.0);
        Self { max_age: Duration::from_secs_f64(secs), last_delivered }
    }

    pub fn with_max_age(max_age: Duration, last_delivered: watch::Receiver<Option<Instant>>) -> Self {
        Self { max_age, last_delivered }
    }

    pub fn max_age(&self) -> Duration {
        self.max_age
    }

    pub fn is_fresh_at(&self, now: Instant) -> bool {
        match *self.last_delivered.borrow() {
            Some(ts) => now.saturating_duration_since(ts) <= self.max_age,
            None => false,
        }
    }

    pub fn is_fresh(&self) -> bool {
        self.is_fresh_at(Instant::now())
    }

    /// Returns `Ok(())` if `kind` may run right now, or `Err` if frame is stale and `kind`
    /// is not in the safety-exempt set (`release`, `hangup`, `stop`, `confirm.cancel`).
    pub fn check(&self, kind: &CommandKind) -> Result<(), &'static str> {
        if kind.is_freshness_exempt() || self.is_fresh() {
            Ok(())
        } else {
            Err("Waiting for a fresh screen capture")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FrameTimestamps;

    fn dummy_frame(tag: u8) -> EncodedFrame {
        EncodedFrame {
            annex_b: vec![tag],
            width: 320,
            height: 180,
            is_keyframe: true,
            timestamps: FrameTimestamps::now(),
        }
    }

    #[tokio::test]
    async fn mailbox_drops_oldest_and_delivers_newest_frame() {
        let mb = LatestFrameMailbox::new();
        mb.push(dummy_frame(1));
        mb.push(dummy_frame(2));
        mb.push(dummy_frame(3));

        let taken = mb.take().await;
        assert_eq!(taken.annex_b, vec![3]);
        let c = mb.counters();
        assert_eq!(c.frames_pushed, 3);
        assert_eq!(c.frames_dropped, 2);
    }

    #[test]
    fn freshness_gate_exempts_release_and_invalidates_immediately_on_capture_error() {
        let mb = LatestFrameMailbox::new();
        let gate = FreshnessGate::new(10.0, mb.last_delivered_rx());

        assert!(gate.check(&CommandKind::Click).is_err());
        assert!(gate.check(&CommandKind::Release).is_ok());
        assert!(gate.check(&CommandKind::Hangup).is_ok());

        mb.mark_delivered(Instant::now());
        assert!(gate.check(&CommandKind::Click).is_ok());

        mb.invalidate_freshness();
        assert!(gate.check(&CommandKind::Click).is_err());
    }
}
