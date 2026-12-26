use std::collections::HashMap;
use std::fmt;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU32, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use bytes::{BufMut, Bytes, BytesMut};
use iroh::{
    Endpoint,
    endpoint::{Connection, QuicTransportConfig, presets},
};
use qs_proto::{
    ALPN, AudioCodec, AudioConfig, ClientControl, ConnectionPath, EpochOrder, EpochUpdate,
    FLAG_KEYFRAME, GateDecision, KeyframeReason, MediaKind, ServerControl, SessionEpoch,
    SessionTicket, StreamWelcome, UNI_STREAM_PREFACE_LEN, VideoCodec, VideoConfig,
    VideoSessionGate, control::MAX_VIEWER_NAME_CHARS, decode_uni_stream_preface, read_control_msg,
    read_media_frame, write_control_msg,
};
use tokio::sync::{Mutex, Notify, Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

const STATS_INTERVAL: Duration = Duration::from_millis(500);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const PLI_THROTTLE: Duration = Duration::from_millis(250);
const MAX_PENDING_PINGS: usize = 16;
const MAX_PENDING_UNI_CLASSIFIERS: usize = 8;
const UNI_TAG_TIMEOUT: Duration = Duration::from_secs(2);
const HEALTHY_SESSION_THRESHOLD: Duration = Duration::from_secs(5);
const WS_MEDIA_HEADER_LEN: usize = 12;

fn selected_connection_path(conn: &Connection) -> ConnectionPath {
    let paths = conn.paths();
    ConnectionPath::select_from(
        paths
            .iter()
            .filter(|p| p.is_selected())
            .map(|p| (true, p.remote_addr().clone())),
    )
}

#[derive(Clone)]
pub struct SessionOptions {
    pub ticket: String,
    pub viewer_name: Option<String>,
    pub supported_video: Vec<VideoCodec>,
    pub supported_audio: Vec<AudioCodec>,
    pub use_relays: bool,
}

impl fmt::Debug for SessionOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionOptions")
            .field("ticket", &"[REDACTED]")
            .field("viewer_name", &self.viewer_name)
            .field("supported_video", &self.supported_video)
            .field("supported_audio", &self.supported_audio)
            .field("use_relays", &self.use_relays)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub enum ClientEvent {
    Status {
        state: &'static str,
        message: String,
    },
    StreamStandby,
    VideoConfig(VideoConfig),
    AudioConfig(Option<AudioConfig>),
    AudioMuteChanged(bool),
    Stats {
        rtt_ms: Option<u32>,
        recv_kbps: u32,
        host_bitrate_kbps: u32,
        dropped_frames: u32,
        viewer_count: u16,
        active_codec: Option<VideoCodec>,
        audio_muted: bool,
        decoded_fps: u16,
        path: ConnectionPath,
    },
    Error(String),
}

/// Binary WebSocket payload sent to `player.js`:
/// `[kind: u8, flags: u8, session_epoch: u16 BE, pts_us: u64 BE, payload...]`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaPayload(pub Bytes);

impl MediaPayload {
    pub fn encode(
        kind: MediaKind,
        is_keyframe: bool,
        session_epoch: SessionEpoch,
        pts_us: u64,
        payload: &[u8],
    ) -> Self {
        let mut buf = BytesMut::with_capacity(WS_MEDIA_HEADER_LEN.saturating_add(payload.len()));
        buf.put_u8(kind.as_u8());
        buf.put_u8(if is_keyframe { FLAG_KEYFRAME } else { 0 });
        buf.put_u16(session_epoch.0);
        buf.put_u64(pts_us);
        buf.put_slice(payload);
        Self(buf.freeze())
    }

    pub fn decode(raw: &[u8]) -> Option<(MediaKind, bool, SessionEpoch, u64, &[u8])> {
        let header = raw.get(..WS_MEDIA_HEADER_LEN)?;
        let kind = MediaKind::from_u8(*header.first()?)?;
        let flags = *header.get(1)?;
        if (flags & !FLAG_KEYFRAME) != 0 {
            return None;
        }
        let is_key = (flags & FLAG_KEYFRAME) != 0;
        let epoch_bytes: [u8; 2] = header.get(2..4)?.try_into().ok()?;
        let pts_bytes: [u8; 8] = header.get(4..12)?.try_into().ok()?;
        let session_epoch = SessionEpoch(u16::from_be_bytes(epoch_bytes));
        let pts_us = u64::from_be_bytes(pts_bytes);
        Some((
            kind,
            is_key,
            session_epoch,
            pts_us,
            raw.get(WS_MEDIA_HEADER_LEN..)?,
        ))
    }
}

#[derive(Debug)]
pub enum ConnectionCommand {
    RequestKeyframe(KeyframeReason),
    Disconnect,
}

/// Separate bounded video & audio channels forwarding frames to the browser WebSocket.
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
        self.current_ms = self.current_ms.saturating_mul(2).min(self.max_ms);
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
        if !self.pending.contains_key(&nonce)
            && self.pending.len() >= MAX_PENDING_PINGS
            && let Some((&oldest_nonce, _)) = self.pending.iter().min_by_key(|&(_, t)| *t)
        {
            self.pending.remove(&oldest_nonce);
        }
        self.pending.insert(nonce, sent_at);
    }

    pub fn record_pong(&mut self, nonce: u64, received_at: Instant) -> Option<u32> {
        let sent_at = self.pending.remove(&nonce)?;
        let sample_ms = u32::try_from(received_at.saturating_duration_since(sent_at).as_millis())
            .unwrap_or(u32::MAX);
        let smoothed = match self.smoothed_rtt_ms {
            None => sample_ms,
            // Integer EWMA: 0.7 * prev + 0.3 * sample (avoids lossy float casts).
            Some(prev) => {
                let weighted = u64::from(prev)
                    .saturating_mul(7)
                    .saturating_add(u64::from(sample_ms).saturating_mul(3))
                    .saturating_add(5)
                    / 10;
                u32::try_from(weighted).unwrap_or(u32::MAX)
            }
        };
        self.smoothed_rtt_ms = Some(smoothed);
        Some(smoothed)
    }

    pub const fn rtt_ms(&self) -> Option<u32> {
        self.smoothed_rtt_ms
    }
}

/// Priority-preserving, coalesced PLI signal with separate urgent/throttled wakeups.
struct PliSignal {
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

    const fn encode(reason: KeyframeReason) -> u8 {
        match reason {
            KeyframeReason::PacketLoss => 1,
            KeyframeReason::DecoderReset => 2,
            KeyframeReason::Manual => 3,
            KeyframeReason::Initial => 4,
        }
    }

    const fn decode(code: u8) -> Option<KeyframeReason> {
        match code {
            1 => Some(KeyframeReason::PacketLoss),
            2 => Some(KeyframeReason::DecoderReset),
            3 => Some(KeyframeReason::Manual),
            4 => Some(KeyframeReason::Initial),
            _ => None,
        }
    }

    const fn is_urgent(reason: KeyframeReason) -> bool {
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

    fn clear(&self) {
        self.priority.store(0, Ordering::Release);
    }
}

pub fn validate_viewer_name(name: Option<&str>) -> Result<Option<String>, String> {
    let Some(trimmed) = name.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    // `MAX_VIEWER_NAME_CHARS * 4 == MAX_VIEWER_NAME_BYTES`, so UTF-8 char limit bounds bytes.
    if trimmed.chars().count() > MAX_VIEWER_NAME_CHARS {
        return Err(format!(
            "Display name too long (max {MAX_VIEWER_NAME_CHARS} characters)"
        ));
    }
    Ok(Some(trimmed.to_string()))
}

pub fn now_unix_us() -> u64 {
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros();
    u64::try_from(micros).unwrap_or(u64::MAX)
}

fn compute_recv_kbps(received_bytes: u64, elapsed: Duration) -> u32 {
    let elapsed_ms = u64::try_from(elapsed.as_millis())
        .unwrap_or(u64::MAX)
        .max(100);
    // bytes * 8 / (elapsed_ms / 1000) / 1000 == bytes * 8 / elapsed_ms
    let kbps = received_bytes.saturating_mul(8) / elapsed_ms;
    u32::try_from(kbps).unwrap_or(u32::MAX)
}

pub async fn build_client_endpoint(use_relays: bool) -> Result<Endpoint> {
    let tc = QuicTransportConfig::builder().build();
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

struct ConnIo<'a> {
    cmd_rx: &'a mut mpsc::Receiver<ConnectionCommand>,
    event_tx: &'a mpsc::Sender<ClientEvent>,
    media_channels: &'a MediaChannels,
    decoded_fps: &'a Arc<AtomicU16>,
    cancel: &'a CancellationToken,
}

/// Runs the receiver session with automatic reconnect until cancelled or rejected.
pub async fn run_receiver_session(
    opts: SessionOptions,
    mut cmd_rx: mpsc::Receiver<ConnectionCommand>,
    event_tx: mpsc::Sender<ClientEvent>,
    media_channels: MediaChannels,
    decoded_fps: Arc<AtomicU16>,
    cancel: CancellationToken,
) {
    if event_tx.is_closed() {
        return;
    }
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
    if opts.supported_video.is_empty() {
        let _ = event_tx
            .send(ClientEvent::Error(
                "No supported video codecs available in this browser".into(),
            ))
            .await;
        return;
    }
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
        if cancel.is_cancelled() || event_tx.is_closed() {
            break;
        }
        if event_tx
            .send(ClientEvent::Status {
                state: "connecting",
                message: "Connecting to host over Iroh...".into(),
            })
            .await
            .is_err()
        {
            break;
        }

        match run_single_connection(
            &endpoint,
            &ticket,
            &opts,
            ConnIo {
                cmd_rx: &mut cmd_rx,
                event_tx: &event_tx,
                media_channels: &media_channels,
                decoded_fps: &decoded_fps,
                cancel: &cancel,
            },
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
            Ok(SessionExit::EventClosed) => {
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
                if event_tx
                    .send(ClientEvent::Status {
                        state: "reconnecting",
                        message: format!("Connection lost ({reason}), retrying..."),
                    })
                    .await
                    .is_err()
                {
                    break;
                }
                if wait_or_disconnect(delay, &mut cmd_rx, &event_tx, &cancel).await {
                    break;
                }
            }
            Err(err) => {
                let delay = backoff.next_delay();
                warn!(
                    "Connect attempt failed: {err:#}; retrying in {}ms",
                    delay.as_millis()
                );
                if event_tx
                    .send(ClientEvent::Status {
                        state: "reconnecting",
                        message: format!("Retrying ({err})..."),
                    })
                    .await
                    .is_err()
                {
                    break;
                }
                if wait_or_disconnect(delay, &mut cmd_rx, &event_tx, &cancel).await {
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
    cancel: &CancellationToken,
) -> bool {
    if event_tx.is_closed() {
        return true;
    }
    let sleep = tokio::time::sleep(delay);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                let _ = event_tx.send(ClientEvent::Status {
                    state: "disconnected",
                    message: "Disconnected".into(),
                }).await;
                return true;
            }
            _ = event_tx.closed() => return true,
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
                    Some(ConnectionCommand::RequestKeyframe(_)) => {}
                }
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SessionExit {
    UserDisconnect,
    EventClosed,
    Rejected(String),
    ConnectionLost { reason: String, was_connected: bool },
}

enum TaskExit {
    EventClosed,
    Rejected(String),
    Control(String),
    MediaAccept(String),
    Writer(String),
}

fn map_task_exit(exit: TaskExit, connected_for: Duration) -> SessionExit {
    let was_connected = connected_for >= HEALTHY_SESSION_THRESHOLD;
    match exit {
        TaskExit::EventClosed => SessionExit::EventClosed,
        TaskExit::Rejected(reason) => SessionExit::Rejected(reason),
        TaskExit::Control(r) => SessionExit::ConnectionLost {
            reason: format!("control: {r}"),
            was_connected,
        },
        TaskExit::MediaAccept(r) => SessionExit::ConnectionLost {
            reason: format!("media: {r}"),
            was_connected,
        },
        TaskExit::Writer(r) => SessionExit::ConnectionLost {
            reason: format!("writer: {r}"),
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

    if opts.supported_video.is_empty() {
        return Err(anyhow!("no supported video codecs available"));
    }
    let hello = ClientControl::Hello {
        session_token: ticket.session_token,
        viewer_name: opts.viewer_name.clone(),
        supported_video: opts.supported_video.clone(),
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

// Inline justification: keeps the four coupled per-connection tasks (control writer,
// control reader, telemetry loop in `tasks: JoinSet`, plus the separate `uni_task` handle
// awaited after cancellation) so lifetime/cancellation coupling stays readable in one place.
#[allow(clippy::too_many_lines)]
async fn run_single_connection(
    endpoint: &Endpoint,
    ticket: &SessionTicket,
    opts: &SessionOptions,
    io: ConnIo<'_>,
) -> Result<SessionExit> {
    let ConnIo {
        cmd_rx,
        event_tx,
        media_channels,
        decoded_fps,
        cancel,
    } = io;
    let (conn, mut send_ctrl, mut recv_ctrl, welcome) =
        tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake(endpoint, ticket, opts))
            .await
            .context("handshake timed out")??;

    let (viewer_id, initial_state, initial_viewer_count) = match welcome {
        ServerControl::Welcome {
            viewer_id,
            state,
            viewer_count,
        } => (viewer_id, state, viewer_count),
        ServerControl::Rejected { reason } => return Ok(SessionExit::Rejected(reason)),
        ServerControl::StreamStarted { .. }
        | ServerControl::VideoConfigReady(_)
        | ServerControl::StreamStandby { .. }
        | ServerControl::AudioMuteChanged { .. }
        | ServerControl::Pong { .. }
        | ServerControl::HostStats { .. } => {
            return Err(anyhow!("unexpected handshake response: {welcome:?}"));
        }
    };

    let connected_at = Instant::now();
    let initial_path = selected_connection_path(&conn);
    info!(
        "Connected as viewer #{viewer_id} ({initial_viewer_count} viewer(s) total, path {})",
        initial_path.label()
    );

    let shared = Arc::new(ConnectionSharedState {
        active_codec: Mutex::new(None),
        host_bitrate_kbps: AtomicU32::new(0),
        viewer_count: AtomicU16::new(initial_viewer_count),
        decoded_fps: Arc::clone(decoded_fps),
        audio_muted: AtomicBool::new(false),
        pings: Mutex::new(PingTracker::default()),
        video_gate: Mutex::new(VideoSessionGate::new()),
        pli_signal: PliSignal::new(),
    });
    decoded_fps.store(0, Ordering::Relaxed);
    let total_dropped = Arc::new(AtomicU32::new(0));
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<ClientControl>(32);

    match initial_state {
        StreamWelcome::Standby => {
            let _ = event_tx.send(ClientEvent::StreamStandby).await;
            let _ = event_tx
                .send(ClientEvent::Status {
                    state: "standby",
                    message: format!("Connected · Standby (viewer #{viewer_id})"),
                })
                .await;
        }
        StreamWelcome::Live {
            session_epoch,
            video_codec,
            video_config,
            audio,
            audio_muted: muted,
        } => {
            *shared.active_codec.lock().await = Some(video_codec);
            shared.audio_muted.store(muted, Ordering::Relaxed);
            let _ = shared
                .video_gate
                .lock()
                .await
                .set_expected(video_codec, session_epoch);
            let _ = event_tx
                .send(ClientEvent::Status {
                    state: "connected",
                    message: format!("Connected (viewer #{viewer_id})"),
                })
                .await;
            if let Some(v) = video_config {
                let _ = event_tx.send(ClientEvent::VideoConfig(v)).await;
            }
            let _ = event_tx.send(ClientEvent::AudioConfig(audio)).await;
            let _ = event_tx.send(ClientEvent::AudioMuteChanged(muted)).await;
            shared.pli_signal.trigger(KeyframeReason::Initial);
        }
    }

    let mut tasks = JoinSet::new();

    // 1. Control writer task with coalesced PLI throttling.
    let writer_shared = Arc::clone(&shared);
    tasks.spawn(async move {
        let mut last_pli: Option<Instant> = None;
        loop {
            let now = Instant::now();
            let next_pli_at = last_pli.and_then(|t| t.checked_add(PLI_THROTTLE));
            let cooling_down = next_pli_at.is_some_and(|ready| now < ready);

            if let Some(reason) = writer_shared.pli_signal.peek()
                && (PliSignal::is_urgent(reason) || !cooling_down)
                && let Some(taken) = writer_shared.pli_signal.take()
            {
                last_pli = Some(now);
                let last_good = writer_shared.video_gate.lock().await.last_good_frame_id();
                let msg = ClientControl::RequestKeyframe {
                    last_good_frame_id: last_good,
                    reason: taken,
                };
                if let Err(err) = write_control_msg(&mut send_ctrl, &msg).await {
                    return TaskExit::Writer(err.to_string());
                }
                continue;
            }

            if let Some(wake_at) = next_pli_at
                && cooling_down
            {
                tokio::select! {
                    biased;
                    msg = ctrl_rx.recv() => {
                        let Some(m) = msg else { return TaskExit::Writer("control channel closed".into()); };
                        if let Err(err) = write_control_msg(&mut send_ctrl, &m).await {
                            return TaskExit::Writer(err.to_string());
                        }
                    }
                    _ = writer_shared.pli_signal.urgent_notify.notified() => {}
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
                    _ = writer_shared.pli_signal.urgent_notify.notified() => {}
                    _ = writer_shared.pli_signal.throttled_notify.notified() => {}
                }
            }
        }
    });

    // 2. Control reader task.
    let ctrl_event_tx = event_tx.clone();
    let ctrl_shared = Arc::clone(&shared);
    tasks.spawn(async move {
        loop {
            match read_control_msg::<_, ServerControl>(&mut recv_ctrl).await {
                Ok(msg) => {
                    if let Some(exit) =
                        handle_server_control(msg, viewer_id, &ctrl_shared, &ctrl_event_tx).await
                    {
                        return exit;
                    }
                }
                Err(err) => {
                    return TaskExit::Control(err.to_string());
                }
            }
        }
    });

    // 3. Dedicated reliable unidirectional stream accept loop.
    //    Preface classification runs off the accept loop with a bounded semaphore and timeout;
    //    each `MediaKind` tracks its active `SessionEpoch` so stale/reordered streams never
    //    evict a newer live reader.
    let uni_conn = conn.clone();
    let uni_video_tx = media_channels.video_tx.clone();
    let uni_audio_tx = media_channels.audio_tx.clone();
    let uni_shared = Arc::clone(&shared);
    let uni_dropped = Arc::clone(&total_dropped);
    let uni_cancel = cancel.child_token();
    let _uni_drop_guard = uni_cancel.clone().drop_guard();
    let uni_cancel_guard = uni_cancel.clone();
    let mut uni_task: Option<tokio::task::JoinHandle<TaskExit>> = Some(tokio::spawn(async move {
        let classifier_permits = Arc::new(Semaphore::new(MAX_PENDING_UNI_CLASSIFIERS));
        let (classified_tx, mut classified_rx) =
            mpsc::channel::<(MediaKind, SessionEpoch, iroh::endpoint::RecvStream)>(
                MAX_PENDING_UNI_CLASSIFIERS,
            );
        let mut classifiers = JoinSet::new();
        let mut video_reader: Option<ActiveReader> = None;
        let mut audio_reader: Option<ActiveReader> = None;
        let mut reader_tasks = JoinSet::new();
        let exit_reason = loop {
            tokio::select! {
                biased;
                _ = uni_cancel_guard.cancelled() => break "cancelled".into(),
                Some(_) = classifiers.join_next(), if !classifiers.is_empty() => {}
                Some(_) = reader_tasks.join_next(), if !reader_tasks.is_empty() => {}
                Some((kind, epoch, stream)) = classified_rx.recv() => {
                    let slot = match kind {
                        MediaKind::Video => &mut video_reader,
                        MediaKind::Audio => &mut audio_reader,
                    };
                    if !should_replace_reader(slot.as_ref().map(|r| r.epoch), epoch) {
                        debug!(
                            "Ignoring stale/ambiguous {kind:?} uni-stream (incoming={epoch:?}, active={:?})",
                            slot.as_ref().map(|r| r.epoch)
                        );
                        continue;
                    }
                    if let Some(old) = slot.take() {
                        old.cancel.cancel();
                        old.handle.abort();
                    }
                    let reader_cancel = uni_cancel_guard.child_token();
                    let handle = match kind {
                        MediaKind::Video => {
                            let video_tx = uni_video_tx.clone();
                            let s = Arc::clone(&uni_shared);
                            let dropped = Arc::clone(&uni_dropped);
                            let rc = reader_cancel.clone();
                            reader_tasks.spawn(async move {
                                read_video_stream_with_shared(stream, video_tx, s, dropped, rc).await;
                            })
                        }
                        MediaKind::Audio => {
                            let audio_tx = uni_audio_tx.clone();
                            let s = Arc::clone(&uni_shared);
                            let rc = reader_cancel.clone();
                            reader_tasks.spawn(async move {
                                read_audio_stream_with_shared(stream, audio_tx, s, rc).await;
                            })
                        }
                    };
                    *slot = Some(ActiveReader {
                        epoch,
                        cancel: reader_cancel,
                        handle,
                    });
                }
                accepted = uni_conn.accept_uni() => {
                    let stream = match accepted {
                        Ok(s) => s,
                        Err(err) => break err.to_string(),
                    };
                    let Ok(permit) = Arc::clone(&classifier_permits).try_acquire_owned() else {
                        debug!("Dropping extra unidirectional stream: too many pending preface reads");
                        continue;
                    };
                    let tx = classified_tx.clone();
                    let c_cancel = uni_cancel_guard.clone();
                    classifiers.spawn(async move {
                        let _permit = permit;
                        classify_and_forward_uni_stream(stream, tx, c_cancel).await;
                    });
                }
            }
        };
        drain_uni_accept_tasks(
            &mut classifiers,
            &mut video_reader,
            &mut audio_reader,
            &mut reader_tasks,
        )
        .await;
        TaskExit::MediaAccept(exit_reason)
    }));

    // 4. Periodic telemetry & ping task.
    let stats_conn = conn.clone();
    let stats_ctrl_tx = ctrl_tx.clone();
    let stats_shared = Arc::clone(&shared);
    let stats_event_tx = event_tx.clone();
    let stats_dropped = Arc::clone(&total_dropped);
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
            let elapsed = now.saturating_duration_since(last_tick);
            last_tick = now;

            nonce = nonce.wrapping_add(1);
            let win = stats_shared.video_gate.lock().await.take_stats_window();
            let dropped = stats_dropped
                .fetch_add(win.dropped_frames, Ordering::Relaxed)
                .saturating_add(win.dropped_frames);
            let recv_kbps = compute_recv_kbps(win.received_bytes, elapsed);
            let rtt = {
                let mut tracker = stats_shared.pings.lock().await;
                tracker.record_ping(nonce, now);
                tracker.rtt_ms()
            };
            let fps = stats_shared.decoded_fps.load(Ordering::Relaxed);

            let ping = ClientControl::Ping {
                nonce,
                client_time_us: now_unix_us(),
            };
            if stats_ctrl_tx.try_send(ping).is_err() {
                debug!("Control channel full while queuing Ping");
            }
            let report = ClientControl::ReceiverStats {
                rtt_ms: rtt,
                loss_permille: 0,
                jitter_ms: 0,
                recv_kbps,
                dropped_frames: dropped,
                decoded_fps: fps,
            };
            if stats_ctrl_tx.try_send(report).is_err() {
                debug!("Control channel full while queuing ReceiverStats");
            }

            let path = selected_connection_path(&stats_conn);
            if path != last_path {
                info!(
                    "Connection path changed: {} -> {}",
                    last_path.label(),
                    path.label()
                );
                last_path = path.clone();
            }

            let codec = *stats_shared.active_codec.lock().await;
            if stats_event_tx
                .send(ClientEvent::Stats {
                    rtt_ms: rtt,
                    recv_kbps,
                    host_bitrate_kbps: stats_shared.host_bitrate_kbps.load(Ordering::Relaxed),
                    dropped_frames: dropped,
                    viewer_count: stats_shared.viewer_count.load(Ordering::Relaxed),
                    active_codec: codec,
                    audio_muted: stats_shared.audio_muted.load(Ordering::Relaxed),
                    decoded_fps: fps,
                    path,
                })
                .await
                .is_err()
            {
                return TaskExit::EventClosed;
            }
        }
    });

    let exit = loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                conn.close(0u32.into(), b"user disconnect");
                break SessionExit::UserDisconnect;
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(ConnectionCommand::Disconnect) | None => {
                        conn.close(0u32.into(), b"user disconnect");
                        break SessionExit::UserDisconnect;
                    }
                    Some(ConnectionCommand::RequestKeyframe(reason)) => {
                        shared.pli_signal.trigger(reason);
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
            joined = async {
                match uni_task.as_mut() {
                    Some(h) => h.await,
                    None => std::future::pending().await,
                }
            }, if uni_task.is_some() => {
                uni_task = None;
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
    uni_cancel.cancel();
    if let Some(handle) = uni_task.take() {
        let _ = handle.await;
    }
    Ok(exit)
}

struct ConnectionSharedState {
    viewer_count: AtomicU16,
    host_bitrate_kbps: AtomicU32,
    decoded_fps: Arc<AtomicU16>,
    audio_muted: AtomicBool,
    active_codec: Mutex<Option<VideoCodec>>,
    video_gate: Mutex<VideoSessionGate>,
    pings: Mutex<PingTracker>,
    pli_signal: PliSignal,
}

impl ConnectionSharedState {
    async fn enter_standby(&self, new_viewer_count: u16) {
        self.viewer_count.store(new_viewer_count, Ordering::Relaxed);
        self.host_bitrate_kbps.store(0, Ordering::Relaxed);
        self.decoded_fps.store(0, Ordering::Relaxed);
        self.audio_muted.store(false, Ordering::Relaxed);
        *self.active_codec.lock().await = None;
        self.video_gate.lock().await.enter_standby();
        self.pli_signal.clear();
    }
}

struct ActiveReader {
    epoch: SessionEpoch,
    cancel: CancellationToken,
    handle: tokio::task::AbortHandle,
}

const fn should_replace_reader(
    current_epoch: Option<SessionEpoch>,
    incoming_epoch: SessionEpoch,
) -> bool {
    match current_epoch {
        None => true,
        Some(cur) => matches!(
            incoming_epoch.cmp_rfc1982(cur),
            EpochOrder::Equal | EpochOrder::Newer
        ),
    }
}

async fn drain_uni_accept_tasks(
    classifiers: &mut JoinSet<()>,
    video_reader: &mut Option<ActiveReader>,
    audio_reader: &mut Option<ActiveReader>,
    reader_tasks: &mut JoinSet<()>,
) {
    classifiers.abort_all();
    while classifiers.join_next().await.is_some() {}
    if let Some(r) = video_reader.take() {
        r.cancel.cancel();
        r.handle.abort();
    }
    if let Some(r) = audio_reader.take() {
        r.cancel.cancel();
        r.handle.abort();
    }
    reader_tasks.abort_all();
    while reader_tasks.join_next().await.is_some() {}
}

async fn handle_server_control(
    msg: ServerControl,
    viewer_id: u32,
    shared: &ConnectionSharedState,
    event_tx: &mpsc::Sender<ClientEvent>,
) -> Option<TaskExit> {
    match msg {
        ServerControl::StreamStarted {
            session_epoch,
            video_codec,
            audio,
            audio_muted,
        } => {
            let update = shared
                .video_gate
                .lock()
                .await
                .set_expected(video_codec, session_epoch);
            match update {
                EpochUpdate::IgnoredStale => None,
                EpochUpdate::Applied | EpochUpdate::Unchanged => {
                    *shared.active_codec.lock().await = Some(video_codec);
                    shared.audio_muted.store(audio_muted, Ordering::Relaxed);
                    let _ = event_tx
                        .send(ClientEvent::Status {
                            state: "connected",
                            message: format!("Connected (viewer #{viewer_id})"),
                        })
                        .await;
                    let _ = event_tx.send(ClientEvent::AudioConfig(audio)).await;
                    let _ = event_tx
                        .send(ClientEvent::AudioMuteChanged(audio_muted))
                        .await;
                    shared.pli_signal.trigger(KeyframeReason::Initial);
                    None
                }
            }
        }
        ServerControl::VideoConfigReady(cfg) => {
            let update = shared
                .video_gate
                .lock()
                .await
                .set_expected(cfg.codec, cfg.session_epoch);
            match update {
                EpochUpdate::IgnoredStale => None,
                EpochUpdate::Applied | EpochUpdate::Unchanged => {
                    *shared.active_codec.lock().await = Some(cfg.codec);
                    let _ = event_tx.send(ClientEvent::VideoConfig(cfg)).await;
                    None
                }
            }
        }
        ServerControl::StreamStandby { viewer_count } => {
            shared.enter_standby(viewer_count).await;
            let _ = event_tx.send(ClientEvent::StreamStandby).await;
            let _ = event_tx
                .send(ClientEvent::Status {
                    state: "standby",
                    message: format!("Connected · Standby (viewer #{viewer_id})"),
                })
                .await;
            None
        }
        ServerControl::AudioMuteChanged { muted } => {
            shared.audio_muted.store(muted, Ordering::Relaxed);
            let _ = event_tx.send(ClientEvent::AudioMuteChanged(muted)).await;
            None
        }
        ServerControl::Pong { nonce, .. } => {
            shared.pings.lock().await.record_pong(nonce, Instant::now());
            None
        }
        ServerControl::HostStats {
            active_bitrate_kbps,
            viewer_count,
            active_codec,
            audio_muted,
        } => {
            shared
                .host_bitrate_kbps
                .store(active_bitrate_kbps, Ordering::Relaxed);
            shared.viewer_count.store(viewer_count, Ordering::Relaxed);
            shared.audio_muted.store(audio_muted, Ordering::Relaxed);
            *shared.active_codec.lock().await = active_codec;
            None
        }
        ServerControl::Rejected { reason } => Some(TaskExit::Rejected(reason)),
        ServerControl::Welcome { .. } => None,
    }
}

async fn classify_and_forward_uni_stream<R>(
    mut stream: R,
    tx: mpsc::Sender<(MediaKind, SessionEpoch, R)>,
    cancel: CancellationToken,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut preface = [0u8; UNI_STREAM_PREFACE_LEN];
    let read_res = tokio::select! {
        _ = cancel.cancelled() => return,
        res = tokio::time::timeout(UNI_TAG_TIMEOUT, tokio::io::AsyncReadExt::read_exact(&mut stream, &mut preface)) => res,
    };
    let Ok(Ok(_)) = read_res else {
        debug!("Ignoring closed or stalled unidirectional stream before preface");
        return;
    };
    let Ok((kind, epoch)) = decode_uni_stream_preface(&preface) else {
        warn!(
            "Ignoring unidirectional stream with unknown MediaKind tag {}",
            preface[0]
        );
        return;
    };
    let _ = tx.send((kind, epoch, stream)).await;
}

async fn read_video_stream_with_shared<R>(
    mut stream: R,
    video_tx: mpsc::Sender<MediaPayload>,
    shared: Arc<ConnectionSharedState>,
    dropped: Arc<AtomicU32>,
    cancel: CancellationToken,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    loop {
        let frame = tokio::select! {
            _ = cancel.cancelled() => break,
            res = read_media_frame(&mut stream) => match res {
                Ok(f) => f,
                Err(err) => {
                    debug!("Video unidirectional stream ended: {err}");
                    break;
                }
            }
        };
        let decision = shared.video_gate.lock().await.accept_frame(&frame.header);
        if decision != GateDecision::Accept {
            continue;
        }
        let payload = MediaPayload::encode(
            MediaKind::Video,
            frame.header.is_keyframe(),
            frame.header.session_epoch(),
            frame.header.pts_us(),
            &frame.payload,
        );
        match video_tx.try_send(payload) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                dropped.fetch_add(1, Ordering::Relaxed);
                shared.video_gate.lock().await.mark_awaiting_keyframe();
                shared.pli_signal.trigger(KeyframeReason::PacketLoss);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => break,
        }
    }
}

async fn read_audio_stream_with_shared<R>(
    mut stream: R,
    audio_tx: mpsc::Sender<MediaPayload>,
    shared: Arc<ConnectionSharedState>,
    cancel: CancellationToken,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    loop {
        let frame = tokio::select! {
            _ = cancel.cancelled() => break,
            res = read_media_frame(&mut stream) => match res {
                Ok(f) => f,
                Err(err) => {
                    debug!("Audio unidirectional stream ended: {err}");
                    break;
                }
            }
        };
        if shared
            .video_gate
            .lock()
            .await
            .accept_audio_frame(&frame.header)
            != GateDecision::Accept
        {
            continue;
        }
        let payload = MediaPayload::encode(
            MediaKind::Audio,
            true,
            frame.header.session_epoch(),
            frame.header.pts_us(),
            &frame.payload,
        );
        match audio_tx.try_send(payload) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => break,
        }
    }
}

#[cfg(test)]
mod tests;
