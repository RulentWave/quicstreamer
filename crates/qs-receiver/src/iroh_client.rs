use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicU8, AtomicU16, AtomicU32, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use bytes::{BufMut, Bytes, BytesMut};
use iroh::{
    Endpoint,
    endpoint::{Connection, QuicTransportConfig, presets},
};
use qs_proto::{
    ALPN, AudioCodec, AudioConfig, ClientControl, ConnectionPath, FLAG_KEYFRAME, FrameReassembler,
    KeyframeReason, MediaKind, ReassembleOutcome, ServerControl, SessionTicket, VideoCodec,
    VideoConfig,
    control::{MAX_VIEWER_NAME_BYTES, MAX_VIEWER_NAME_CHARS},
    read_control_msg, write_control_msg,
};
use tokio::sync::{Mutex, Notify, mpsc};
use tokio::task::JoinSet;
use tokio::time::MissedTickBehavior;
use tracing::{debug, info, warn};

const DATAGRAM_RECV_BUF: usize = 4 * 1024 * 1024;
const DATAGRAM_SEND_BUF: usize = 2 * 1024 * 1024;
const STATS_INTERVAL: Duration = Duration::from_millis(500);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const PLI_THROTTLE: Duration = Duration::from_millis(250);
const MAX_PENDING_PINGS: usize = 16;

fn selected_connection_path(conn: &Connection) -> ConnectionPath {
    let paths = conn.paths();
    ConnectionPath::select_from(
        paths
            .iter()
            .filter(|p| p.is_selected())
            .map(|p| (true, p.remote_addr().clone())),
    )
}

#[derive(Debug, Clone)]
pub struct SessionOptions {
    pub ticket: String,
    pub viewer_name: Option<String>,
    pub supported_video: Vec<VideoCodec>,
    pub supported_audio: Vec<AudioCodec>,
    pub use_relays: bool,
}

#[derive(Debug, Clone)]
pub enum ClientEvent {
    Status {
        state: &'static str,
        message: String,
    },
    VideoConfig(VideoConfig),
    AudioConfig(Option<AudioConfig>),
    Stats {
        rtt_ms: Option<u32>,
        loss_pct: f32,
        jitter_ms: u16,
        recv_kbps: u32,
        host_bitrate_kbps: u32,
        dropped_frames: u32,
        viewer_count: u16,
        active_codec: Option<VideoCodec>,
        decoded_fps: u16,
        path: ConnectionPath,
    },
    Error(String),
}

/// Binary WebSocket payload sent to `player.js`:
/// `[kind: u8, flags: u8, pts_us: u64 BE, payload...]`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaPayload(pub Bytes);

impl MediaPayload {
    pub fn encode(kind: MediaKind, is_keyframe: bool, pts_us: u64, payload: &[u8]) -> Self {
        let mut buf = BytesMut::with_capacity(10 + payload.len());
        buf.put_u8(kind as u8);
        buf.put_u8(if is_keyframe { FLAG_KEYFRAME } else { 0 });
        buf.put_u64(pts_us);
        buf.put_slice(payload);
        Self(buf.freeze())
    }

    pub fn decode(raw: &[u8]) -> Option<(MediaKind, bool, u64, &[u8])> {
        if raw.len() < 10 {
            return None;
        }
        let kind = MediaKind::from_u8(raw[0])?;
        let is_key = (raw[1] & FLAG_KEYFRAME) != 0;
        let pts_us = u64::from_be_bytes(raw[2..10].try_into().ok()?);
        Some((kind, is_key, pts_us, &raw[10..]))
    }
}

#[derive(Debug)]
pub enum ConnectionCommand {
    RequestKeyframe(KeyframeReason),
    DecodedFps(u16),
    Disconnect,
}

/// Separate bounded video & audio channels keeping queue depth strictly `<100ms`.
#[derive(Clone)]
pub struct MediaChannels {
    pub video_tx: mpsc::Sender<MediaPayload>,
    pub audio_tx: mpsc::Sender<MediaPayload>,
}

/// Exponential reconnect backoff that resets cleanly after a healthy connection.
#[derive(Debug, Clone)]
pub struct ReconnectBackoff {
    initial_ms: u64,
    max_ms: u64,
    current_ms: u64,
}

impl Default for ReconnectBackoff {
    fn default() -> Self {
        Self::new(500, 5_000)
    }
}

impl ReconnectBackoff {
    pub const fn new(initial_ms: u64, max_ms: u64) -> Self {
        Self {
            initial_ms,
            max_ms,
            current_ms: initial_ms,
        }
    }

    pub fn next_delay(&mut self) -> Duration {
        let d = Duration::from_millis(self.current_ms);
        self.current_ms = (self.current_ms.saturating_mul(2)).min(self.max_ms);
        d
    }

    pub fn reset(&mut self) {
        self.current_ms = self.initial_ms;
    }
}

/// Monotonic RTT tracker matching Pong nonces against outstanding Ping timestamps.
#[derive(Debug, Default)]
pub struct PingTracker {
    pending: HashMap<u64, Instant>,
    smoothed_rtt_ms: Option<u32>,
}

impl PingTracker {
    pub fn record_ping(&mut self, nonce: u64, sent_at: Instant) {
        if self.pending.len() >= MAX_PENDING_PINGS
            && let Some((&oldest_nonce, _)) = self.pending.iter().min_by_key(|&(_, t)| *t)
        {
            self.pending.remove(&oldest_nonce);
        }
        self.pending.insert(nonce, sent_at);
    }

    pub fn record_pong(&mut self, nonce: u64, received_at: Instant) -> Option<u32> {
        let sent_at = self.pending.remove(&nonce)?;
        let sample_ms = received_at.saturating_duration_since(sent_at).as_millis() as u32;
        let smoothed = match self.smoothed_rtt_ms {
            None => sample_ms,
            Some(prev) => ((f64::from(prev)) * 0.7 + (f64::from(sample_ms)) * 0.3).round() as u32,
        };
        self.smoothed_rtt_ms = Some(smoothed);
        Some(smoothed)
    }

    pub fn rtt_ms(&self) -> Option<u32> {
        self.smoothed_rtt_ms
    }
}

/// Priority-preserving, coalesced PLI signal with separate urgent/throttled wakeups
/// so throttled `PacketLoss` retries never downgrade `Initial`/`Manual` or spin during cooldown.
struct PliSignal {
    /// 0 = None, 1 = PacketLoss, 2 = DecoderReset, 3 = Manual, 4 = Initial
    priority: AtomicU8,
    urgent_notify: Notify,
    throttled_notify: Notify,
}

impl PliSignal {
    fn new() -> Self {
        Self {
            priority: AtomicU8::new(0),
            urgent_notify: Notify::new(),
            throttled_notify: Notify::new(),
        }
    }

    fn encode(reason: KeyframeReason) -> u8 {
        match reason {
            KeyframeReason::PacketLoss => 1,
            KeyframeReason::DecoderReset => 2,
            KeyframeReason::Manual => 3,
            KeyframeReason::Initial => 4,
        }
    }

    fn decode(code: u8) -> Option<KeyframeReason> {
        match code {
            1 => Some(KeyframeReason::PacketLoss),
            2 => Some(KeyframeReason::DecoderReset),
            3 => Some(KeyframeReason::Manual),
            4 => Some(KeyframeReason::Initial),
            _ => None,
        }
    }

    fn is_urgent(reason: KeyframeReason) -> bool {
        matches!(reason, KeyframeReason::Initial | KeyframeReason::Manual)
    }

    fn trigger(&self, reason: KeyframeReason) {
        let code = Self::encode(reason);
        self.priority.fetch_max(code, Ordering::AcqRel);
        if Self::is_urgent(reason) {
            self.urgent_notify.notify_one();
        } else {
            self.throttled_notify.notify_one();
        }
    }

    fn take(&self) -> Option<KeyframeReason> {
        let code = self.priority.swap(0, Ordering::AcqRel);
        Self::decode(code)
    }

    fn peek(&self) -> Option<KeyframeReason> {
        Self::decode(self.priority.load(Ordering::Acquire))
    }
}

pub fn validate_viewer_name(name: Option<&str>) -> Result<Option<String>, String> {
    let Some(trimmed) = name.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if trimmed.len() > MAX_VIEWER_NAME_BYTES || trimmed.chars().count() > MAX_VIEWER_NAME_CHARS {
        return Err(format!(
            "Display name too long (max {MAX_VIEWER_NAME_CHARS} characters / {MAX_VIEWER_NAME_BYTES} bytes)"
        ));
    }
    Ok(Some(trimmed.to_string()))
}

pub fn now_unix_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

pub async fn build_client_endpoint(use_relays: bool) -> Result<Endpoint> {
    let tc = QuicTransportConfig::builder()
        .datagram_receive_buffer_size(Some(DATAGRAM_RECV_BUF))
        .datagram_send_buffer_size(DATAGRAM_SEND_BUF)
        .build();
    let builder = if use_relays {
        Endpoint::builder(presets::N0)
    } else {
        Endpoint::builder(presets::Minimal)
    };
    builder
        .alpns(vec![ALPN.to_vec()])
        .transport_config(tc)
        .bind()
        .await
        .context("failed to bind Iroh endpoint")
}

/// Runs the receiver session with automatic reconnect until `Disconnect` is received.
pub async fn run_receiver_session(
    opts: SessionOptions,
    mut cmd_rx: mpsc::Receiver<ConnectionCommand>,
    event_tx: mpsc::Sender<ClientEvent>,
    media_channels: MediaChannels,
) {
    let ticket = match SessionTicket::decode(&opts.ticket) {
        Ok(t) => t,
        Err(err) => {
            let _ = event_tx
                .send(ClientEvent::Error(format!("Invalid ticket: {err}")))
                .await;
            return;
        }
    };

    let viewer_name = match validate_viewer_name(opts.viewer_name.as_deref()) {
        Ok(n) => n,
        Err(msg) => {
            let _ = event_tx.send(ClientEvent::Error(msg)).await;
            return;
        }
    };
    let mut opts = opts;
    opts.viewer_name = viewer_name;

    let endpoint = match build_client_endpoint(opts.use_relays).await {
        Ok(ep) => ep,
        Err(err) => {
            let _ = event_tx
                .send(ClientEvent::Error(format!("Endpoint error: {err}")))
                .await;
            return;
        }
    };

    let mut backoff = ReconnectBackoff::default();
    loop {
        let _ = event_tx
            .send(ClientEvent::Status {
                state: "connecting",
                message: "Connecting to host over Iroh...".into(),
            })
            .await;

        match run_single_connection(
            &endpoint,
            &ticket,
            &opts,
            &mut cmd_rx,
            &event_tx,
            &media_channels,
        )
        .await
        {
            Ok(SessionExit::UserDisconnect) => {
                let _ = event_tx
                    .send(ClientEvent::Status {
                        state: "disconnected",
                        message: "Disconnected".into(),
                    })
                    .await;
                break;
            }
            Ok(SessionExit::Rejected(reason)) => {
                let _ = event_tx
                    .send(ClientEvent::Error(format!(
                        "Host rejected connection: {reason}"
                    )))
                    .await;
                break;
            }
            Ok(SessionExit::ConnectionLost {
                reason,
                was_connected,
            }) => {
                if was_connected {
                    backoff.reset();
                }
                let delay = backoff.next_delay();
                warn!(
                    "Connection lost ({reason}); reconnecting in {}ms",
                    delay.as_millis()
                );
                let _ = event_tx
                    .send(ClientEvent::Status {
                        state: "reconnecting",
                        message: format!("Connection lost ({reason}), retrying..."),
                    })
                    .await;
                if wait_or_disconnect(delay, &mut cmd_rx, &event_tx).await {
                    break;
                }
            }
            Err(err) => {
                let delay = backoff.next_delay();
                warn!(
                    "Connect attempt failed: {err:#}; retrying in {}ms",
                    delay.as_millis()
                );
                let _ = event_tx
                    .send(ClientEvent::Status {
                        state: "reconnecting",
                        message: format!("Retrying ({err})..."),
                    })
                    .await;
                if wait_or_disconnect(delay, &mut cmd_rx, &event_tx).await {
                    break;
                }
            }
        }
    }

    endpoint.close().await;
}

async fn wait_or_disconnect(
    delay: Duration,
    cmd_rx: &mut mpsc::Receiver<ConnectionCommand>,
    event_tx: &mpsc::Sender<ClientEvent>,
) -> bool {
    let sleep = tokio::time::sleep(delay);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            _ = &mut sleep => return false,
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(ConnectionCommand::Disconnect) | None => {
                        let _ = event_tx.send(ClientEvent::Status {
                            state: "disconnected",
                            message: "Disconnected".into(),
                        }).await;
                        return true;
                    }
                    Some(_) => {}
                }
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SessionExit {
    UserDisconnect,
    Rejected(String),
    ConnectionLost { reason: String, was_connected: bool },
}

enum TaskExit {
    Rejected(String),
    Control(String),
    Datagram(String),
    Writer(String),
    Stats(String),
}

const HEALTHY_SESSION_THRESHOLD: Duration = Duration::from_secs(5);

fn map_task_exit(exit: TaskExit, connected_for: Duration) -> SessionExit {
    let was_connected = connected_for >= HEALTHY_SESSION_THRESHOLD;
    match exit {
        TaskExit::Rejected(reason) => SessionExit::Rejected(reason),
        TaskExit::Control(r) => SessionExit::ConnectionLost {
            reason: format!("control: {r}"),
            was_connected,
        },
        TaskExit::Datagram(r) => SessionExit::ConnectionLost {
            reason: format!("datagram: {r}"),
            was_connected,
        },
        TaskExit::Writer(r) => SessionExit::ConnectionLost {
            reason: format!("writer: {r}"),
            was_connected,
        },
        TaskExit::Stats(r) => SessionExit::ConnectionLost {
            reason: format!("stats: {r}"),
            was_connected,
        },
    }
}

async fn handshake(
    endpoint: &Endpoint,
    ticket: &SessionTicket,
    opts: &SessionOptions,
) -> Result<(
    Connection,
    iroh::endpoint::SendStream,
    iroh::endpoint::RecvStream,
    ServerControl,
)> {
    let conn = endpoint
        .connect(ticket.addr.clone(), ALPN)
        .await
        .context("could not connect to host")?;
    let (mut send_ctrl, mut recv_ctrl) = conn
        .open_bi()
        .await
        .context("could not open control stream")?;

    let hello = ClientControl::Hello {
        session_token: ticket.session_token,
        viewer_name: opts.viewer_name.clone(),
        supported_video: if opts.supported_video.is_empty() {
            vec![VideoCodec::H264]
        } else {
            opts.supported_video.clone()
        },
        supported_audio: opts.supported_audio.clone(),
    };
    write_control_msg(&mut send_ctrl, &hello)
        .await
        .context("failed to send Hello")?;

    let welcome: ServerControl = read_control_msg(&mut recv_ctrl)
        .await
        .context("failed to read Welcome")?;
    Ok((conn, send_ctrl, recv_ctrl, welcome))
}

async fn run_single_connection(
    endpoint: &Endpoint,
    ticket: &SessionTicket,
    opts: &SessionOptions,
    cmd_rx: &mut mpsc::Receiver<ConnectionCommand>,
    event_tx: &mpsc::Sender<ClientEvent>,
    media_channels: &MediaChannels,
) -> Result<SessionExit> {
    let (conn, mut send_ctrl, mut recv_ctrl, welcome) =
        tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake(endpoint, ticket, opts))
            .await
            .context("handshake timed out")??;

    let (viewer_id, active_video, active_audio, initial_viewer_count) = match welcome {
        ServerControl::Welcome {
            viewer_id,
            active_video,
            active_audio,
            viewer_count,
        } => (viewer_id, active_video, active_audio, viewer_count),
        ServerControl::Rejected { reason } => return Ok(SessionExit::Rejected(reason)),
        other => return Err(anyhow!("unexpected handshake response: {other:?}")),
    };

    let connected_at = Instant::now();
    let initial_path = selected_connection_path(&conn);
    info!(
        "Connected as viewer #{viewer_id} ({initial_viewer_count} viewer(s) total, path {})",
        initial_path.label()
    );
    match &initial_path {
        ConnectionPath::Relay(_) => {
            warn!(
                "Connected via {} (direct hole-punching may upgrade or may be rate-limited)",
                initial_path.label()
            );
        }
        ConnectionPath::Unknown => {
            warn!("Connected with no selected transport path yet");
        }
        ConnectionPath::Direct(_) | ConnectionPath::Custom(_) => {}
    }
    let _ = event_tx
        .send(ClientEvent::Status {
            state: "connected",
            message: format!("Connected (viewer #{viewer_id})"),
        })
        .await;

    let active_codec = Arc::new(Mutex::new(active_video.as_ref().map(|v| v.codec)));
    let host_bitrate_kbps = Arc::new(AtomicU32::new(0));
    let viewer_count = Arc::new(AtomicU16::new(initial_viewer_count));
    let decoded_fps = Arc::new(AtomicU16::new(0));
    let total_dropped = Arc::new(AtomicU32::new(0));
    let pending_codec = Arc::new(Mutex::new(active_video.as_ref().map(|v| v.codec.id())));
    let pings = Arc::new(Mutex::new(PingTracker::default()));
    let reassembler = Arc::new(Mutex::new(FrameReassembler::new()));
    if let Some(ref v) = active_video {
        reassembler
            .lock()
            .await
            .set_expected_video_codec(v.codec.id());
    }
    let pli_signal = Arc::new(PliSignal::new());
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<ClientControl>(32);

    if let Some(v) = active_video {
        let _ = event_tx.send(ClientEvent::VideoConfig(v)).await;
    }
    if active_audio.is_some() {
        let _ = event_tx.send(ClientEvent::AudioConfig(active_audio)).await;
    }

    pli_signal.trigger(KeyframeReason::Initial);

    let mut tasks = JoinSet::new();

    // 1. Single-owner control writer task: never spins during PLI cooldown and never
    //    starves `ctrl_rx` (pings/stats).
    let writer_pli = Arc::clone(&pli_signal);
    let writer_reasm = Arc::clone(&reassembler);
    tasks.spawn(async move {
        let mut last_pli: Option<Instant> = None;
        loop {
            let now = Instant::now();
            let next_pli_at = last_pli.and_then(|t| t.checked_add(PLI_THROTTLE));
            let cooling_down = next_pli_at.is_some_and(|ready| now < ready);

            // Check urgent PLIs first, then drain queued control messages.
            if let Some(reason) = writer_pli.peek()
                && (PliSignal::is_urgent(reason) || !cooling_down)
                && let Some(taken) = writer_pli.take()
            {
                last_pli = Some(now);
                let last_good = writer_reasm.lock().await.last_good_video_frame_id();
                let msg = ClientControl::RequestKeyframe {
                    last_good_frame_id: last_good,
                    reason: taken,
                };
                if let Err(err) = write_control_msg(&mut send_ctrl, &msg).await {
                    return TaskExit::Writer(err.to_string());
                }
                continue;
            }

            if cooling_down {
                let wake_at = next_pli_at.unwrap();
                tokio::select! {
                    biased;
                    msg = ctrl_rx.recv() => {
                        let Some(m) = msg else { return TaskExit::Writer("control channel closed".into()); };
                        if let Err(err) = write_control_msg(&mut send_ctrl, &m).await {
                            return TaskExit::Writer(err.to_string());
                        }
                    }
                    _ = writer_pli.urgent_notify.notified() => {}
                    _ = tokio::time::sleep_until(wake_at.into()) => {}
                }
            } else {
                tokio::select! {
                    biased;
                    msg = ctrl_rx.recv() => {
                        let Some(m) = msg else { return TaskExit::Writer("control channel closed".into()); };
                        if let Err(err) = write_control_msg(&mut send_ctrl, &m).await {
                            return TaskExit::Writer(err.to_string());
                        }
                    }
                    _ = writer_pli.urgent_notify.notified() => {}
                    _ = writer_pli.throttled_notify.notified() => {}
                }
            }
        }
    });

    // 2. Control reader task.
    let ctrl_event_tx = event_tx.clone();
    let ctrl_codec = Arc::clone(&active_codec);
    let ctrl_host_br = Arc::clone(&host_bitrate_kbps);
    let ctrl_viewers = Arc::clone(&viewer_count);
    let ctrl_pings = Arc::clone(&pings);
    let ctrl_pending_codec = Arc::clone(&pending_codec);
    let ctrl_reasm = Arc::clone(&reassembler);
    tasks.spawn(async move {
        loop {
            match read_control_msg::<_, ServerControl>(&mut recv_ctrl).await {
                Ok(ServerControl::VideoConfigChanged(cfg)) => {
                    *ctrl_codec.lock().await = Some(cfg.codec);
                    *ctrl_pending_codec.lock().await = Some(cfg.codec.id());
                    ctrl_reasm
                        .lock()
                        .await
                        .set_expected_video_codec(cfg.codec.id());
                    let _ = ctrl_event_tx.send(ClientEvent::VideoConfig(cfg)).await;
                }
                Ok(ServerControl::AudioConfigChanged(cfg)) => {
                    let _ = ctrl_event_tx.send(ClientEvent::AudioConfig(cfg)).await;
                }
                Ok(ServerControl::Pong { nonce, .. }) => {
                    ctrl_pings.lock().await.record_pong(nonce, Instant::now());
                }
                Ok(ServerControl::HostStats {
                    active_bitrate_kbps,
                    viewer_count,
                    active_codec,
                }) => {
                    ctrl_host_br.store(active_bitrate_kbps, Ordering::Relaxed);
                    ctrl_viewers.store(viewer_count, Ordering::Relaxed);
                    *ctrl_codec.lock().await = Some(active_codec);
                }
                Ok(ServerControl::Rejected { reason }) => {
                    return TaskExit::Rejected(reason);
                }
                Ok(ServerControl::Welcome { .. }) => {}
                Err(err) => {
                    return TaskExit::Control(err.to_string());
                }
            }
        }
    });

    // 3. Hot datagram receive task (separate video/audio channels, zero control I/O).
    let dg_conn = conn.clone();
    let dg_video_tx = media_channels.video_tx.clone();
    let dg_audio_tx = media_channels.audio_tx.clone();
    let dg_reassembler = Arc::clone(&reassembler);
    let dg_pli = Arc::clone(&pli_signal);
    let dg_dropped = Arc::clone(&total_dropped);
    tasks.spawn(async move {
        loop {
            let datagram = match dg_conn.read_datagram().await {
                Ok(d) => d,
                Err(err) => return TaskExit::Datagram(err.to_string()),
            };
            let now = Instant::now();
            let outcome = {
                let mut r = dg_reassembler.lock().await;
                match r.push_datagram(datagram, now) {
                    Ok(out) => out,
                    Err(err) => {
                        debug!("Ignoring bad datagram: {err}");
                        continue;
                    }
                }
            };

            match outcome {
                ReassembleOutcome::Incomplete | ReassembleOutcome::Dropped => {}
                ReassembleOutcome::NeedsKeyframe { .. } => {
                    dg_pli.trigger(KeyframeReason::PacketLoss);
                }
                ReassembleOutcome::Frame(frame) => {
                    let kind = frame.kind;
                    let payload =
                        MediaPayload::encode(kind, frame.is_keyframe, frame.pts_us, &frame.payload);
                    match kind {
                        MediaKind::Video => {
                            if dg_video_tx.try_send(payload).is_err() {
                                dg_dropped.fetch_add(1, Ordering::Relaxed);
                                dg_reassembler.lock().await.request_keyframe_resync();
                                dg_pli.trigger(KeyframeReason::PacketLoss);
                            }
                        }
                        MediaKind::Audio => {
                            let _ = dg_audio_tx.try_send(payload);
                        }
                    }
                }
            }
        }
    });

    // 4. Periodic telemetry & ping task (starts after one full interval, skips missed ticks).
    let stats_conn = conn.clone();
    let stats_ctrl_tx = ctrl_tx.clone();
    let stats_reassembler = Arc::clone(&reassembler);
    let stats_event_tx = event_tx.clone();
    let stats_pings = Arc::clone(&pings);
    let stats_fps = Arc::clone(&decoded_fps);
    let stats_dropped = Arc::clone(&total_dropped);
    let stats_host_br = Arc::clone(&host_bitrate_kbps);
    let stats_viewers = Arc::clone(&viewer_count);
    let stats_codec = Arc::clone(&active_codec);
    tasks.spawn(async move {
        let mut last_path = initial_path;
        let mut last_tick = Instant::now();
        let mut ticker =
            tokio::time::interval_at((last_tick + STATS_INTERVAL).into(), STATS_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut nonce = 0u64;
        loop {
            ticker.tick().await;
            let now = Instant::now();
            let elapsed_s = now
                .saturating_duration_since(last_tick)
                .as_secs_f64()
                .max(0.1);
            last_tick = now;

            nonce = nonce.wrapping_add(1);
            let win = stats_reassembler.lock().await.take_stats_window();
            let dropped =
                stats_dropped.fetch_add(win.dropped_frames, Ordering::Relaxed) + win.dropped_frames;
            let loss_permille = win.loss_permille();
            let recv_kbps = ((win.received_bytes as f64 * 8.0) / elapsed_s / 1000.0) as u32;
            let rtt = {
                let mut tracker = stats_pings.lock().await;
                tracker.record_ping(nonce, now);
                tracker.rtt_ms()
            };
            let fps = stats_fps.load(Ordering::Relaxed);

            let ping = ClientControl::Ping {
                nonce,
                client_time_us: now_unix_us(),
            };
            if stats_ctrl_tx.try_send(ping).is_err() {
                debug!("Control channel full while queuing Ping");
            }
            let report = ClientControl::ReceiverStats {
                rtt_ms: rtt,
                loss_permille,
                jitter_ms: win.jitter_ms,
                recv_kbps,
                dropped_frames: dropped,
                decoded_fps: fps,
            };
            if stats_ctrl_tx.try_send(report).is_err() {
                debug!("Control channel full while queuing ReceiverStats");
            }

            let path = selected_connection_path(&stats_conn);
            if path != last_path {
                if path.is_degraded() {
                    warn!(
                        "Connection path changed: {} -> {}",
                        last_path.label(),
                        path.label()
                    );
                } else {
                    info!(
                        "Connection path changed: {} -> {}",
                        last_path.label(),
                        path.label()
                    );
                }
                last_path = path.clone();
            }

            let codec = *stats_codec.lock().await;
            if stats_event_tx
                .send(ClientEvent::Stats {
                    rtt_ms: rtt,
                    loss_pct: (loss_permille as f32) / 10.0,
                    jitter_ms: win.jitter_ms,
                    recv_kbps,
                    host_bitrate_kbps: stats_host_br.load(Ordering::Relaxed),
                    dropped_frames: dropped,
                    viewer_count: stats_viewers.load(Ordering::Relaxed),
                    active_codec: codec,
                    decoded_fps: fps,
                    path,
                })
                .await
                .is_err()
            {
                return TaskExit::Stats("event channel closed".into());
            }
        }
    });

    let exit = loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(ConnectionCommand::Disconnect) | None => {
                        conn.close(0u32.into(), b"user disconnect");
                        break SessionExit::UserDisconnect;
                    }
                    Some(ConnectionCommand::RequestKeyframe(reason)) => {
                        pli_signal.trigger(reason);
                    }
                    Some(ConnectionCommand::DecodedFps(fps)) => {
                        decoded_fps.store(fps, Ordering::Relaxed);
                    }
                }
            }
            Some(joined) = tasks.join_next() => {
                let connected_for = connected_at.elapsed();
                match joined {
                    Ok(task_exit) => break map_task_exit(task_exit, connected_for),
                    Err(e) => {
                        break SessionExit::ConnectionLost {
                            reason: format!("task panic: {e}"),
                            was_connected: connected_for >= HEALTHY_SESSION_THRESHOLD,
                        };
                    }
                }
            }
        }
    };

    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    Ok(exit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_payload_roundtrip_and_rejects_short() {
        let enc = MediaPayload::encode(MediaKind::Video, true, 987_654_321, &[1, 2, 3, 4]);
        let (kind, key, pts, data) = MediaPayload::decode(&enc.0).unwrap();
        assert_eq!(kind, MediaKind::Video);
        assert!(key);
        assert_eq!(pts, 987_654_321);
        assert_eq!(data, &[1, 2, 3, 4]);
        assert!(MediaPayload::decode(&[1, 0, 0]).is_none());
    }

    #[test]
    fn reconnect_backoff_grows_and_resets() {
        let mut b = ReconnectBackoff::new(500, 2_000);
        assert_eq!(b.next_delay(), Duration::from_millis(500));
        assert_eq!(b.next_delay(), Duration::from_millis(1_000));
        assert_eq!(b.next_delay(), Duration::from_millis(2_000));
        assert_eq!(b.next_delay(), Duration::from_millis(2_000));
        b.reset();
        assert_eq!(b.next_delay(), Duration::from_millis(500));
    }

    #[test]
    fn ping_tracker_is_monotonic_ignores_unknown_and_bounds_map() {
        let mut pt = PingTracker::default();
        let t0 = Instant::now();
        assert_eq!(pt.rtt_ms(), None);
        assert_eq!(pt.record_pong(999, t0), None);

        pt.record_ping(1, t0);
        assert_eq!(pt.record_pong(1, t0 + Duration::from_millis(40)), Some(40));
        assert_eq!(pt.record_pong(1, t0 + Duration::from_millis(100)), None);

        for n in 0..(MAX_PENDING_PINGS as u64 + 5) {
            pt.record_ping(100 + n, t0 + Duration::from_millis(n));
        }
        assert!(pt.pending.len() <= MAX_PENDING_PINGS);
    }

    #[test]
    fn pli_signal_preserves_higher_priority_reason_and_task_exit_maps_rejected() {
        let sig = PliSignal::new();
        sig.trigger(KeyframeReason::Manual);
        sig.trigger(KeyframeReason::PacketLoss);
        assert_eq!(sig.take(), Some(KeyframeReason::Manual));
        assert_eq!(sig.take(), None);

        assert_eq!(
            map_task_exit(TaskExit::Rejected("banned".into()), Duration::from_secs(10)),
            SessionExit::Rejected("banned".into())
        );
        assert_eq!(
            map_task_exit(TaskExit::Control("drop".into()), Duration::from_secs(2)),
            SessionExit::ConnectionLost {
                reason: "control: drop".into(),
                was_connected: false,
            }
        );
        assert_eq!(
            map_task_exit(TaskExit::Control("drop".into()), HEALTHY_SESSION_THRESHOLD),
            SessionExit::ConnectionLost {
                reason: "control: drop".into(),
                was_connected: true,
            }
        );
        assert!(validate_viewer_name(Some("  Alice  ")).unwrap().as_deref() == Some("Alice"));
        assert!(validate_viewer_name(Some(&"x".repeat(MAX_VIEWER_NAME_CHARS + 1))).is_err());
    }
}
