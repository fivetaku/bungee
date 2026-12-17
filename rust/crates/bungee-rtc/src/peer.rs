//! Sans-IO WebRTC transport backed by `str0m` with pre-negotiated DataChannel `id=0`,
//! answer SDP H.264 payload-type renegotiation, preserved capture timestamps,
//! epoch-based lifecycle watch, and a built-in real loopback peer for offline E2E tests.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bungee_capture::mailbox::LatestFrameMailbox;
use bungee_protocol::wire::MAX_EVENT_BYTES;
use str0m::channel::{ChannelConfig, ChannelId, Reliability};
use str0m::change::{SdpAnswer, SdpOffer};
use str0m::format::Codec;
use str0m::media::{Direction, MediaKind, MediaTime, Mid, Pt};
use str0m::rtp::{AbsCaptureTime, Extension};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};

use crate::RtcError;

const TEARDOWN_DRAIN_MAX: Duration = Duration::from_millis(75);
const TEARDOWN_DRAIN_IDLE: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerLifecycle {
    Connecting,
    Connected,
    Disconnected { epoch: u64 },
    Failed,
}

/// Handle to a running `str0m` WebRTC peer.
/// Video frames are pumped directly inside the peer I/O task from `LatestFrameMailbox`,
/// decoupling media transmission completely from command execution.
pub struct PeerHandle {
    pub dc_rx: mpsc::Receiver<Vec<u8>>,
    pub dc_tx: mpsc::Sender<String>,
    pub lifecycle: watch::Receiver<PeerLifecycle>,
    /// Transport diagnostics (RTP egress stats, keyframe requests, incoming media) for traces.
    pub diag_rx: mpsc::Receiver<serde_json::Value>,
    shutdown_tx: watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl PeerHandle {
    pub async fn send_text(&self, msg: String) -> Result<(), RtcError> {
        if msg.len() > MAX_EVENT_BYTES {
            return Err(RtcError::Protocol(format!(
                "outbound event exceeds 64 KiB ({} bytes)",
                msg.len()
            )));
        }
        self.dc_tx
            .send(msg)
            .await
            .map_err(|_| RtcError::Transport("datachannel closed".into()))
    }

    /// Deterministic teardown: stops I/O loop gracefully with a bounded 75ms/20ms drain.
    pub async fn close(mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(handle) = self.task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }
        // Bounded drain of any remaining diagnostic messages without stalling exit.
        let deadline = tokio::time::Instant::now() + TEARDOWN_DRAIN_MAX;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                break;
            }
            let wait = left.min(TEARDOWN_DRAIN_IDLE);
            match tokio::time::timeout(wait, self.dc_rx.recv()).await {
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
    }
}

/// Prepared local WebRTC offer waiting for a remote SDP answer.
pub struct PreparedOffer {
    pub sdp: String,
    rtc: Rtc,
    pending: str0m::change::SdpPendingOffer,
    video_mid: Mid,
    audio_mid: Mid,
    dc_id: ChannelId,
    socket: UdpSocket,
    local_addr: SocketAddr,
}

/// One 20 ms Opus frame of digital silence (TOC 0xF8: CELT FB 20 ms, mono, code 0).
const OPUS_SILENCE_20MS: [u8; 3] = [0xF8, 0xFF, 0xFE];
const AUDIO_FRAME: Duration = Duration::from_millis(20);

impl PreparedOffer {
    /// Creates a `str0m` client offer advertising:
    /// - H.264 video (`sendonly`, stream `"skydive"`, track `"screen"`)
    /// - Pre-negotiated ordered DataChannel `id = 0, label = ""` (immune to early-message race)
    pub async fn create(loopback_only: bool) -> Result<Self, RtcError> {
        let bind_ip = if loopback_only {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            discover_local_ip().unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
        };
        let socket = UdpSocket::bind(SocketAddr::new(bind_ip, 0)).await?;
        let local_addr = socket.local_addr()?;

        let mut rtc = Rtc::builder()
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .set_extension(5, Extension::AbsoluteCaptureTime)
            .set_stats_interval(Some(Duration::from_secs(2)))
            .build(Instant::now());

        let cand = Candidate::host(local_addr, Protocol::Udp)
            .map_err(|e| RtcError::Transport(format!("host candidate failed: {e}")))?;
        rtc.add_local_candidate(cand);

        let mut sdp_api = rtc.sdp_api();
        // The server rejects offers without an audio m-section (`invalid_offer`).
        // We never capture the microphone; a silent Opus stream keeps the track live.
        let audio_mid = sdp_api.add_media(
            MediaKind::Audio,
            Direction::SendRecv,
            Some("skydive".into()),
            Some("mic".into()),
            None,
        );
        let video_mid = sdp_api.add_media(
            MediaKind::Video,
            Direction::SendOnly,
            Some("skydive".into()),
            Some("screen".into()),
            None,
        );
        let dc_id = sdp_api.add_channel_with_config(ChannelConfig {
            label: String::new(),
            ordered: true,
            reliability: Reliability::Reliable,
            negotiated: Some(0),
            protocol: String::new(),
        });

        let (offer, pending) = sdp_api
            .apply()
            .ok_or_else(|| RtcError::Transport("failed to generate SDP offer".into()))?;

        Ok(Self {
            sdp: offer.to_sdp_string(),
            rtc,
            pending,
            video_mid,
            audio_mid,
            dc_id,
            socket,
            local_addr,
        })
    }

    /// Applies the remote SDP answer, negotiates the actual H.264 payload type from the
    /// answer, and spawns the concurrent media+control Sans-IO pump.
    pub fn connect(
        mut self,
        answer_sdp: &str,
        mailbox: LatestFrameMailbox,
    ) -> Result<PeerHandle, RtcError> {
        let answer = SdpAnswer::from_sdp_string(answer_sdp)
            .map_err(|e| RtcError::Transport(format!("invalid answer SDP: {e}")))?;
        self.rtc
            .sdp_api()
            .accept_answer(self.pending, answer)
            .map_err(|e| RtcError::Transport(format!("accept_answer failed: {e}")))?;

        let (dc_in_tx, dc_in_rx) = mpsc::channel::<Vec<u8>>(256);
        let (dc_out_tx, mut dc_out_rx) = mpsc::channel::<String>(64);
        let (life_tx, life_rx) = watch::channel(PeerLifecycle::Connecting);
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let (diag_tx, diag_rx) = mpsc::channel::<serde_json::Value>(256);

        let video_mid = self.video_mid;
        let audio_mid = self.audio_mid;
        let dc_id = self.dc_id;
        let socket = self.socket;
        let local_addr = self.local_addr;
        let mut rtc = self.rtc;

        let task = tokio::spawn(async move {
            let mut recv_buf = vec![0u8; 65_536];
            let mut connected = false;
            let mut dc_open = false;
            let mut disconnect_epoch = 0u64;
            let mut negotiated_h264_pt: Option<Pt> = None;
            let mut opus_pt: Option<Pt> = None;
            let mut media_in_frames: u64 = 0;
            let mut audio_ts: u64 = 0;
            let mut next_audio = Instant::now();
            let start = Instant::now();
            let mut pending_outbound: Vec<String> = Vec::new();

            loop {
                // 1. Drain all str0m outputs until Timeout.
                let next_timeout = loop {
                    match rtc.poll_output() {
                        Ok(Output::Timeout(t)) => break t,
                        Ok(Output::Transmit(tx)) => {
                            let _ = socket.send_to(&tx.contents, tx.destination).await;
                        }
                        Ok(Output::Event(ev)) => match ev {
                            Event::Connected => {
                                connected = true;
                                if negotiated_h264_pt.is_none() {
                                    negotiated_h264_pt = pick_negotiated_h264_pt(&mut rtc, video_mid);
                                }
                                if opus_pt.is_none() {
                                    opus_pt = pick_opus_pt(&mut rtc, audio_mid);
                                }
                                // The first frame the server decodes must be an IDR with SPS/PPS.
                                mailbox.request_keyframe();
                                let _ = life_tx.send(PeerLifecycle::Connected);
                                // Pre-negotiated DC id=0 is usable as soon as SCTP opens; flush any queued sends.
                                flush_pending(&mut rtc, dc_id, &mut pending_outbound);
                            }
                            Event::ChannelOpen(id, _) if id == dc_id => {
                                dc_open = true;
                                flush_pending(&mut rtc, dc_id, &mut pending_outbound);
                            }
                            Event::ChannelData(cd) => {
                                dc_open = true;
                                if cd.data.len() <= MAX_EVENT_BYTES {
                                    let _ = dc_in_tx.send(cd.data).await;
                                }
                            }
                            Event::ChannelClose(id) if id == dc_id => {
                                // Drop dc_in_tx so the session can report an unexpected close.
                                rtc.disconnect();
                                return;
                            }
                            Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                                disconnect_epoch += 1;
                                let _ = life_tx
                                    .send(PeerLifecycle::Disconnected { epoch: disconnect_epoch });
                            }
                            Event::KeyframeRequest(req) if req.mid == video_mid => {
                                mailbox.request_keyframe();
                                let _ = diag_tx.try_send(serde_json::json!({
                                    "event": "keyframe_request", "kind": format!("{:?}", req.kind)
                                }));
                            }
                            Event::MediaEgressStats(st) => {
                                let kind = if st.mid == video_mid { "video" } else if st.mid == audio_mid { "audio" } else { "other" };
                                let _ = diag_tx.try_send(serde_json::json!({
                                    "event": "egress_stats", "kind": kind, "bytes": st.bytes,
                                    "packets": st.packets, "plis": st.plis, "firs": st.firs,
                                    "nacks": st.nacks, "rtt_ms": st.rtt.map(|d| d.as_millis() as u64),
                                    "loss": st.loss,
                                }));
                            }
                            Event::MediaData(md) => {
                                media_in_frames += 1;
                                if media_in_frames == 1 || media_in_frames % 250 == 0 {
                                    let _ = diag_tx.try_send(serde_json::json!({
                                        "event": "media_in", "mid": md.mid.to_string(),
                                        "frames": media_in_frames, "bytes": md.data.len(),
                                    }));
                                }
                            }
                            Event::IceConnectionStateChange(IceConnectionState::Completed) => {
                                connected = true;
                                let _ = life_tx.send(PeerLifecycle::Connected);
                            }
                            _ => {}
                        },
                        Err(_) => {
                            let _ = life_tx.send(PeerLifecycle::Failed);
                            return;
                        }
                    }
                };

                if *shutdown_rx.borrow() || !rtc.is_alive() {
                    rtc.disconnect();
                    return;
                }

                // Silent Opus keeps the audio track alive at 20 ms cadence once connected.
                if connected && std::env::var_os("BUNGEE_DEBUG_NO_AUDIO").is_none() {
                    if opus_pt.is_none() {
                        opus_pt = pick_opus_pt(&mut rtc, audio_mid);
                    }
                    let now = Instant::now();
                    if let Some(pt) = opus_pt {
                        // Don't replay an entire backlog after a suspended Mac wakes.
                        if now.saturating_duration_since(next_audio) > AUDIO_FRAME {
                            next_audio = now;
                        }
                        if next_audio <= now {
                            let ts = MediaTime::new(audio_ts, str0m::media::Frequency::FORTY_EIGHT_KHZ);
                            if let Some(w) = rtc.writer(audio_mid) {
                                let _ = w.write(pt, next_audio, ts, OPUS_SILENCE_20MS.to_vec());
                            }
                            audio_ts += 960;
                            next_audio += AUDIO_FRAME;
                        }
                    }
                }
                let audio_on = connected && opus_pt.is_some() && std::env::var_os("BUNGEE_DEBUG_NO_AUDIO").is_none();
                let wake = if audio_on { next_timeout.min(next_audio) } else { next_timeout };
                let sleep_dur = wake.saturating_duration_since(Instant::now());
                let timer = tokio::time::sleep(sleep_dur);
                tokio::pin!(timer);

                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => {
                        rtc.disconnect();
                        return;
                    }
                    recv = socket.recv_from(&mut recv_buf) => {
                        if let Ok((n, src)) = recv {
                            if let Ok(contents) = recv_buf[..n].try_into() {
                                let input = Input::Receive(
                                    Instant::now(),
                                    Receive {
                                        proto: Protocol::Udp,
                                        source: src,
                                        destination: local_addr,
                                        contents,
                                    },
                                );
                                if rtc.handle_input(input).is_err() {
                                    let _ = life_tx.send(PeerLifecycle::Failed);
                                    return;
                                }
                            }
                        }
                    }
                    frame = mailbox.take(), if connected => {
                        if negotiated_h264_pt.is_none() {
                            negotiated_h264_pt = pick_negotiated_h264_pt(&mut rtc, video_mid);
                        }
                        if let Some(pt) = negotiated_h264_pt {
                            let elapsed_us = frame.timestamps.captured_mono.saturating_duration_since(start).as_micros() as u64;
                            let rtp_ts = MediaTime::new((elapsed_us * 90) / 1_000, str0m::media::Frequency::NINETY_KHZ);
                            if let Some(writer) = rtc.writer(video_mid) {
                                let capture_wall = std::time::UNIX_EPOCH
                                    + Duration::from_millis(frame.timestamps.captured_ntp_ms);
                                let writer = writer.abs_capture_time(AbsCaptureTime {
                                    capture_time: capture_wall,
                                    clock_offset: None,
                                });
                                // Carry REAL capture wallclock (`captured_mono`) directly into RTP!
                                if writer.write(pt, frame.timestamps.captured_mono, rtp_ts, frame.annex_b).is_ok() {
                                    mailbox.mark_delivered(frame.timestamps.captured_mono);
                                }
                            }
                        }
                    }
                    Some(msg) = dc_out_rx.recv() => {
                        if connected || dc_open {
                            if let Some(mut ch) = rtc.channel(dc_id) {
                                if !ch.write(false, msg.as_bytes()).unwrap_or(false) {
                                    pending_outbound.push(msg);
                                }
                            } else {
                                pending_outbound.push(msg);
                            }
                        } else {
                            pending_outbound.push(msg);
                        }
                    }
                    _ = &mut timer => {
                        if rtc.handle_input(Input::Timeout(Instant::now())).is_err() {
                            let _ = life_tx.send(PeerLifecycle::Failed);
                            return;
                        }
                        if connected || dc_open {
                            flush_pending(&mut rtc, dc_id, &mut pending_outbound);
                        }
                    }
                }
            }
        });

        Ok(PeerHandle {
            dc_rx: dc_in_rx,
            dc_tx: dc_out_tx,
            lifecycle: life_rx,
            diag_rx,
            shutdown_tx,
            task: Some(task),
        })
    }
}

fn pick_negotiated_h264_pt(rtc: &mut Rtc, mid: Mid) -> Option<Pt> {
    let writer = rtc.writer(mid)?;
    let mut fallback: Option<Pt> = None;
    for p in writer.payload_params() {
        if p.spec().codec == Codec::H264 {
            if matches!(p.spec().format.profile_level_id, Some(0x42001f) | Some(0x42e01f)) {
                return Some(p.pt());
            }
            if fallback.is_none() {
                fallback = Some(p.pt());
            }
        }
    }
    fallback
}

fn pick_opus_pt(rtc: &mut Rtc, mid: Mid) -> Option<Pt> {
    let writer = rtc.writer(mid)?;
    let pt = writer
        .payload_params()
        .find(|p| p.spec().codec == Codec::Opus)
        .map(|p| p.pt());
    pt
}

fn flush_pending(rtc: &mut Rtc, dc_id: ChannelId, pending: &mut Vec<String>) {
    if pending.is_empty() {
        return;
    }
    let Some(mut ch) = rtc.channel(dc_id) else {
        return;
    };
    let mut keep = Vec::new();
    for msg in pending.drain(..) {
        if !ch.write(false, msg.as_bytes()).unwrap_or(false) {
            keep.push(msg);
        }
    }
    *pending = keep;
}

fn discover_local_ip() -> Option<IpAddr> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    Some(sock.local_addr().ok()?.ip())
}

/// Real in-process loopback `str0m` peer acting as the remote server for offline E2E tests:
/// - Accepts client SDP offer and pre-opens SCTP stream 0
/// - Sends `session.created` immediately upon connection (regression test for early stream-0)
/// - Counts received H.264 video frames & captures client DC responses
pub struct LoopbackMockServer {
    pub answer_sdp: String,
    pub video_frames_rx: Arc<std::sync::atomic::AtomicU64>,
    pub client_messages: Arc<std::sync::Mutex<Vec<String>>>,
    pub server_tx: mpsc::Sender<String>,
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl LoopbackMockServer {
    pub async fn start_for_offer(offer_sdp: &str, early_greeting: String) -> Result<Self, RtcError> {
        let socket = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).await?;
        let local_addr = socket.local_addr()?;

        let mut rtc = Rtc::builder()
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .build(Instant::now());

        let cand = Candidate::host(local_addr, Protocol::Udp)
            .map_err(|e| RtcError::Transport(e.to_string()))?;
        rtc.add_local_candidate(cand);

        let offer = SdpOffer::from_sdp_string(offer_sdp)
            .map_err(|e| RtcError::Transport(format!("bad offer: {e}")))?;
        let answer = rtc
            .sdp_api()
            .accept_offer(offer)
            .map_err(|e| RtcError::Transport(format!("accept_offer failed: {e}")))?;

        // Pre-negotiated stream 0 on server side too.
        let server_dc_id = rtc.direct_api().create_data_channel(ChannelConfig {
            label: String::new(),
            ordered: true,
            reliability: Reliability::Reliable,
            negotiated: Some(0),
            protocol: String::new(),
        });

        let video_frames_rx = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let v_cnt = Arc::clone(&video_frames_rx);
        let client_messages = Arc::new(std::sync::Mutex::new(Vec::new()));
        let msg_log = Arc::clone(&client_messages);
        let (server_tx, mut server_rx) = mpsc::channel::<String>(64);
        let (shutdown, mut shutdown_rx) = watch::channel(false);

        let task = tokio::spawn(async move {
            let mut buf = vec![0u8; 65_536];
            let mut greeted = false;
            let mut queue = vec![early_greeting];
            loop {
                let next_timeout = loop {
                    match rtc.poll_output() {
                        Ok(Output::Timeout(t)) => break t,
                        Ok(Output::Transmit(tx)) => {
                            let _ = socket.send_to(&tx.contents, tx.destination).await;
                        }
                        Ok(Output::Event(ev)) => match ev {
                            Event::Connected | Event::ChannelOpen(_, _) => {
                                if !greeted {
                                    greeted = true;
                                }
                                flush_pending(&mut rtc, server_dc_id, &mut queue);
                            }
                            Event::ChannelData(cd) => {
                                if let Ok(s) = String::from_utf8(cd.data) {
                                    msg_log.lock().unwrap().push(s);
                                }
                            }
                            Event::MediaData(md) => {
                                if !md.data.is_empty() {
                                    v_cnt.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                }
                            }
                            _ => {}
                        },
                        Err(_) => return,
                    }
                };
                if *shutdown_rx.borrow() || !rtc.is_alive() {
                    rtc.disconnect();
                    return;
                }
                if greeted && !queue.is_empty() {
                    flush_pending(&mut rtc, server_dc_id, &mut queue);
                }
                let sleep_dur = next_timeout.saturating_duration_since(Instant::now());
                let timer = tokio::time::sleep(sleep_dur);
                tokio::pin!(timer);

                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => {
                        rtc.disconnect();
                        return;
                    }
                    recv = socket.recv_from(&mut buf) => {
                        if let Ok((n, src)) = recv {
                            if let Ok(contents) = buf[..n].try_into() {
                                let _ = rtc.handle_input(Input::Receive(
                                    Instant::now(),
                                    Receive {
                                        proto: Protocol::Udp,
                                        source: src,
                                        destination: local_addr,
                                        contents,
                                    },
                                ));
                            }
                        }
                    }
                    Some(msg) = server_rx.recv() => {
                        queue.push(msg);
                        if greeted {
                            flush_pending(&mut rtc, server_dc_id, &mut queue);
                        }
                    }
                    _ = &mut timer => {
                        let _ = rtc.handle_input(Input::Timeout(Instant::now()));
                    }
                }
            }
        });

        Ok(Self {
            answer_sdp: answer.to_sdp_string(),
            video_frames_rx,
            client_messages,
            server_tx,
            shutdown,
            task,
        })
    }

    pub async fn stop(self) {
        let _ = self.shutdown.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(1), self.task).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bungee_capture::videotoolbox::encode_synthetic_fiducial_sequence;
    use bungee_protocol::wire::parse_server_event;
    use std::sync::atomic::Ordering;

    #[tokio::test]
    async fn loopback_str0m_handles_early_stream0_session_created_and_delivers_real_h264_rtp() {
        let mailbox = LatestFrameMailbox::new();
        let offer = PreparedOffer::create(true).await.unwrap();
        let greeting = r#"{"type":"session.created","session":{"id":"sess_loop_1"}}"#.to_string();
        let server = LoopbackMockServer::start_for_offer(&offer.sdp, greeting).await.unwrap();

        let mut peer = offer.connect(&server.answer_sdp, mailbox.clone()).unwrap();

        // 1. Verify pre-negotiated stream-0 receives early `session.created` without race.
        let first_msg = tokio::time::timeout(Duration::from_secs(5), peer.dc_rx.recv())
            .await
            .expect("timed out waiting for early stream-0 greeting")
            .expect("dc closed");
        let parsed = parse_server_event(&first_msg).unwrap();
        assert!(matches!(parsed, bungee_protocol::wire::ServerEvent::SessionCreated { .. }));

        // 2. Push real VideoToolbox H.264 Constrained Baseline L3.1 frames and assert remote receives them.
        let frames = encode_synthetic_fiducial_sequence(320, 180, 10.0, 4).unwrap();
        for f in frames {
            mailbox.push(f);
            tokio::time::sleep(Duration::from_millis(60)).await;
        }

        let got_video = tokio::time::timeout(Duration::from_secs(3), async {
            while server.video_frames_rx.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            server.video_frames_rx.load(Ordering::SeqCst)
        })
        .await
        .expect("remote loopback peer did not receive H.264 RTP frames");
        assert!(got_video >= 1);

        peer.close().await;
        server.stop().await;
    }
}

