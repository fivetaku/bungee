//! macOS ScreenCaptureKit zero-copy capture -> VideoToolbox H.264 -> LatestFrameMailbox.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bungee_protocol::coords::{DisplayGeometry, Region};
use bungee_protocol::video::{compute_encoded_dimensions, validate_fps};
use screencapturekit::cm::{CMSampleBufferExt, CMSampleBufferSCExt, SCFrameStatus};
use screencapturekit::prelude::*;
use screencapturekit::stream::ErrorHandler;
use screencapturekit::cv::CVPixelBuffer;

use crate::mailbox::LatestFrameMailbox;
use crate::videotoolbox::VtH264Encoder;
use crate::{CaptureError, FrameTimestamps};

pub const MAX_CONSECUTIVE_CAPTURE_FAILURES: u32 = 3;

pub struct SckCaptureConfig {
    pub display_id: Option<u32>,
    pub region: Option<Region>,
    pub max_width: u32,
    pub fps: f64,
    pub shows_cursor: bool,
}

pub struct SckCapturer {
    stream: SCStream,
    stop: Arc<AtomicBool>,
    pub display: DisplayGeometry,
    pub encoded_width: u32,
    pub encoded_height: u32,
}

impl SckCapturer {
    /// Starts a ScreenCaptureKit `SCStream` feeding NV12 `CVPixelBuffer` directly into
    /// VideoToolbox hardware H.264 encoding and pushing results into `mailbox`.
    pub fn start(
        cfg: SckCaptureConfig,
        mailbox: LatestFrameMailbox,
        fatal_tx: tokio::sync::watch::Sender<Option<String>>,
    ) -> Result<Self, CaptureError> {
        let fps = validate_fps(cfg.fps).map_err(|e| CaptureError::Config(e.to_string()))?;
        let content =
            SCShareableContent::get().map_err(|e| CaptureError::ScreenCapture(format!("{e:?}")))?;
        let displays = content.displays();
        let sc_display = match cfg.display_id {
            Some(id) => displays
                .into_iter()
                .find(|d| d.display_id() == id)
                .ok_or(CaptureError::DisplayNotFound(id))?,
            None => displays
                .into_iter()
                .next()
                .ok_or_else(|| CaptureError::ScreenCapture("no displays available".into()))?,
        };

        let frame = sc_display.frame();
        let src_w = cfg.region.map(|r| r.w.round().max(16.0) as u32).unwrap_or(sc_display.width());
        let src_h = cfg.region.map(|r| r.h.round().max(16.0) as u32).unwrap_or(sc_display.height());
        let (enc_w, enc_h) = compute_encoded_dimensions(src_w, src_h, cfg.max_width, fps)
            .map_err(|e| CaptureError::Config(e.to_string()))?;

        let display_geom = DisplayGeometry {
            id: sc_display.display_id(),
            origin_x: frame.origin.x,
            origin_y: frame.origin.y,
            logical_w: frame.size.width,
            logical_h: frame.size.height,
            scale_factor: if frame.size.width > 0.0 {
                (f64::from(sc_display.width()) / frame.size.width).max(1.0)
            } else {
                1.0
            },
        };

        let filter = SCContentFilter::create()
            .with_display(&sc_display)
            .with_excluding_windows(&[])
            .build()
            .map_err(|e| CaptureError::ScreenCapture(format!("filter build failed: {e:?}")))?;

        let interval = CMTime::new(1, fps.round().max(1.0) as i32);
        let mut sc_cfg = SCStreamConfiguration::new()
            .with_width(enc_w)
            .with_height(enc_h)
            .with_pixel_format(PixelFormat::YCbCr_420v)
            .with_shows_cursor(cfg.shows_cursor)
            .with_queue_depth(5)
            .with_minimum_frame_interval(&interval);

        if let Some(r) = cfg.region {
            sc_cfg = sc_cfg.with_source_rect(CGRect::new(r.x, r.y, r.w, r.h));
        }

        let mb_for_enc = mailbox.clone();
        let encoder = Arc::new(Mutex::new(VtH264Encoder::new(enc_w, enc_h, fps, move |encoded| {
            mb_for_enc.push(encoded);
        })?));

        let stop = Arc::new(AtomicBool::new(false));
        let failures = Arc::new(AtomicU32::new(0));
        let fatal_tx = Arc::new(fatal_tx);
        // Last complete frame, re-encoded by the keep-alive thread while the screen is static.
        // ScreenCaptureKit stops delivering Complete frames when nothing changes, which would
        // otherwise starve the server of video and expire the freshness gate.
        let last_pb: Arc<Mutex<Option<CVPixelBuffer>>> = Arc::new(Mutex::new(None));
        let last_encode: Arc<Mutex<Instant>> = Arc::new(Mutex::new(Instant::now()));

        let encode_once = {
            let encoder = Arc::clone(&encoder);
            let failures = Arc::clone(&failures);
            let fatal_tx = Arc::clone(&fatal_tx);
            let mailbox = mailbox.clone();
            let last_encode = Arc::clone(&last_encode);
            Arc::new(move |pb: &CVPixelBuffer| {
                let ts = FrameTimestamps::now();
                let (encode_res, async_errs) = {
                    let mut enc = encoder.lock().unwrap();
                    if mailbox.take_keyframe_request() {
                        enc.request_keyframe();
                    }
                    let r = unsafe { enc.encode_pixel_buffer(pb.as_ptr(), ts) };
                    let errs = enc.take_async_errors();
                    // Automatic software VideoToolbox fallback on kVTSessionMalfunctionErr (-17691)
                    // when hardware encoder is unavailable (e.g. after display lock/sleep).
                    if errs.0 > 0 && errs.1 == -17691 && enc.is_hardware() {
                        let mb_sw = mailbox.clone();
                        if let Ok(mut sw) = VtH264Encoder::new_with_hardware(
                            enc_w,
                            enc_h,
                            fps,
                            false,
                            move |encoded| {
                                mb_sw.push(encoded);
                            },
                        ) {
                            eprintln!(
                                "bungee: VideoToolbox hardware encoder returned -17691; falling back to software H.264"
                            );
                            let r2 = unsafe { sw.encode_pixel_buffer(pb.as_ptr(), ts) };
                            let e2 = sw.take_async_errors();
                            *enc = sw;
                            (r2, e2)
                        } else {
                            (r, errs)
                        }
                    } else {
                        (r, errs)
                    }
                };
                *last_encode.lock().unwrap() = Instant::now();
                let failed = match (&encode_res, async_errs) {
                    (Err(e), _) => Some(e.to_string()),
                    (Ok(()), (n, st)) if n > 0 => {
                        Some(format!("asynchronous encode failure x{n} (OSStatus {st})"))
                    }
                    _ => None,
                };
                match failed {
                    None => failures.store(0, Ordering::Release),
                    Some(msg) => {
                        mailbox.invalidate_freshness();
                        let n = failures.fetch_add(1, Ordering::AcqRel) + 1;
                        if n >= MAX_CONSECUTIVE_CAPTURE_FAILURES {
                            let _ = fatal_tx.send(Some(format!(
                                "video encoder failed {n} consecutive times: {msg}"
                            )));
                        }
                    }
                }
            })
        };

        let stream_fatal = Arc::clone(&fatal_tx);
        let mut stream = SCStream::new_with_delegate(
            &filter,
            &sc_cfg,
            ErrorHandler::new(move |err| {
                let _ = stream_fatal.send(Some(format!("screen capture stream stopped: {err}")));
            }),
        )
        .map_err(|e| CaptureError::ScreenCapture(format!("SCStream::new failed: {e:?}")))?;

        let stop_cb = Arc::clone(&stop);
        let failures_cb = Arc::clone(&failures);
        let fatal_cb = Arc::clone(&fatal_tx);
        let mb_cb = mailbox.clone();
        let last_pb_cb = Arc::clone(&last_pb);
        let encode_cb = Arc::clone(&encode_once);
        stream
            .add_output_handler(
            move |sample: CMSampleBuffer, of_type: SCStreamOutputType| {
                if stop_cb.load(Ordering::Acquire) || !matches!(of_type, SCStreamOutputType::Screen)
                {
                    return;
                }
                if sample.frame_status() != Some(SCFrameStatus::Complete) {
                    return;
                }
                let Some(pb) = sample.pixel_buffer() else {
                    mb_cb.invalidate_freshness();
                    let n = failures_cb.fetch_add(1, Ordering::AcqRel) + 1;
                    if n >= MAX_CONSECUTIVE_CAPTURE_FAILURES {
                        let _ = fatal_cb.send(Some(format!(
                            "screen capture failed {n} consecutive times (missing pixel buffer)"
                        )));
                    }
                    return;
                };
                encode_cb(&pb);
                *last_pb_cb.lock().unwrap() = Some(pb);
            },
            SCStreamOutputType::Screen,
        )
        .map_err(|e| CaptureError::ScreenCapture(format!("add_output_handler failed: {e:?}")))?;

        stream
            .start_capture()
            .map_err(|e| CaptureError::ScreenCapture(format!("start_capture failed: {e:?}")))?;

        // Keep-alive: re-encode the last frame whenever no new frame arrived for one interval.
        {
            let stop = Arc::clone(&stop);
            let last_pb = Arc::clone(&last_pb);
            let last_encode = Arc::clone(&last_encode);
            let encode = Arc::clone(&encode_once);
            let period = Duration::from_secs_f64((1.0 / fps).max(0.05));
            std::thread::Builder::new()
                .name("bungee-capture-keepalive".into())
                .spawn(move || {
                    while !stop.load(Ordering::Acquire) {
                        std::thread::sleep(period);
                        if last_encode.lock().unwrap().elapsed() < period {
                            continue;
                        }
                        let pb = last_pb.lock().unwrap().clone();
                        if let Some(pb) = pb {
                            encode(&pb);
                        }
                    }
                })
                .map_err(CaptureError::Io)?;
        }

        Ok(Self {
            stream,
            stop,
            display: display_geom,
            encoded_width: enc_w,
            encoded_height: enc_h,
        })
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.stream.stop_capture();
    }
}

impl Drop for SckCapturer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Captures a single PNG screenshot of the target display via ScreenCaptureKit/macOS ImageIO
/// for post-run visual verification (`--final-screenshot`).
pub fn save_final_screenshot_png(display_id: Option<u32>, path: &Path) -> Result<(), CaptureError> {
    use std::process::Command;
    // Use macOS built-in screencapture in silent non-interactive mode (avoids AppKit main-thread
    // requirements while saving a crisp lossless PNG).
    let mut cmd = Command::new("/usr/sbin/screencapture");
    cmd.arg("-x").arg("-t").arg("png");
    match display_id {
        // `screencapture -D` takes a 1-based index in the active display list, not a display id.
        Some(id) => {
            let index = active_display_index(id).ok_or(CaptureError::DisplayNotFound(id))?;
            cmd.arg("-D").arg(index.to_string());
        }
        None => {
            cmd.arg("-m");
        }
    }
    cmd.arg(path);
    let status = cmd.status()?;
    if !status.success() {
        return Err(CaptureError::ScreenCapture(format!(
            "final screenshot exited with {status}"
        )));
    }
    Ok(())
}

fn active_display_index(display_id: u32) -> Option<usize> {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGGetActiveDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
    }
    let mut ids = [0u32; 32];
    let mut count = 0u32;
    let err = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if err != 0 {
        return None;
    }
    ids[..count as usize].iter().position(|&d| d == display_id).map(|i| i + 1)
}
