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
    ALPN, AbrConfig, AbrConfigError, AbrController, AudioConfig, BitrateMode, ClientControl,
    CodecAvailability, CodecNegotiator, ConnectionPath, MEDIA_HEADER_LEN, MediaKind, PliThrottler,
    ServerControl, SessionTicket, SessionToken, VideoCodec, VideoConfig, ViewerNetStats,
    codec_availability, fragment_frame, read_control_msg, write_control_msg,
};
use rand::RngCore;
use tokio::sync::{Mutex, Semaphore, mpsc, watch};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

const DATAGRAM_RECV_BUF: usize = 4 * 1024 * 1024;
const DATAGRAM_SEND_BUF: usize = 2 * 1024 * 1024;
const ONLINE_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodecState {
    pub codec: VideoCodec,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitrateState {
    pub kbps: u32,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecChangeOutcome {
    Switched(CodecState),
    AlreadyActive,
    PinnedByForceCodec(VideoCodec),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollbackOutcome {
    RolledBack(CodecState),
    Superseded(CodecState),
}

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

#[derive(Debug, Clone)]
pub struct MediaFrame {
    pub kind: MediaKind,
    pub codec_id: u8,
    pub codec_generation: u64,
    pub is_keyframe: bool,
    pub pts_us: u64,
    pub data: Bytes,
    pub video_config: Option<VideoConfig>,
}

pub struct HostSignals {
    pub codec_rx: watch::Receiver<CodecState>,
    pub bitrate_rx: watch::Receiver<BitrateState>,
    pub pli_rx: mpsc::Receiver<()>,
}

#[derive(Debug, Clone)]
pub struct ServerOptions {
    pub use_relays: bool,
    pub preferred_codec: VideoCodec,
    pub force_codec: Option<VideoCodec>,
    pub host_supported_codecs: Vec<VideoCodec>,
    pub abr_config: AbrConfig,
    pub bitrate_mode: BitrateMode,
    pub fixed_bitrate_kbps: u32,
    pub active_audio: Option<AudioConfig>,
    pub limits: ServerLimits,
}

impl Default for ServerOptions {
    fn default() -> Self {
        let abr_config = AbrConfig::default();
        Self {
            use_relays: true,
            preferred_codec: VideoCodec::Av1,
            force_codec: None,
            host_supported_codecs: VideoCodec::ALL.to_vec(),
            abr_config,
            bitrate_mode: BitrateMode::Abr,
            fixed_bitrate_kbps: abr_config.start_kbps,
            active_audio: None,
            limits: ServerLimits::default(),
        }
    }
}

struct ViewerHandle {
    name: Option<String>,
    conn: Connection,
    supported_video: Vec<VideoCodec>,
    video_cfg_tx: watch::Sender<Option<VideoConfig>>,
    audio_cfg_tx: watch::Sender<Option<AudioConfig>>,
    stats_tx: watch::Sender<Option<ServerControl>>,
    pong_tx: mpsc::Sender<ServerControl>,
    last_path: ConnectionPath,
    rtt_ms: Option<u32>,
    loss_permille: u16,
    jitter_ms: u16,
    recv_kbps: u32,
    dropped_frames: u32,
    decoded_fps: u16,
}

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerStatusSnapshot {
    pub bitrate_kbps: u32,
    pub bitrate_mode: BitrateMode,
    pub abr_config: AbrConfig,
    pub preferred_codec: VideoCodec,
    pub host_supported_codecs: Vec<VideoCodec>,
    pub codec_state: CodecState,
    pub viewers: Vec<ViewerPathInfo>,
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

struct ServerShared {
    session_token: SessionToken,
    limits: ServerLimits,
    handshake_permits: Arc<Semaphore>,
    codec_tx: watch::Sender<CodecState>,
    bitrate_tx: watch::Sender<BitrateState>,
    pli_tx: mpsc::Sender<()>,
    state: Mutex<ServerState>,
}

struct ServerState {
    next_viewer_id: u32,
    viewers: HashMap<u32, ViewerHandle>,
    negotiator: CodecNegotiator,
    active_codec: VideoCodec,
    codec_generation: u64,
    bitrate_generation: u64,
    active_video: Option<VideoConfig>,
    active_audio: Option<AudioConfig>,
    abr: AbrController,
    pli: PliThrottler,
}

impl ServerState {
    fn desired_codec(&self) -> VideoCodec {
        self.negotiator
            .negotiate(self.viewers.values().map(|v| v.supported_video.as_slice()))
    }

    fn current_codec_state(&self) -> CodecState {
        CodecState {
            codec: self.active_codec,
            generation: self.codec_generation,
        }
    }

    fn current_bitrate_state(&self) -> BitrateState {
        BitrateState {
            kbps: self.abr.current_kbps(),
            generation: self.bitrate_generation,
        }
    }

    /// Single monotonic transition publisher for `CodecState` so `st.codec_generation`
    /// and `codec_tx` can never diverge.
    fn transition_codec_state(
        &mut self,
        codec_tx: &watch::Sender<CodecState>,
        next_codec: VideoCodec,
    ) -> CodecState {
        self.active_codec = next_codec;
        self.codec_generation = self.codec_generation.wrapping_add(1);
        self.active_video = None;
        let st = self.current_codec_state();
        let _ = codec_tx.send(st);
        st
    }

    fn publish_bitrate(
        &mut self,
        bitrate_tx: &watch::Sender<BitrateState>,
        kbps: u32,
    ) -> BitrateState {
        self.bitrate_generation = self.bitrate_generation.wrapping_add(1);
        let st = BitrateState {
            kbps,
            generation: self.bitrate_generation,
        };
        let _ = bitrate_tx.send(st);
        st
    }

    fn apply_codec_if_changed(
        &mut self,
        codec_tx: &watch::Sender<CodecState>,
    ) -> Option<(VideoCodec, CodecState)> {
        let desired = self.desired_codec();
        if desired != self.active_codec {
            let prev = self.active_codec;
            let st = self.transition_codec_state(codec_tx, desired);
            Some((prev, st))
        } else {
            None
        }
    }

    fn codec_availability_for(&self, codec: VideoCodec) -> CodecAvailability {
        let host_has = self.negotiator.host_supported().contains(&codec);
        codec_availability(
            codec,
            host_has,
            self.viewers.values().map(|v| v.supported_video.as_slice()),
        )
    }

    fn broadcast_video_config(&self, cfg: VideoConfig) {
        for v in self.viewers.values() {
            let _ = v.video_cfg_tx.send(Some(cfg.clone()));
        }
    }

    fn broadcast_stats(&self, msg: ServerControl) {
        for v in self.viewers.values() {
            let _ = v.stats_tx.send(Some(msg.clone()));
        }
    }
}

pub fn generate_session_token() -> SessionToken {
    let mut token = [0u8; 16];
    rand::rng().fill_bytes(&mut token);
    SessionToken::new(token)
}

pub fn now_unix_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

pub async fn bind_host_endpoint(use_relays: bool) -> Result<Endpoint> {
    let tc = QuicTransportConfig::builder()
        .datagram_receive_buffer_size(Some(DATAGRAM_RECV_BUF))
        .datagram_send_buffer_size(DATAGRAM_SEND_BUF)
        .build();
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

pub struct BroadcastServer {
    pub ticket: SessionTicket,
    endpoint: Endpoint,
    shared: Arc<ServerShared>,
    video_frame_id: AtomicU32,
    audio_frame_id: AtomicU32,
    cancel_tx: watch::Sender<bool>,
    tasks: JoinSet<()>,
    stopped: bool,
}

impl BroadcastServer {
    pub async fn start(
        use_relays: bool,
        preferred_codec: VideoCodec,
        force_codec: Option<VideoCodec>,
        abr_config: AbrConfig,
        active_audio: Option<AudioConfig>,
    ) -> Result<(Self, HostSignals)> {
        Self::start_with_limits(
            use_relays,
            preferred_codec,
            force_codec,
            abr_config,
            active_audio,
            ServerLimits::default(),
        )
        .await
    }

    pub async fn start_with_limits(
        use_relays: bool,
        preferred_codec: VideoCodec,
        force_codec: Option<VideoCodec>,
        abr_config: AbrConfig,
        active_audio: Option<AudioConfig>,
        limits: ServerLimits,
    ) -> Result<(Self, HostSignals)> {
        Self::start_with_options(ServerOptions {
            use_relays,
            preferred_codec,
            force_codec,
            host_supported_codecs: VideoCodec::ALL.to_vec(),
            abr_config,
            bitrate_mode: BitrateMode::Abr,
            fixed_bitrate_kbps: abr_config.start_kbps,
            active_audio,
            limits,
        })
        .await
    }

    pub async fn start_with_options(opts: ServerOptions) -> Result<(Self, HostSignals)> {
        let endpoint = bind_host_endpoint(opts.use_relays).await?;
        let session_token = generate_session_token();
        let ticket = SessionTicket::new(endpoint.addr(), session_token);
        let negotiator = CodecNegotiator::with_host_codecs(
            opts.preferred_codec,
            opts.force_codec,
            opts.host_supported_codecs,
        );
        let initial_codec = negotiator.negotiate([] as [&[VideoCodec]; 0]);
        let initial_state = CodecState {
            codec: initial_codec,
            generation: 1,
        };
        let mut abr = AbrController::new(opts.abr_config);
        if opts.bitrate_mode == BitrateMode::Fixed {
            abr.set_manual_bitrate(opts.fixed_bitrate_kbps);
        }
        let start_bitrate = BitrateState {
            kbps: abr.current_kbps(),
            generation: 1,
        };

        let (codec_tx, codec_rx) = watch::channel(initial_state);
        let (bitrate_tx, bitrate_rx) = watch::channel(start_bitrate);
        let (pli_tx, pli_rx) = mpsc::channel(8);
        let (cancel_tx, cancel_rx) = watch::channel(false);

        let shared = Arc::new(ServerShared {
            session_token,
            limits: opts.limits,
            handshake_permits: Arc::new(Semaphore::new(opts.limits.max_pending_handshakes.max(1))),
            codec_tx,
            bitrate_tx,
            pli_tx,
            state: Mutex::new(ServerState {
                next_viewer_id: 1,
                viewers: HashMap::new(),
                negotiator,
                active_codec: initial_codec,
                codec_generation: 1,
                bitrate_generation: 1,
                active_video: None,
                active_audio: opts.active_audio,
                abr,
                pli: PliThrottler::default(),
            }),
        });

        let mut tasks = JoinSet::new();

        // Accept loop owning all per-viewer tasks inside a local JoinSet.
        let accept_ep = endpoint.clone();
        let accept_shared = Arc::clone(&shared);
        let mut accept_cancel = cancel_rx.clone();
        tasks.spawn(async move {
            let mut viewer_tasks = JoinSet::new();
            loop {
                tokio::select! {
                    _ = accept_cancel.changed() => {
                        if *accept_cancel.borrow() {
                            break;
                        }
                    }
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
                        let mut v_cancel = accept_cancel.clone();
                        viewer_tasks.spawn(async move {
                            let conn = tokio::select! {
                                _ = v_cancel.changed() => return,
                                res = tokio::time::timeout(sh.limits.handshake_timeout, incoming) => match res {
                                    Ok(Ok(c)) => c,
                                    _ => return,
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

        // ABR + HostStats tick loop with explicit cancellation exit.
        let abr_shared = Arc::clone(&shared);
        let mut abr_cancel = cancel_rx;
        tasks.spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_millis(500));
            loop {
                tokio::select! {
                    _ = abr_cancel.changed() => {
                        if *abr_cancel.borrow() {
                            break;
                        }
                    }
                    _ = ticker.tick() => {
                        let now = Instant::now();
                        let mut st = abr_shared.state.lock().await;
                        if let Some(kbps) = st.abr.step(now) {
                            let _ = st.publish_bitrate(&abr_shared.bitrate_tx, kbps);
                        }
                        if !st.viewers.is_empty() {
                            for (&id, v) in st.viewers.iter_mut() {
                                let cur = selected_connection_path(&v.conn);
                                if cur != v.last_path {
                                    let vname = v.name.as_deref().unwrap_or("anonymous");
                                    if cur.is_degraded() {
                                        warn!(
                                            "Viewer #{id} ({vname}) path changed: {} -> {}",
                                            v.last_path.label(),
                                            cur.label()
                                        );
                                    } else {
                                        info!(
                                            "Viewer #{id} ({vname}) path changed: {} -> {}",
                                            v.last_path.label(),
                                            cur.label()
                                        );
                                    }
                                    v.last_path = cur;
                                }
                            }
                            let viewer_count = u16::try_from(st.viewers.len()).unwrap_or(u16::MAX);
                            let msg = ServerControl::HostStats {
                                active_bitrate_kbps: st.abr.current_kbps(),
                                viewer_count,
                                active_codec: st.active_codec,
                            };
                            st.broadcast_stats(msg);
                        }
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
                cancel_tx,
                tasks,
                stopped: false,
            },
            HostSignals {
                codec_rx,
                bitrate_rx,
                pli_rx,
            },
        ))
    }

    pub async fn send_frame(&self, frame: MediaFrame) {
        let (frame_id, conns) = {
            let mut st = self.shared.state.lock().await;
            if frame.kind == MediaKind::Video {
                // Reject stale-generation / wrong-codec frames BEFORE advancing frame_id
                // or mutating active_video.
                if frame.codec_generation != st.codec_generation
                    || frame.codec_id != st.active_codec.id()
                {
                    return;
                }
                if let Some(ref cfg) = frame.video_config
                    && cfg.codec == st.active_codec
                    && st.active_video.as_ref() != Some(cfg)
                {
                    st.active_video = Some(cfg.clone());
                    st.broadcast_video_config(cfg.clone());
                }
            }
            let conns: Vec<Connection> = st.viewers.values().map(|v| v.conn.clone()).collect();
            if conns.is_empty() {
                return;
            }
            let fid = match frame.kind {
                MediaKind::Video => self.video_frame_id.fetch_add(1, Ordering::Relaxed),
                MediaKind::Audio => self.audio_frame_id.fetch_add(1, Ordering::Relaxed),
            };
            (fid, conns)
        };

        // Cache fragmented Vec<Bytes> per MTU so multiple viewers share refcounted buffers.
        let mut cache: HashMap<usize, Vec<Bytes>> = HashMap::with_capacity(1);
        for conn in conns {
            let Some(max_raw) = conn.max_datagram_size() else {
                continue;
            };
            let max_dg = max_raw.min(1200);
            if max_dg <= MEDIA_HEADER_LEN {
                continue;
            }
            let frags = match cache.entry(max_dg) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    match fragment_frame(
                        frame.kind,
                        frame.codec_id,
                        frame.is_keyframe,
                        frame_id,
                        frame.pts_us,
                        &frame.data,
                        max_dg,
                    ) {
                        Ok(list) => e.insert(list),
                        Err(err) => {
                            debug!("Skipping {:?} frame for MTU {max_dg}: {err}", frame.kind);
                            continue;
                        }
                    }
                }
            };
            for dg in frags.iter() {
                if let Err(err) = conn.send_datagram(dg.clone()) {
                    debug!("Dropping datagram for viewer {}: {err}", conn.remote_id());
                    break;
                }
            }
        }
    }

    /// Restore the codec state for an already-running `VideoPipeline` using a
    /// strictly monotonic generation bump, only if `expected_generation` is still
    /// current (prevents both ABA generation rewinds and clobbering newer switches).
    pub async fn restore_running_codec(
        &self,
        codec: VideoCodec,
        expected_generation: u64,
    ) -> Option<CodecState> {
        let mut st = self.shared.state.lock().await;
        if st.codec_generation != expected_generation {
            return None;
        }
        Some(st.transition_codec_state(&self.shared.codec_tx, codec))
    }

    /// Force an active codec state transition with a new generation (for restarted encoders).
    pub async fn force_codec_state(&self, codec: VideoCodec) -> CodecState {
        let mut st = self.shared.state.lock().await;
        st.transition_codec_state(&self.shared.codec_tx, codec)
    }

    /// Roll back codec state after a failed pipeline rebuild. If `revert_preferred`
    /// is provided as `(failed_preferred, prev_preferred)` and `negotiator.preferred()`
    /// still matches `failed_preferred`, restores `prev_preferred` even when a viewer
    /// joined/left mid-rebuild (cannot disturb the stricter viewer's active codec and
    /// prevents auto-upgrading to a broken encoder later). Only transitions
    /// `active_codec`/`codec_generation` when `st.codec_generation == failed_gen`.
    pub async fn rollback_codec_if_current(
        &self,
        failed_gen: u64,
        revert_preferred: Option<(VideoCodec, VideoCodec)>,
    ) -> RollbackOutcome {
        let mut st = self.shared.state.lock().await;
        if let Some((failed_pref, prev_pref)) = revert_preferred
            && st.negotiator.preferred() == failed_pref
        {
            st.negotiator.set_preferred(prev_pref);
        }
        if st.codec_generation != failed_gen {
            return RollbackOutcome::Superseded(st.current_codec_state());
        }
        let target = st.desired_codec();
        RollbackOutcome::RolledBack(st.transition_codec_state(&self.shared.codec_tx, target))
    }

    /// Update the active audio configuration and notify all connected viewers.
    pub async fn set_audio_config(&self, cfg: Option<AudioConfig>) {
        let mut st = self.shared.state.lock().await;
        st.active_audio = cfg.clone();
        for v in st.viewers.values() {
            let _ = v.audio_cfg_tx.send(cfg.clone());
        }
    }

    /// Update the preferred codec if host and every connected viewer support it.
    /// Returns `Err(CodecAvailability)` when the codec is unavailable (grayed out).
    pub async fn set_preferred_codec(
        &self,
        codec: VideoCodec,
    ) -> Result<CodecChangeOutcome, CodecAvailability> {
        let mut st = self.shared.state.lock().await;
        if let Some(forced) = st.negotiator.force_codec() {
            return Ok(CodecChangeOutcome::PinnedByForceCodec(forced));
        }
        let avail = st.codec_availability_for(codec);
        if avail != CodecAvailability::Available {
            return Err(avail);
        }
        st.negotiator.set_preferred(codec);
        match st.apply_codec_if_changed(&self.shared.codec_tx) {
            Some((_, next)) => Ok(CodecChangeOutcome::Switched(next)),
            None => Ok(CodecChangeOutcome::AlreadyActive),
        }
    }

    /// Switch between ABR (Auto) and Fixed (Manual) bitrate modes.
    pub async fn set_bitrate_mode(&self, mode: BitrateMode) -> BitrateState {
        let mut st = self.shared.state.lock().await;
        if let Some(kbps) = st.abr.set_mode(mode) {
            return st.publish_bitrate(&self.shared.bitrate_tx, kbps);
        }
        st.current_bitrate_state()
    }

    /// Pin a fixed manual video bitrate (also switches mode to `BitrateMode::Fixed`).
    pub async fn set_fixed_bitrate(&self, kbps: u32) -> BitrateState {
        let mut st = self.shared.state.lock().await;
        if let Some(applied) = st.abr.set_manual_bitrate(kbps) {
            return st.publish_bitrate(&self.shared.bitrate_tx, applied);
        }
        st.current_bitrate_state()
    }

    /// Update ABR min/max bounds and immediately clamp the active bitrate when in ABR mode.
    pub async fn set_abr_bounds(
        &self,
        min_kbps: u32,
        max_kbps: u32,
    ) -> Result<BitrateState, AbrConfigError> {
        let mut st = self.shared.state.lock().await;
        if let Some(applied) = st.abr.set_bounds(min_kbps, max_kbps)? {
            return Ok(st.publish_bitrate(&self.shared.bitrate_tx, applied));
        }
        Ok(st.current_bitrate_state())
    }

    /// Advance `codec_generation`, clear cached `VideoConfig`, and publish on `codec_tx`
    /// for in-place pipeline rebuilds (so `codec_rx` never lags behind `st.codec_generation`).
    pub async fn bump_video_generation(&self) -> CodecState {
        let mut st = self.shared.state.lock().await;
        let codec = st.active_codec;
        st.transition_codec_state(&self.shared.codec_tx, codec)
    }

    /// Trigger an immediate keyframe request on the PLI signal channel.
    pub fn trigger_keyframe(&self) {
        let _ = self.shared.pli_tx.try_send(());
    }

    pub async fn status_summary(&self) -> (usize, u32, CodecState) {
        let st = self.shared.state.lock().await;
        (
            st.viewers.len(),
            st.abr.current_kbps(),
            CodecState {
                codec: st.active_codec,
                generation: st.codec_generation,
            },
        )
    }

    pub async fn status_snapshot(&self) -> ServerStatusSnapshot {
        let st = self.shared.state.lock().await;
        let mut viewers: Vec<ViewerPathInfo> = st
            .viewers
            .iter()
            .map(|(&id, v)| ViewerPathInfo {
                id,
                name: v.name.clone(),
                path: selected_connection_path(&v.conn),
                supported_video: v.supported_video.clone(),
                rtt_ms: v.rtt_ms,
                loss_permille: v.loss_permille,
                jitter_ms: v.jitter_ms,
                recv_kbps: v.recv_kbps,
                dropped_frames: v.dropped_frames,
                decoded_fps: v.decoded_fps,
            })
            .collect();
        viewers.sort_by_key(|info| info.id);
        ServerStatusSnapshot {
            bitrate_kbps: st.abr.current_kbps(),
            bitrate_mode: st.abr.mode(),
            abr_config: st.abr.config(),
            preferred_codec: st.negotiator.preferred(),
            host_supported_codecs: st.negotiator.host_supported().to_vec(),
            codec_state: CodecState {
                codec: st.active_codec,
                generation: st.codec_generation,
            },
            viewers,
        }
    }

    pub async fn viewer_paths(&self) -> Vec<ViewerPathInfo> {
        self.status_snapshot().await.viewers
    }

    pub async fn shutdown(mut self) {
        self.stopped = true;
        let _ = self.cancel_tx.send(true);
        self.endpoint.close().await;
        let _ = tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, async {
            while self.tasks.join_next().await.is_some() {}
        })
        .await;
        self.tasks.abort_all();
    }
}

impl Drop for BroadcastServer {
    fn drop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        let _ = self.cancel_tx.send(true);
        self.tasks.abort_all();
    }
}

async fn unregister_viewer(shared: &ServerShared, viewer_id: u32) {
    let mut st = shared.state.lock().await;
    let removed = st.viewers.remove(&viewer_id);
    st.abr.remove_viewer(viewer_id);
    if let Some(v) = removed {
        info!(
            "Viewer #{viewer_id} ({}) left ({} remaining)",
            v.name.as_deref().unwrap_or("anonymous"),
            st.viewers.len()
        );
    }
    if let Some((prev, next)) = st.apply_codec_if_changed(&shared.codec_tx) {
        if next.codec == st.negotiator.preferred() {
            info!(
                "Auto-upgrading codec {} -> {} (all viewers now support preferred codec, gen {})",
                prev.display_name(),
                next.codec.display_name(),
                next.generation
            );
        } else {
            info!(
                "Switching encoder codec {} -> {} (gen {})",
                prev.display_name(),
                next.codec.display_name(),
                next.generation
            );
        }
    }
}

async fn handle_viewer_connection(
    conn: Connection,
    shared: Arc<ServerShared>,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<()> {
    let hs_timeout = shared.limits.handshake_timeout;
    let wr_timeout = shared.limits.control_write_timeout;

    let (mut send_ctrl, mut recv_ctrl) =
        match tokio::time::timeout(hs_timeout, conn.accept_bi()).await {
            Ok(Ok(streams)) => streams,
            _ => return Ok(()),
        };

    let hello: ClientControl =
        match tokio::time::timeout(hs_timeout, read_control_msg(&mut recv_ctrl)).await {
            Ok(Ok(m)) => m,
            _ => return Ok(()),
        };

    let (token, viewer_name, supported_video) = match hello {
        ClientControl::Hello {
            session_token,
            viewer_name,
            supported_video,
            ..
        } => (session_token, viewer_name, supported_video),
        _ => {
            reject_connection(&conn, &mut send_ctrl, "Expected Hello", wr_timeout).await;
            drop(permit);
            return Ok(());
        }
    };

    // Constant-time, lock-free authentication check (zero mutex held across I/O).
    if !shared.session_token.verify(&token) {
        warn!(
            "Rejected connection from {} (bad session token)",
            conn.remote_id()
        );
        reject_connection(&conn, &mut send_ctrl, "Invalid session token", wr_timeout).await;
        drop(permit);
        return Ok(());
    }

    let (pong_tx, mut pong_rx) = mpsc::channel::<ServerControl>(16);
    let reg_result = {
        let mut st = shared.state.lock().await;
        if st.viewers.len() >= shared.limits.max_viewers {
            Err("Host viewer limit reached")
        } else {
            let viewer_id = st.next_viewer_id;
            st.next_viewer_id = st.next_viewer_id.checked_add(1).unwrap_or(1);

            let (video_cfg_tx, video_cfg_rx) = watch::channel(st.active_video.clone());
            let (audio_cfg_tx, audio_cfg_rx) = watch::channel(st.active_audio.clone());
            let (stats_tx, stats_rx) = watch::channel(None);
            let initial_path = selected_connection_path(&conn);

            st.viewers.insert(
                viewer_id,
                ViewerHandle {
                    name: viewer_name.clone(),
                    conn: conn.clone(),
                    supported_video,
                    video_cfg_tx,
                    audio_cfg_tx,
                    stats_tx,
                    pong_tx,
                    last_path: initial_path.clone(),
                    rtt_ms: None,
                    loss_permille: 0,
                    jitter_ms: 0,
                    recv_kbps: 0,
                    dropped_frames: 0,
                    decoded_fps: 0,
                },
            );

            let vname = viewer_name.as_deref().unwrap_or("anonymous");
            let switched = st.apply_codec_if_changed(&shared.codec_tx);
            if let Some((prev, next)) = switched {
                if next.codec != st.negotiator.preferred() {
                    info!(
                        "Auto-downgrading codec {} -> {} (Viewer #{viewer_id} ({vname}) lacks {}, gen {})",
                        prev.display_name(),
                        next.codec.display_name(),
                        prev.display_name(),
                        next.generation
                    );
                } else {
                    info!(
                        "Switching codec {} -> {} (gen {})",
                        prev.display_name(),
                        next.codec.display_name(),
                        next.generation
                    );
                }
            }
            let trigger_pli = switched.is_none() && st.pli.should_trigger(Instant::now(), true);
            let viewer_count = u16::try_from(st.viewers.len()).unwrap_or(u16::MAX);
            let welcome = ServerControl::Welcome {
                viewer_id,
                active_video: st.active_video.clone(),
                active_audio: st.active_audio.clone(),
                viewer_count,
            };
            info!(
                "Viewer #{viewer_id} ({vname}) joined ({viewer_count} total, codec {:?}, path {})",
                st.active_codec,
                initial_path.label()
            );
            match &initial_path {
                ConnectionPath::Relay(_) => {
                    warn!(
                        "Viewer #{viewer_id} ({vname}) is connected via {} (direct hole-punching may upgrade or may be rate-limited)",
                        initial_path.label()
                    );
                }
                ConnectionPath::Unknown => {
                    warn!("Viewer #{viewer_id} ({vname}) has no selected transport path yet");
                }
                ConnectionPath::Direct(_) | ConnectionPath::Custom(_) => {}
            }
            Ok((
                viewer_id,
                welcome,
                trigger_pli,
                video_cfg_rx,
                audio_cfg_rx,
                stats_rx,
            ))
        }
    };
    let (viewer_id, welcome, trigger_pli, mut video_cfg_rx, mut audio_cfg_rx, mut stats_rx) =
        match reg_result {
            Ok(v) => {
                drop(permit);
                v
            }
            Err(reason) => {
                reject_connection(&conn, &mut send_ctrl, reason, wr_timeout).await;
                drop(permit);
                return Ok(());
            }
        };

    // Unconditional cleanup wrapper guarantees `unregister_viewer` runs even if
    // writing `Welcome` fails, writer times out, or viewer task is aborted.
    let res = async {
        if !send_control_timed(&mut send_ctrl, &welcome, wr_timeout).await {
            return Ok(());
        }
        if trigger_pli {
            let _ = shared.pli_tx.try_send(());
        }

        // Split reader and writer into sibling local futures owned by this task so
        // `read_control_msg` is never dropped mid-frame by writer ticks, while still
        // tearing down the viewer immediately if either side fails or times out.
        // Note: `watch::channel(init)` already marks `init` as seen; do NOT call
        // `borrow_and_update()` here or concurrent updates after unlocking are lost!
        let reader = async {
            loop {
                let Ok(msg) = read_control_msg::<_, ClientControl>(&mut recv_ctrl).await else {
                    break;
                };
                match msg {
                    ClientControl::RequestKeyframe { .. } => {
                        let trigger = shared
                            .state
                            .lock()
                            .await
                            .pli
                            .should_trigger(Instant::now(), false);
                        if trigger {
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
                        st.abr.update_viewer(
                            viewer_id,
                            ViewerNetStats {
                                rtt_ms,
                                loss_permille,
                                jitter_ms,
                            },
                            Instant::now(),
                        );
                    }
                    ClientControl::Ping {
                        nonce,
                        client_time_us,
                    } => {
                        let pong_sender = {
                            let st = shared.state.lock().await;
                            st.viewers.get(&viewer_id).map(|v| v.pong_tx.clone())
                        };
                        if let Some(tx) = pong_sender {
                            let _ = tx.try_send(ServerControl::Pong {
                                nonce,
                                client_time_us,
                                server_time_us: now_unix_us(),
                            });
                        }
                    }
                    ClientControl::Hello { .. } => {}
                }
            }
        };

        let writer = async {
            loop {
                tokio::select! {
                    biased;

                    // Prioritize reliable config channels over stats/pong.
                    changed = video_cfg_rx.changed() => {
                        if changed.is_err() { return false; }
                        let Some(cfg) = video_cfg_rx.borrow_and_update().clone() else { continue; };
                        if !send_control_timed(&mut send_ctrl, &ServerControl::VideoConfigChanged(cfg), wr_timeout).await {
                            return true;
                        }
                    }
                    changed = audio_cfg_rx.changed() => {
                        if changed.is_err() { return false; }
                        let cfg = audio_cfg_rx.borrow_and_update().clone();
                        if !send_control_timed(&mut send_ctrl, &ServerControl::AudioConfigChanged(cfg), wr_timeout).await {
                            return true;
                        }
                    }
                    changed = stats_rx.changed() => {
                        if changed.is_err() { return false; }
                        let Some(s) = stats_rx.borrow_and_update().clone() else { continue; };
                        if !send_control_timed(&mut send_ctrl, &s, wr_timeout).await {
                            return true;
                        }
                    }
                    pong = pong_rx.recv() => {
                        let Some(p) = pong else { return false; };
                        if !send_control_timed(&mut send_ctrl, &p, wr_timeout).await {
                            return true;
                        }
                    }
                }
            }
        };

        tokio::select! {
            _ = reader => {}
            write_failed = writer => {
                if write_failed {
                    conn.close(2u32.into(), b"control write timeout");
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;

    unregister_viewer(&shared, viewer_id).await;
    res
}
