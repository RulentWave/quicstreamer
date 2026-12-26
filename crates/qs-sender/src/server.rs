use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use bytes::Bytes;
use iroh::{
    Endpoint,
    endpoint::{Connection, QuicTransportConfig, presets},
};
use qs_proto::{
    ALPN, AudioConfig, ClientControl, ConnectionPath, MediaFrameHeader, MediaKind, PliThrottler,
    ServerControl, SessionEpoch, SessionTicket, SessionToken, StreamWelcome, VideoCodec,
    VideoConfig, check_viewer_codec_compatibility, encode_uni_stream_preface, read_control_msg,
    write_control_msg,
};
use rand::Rng;
use tokio::sync::{Mutex, Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

const ONLINE_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const PLI_MIN_INTERVAL: Duration = Duration::from_millis(250);
const PING_MIN_INTERVAL: Duration = Duration::from_millis(100);
const LIFECYCLE_QUEUE_CAP: usize = 32;
const PONG_QUEUE_CAP: usize = 8;
/// Per-viewer bounded reliable uni-stream queue capacity for video and audio.
pub const VIEWER_MEDIA_QUEUE_CAP: usize = 64;

/// Bounds guarding the host control plane against abusive connection floods.
#[derive(Debug, Clone, Copy)]
pub struct ServerLimits {
    pub max_pending_handshakes: usize,
    pub max_viewers: usize,
    pub handshake_timeout: Duration,
    pub control_write_timeout: Duration,
}

impl Default for ServerLimits {
    fn default() -> Self {
        Self {
            max_pending_handshakes: 32,
            max_viewers: 32,
            handshake_timeout: Duration::from_secs(10),
            control_write_timeout: Duration::from_secs(3),
        }
    }
}

/// Encoded frame submitted to [`BroadcastServer::send_frame`].
#[derive(Debug, Clone)]
pub struct MediaFrame {
    pub kind: MediaKind,
    pub codec_id: u8,
    pub session_epoch: SessionEpoch,
    pub is_keyframe: bool,
    pub pts_us: u64,
    pub data: Bytes,
    pub video_config: Option<VideoConfig>,
}

/// Signals delivered from connected viewers to the host session loop.
pub struct HostSignals {
    pub pli_rx: mpsc::Receiver<()>,
}

/// Options used to bind a persistent-ticket [`BroadcastServer`].
#[derive(Debug, Clone)]
pub struct ServerOptions {
    pub use_relays: bool,
    pub limits: ServerLimits,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            use_relays: true,
            limits: ServerLimits::default(),
        }
    }
}

/// Immutable metadata describing an active `Live` broadcast session on the
/// persistent ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveSession {
    pub session_epoch: SessionEpoch,
    pub video_codec: VideoCodec,
    pub bitrate_kbps: u32,
    pub video_config: Option<VideoConfig>,
    pub audio: Option<AudioConfig>,
    pub audio_muted: bool,
}

/// Explicit broadcast lifecycle state making invalid Standby/Live combinations unrepresentable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerStreamState {
    Standby,
    Live(LiveSession),
}

/// Snapshot of a single connected viewer for TUI display and QA assertions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewerPathInfo {
    pub id: u32,
    pub name: Option<String>,
    pub path: ConnectionPath,
    pub supported_video: Vec<VideoCodec>,
    pub rtt_ms: Option<u32>,
    pub loss_permille: u16,
    pub jitter_ms: u16,
    pub recv_kbps: u32,
    pub dropped_frames: u32,
    pub decoded_fps: u16,
}

/// Outcome of transitioning from `Standby` to `Live`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnterLiveOutcome {
    pub session_epoch: SessionEpoch,
    pub compatible_viewers: usize,
    pub rejected_viewers: usize,
}

pub fn selected_connection_path(conn: &Connection) -> ConnectionPath {
    let paths = conn.paths();
    ConnectionPath::select_from(
        paths
            .iter()
            .filter(|p| p.is_selected())
            .map(|p| (true, p.remote_addr().clone())),
    )
}

pub fn generate_session_token() -> SessionToken {
    let mut token = [0u8; 16];
    rand::rng().fill_bytes(&mut token);
    SessionToken::new(token)
}

pub fn now_unix_us() -> u64 {
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros();
    u64::try_from(micros).unwrap_or(u64::MAX)
}

/// Per-viewer live media stream senders (dropped cleanly on `enter_standby`).
struct ViewerMediaStreams {
    video_tx: mpsc::Sender<Bytes>,
    audio_tx: Option<mpsc::Sender<Bytes>>,
    video_needs_keyframe: bool,
    cancel: CancellationToken,
}

#[derive(Debug, Clone)]
enum LifecycleMsg {
    StreamStarted {
        session_epoch: SessionEpoch,
        video_codec: VideoCodec,
        audio: Option<AudioConfig>,
        audio_muted: bool,
    },
    StreamStandby {
        viewer_count: u16,
    },
    VideoConfigReady(VideoConfig),
    AudioMuteChanged {
        muted: bool,
    },
}

impl LifecycleMsg {
    fn into_server_control(self) -> ServerControl {
        match self {
            Self::StreamStarted {
                session_epoch,
                video_codec,
                audio,
                audio_muted,
            } => ServerControl::StreamStarted {
                session_epoch,
                video_codec,
                audio,
                audio_muted,
            },
            Self::StreamStandby { viewer_count } => ServerControl::StreamStandby { viewer_count },
            Self::VideoConfigReady(cfg) => ServerControl::VideoConfigReady(cfg),
            Self::AudioMuteChanged { muted } => ServerControl::AudioMuteChanged { muted },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LifecycleSendResult {
    Sent,
    Full,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriterExit {
    Completed,
    WriteFailed,
}

/// Prioritized per-viewer control egress separating mandatory lifecycle messages
/// from coalesced `HostStats` and rate-limited `Pong` replies.
#[derive(Clone)]
struct ViewerControlTx {
    lifecycle_tx: mpsc::Sender<LifecycleMsg>,
    pong_tx: mpsc::Sender<ServerControl>,
    stats_tx: watch::Sender<Option<ServerControl>>,
}

impl ViewerControlTx {
    /// Enqueue a mandatory lifecycle transition, distinguishing full vs closed.
    fn send_lifecycle(&self, msg: LifecycleMsg) -> LifecycleSendResult {
        match self.lifecycle_tx.try_send(msg) {
            Ok(()) => LifecycleSendResult::Sent,
            Err(mpsc::error::TrySendError::Full(_)) => LifecycleSendResult::Full,
            Err(mpsc::error::TrySendError::Closed(_)) => LifecycleSendResult::Closed,
        }
    }

    fn send_stats(&self, msg: ServerControl) {
        let _ = self.stats_tx.send(Some(msg));
    }

    fn send_pong(&self, msg: ServerControl) {
        let _ = self.pong_tx.try_send(msg);
    }
}

struct ViewerHandle {
    name: Option<String>,
    conn: Connection,
    supported_video: Vec<VideoCodec>,
    ctrl: ViewerControlTx,
    reject_tx: Option<oneshot::Sender<String>>,
    session_cancel: CancellationToken,
    media: Option<ViewerMediaStreams>,
    last_path: ConnectionPath,
    last_ping_at: Option<Instant>,
    rtt_ms: Option<u32>,
    loss_permille: u16,
    jitter_ms: u16,
    recv_kbps: u32,
    dropped_frames: u32,
    decoded_fps: u16,
}

impl ViewerHandle {
    fn close_media_streams(&mut self) {
        if let Some(m) = self.media.take() {
            m.cancel.cancel();
            drop(m.video_tx);
            drop(m.audio_tx);
        }
    }

    fn trigger_reject(&mut self, reason: String) {
        if let Some(tx) = self.reject_tx.take() {
            let _ = tx.send(reason);
        }
    }

    fn spawn_media_streams(
        &mut self,
        epoch: SessionEpoch,
        enable_audio: bool,
        bg_tasks: &mut JoinSet<()>,
    ) {
        self.close_media_streams();
        reap_finished(bg_tasks);
        let cancel = self.session_cancel.child_token();
        let (video_tx, video_rx) = mpsc::channel::<Bytes>(VIEWER_MEDIA_QUEUE_CAP);
        spawn_uni_stream_writer(
            self.conn.clone(),
            MediaKind::Video,
            epoch,
            video_rx,
            cancel.clone(),
            bg_tasks,
        );
        let audio_tx = if enable_audio {
            let (tx, rx) = mpsc::channel::<Bytes>(VIEWER_MEDIA_QUEUE_CAP);
            spawn_uni_stream_writer(
                self.conn.clone(),
                MediaKind::Audio,
                epoch,
                rx,
                cancel.clone(),
                bg_tasks,
            );
            Some(tx)
        } else {
            None
        };
        self.media = Some(ViewerMediaStreams {
            video_tx,
            audio_tx,
            video_needs_keyframe: true,
            cancel,
        });
    }
}

fn reap_finished(tasks: &mut JoinSet<()>) {
    while tasks.try_join_next().is_some() {}
}

fn spawn_uni_stream_writer(
    conn: Connection,
    kind: MediaKind,
    epoch: SessionEpoch,
    mut rx: mpsc::Receiver<Bytes>,
    cancel: CancellationToken,
    bg_tasks: &mut JoinSet<()>,
) {
    bg_tasks.spawn(async move {
        let mut stream = tokio::select! {
            _ = cancel.cancelled() => return,
            res = conn.open_uni() => match res {
                Ok(s) => s,
                Err(err) => {
                    debug!("Failed opening {kind:?} uni-stream: {err}");
                    return;
                }
            }
        };
        let preface = encode_uni_stream_preface(kind, epoch);
        let write_preface = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let _ = stream.reset(0u32.into());
                return;
            }
            res = stream.write_all(&preface) => res,
        };
        if let Err(err) = write_preface {
            debug!("Failed writing {kind:?} stream preface: {err}");
            return;
        }
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let _ = stream.reset(0u32.into());
                    break;
                }
                item = rx.recv() => {
                    let Some(frame_bytes) = item else {
                        let _ = stream.finish();
                        break;
                    };
                    let write_res = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            let _ = stream.reset(0u32.into());
                            break;
                        }
                        res = stream.write_all(&frame_bytes) => res,
                    };
                    if let Err(err) = write_res {
                        debug!("Viewer {kind:?} uni-stream write ended: {err}");
                        break;
                    }
                }
            }
        }
    });
}

struct ServerState {
    next_viewer_id: u32,
    next_epoch: SessionEpoch,
    stream_state: ServerStreamState,
    viewers: HashMap<u32, ViewerHandle>,
    bg_tasks: JoinSet<()>,
    pli: PliThrottler,
}

impl ServerState {
    fn viewer_count_u16(&self) -> u16 {
        u16::try_from(self.viewers.len()).unwrap_or(u16::MAX)
    }

    fn allocate_viewer_id(&mut self) -> Option<u32> {
        let start = self.next_viewer_id.max(1);
        for offset in 0..u32::MAX {
            let candidate = start.wrapping_add(offset).max(1);
            if !self.viewers.contains_key(&candidate) {
                self.next_viewer_id = candidate.wrapping_add(1).max(1);
                return Some(candidate);
            }
        }
        None
    }

    fn broadcast_lifecycle(&mut self, msg: &LifecycleMsg) {
        let mut failed = Vec::new();
        for (&id, v) in &self.viewers {
            match v.ctrl.send_lifecycle(msg.clone()) {
                LifecycleSendResult::Sent => {}
                LifecycleSendResult::Full => failed.push((id, "lifecycle control queue saturated")),
                LifecycleSendResult::Closed => failed.push((id, "lifecycle control writer closed")),
            }
        }
        for (id, reason) in failed {
            if let Some(mut v) = self.viewers.remove(&id) {
                warn!("Disconnecting viewer #{id}: {reason}");
                v.close_media_streams();
                v.session_cancel.cancel();
                let conn = v.conn;
                reap_finished(&mut self.bg_tasks);
                self.bg_tasks.spawn(async move {
                    conn.close(1u32.into(), b"control overflow");
                });
            }
        }
    }

    fn broadcast_stats(&self, msg: &ServerControl) {
        for v in self.viewers.values() {
            v.ctrl.send_stats(msg.clone());
        }
    }

    fn welcome_for_current(&self) -> StreamWelcome {
        match &self.stream_state {
            ServerStreamState::Standby => StreamWelcome::Standby,
            ServerStreamState::Live(live) => StreamWelcome::Live {
                session_epoch: live.session_epoch,
                video_codec: live.video_codec,
                video_config: live.video_config.clone(),
                audio: live.audio.clone(),
                audio_muted: live.audio_muted,
            },
        }
    }

    fn request_keyframe_if_eligible(&mut self, viewer_id: u32, now: Instant) -> bool {
        if !matches!(self.stream_state, ServerStreamState::Live(_)) {
            return false;
        }
        if !self.viewers.contains_key(&viewer_id) {
            return false;
        }
        self.pli.should_fire(now)
    }

    fn record_ping_and_should_pong(&mut self, viewer_id: u32, now: Instant) -> bool {
        let Some(v) = self.viewers.get_mut(&viewer_id) else {
            return false;
        };
        if let Some(last) = v.last_ping_at
            && now.saturating_duration_since(last) < PING_MIN_INTERVAL
        {
            return false;
        }
        v.last_ping_at = Some(now);
        true
    }
}

struct ServerShared {
    session_token: SessionToken,
    limits: ServerLimits,
    handshake_permits: Arc<Semaphore>,
    pli_tx: mpsc::Sender<()>,
    cancel: CancellationToken,
    state: Mutex<ServerState>,
}

pub async fn bind_host_endpoint(use_relays: bool) -> Result<Endpoint> {
    let tc = QuicTransportConfig::builder().build();
    let builder = if use_relays {
        Endpoint::builder(presets::N0)
    } else {
        Endpoint::builder(presets::Minimal)
    };
    let endpoint = builder
        .alpns(vec![ALPN.to_vec()])
        .transport_config(tc)
        .bind()
        .await
        .context("failed to bind Iroh host endpoint")?;
    if use_relays
        && tokio::time::timeout(ONLINE_TIMEOUT, endpoint.online())
            .await
            .is_err()
    {
        warn!(
            "Relay discovery timed out after {:?}; continuing with local/direct addresses",
            ONLINE_TIMEOUT
        );
    }
    Ok(endpoint)
}

async fn send_control_timed(
    writer: &mut iroh::endpoint::SendStream,
    msg: &ServerControl,
    timeout: Duration,
) -> bool {
    matches!(
        tokio::time::timeout(timeout, write_control_msg(writer, msg)).await,
        Ok(Ok(()))
    )
}

async fn reject_connection(
    conn: &Connection,
    send_ctrl: &mut iroh::endpoint::SendStream,
    reason: &str,
    timeout: Duration,
) {
    let _ = send_control_timed(
        send_ctrl,
        &ServerControl::Rejected {
            reason: reason.into(),
        },
        timeout,
    )
    .await;
    let _ = send_ctrl.finish();
    let _ = tokio::time::timeout(Duration::from_millis(500), send_ctrl.stopped()).await;
    conn.close(1u32.into(), b"rejected");
}

/// Persistent-ticket Iroh broadcast server supporting `Standby <-> Live` transitions
/// over dedicated reliable QUIC unidirectional streams.
pub struct BroadcastServer {
    pub ticket: SessionTicket,
    endpoint: Endpoint,
    shared: Arc<ServerShared>,
    video_frame_id: AtomicU32,
    audio_frame_id: AtomicU32,
    cancel: CancellationToken,
    tasks: JoinSet<()>,
    stopped: bool,
}

impl BroadcastServer {
    pub async fn start(opts: ServerOptions) -> Result<(Self, HostSignals)> {
        let endpoint = bind_host_endpoint(opts.use_relays).await?;
        let session_token = generate_session_token();
        let ticket = SessionTicket::new(endpoint.addr(), session_token);
        let (pli_tx, pli_rx) = mpsc::channel(8);
        let cancel = CancellationToken::new();

        let shared = Arc::new(ServerShared {
            session_token,
            limits: opts.limits,
            handshake_permits: Arc::new(Semaphore::new(opts.limits.max_pending_handshakes.max(1))),
            pli_tx,
            cancel: cancel.clone(),
            state: Mutex::new(ServerState {
                next_viewer_id: 1,
                next_epoch: SessionEpoch(1),
                stream_state: ServerStreamState::Standby,
                viewers: HashMap::new(),
                bg_tasks: JoinSet::new(),
                pli: PliThrottler::new(PLI_MIN_INTERVAL),
            }),
        });

        let mut tasks = JoinSet::new();

        // Accept loop owning per-viewer tasks inside a local JoinSet.
        let accept_ep = endpoint.clone();
        let accept_shared = Arc::clone(&shared);
        let accept_cancel = cancel.clone();
        tasks.spawn(async move {
            let mut viewer_tasks = JoinSet::new();
            loop {
                tokio::select! {
                    _ = accept_cancel.cancelled() => break,
                    Some(_) = viewer_tasks.join_next(), if !viewer_tasks.is_empty() => {}
                    incoming = accept_ep.accept() => {
                        let Some(incoming) = incoming else {
                            break;
                        };
                        let Ok(permit) = Arc::clone(&accept_shared.handshake_permits).try_acquire_owned() else {
                            debug!("Dropping incoming connection: max pending handshakes reached");
                            continue;
                        };
                        let sh = Arc::clone(&accept_shared);
                        let v_cancel = accept_cancel.clone();
                        viewer_tasks.spawn(async move {
                            let conn = tokio::select! {
                                _ = v_cancel.cancelled() => return,
                                res = tokio::time::timeout(sh.limits.handshake_timeout, incoming) => match res {
                                    Ok(Ok(c)) => c,
                                    Ok(Err(_)) | Err(_) => return,
                                },
                            };
                            if let Err(err) = handle_viewer_connection(conn, sh, permit).await {
                                debug!("Viewer session ended: {err:#}");
                            }
                        });
                    }
                }
            }
            viewer_tasks.abort_all();
            let _ = tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, async {
                while viewer_tasks.join_next().await.is_some() {}
            })
            .await;
        });

        // Periodic HostStats + path telemetry tick loop.
        let stats_shared = Arc::clone(&shared);
        let stats_cancel = cancel.clone();
        tasks.spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_millis(500));
            loop {
                tokio::select! {
                    _ = stats_cancel.cancelled() => break,
                    _ = ticker.tick() => {
                        let mut st = stats_shared.state.lock().await;
                        if st.viewers.is_empty() {
                            continue;
                        }
                        for (&id, v) in st.viewers.iter_mut() {
                            let cur = selected_connection_path(&v.conn);
                            if cur != v.last_path {
                                let vname = v.name.as_deref().unwrap_or("anonymous");
                                info!(
                                    "Viewer #{id} ({vname}) path changed: {} -> {}",
                                    v.last_path.label(),
                                    cur.label()
                                );
                                v.last_path = cur;
                            }
                        }
                        let viewer_count = st.viewer_count_u16();
                        let (active_bitrate_kbps, active_codec, audio_muted) = match &st.stream_state {
                            ServerStreamState::Standby => (0, None, false),
                            ServerStreamState::Live(live) => {
                                (live.bitrate_kbps, Some(live.video_codec), live.audio_muted)
                            }
                        };
                        let msg = ServerControl::HostStats {
                            active_bitrate_kbps,
                            viewer_count,
                            active_codec,
                            audio_muted,
                        };
                        st.broadcast_stats(&msg);
                    }
                }
            }
        });

        Ok((
            Self {
                ticket,
                endpoint,
                shared,
                video_frame_id: AtomicU32::new(1),
                audio_frame_id: AtomicU32::new(1),
                cancel,
                tasks,
                stopped: false,
            },
            HostSignals { pli_rx },
        ))
    }

    /// Reserve the next monotonic [`SessionEpoch`] before initializing local
    /// capture/encoder pipelines, so failed starts never disturb connected viewers.
    pub async fn reserve_epoch(&self) -> SessionEpoch {
        let mut st = self.shared.state.lock().await;
        let epoch = st.next_epoch;
        st.next_epoch = epoch.next();
        epoch
    }

    /// Transition from `Standby` into `Live` using a pre-reserved [`SessionEpoch`]
    /// on the same persistent ticket.
    pub async fn enter_live_with_epoch(
        &self,
        epoch: SessionEpoch,
        video_codec: VideoCodec,
        bitrate_kbps: u32,
        audio: Option<AudioConfig>,
        audio_muted: bool,
    ) -> EnterLiveOutcome {
        let mut st = self.shared.state.lock().await;
        st.pli.reset();

        let mut incompatible = Vec::new();
        for (&id, v) in &st.viewers {
            if let Err(err) = check_viewer_codec_compatibility(video_codec, &v.supported_video) {
                incompatible.push((id, err.to_string()));
            }
        }
        let rejected_viewers = incompatible.len();
        let fallback_close_delay = self
            .shared
            .limits
            .control_write_timeout
            .saturating_add(Duration::from_millis(750));
        for (id, reason) in incompatible {
            if let Some(mut v) = st.viewers.remove(&id) {
                v.close_media_streams();
                v.trigger_reject(reason);
                v.session_cancel.cancel();
                let conn = v.conn;
                reap_finished(&mut st.bg_tasks);
                st.bg_tasks.spawn(async move {
                    tokio::time::sleep(fallback_close_delay).await;
                    conn.close(1u32.into(), b"rejected");
                });
            }
        }

        let enable_audio = audio.is_some();
        let mut bg_tasks = std::mem::take(&mut st.bg_tasks);
        for v in st.viewers.values_mut() {
            v.spawn_media_streams(epoch, enable_audio, &mut bg_tasks);
        }
        st.bg_tasks = bg_tasks;

        let started_msg = LifecycleMsg::StreamStarted {
            session_epoch: epoch,
            video_codec,
            audio: audio.clone(),
            audio_muted,
        };
        st.broadcast_lifecycle(&started_msg);
        let compatible_viewers = st.viewers.len();
        st.stream_state = ServerStreamState::Live(LiveSession {
            session_epoch: epoch,
            video_codec,
            bitrate_kbps,
            video_config: None,
            audio,
            audio_muted,
        });
        EnterLiveOutcome {
            session_epoch: epoch,
            compatible_viewers,
            rejected_viewers,
        }
    }

    /// Convenience wrapper allocating a fresh [`SessionEpoch`] and entering `Live`.
    pub async fn enter_live(
        &self,
        video_codec: VideoCodec,
        bitrate_kbps: u32,
        audio: Option<AudioConfig>,
        audio_muted: bool,
    ) -> EnterLiveOutcome {
        let epoch = self.reserve_epoch().await;
        self.enter_live_with_epoch(epoch, video_codec, bitrate_kbps, audio, audio_muted)
            .await
    }

    /// Return the server to `Standby` on the same persistent ticket, closing
    /// live media uni-streams while keeping viewers connected on the control stream.
    pub async fn enter_standby(&self) {
        let mut st = self.shared.state.lock().await;
        st.stream_state = ServerStreamState::Standby;
        for v in st.viewers.values_mut() {
            v.close_media_streams();
        }
        let msg = LifecycleMsg::StreamStandby {
            viewer_count: st.viewer_count_u16(),
        };
        st.broadcast_lifecycle(&msg);
    }

    /// Toggle soft audio mute while `Live` without stopping PipeWire or closing uni-streams.
    /// No-op when the server is in `Standby`.
    pub async fn set_audio_muted(&self, muted: bool) {
        let mut st = self.shared.state.lock().await;
        if let ServerStreamState::Live(ref mut live) = st.stream_state {
            live.audio_muted = muted;
            st.broadcast_lifecycle(&LifecycleMsg::AudioMuteChanged { muted });
        }
    }

    /// Encode a frame once into a shared [`Bytes`] handle outside the server mutex
    /// and fan it out to connected viewers' bounded reliable uni-stream queues.
    pub async fn send_frame(&self, frame: MediaFrame) {
        // Phase 1: briefly validate metadata & publish new VideoConfig before encoding.
        let frame_id = {
            let mut st = self.shared.state.lock().await;
            let live = match st.stream_state {
                ServerStreamState::Standby => return,
                ServerStreamState::Live(ref mut live) => live,
            };
            if frame.session_epoch != live.session_epoch {
                return;
            }
            let maybe_cfg = match frame.kind {
                MediaKind::Video => {
                    if frame.codec_id != live.video_codec.id() {
                        return;
                    }
                    if let Some(ref cfg) = frame.video_config
                        && cfg.codec == live.video_codec
                        && cfg.session_epoch == live.session_epoch
                        && live.video_config.as_ref() != Some(cfg)
                    {
                        live.video_config = Some(cfg.clone());
                        Some(LifecycleMsg::VideoConfigReady(cfg.clone()))
                    } else {
                        None
                    }
                }
                MediaKind::Audio => {
                    let Some(ref audio) = live.audio else {
                        return;
                    };
                    if live.audio_muted || frame.codec_id != audio.codec.id() {
                        return;
                    }
                    None
                }
            };
            if let Some(msg) = maybe_cfg {
                st.broadcast_lifecycle(&msg);
            }
            if st.viewers.is_empty() {
                return;
            }
            match frame.kind {
                MediaKind::Video => self.video_frame_id.fetch_add(1, Ordering::Relaxed),
                MediaKind::Audio => self.audio_frame_id.fetch_add(1, Ordering::Relaxed),
            }
        };

        // Phase 2: allocate and copy frame payload into shared immutable Bytes without holding lock.
        let hdr = match MediaFrameHeader::try_new(
            frame.kind,
            frame.is_keyframe,
            frame.codec_id,
            frame.session_epoch,
            frame_id,
            frame.data.len(),
            frame.pts_us,
        ) {
            Ok(h) => h,
            Err(err) => {
                warn!("Skipping invalid outgoing {:?} frame: {err}", frame.kind);
                return;
            }
        };
        let shared_bytes = match hdr.encode_frame(&frame.data) {
            Ok(b) => b,
            Err(err) => {
                warn!("Failed encoding outgoing {:?} frame: {err}", frame.kind);
                return;
            }
        };

        // Phase 3: briefly re-lock, verify still Live on same epoch/codec, and fan out.
        let should_request_pli = {
            let mut st = self.shared.state.lock().await;
            let live = match st.stream_state {
                ServerStreamState::Standby => return,
                ServerStreamState::Live(ref live) => live,
            };
            if frame.session_epoch != live.session_epoch {
                return;
            }
            match frame.kind {
                MediaKind::Video if frame.codec_id != live.video_codec.id() => return,
                MediaKind::Audio => {
                    let Some(ref audio) = live.audio else {
                        return;
                    };
                    if live.audio_muted || frame.codec_id != audio.codec.id() {
                        return;
                    }
                }
                MediaKind::Video => {}
            }
            let mut need_pli = false;
            for v in st.viewers.values_mut() {
                let Some(ref mut media) = v.media else {
                    continue;
                };
                match frame.kind {
                    MediaKind::Video => {
                        if media.video_needs_keyframe && !frame.is_keyframe {
                            continue;
                        }
                        match media.video_tx.try_send(shared_bytes.clone()) {
                            Ok(()) => {
                                if frame.is_keyframe {
                                    media.video_needs_keyframe = false;
                                }
                            }
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                media.video_needs_keyframe = true;
                                need_pli = true;
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => {}
                        }
                    }
                    MediaKind::Audio => {
                        if let Some(ref atx) = media.audio_tx {
                            let _ = atx.try_send(shared_bytes.clone());
                        }
                    }
                }
            }
            need_pli && st.pli.should_fire(Instant::now())
        };
        if should_request_pli {
            let _ = self.shared.pli_tx.try_send(());
        }
    }

    pub async fn viewers_snapshot(&self) -> Vec<ViewerPathInfo> {
        let st = self.shared.state.lock().await;
        let mut out: Vec<ViewerPathInfo> = st
            .viewers
            .iter()
            .map(|(&id, v)| ViewerPathInfo {
                id,
                name: v.name.clone(),
                path: v.last_path.clone(),
                supported_video: v.supported_video.clone(),
                rtt_ms: v.rtt_ms,
                loss_permille: v.loss_permille,
                jitter_ms: v.jitter_ms,
                recv_kbps: v.recv_kbps,
                dropped_frames: v.dropped_frames,
                decoded_fps: v.decoded_fps,
            })
            .collect();
        out.sort_by_key(|v| v.id);
        out
    }

    pub async fn stream_state(&self) -> ServerStreamState {
        self.shared.state.lock().await.stream_state.clone()
    }

    pub async fn viewer_count(&self) -> usize {
        self.shared.state.lock().await.viewers.len()
    }

    pub async fn shutdown(mut self) {
        self.stopped = true;
        self.cancel.cancel();
        let mut bg_tasks = {
            let mut st = self.shared.state.lock().await;
            for (_, mut v) in st.viewers.drain() {
                v.close_media_streams();
                v.session_cancel.cancel();
                v.conn.close(0u32.into(), b"host shutdown");
            }
            std::mem::take(&mut st.bg_tasks)
        };
        let _ = tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, async {
            while bg_tasks.join_next().await.is_some() {}
        })
        .await;
        bg_tasks.abort_all();
        while self.tasks.join_next().await.is_some() {}
        self.endpoint.close().await;
    }
}

impl Drop for BroadcastServer {
    fn drop(&mut self) {
        if !self.stopped {
            self.cancel.cancel();
            self.tasks.abort_all();
        }
    }
}

async fn handle_viewer_connection(
    conn: Connection,
    shared: Arc<ServerShared>,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<()> {
    let (mut send_ctrl, mut recv_ctrl) =
        tokio::time::timeout(shared.limits.handshake_timeout, conn.accept_bi())
            .await
            .context("accept_bi timed out")??;

    let hello: ClientControl = tokio::time::timeout(
        shared.limits.handshake_timeout,
        read_control_msg(&mut recv_ctrl),
    )
    .await
    .context("reading Hello timed out")??;

    let (token, viewer_name, supported_video) = match hello {
        ClientControl::Hello {
            session_token,
            viewer_name,
            supported_video,
            supported_audio: _,
        } => (session_token, viewer_name, supported_video),
        ClientControl::RequestKeyframe { .. }
        | ClientControl::ReceiverStats { .. }
        | ClientControl::Ping { .. } => {
            reject_connection(
                &conn,
                &mut send_ctrl,
                "expected Hello as first message",
                shared.limits.control_write_timeout,
            )
            .await;
            return Ok(());
        }
    };

    if !shared.session_token.verify(&token) {
        reject_connection(
            &conn,
            &mut send_ctrl,
            "invalid session token",
            shared.limits.control_write_timeout,
        )
        .await;
        return Ok(());
    }

    let (lifecycle_tx, mut lifecycle_rx) = mpsc::channel::<LifecycleMsg>(LIFECYCLE_QUEUE_CAP);
    let (pong_tx, mut pong_rx) = mpsc::channel::<ServerControl>(PONG_QUEUE_CAP);
    let (stats_tx, mut stats_rx) = watch::channel::<Option<ServerControl>>(None);
    let (reject_tx, reject_rx) = oneshot::channel::<String>();
    let ctrl = ViewerControlTx {
        lifecycle_tx,
        pong_tx,
        stats_tx,
    };
    let mut reject_tx_opt = Some(reject_tx);
    let session_cancel = shared.cancel.child_token();
    let initial_path = selected_connection_path(&conn);
    let (viewer_id, welcome_state, viewer_count, reject_reason) = {
        let mut st = shared.state.lock().await;
        if st.viewers.len() >= shared.limits.max_viewers {
            drop(st);
            reject_connection(
                &conn,
                &mut send_ctrl,
                "host reached maximum viewer limit",
                shared.limits.control_write_timeout,
            )
            .await;
            return Ok(());
        }
        let compat_err = match &st.stream_state {
            ServerStreamState::Standby => None,
            ServerStreamState::Live(live) => {
                check_viewer_codec_compatibility(live.video_codec, &supported_video).err()
            }
        };
        if let Some(err) = compat_err {
            (0, StreamWelcome::Standby, 0, Some(err.to_string()))
        } else {
            let Some(id) = st.allocate_viewer_id() else {
                drop(st);
                reject_connection(
                    &conn,
                    &mut send_ctrl,
                    "viewer ID space exhausted",
                    shared.limits.control_write_timeout,
                )
                .await;
                return Ok(());
            };
            let handle = ViewerHandle {
                name: viewer_name.clone(),
                conn: conn.clone(),
                supported_video: supported_video.clone(),
                ctrl: ctrl.clone(),
                reject_tx: reject_tx_opt.take(),
                session_cancel: session_cancel.clone(),
                media: None,
                last_path: initial_path,
                last_ping_at: None,
                rtt_ms: None,
                loss_permille: 0,
                jitter_ms: 0,
                recv_kbps: 0,
                dropped_frames: 0,
                decoded_fps: 0,
            };
            let welcome = st.welcome_for_current();
            st.viewers.insert(id, handle);
            (id, welcome, st.viewer_count_u16(), None)
        }
    };

    drop(permit);

    if let Some(reason) = reject_reason {
        reject_connection(
            &conn,
            &mut send_ctrl,
            &reason,
            shared.limits.control_write_timeout,
        )
        .await;
        return Ok(());
    }

    // Complete Welcome write without truncating on session_cancel, then re-check membership.
    let welcome = ServerControl::Welcome {
        viewer_id,
        state: welcome_state,
        viewer_count,
    };
    if !send_control_timed(
        &mut send_ctrl,
        &welcome,
        shared.limits.control_write_timeout,
    )
    .await
    {
        remove_viewer(&shared, viewer_id).await;
        return Ok(());
    }

    let still_active = {
        let mut st = shared.state.lock().await;
        if session_cancel.is_cancelled() || !st.viewers.contains_key(&viewer_id) {
            false
        } else {
            let live_media = match &st.stream_state {
                ServerStreamState::Standby => None,
                ServerStreamState::Live(live) => Some((live.session_epoch, live.audio.is_some())),
            };
            if let Some((epoch, with_audio)) = live_media {
                let mut bg_tasks = std::mem::take(&mut st.bg_tasks);
                if let Some(v) = st.viewers.get_mut(&viewer_id)
                    && v.media.is_none()
                {
                    v.spawn_media_streams(epoch, with_audio, &mut bg_tasks);
                }
                st.bg_tasks = bg_tasks;
            }
            true
        }
    };
    let mut reject_rx_opt = Some(reject_rx);
    if !still_active {
        if let Some(mut rx) = reject_rx_opt.take()
            && let Ok(reason) = rx.try_recv()
        {
            reject_connection(
                &conn,
                &mut send_ctrl,
                &reason,
                shared.limits.control_write_timeout,
            )
            .await;
            return Ok(());
        }
        let _ = send_ctrl.finish();
        return Ok(());
    }

    info!(
        "Viewer #{viewer_id} ({}) connected ({viewer_count} total)",
        viewer_name.as_deref().unwrap_or("anonymous")
    );

    let (close_tx, mut close_rx) = watch::channel(false);
    let write_timeout = shared.limits.control_write_timeout;
    let writer_flush_bound = write_timeout.saturating_add(Duration::from_millis(750));
    let writer_cancel = session_cancel.clone();
    let writer_conn = conn.clone();
    let writer_task = tokio::spawn(async move {
        let mut reject_rx = reject_rx_opt;
        loop {
            tokio::select! {
                biased;
                res = async {
                    match reject_rx.as_mut() {
                        Some(rx) => rx.await,
                        None => std::future::pending().await,
                    }
                }, if reject_rx.is_some() => {
                    match res {
                        Ok(reason) => {
                            reject_connection(&writer_conn, &mut send_ctrl, &reason, write_timeout).await;
                            return WriterExit::Completed;
                        }
                        Err(_) => {
                            reject_rx = None;
                        }
                    }
                }
                _ = writer_cancel.cancelled() => return WriterExit::Completed,
                _ = close_rx.changed() => {
                    if *close_rx.borrow() {
                        return WriterExit::Completed;
                    }
                }
                msg = lifecycle_rx.recv() => {
                    let Some(m) = msg else { return WriterExit::Completed; };
                    let wire_msg = m.into_server_control();
                    if !send_control_timed(&mut send_ctrl, &wire_msg, write_timeout).await {
                        writer_cancel.cancel();
                        writer_conn.close(1u32.into(), b"control write failed");
                        return WriterExit::WriteFailed;
                    }
                }
                pong = pong_rx.recv() => {
                    let Some(p) = pong else { return WriterExit::Completed; };
                    if !send_control_timed(&mut send_ctrl, &p, write_timeout).await {
                        writer_cancel.cancel();
                        writer_conn.close(1u32.into(), b"control write failed");
                        return WriterExit::WriteFailed;
                    }
                }
                changed = stats_rx.changed() => {
                    if changed.is_err() {
                        return WriterExit::Completed;
                    }
                    let maybe_stats = stats_rx.borrow_and_update().clone();
                    if let Some(s) = maybe_stats
                        && !send_control_timed(&mut send_ctrl, &s, write_timeout).await
                    {
                        writer_cancel.cancel();
                        writer_conn.close(1u32.into(), b"control write failed");
                        return WriterExit::WriteFailed;
                    }
                }
            }
        }
    });

    loop {
        tokio::select! {
            _ = session_cancel.cancelled() => break,
            res = read_control_msg::<_, ClientControl>(&mut recv_ctrl) => {
                let msg = match res {
                    Ok(m) => m,
                    Err(err) => {
                        debug!("Viewer #{viewer_id} control stream closed: {err}");
                        break;
                    }
                };
                match msg {
                    ClientControl::Hello { .. } => {}
                    ClientControl::RequestKeyframe { .. } => {
                        let fire = shared
                            .state
                            .lock()
                            .await
                            .request_keyframe_if_eligible(viewer_id, Instant::now());
                        if fire {
                            let _ = shared.pli_tx.try_send(());
                        }
                    }
                    ClientControl::ReceiverStats {
                        rtt_ms,
                        loss_permille,
                        jitter_ms,
                        recv_kbps,
                        dropped_frames,
                        decoded_fps,
                    } => {
                        let mut st = shared.state.lock().await;
                        if let Some(v) = st.viewers.get_mut(&viewer_id) {
                            v.rtt_ms = rtt_ms;
                            v.loss_permille = loss_permille;
                            v.jitter_ms = jitter_ms;
                            v.recv_kbps = recv_kbps;
                            v.dropped_frames = dropped_frames;
                            v.decoded_fps = decoded_fps;
                        }
                    }
                    ClientControl::Ping {
                        nonce,
                        client_time_us,
                    } => {
                        let allow = shared
                            .state
                            .lock()
                            .await
                            .record_ping_and_should_pong(viewer_id, Instant::now());
                        if allow {
                            ctrl.send_pong(ServerControl::Pong {
                                nonce,
                                client_time_us,
                                server_time_us: now_unix_us(),
                            });
                        }
                    }
                }
            }
        }
    }

    let _ = close_tx.send(true);
    let mut writer_task = writer_task;
    match tokio::time::timeout(writer_flush_bound, &mut writer_task).await {
        Ok(Ok(WriterExit::Completed)) => {}
        Ok(Ok(WriterExit::WriteFailed)) => {
            debug!("Viewer #{viewer_id} control writer exited after write failure/timeout");
        }
        Ok(Err(err)) => {
            debug!("Viewer #{viewer_id} control writer panicked: {err}");
        }
        Err(_) => {
            writer_task.abort();
            let _ = writer_task.await;
        }
    }
    remove_viewer(&shared, viewer_id).await;
    Ok(())
}

async fn remove_viewer(shared: &Arc<ServerShared>, viewer_id: u32) {
    let mut st = shared.state.lock().await;
    if let Some(mut v) = st.viewers.remove(&viewer_id) {
        v.close_media_streams();
        v.session_cancel.cancel();
        info!(
            "Viewer #{viewer_id} ({}) disconnected ({} remaining)",
            v.name.as_deref().unwrap_or("anonymous"),
            st.viewers.len()
        );
    }
}

#[cfg(test)]
mod tests;
