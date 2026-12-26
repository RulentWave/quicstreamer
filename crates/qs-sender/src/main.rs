#![forbid(unsafe_code)]

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("quicstreamer-host requires Linux (Wayland + xdg-desktop-portal + PipeWire).");
    eprintln!("On macOS and Windows, run quicstreamer-rx instead.");
    std::process::exit(1);
}

#[cfg(target_os = "linux")]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    linux_main::run().await
}

#[cfg(target_os = "linux")]
mod linux_main {
    use std::io::{self, IsTerminal};
    use std::path::PathBuf;
    use std::process::Stdio;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result, anyhow};
    use clap::{Parser, ValueEnum};
    use qs_proto::{AudioCodec, AudioConfig, MediaKind, SessionEpoch, VideoCodec, VideoConfig};
    use qs_sender::audio_pw::{
        AudioSelection, default_capture_node_name, list_audio_nodes, resolve_audio_targets,
    };
    use qs_sender::config::{
        AudioMode, HostConfig, OpusFrameMs, RateControlMode, write_secret_atomic,
    };
    use qs_sender::encoder::EncoderRegistry;
    use qs_sender::logging::{HostConsoleTarget, init_host_logging};
    use qs_sender::pipeline::{
        AudioPipeline, EncodedAudioFrame, EncodedVideoFrame, PipelineEvent, VideoCaptureSource,
        VideoParams, VideoPipeline,
    };
    use qs_sender::portal::ScreenCastSession;
    use qs_sender::server::{BroadcastServer, MediaFrame, ServerLimits, ServerOptions};
    use qs_sender::tui::{
        AppPhase, LogBuffer, TerminalGuard, ToastKind, TuiApp, UiCommand, render, state::TuiInit,
    };
    use ratatui::crossterm::event::Event;
    use tokio::io::AsyncWriteExt;
    use tokio::process::Command;
    use tokio::sync::{Notify, mpsc, watch};
    use tokio::task::JoinHandle;
    use tracing::{info, warn};

    /// Relaxed bounded frame channels between GStreamer pipelines and the host loop.
    const VIDEO_FRAME_CHANNEL_CAP: usize = 64;
    const AUDIO_FRAME_CHANNEL_CAP: usize = 64;
    const EVENT_CHANNEL_CAP: usize = 32;
    const TICKET_COPY_TIMEOUT: Duration = Duration::from_secs(1);
    const PORTAL_CANCEL_TIMEOUT: Duration = Duration::from_secs(4);

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ConfigLoadState {
        Loaded,
        Failed,
    }

    #[derive(Debug, Clone, Copy, ValueEnum)]
    enum CodecArg {
        Av1,
        #[value(alias = "hevc")]
        H265,
        H264,
        Vp9,
    }

    impl CodecArg {
        const fn into_proto(self) -> VideoCodec {
            match self {
                Self::Av1 => VideoCodec::Av1,
                Self::H265 => VideoCodec::H265,
                Self::H264 => VideoCodec::H264,
                Self::Vp9 => VideoCodec::Vp9,
            }
        }
    }

    #[derive(Debug, Clone, Copy, ValueEnum)]
    enum RateControlArg {
        Cbr,
        Vbr,
        Cqp,
        Qvbr,
    }

    impl RateControlArg {
        const fn into_cfg(self) -> RateControlMode {
            match self {
                Self::Cbr => RateControlMode::Cbr,
                Self::Vbr => RateControlMode::Vbr,
                Self::Cqp => RateControlMode::Cqp,
                Self::Qvbr => RateControlMode::Qvbr,
            }
        }
    }

    #[derive(Debug, Parser)]
    #[command(
        name = "quicstreamer-host",
        about = "QuicStreamer Linux host (Configure-First, Persistent-Ticket)"
    )]
    struct Cli {
        #[arg(long, value_enum)]
        codec: Option<CodecArg>,
        /// Preferred GStreamer video encoder factory name.
        #[arg(long)]
        encoder: Option<String>,
        #[arg(long)]
        width: Option<u32>,
        #[arg(long)]
        height: Option<u32>,
        #[arg(long)]
        fps: Option<u32>,
        /// Fixed video bitrate in kbps (100..=2_048_000).
        #[arg(long)]
        bitrate: Option<u32>,
        #[arg(long, value_enum)]
        rate_control: Option<RateControlArg>,
        #[arg(long)]
        qp: Option<u32>,
        #[arg(long)]
        speed: Option<u32>,
        /// Opus audio bitrate in kbps (4..=650).
        #[arg(long)]
        audio_bitrate: Option<u32>,
        /// PipeWire sink monitor, app, or source (repeatable to mix).
        #[arg(long, conflicts_with_all = ["audio_default_sink", "no_audio"])]
        audio_target: Vec<String>,
        #[arg(long, conflicts_with_all = ["audio_target", "no_audio"])]
        audio_default_sink: bool,
        #[arg(long, conflicts_with_all = ["audio_target", "audio_default_sink"])]
        no_audio: bool,
        /// Use synthetic videotestsrc + audiotestsrc instead of Portal/PipeWire.
        #[arg(long)]
        synthetic: bool,
        /// Write the persistent session ticket (qst1_...) immediately on startup.
        #[arg(long)]
        ticket_file: Option<PathBuf>,
        /// Disable Iroh relay servers (local loopback QA only).
        #[arg(long)]
        no_relays: bool,
        /// Reuse the saved xdg-desktop-portal restore token instead of prompting.
        #[arg(long)]
        restore: bool,
        /// Start streaming immediately even in TUI mode.
        #[arg(long)]
        auto_start: bool,
        #[arg(long)]
        save_config: bool,
        /// Disable the Ratatui interface and run headless.
        #[arg(long, visible_alias = "headless")]
        no_tui: bool,
        /// Append debug logs to a file (uses RUST_LOG if set; keeps terminal/TUI at info).
        #[arg(long)]
        log_file: Option<PathBuf>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum RestoreTokenUpdate {
        Unchanged,
        Set(Option<String>),
    }

    fn apply_restore_token_update(
        cfg_state: ConfigLoadState,
        disk_cfg: &mut HostConfig,
        cfg: &mut HostConfig,
        update: RestoreTokenUpdate,
        path: Option<&std::path::Path>,
    ) {
        let RestoreTokenUpdate::Set(new_tok) = update else {
            return;
        };
        if cfg_state == ConfigLoadState::Loaded
            && let Some(p) = path
            && let Err(err) = HostConfig::update_restore_token_at(p, disk_cfg, new_tok)
        {
            warn!("Failed to persist ScreenCast restore_token: {err:#}");
        }
        cfg.restore_token = disk_cfg.restore_token.clone();
    }

    fn validate_cli_audio_targets(targets: &[String]) -> Result<()> {
        for target in targets {
            if target.trim().is_empty() {
                return Err(anyhow!("--audio-target cannot be empty or whitespace"));
            }
        }
        Ok(())
    }

    struct LiveSessionHandle {
        epoch: SessionEpoch,
        codec: VideoCodec,
        fps: u32,
        audio_muted: bool,
        video_pipe: VideoPipeline,
        audio_pipe: Option<AudioPipeline>,
        portal: Option<ScreenCastSession>,
        video_rx: mpsc::Receiver<EncodedVideoFrame>,
        audio_rx: mpsc::Receiver<EncodedAudioFrame>,
        event_rx: mpsc::Receiver<PipelineEvent>,
        pli_notify: Arc<Notify>,
    }

    impl LiveSessionHandle {
        const fn has_active_audio(&self) -> bool {
            self.audio_pipe.is_some()
        }

        /// Stop the active audio pipeline and return whether it had been muted.
        async fn stop_audio(&mut self) -> bool {
            if let Some(a) = self.audio_pipe.take() {
                a.stop().await;
            }
            std::mem::replace(&mut self.audio_muted, false)
        }

        async fn stop(self) -> RestoreTokenUpdate {
            self.video_pipe.stop().await;
            if let Some(a) = self.audio_pipe {
                a.stop().await;
            }
            if let Some(portal) = self.portal {
                let token = portal.restore_token.clone();
                portal.close().await;
                RestoreTokenUpdate::Set(token)
            } else {
                RestoreTokenUpdate::Unchanged
            }
        }
    }

    struct PendingPortalStart {
        cancel_tx: watch::Sender<bool>,
        task: JoinHandle<Result<ScreenCastSession>>,
        params: StartParams,
    }

    impl PendingPortalStart {
        /// Cooperatively cancel portal start so D-Bus Request::Close / Session::Close run
        /// cleanly; abort only if the timeout expires.
        async fn cancel_and_close(mut self, timeout: Duration) {
            let _ = self.cancel_tx.send(true);
            match tokio::time::timeout(timeout, &mut self.task).await {
                Ok(Ok(Ok(sess))) => {
                    sess.close().await;
                }
                Ok(Ok(Err(_)) | Err(_)) => {}
                Err(_) => {
                    warn!("Portal cancellation timed out after {timeout:?}; aborting task");
                    self.task.abort();
                    let _ = self.task.await;
                }
            }
        }
    }

    struct StatsWindow {
        video_bytes: u64,
        audio_bytes: u64,
        video_frames: u32,
    }

    impl StatsWindow {
        const fn new() -> Self {
            Self {
                video_bytes: 0,
                audio_bytes: 0,
                video_frames: 0,
            }
        }

        const fn reset(&mut self) {
            self.video_bytes = 0;
            self.audio_bytes = 0;
            self.video_frames = 0;
        }
    }

    async fn stop_live_session(
        server: &BroadcastServer,
        handle: LiveSessionHandle,
        disk_cfg: &mut HostConfig,
        cfg: &mut HostConfig,
        cfg_state: ConfigLoadState,
        last_video_cfg: &mut Option<VideoConfig>,
        stats_win: &mut StatsWindow,
    ) {
        // Transition viewers to Standby immediately before awaiting local GStreamer/portal shutdown.
        server.enter_standby().await;
        *last_video_cfg = None;
        stats_win.reset();
        let update = handle.stop().await;
        let path = HostConfig::config_path();
        apply_restore_token_update(cfg_state, disk_cfg, cfg, update, path.as_deref());
    }

    #[derive(Clone)]
    struct StartParams {
        codec: VideoCodec,
        encoder_factory: Option<String>,
        rate_control: RateControlMode,
        qp: Option<u32>,
        speed_preset: Option<u32>,
        bitrate_kbps: u32,
        max_width: u32,
        max_height: u32,
        fps: u32,
        audio_selection: AudioSelection,
        audio_bitrate_bps: u32,
        opus_frame_ms: OpusFrameMs,
    }

    fn recover_video_overflow(
        video_pipe: &VideoPipeline,
        video_rx: &mut mpsc::Receiver<EncodedVideoFrame>,
    ) {
        // Always drain stale queued frames BEFORE requesting a fresh keyframe.
        while video_rx.try_recv().is_ok() {}
        video_pipe.force_keyframe();
    }

    fn selection_label(sel: &AudioSelection) -> String {
        match sel {
            AudioSelection::DefaultSinkMonitor => "Default system output sink".into(),
            AudioSelection::Targets(targets) => targets
                .iter()
                .map(|t| t.label.as_str())
                .collect::<Vec<_>>()
                .join(" + "),
            AudioSelection::Disabled => "Off (video only)".into(),
        }
    }

    fn apply_audio_selection_to_cfg(cfg: &mut HostConfig, sel: &AudioSelection) {
        match sel {
            AudioSelection::DefaultSinkMonitor => {
                cfg.audio_mode = AudioMode::SystemMonitor;
                cfg.audio_target = None;
                cfg.audio_targets.clear();
            }
            AudioSelection::Targets(targets) if !targets.is_empty() => {
                cfg.audio_mode = AudioMode::Target;
                cfg.audio_target = if targets.len() == 1 {
                    targets.first().map(|t| t.target_object.clone())
                } else {
                    None
                };
                cfg.audio_targets = targets.iter().map(|t| t.target_object.clone()).collect();
            }
            AudioSelection::Targets(_) | AudioSelection::Disabled => {
                cfg.audio_mode = AudioMode::Disabled;
                cfg.audio_target = None;
                cfg.audio_targets.clear();
            }
        }
    }

    async fn try_copy_to_clipboard(text: &str) -> bool {
        let mut child = match Command::new("wl-copy")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(c) => c,
            Err(_) => return false,
        };
        if let Some(mut stdin) = child.stdin.take() {
            let write_res =
                tokio::time::timeout(TICKET_COPY_TIMEOUT, stdin.write_all(text.as_bytes())).await;
            drop(stdin);
            if !matches!(write_res, Ok(Ok(()))) {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return false;
            }
        }
        match tokio::time::timeout(TICKET_COPY_TIMEOUT, child.wait()).await {
            Ok(Ok(status)) => status.success(),
            Ok(Err(_)) | Err(_) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                false
            }
        }
    }

    async fn shutdown_signal() {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut sigterm = signal(SignalKind::terminate()).ok();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = async {
                    match sigterm.as_mut() {
                        Some(s) => {
                            let _ = s.recv().await;
                        }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
            }
        }
    }

    async fn resolve_initial_audio(
        cli: &Cli,
        cfg: &qs_sender::config::ValidatedHostConfig,
        capture_node: &str,
    ) -> Result<AudioSelection> {
        if cli.no_audio {
            return Ok(AudioSelection::Disabled);
        }
        if cli.audio_default_sink {
            return Ok(AudioSelection::DefaultSinkMonitor);
        }
        if !cli.audio_target.is_empty() {
            validate_cli_audio_targets(&cli.audio_target)?;
            let nodes = list_audio_nodes(capture_node)
                .await
                .context("failed to enumerate PipeWire audio nodes for --audio-target")?;
            return resolve_audio_targets(&nodes, &cli.audio_target).map_err(|missing| {
                anyhow!("--audio-target '{missing}' did not match any PipeWire audio node")
            });
        }
        match cfg.audio_mode {
            AudioMode::Disabled => Ok(AudioSelection::Disabled),
            AudioMode::SystemMonitor | AudioMode::Prompt => Ok(AudioSelection::DefaultSinkMonitor),
            AudioMode::Target => {
                let nodes = match list_audio_nodes(capture_node).await {
                    Ok(n) => n,
                    Err(err) => {
                        warn!(
                            "Could not enumerate PipeWire audio nodes for saved target ({err:#}); disabling audio"
                        );
                        return Ok(AudioSelection::Disabled);
                    }
                };
                match resolve_audio_targets(&nodes, &cfg.audio_targets) {
                    Ok(sel) => Ok(sel),
                    Err(missing) => {
                        warn!(
                            "Saved audio target '{missing}' not found; disabling audio instead of widening capture"
                        );
                        Ok(AudioSelection::Disabled)
                    }
                }
            }
        }
    }

    async fn start_live_session(
        server: &BroadcastServer,
        params: &StartParams,
        synthetic: bool,
        mut portal: Option<ScreenCastSession>,
        capture_node_name: &str,
    ) -> Result<LiveSessionHandle> {
        let res =
            start_live_session_inner(server, params, synthetic, &mut portal, capture_node_name)
                .await;
        if res.is_err()
            && let Some(sess) = portal.take()
        {
            sess.close().await;
        }
        res
    }

    async fn start_live_session_inner(
        server: &BroadcastServer,
        params: &StartParams,
        synthetic: bool,
        portal: &mut Option<ScreenCastSession>,
        capture_node_name: &str,
    ) -> Result<LiveSessionHandle> {
        let capture = if synthetic {
            VideoCaptureSource::Synthetic {
                width: params.max_width,
                height: params.max_height,
                source_fps: params.fps,
            }
        } else {
            let sess = portal
                .as_mut()
                .ok_or_else(|| anyhow!("missing ScreenCast portal session"))?;
            let fd = sess.acquire_pw_fd().await?;
            VideoCaptureSource::PipeWire {
                fd,
                node_id: sess.node_id,
                keepalive_ms: 1000,
                src_width: sess.width,
                src_height: sess.height,
            }
        };

        let planned_audio_cfg = match params.audio_selection {
            AudioSelection::Disabled => None,
            AudioSelection::DefaultSinkMonitor | AudioSelection::Targets(_) => Some(AudioConfig {
                codec: AudioCodec::Opus,
                sample_rate: 48_000,
                channels: 2,
                frame_ms: params.opus_frame_ms.as_u16(),
            }),
        };

        // Reserve epoch BEFORE starting pipelines so startup failures leave viewers undisturbed in Standby.
        let epoch = server.reserve_epoch().await;
        let (video_tx, video_rx) = mpsc::channel(VIDEO_FRAME_CHANNEL_CAP);
        let (audio_tx, audio_rx) = mpsc::channel(AUDIO_FRAME_CHANNEL_CAP);
        let (event_tx, event_rx) = mpsc::channel(EVENT_CHANNEL_CAP);
        let pli_notify = Arc::new(Notify::new());
        let (src_width, src_height) = capture.dims();

        let video_params = VideoParams {
            codec: params.codec,
            session_epoch: epoch,
            src_width,
            src_height,
            max_width: params.max_width,
            max_height: params.max_height,
            fps: params.fps,
            bitrate_kbps: params.bitrate_kbps,
            encoder_factory: params.encoder_factory.clone(),
            rate_control: params.rate_control,
            qp: params.qp,
            speed_preset: params.speed_preset,
        };

        let video_pipe = VideoPipeline::start(
            capture,
            &video_params,
            video_tx,
            Arc::clone(&pli_notify),
            event_tx.clone(),
        )?;

        let audio_pipe = match params.audio_selection {
            AudioSelection::Disabled => None,
            AudioSelection::DefaultSinkMonitor | AudioSelection::Targets(_) => {
                let res = if synthetic {
                    AudioPipeline::synthetic(
                        params.audio_bitrate_bps,
                        params.opus_frame_ms,
                        epoch,
                        audio_tx,
                        event_tx,
                    )
                } else {
                    AudioPipeline::from_pipewire(
                        capture_node_name,
                        &params.audio_selection,
                        params.audio_bitrate_bps,
                        params.opus_frame_ms,
                        epoch,
                        audio_tx,
                        event_tx,
                    )
                };
                match res {
                    Ok(ap) => Some(ap),
                    Err(err) => {
                        warn!("Audio pipeline failed to start ({err}); continuing video-only");
                        None
                    }
                }
            }
        };

        let actual_audio_cfg = if audio_pipe.is_some() {
            planned_audio_cfg
        } else {
            None
        };
        let outcome = server
            .enter_live_with_epoch(
                epoch,
                params.codec,
                params.bitrate_kbps,
                actual_audio_cfg,
                false,
            )
            .await;
        if outcome.rejected_viewers > 0 {
            warn!(
                "Rejected {} incompatible waiting viewer(s) for {}",
                outcome.rejected_viewers,
                params.codec.display_name()
            );
        }

        Ok(LiveSessionHandle {
            epoch,
            codec: params.codec,
            fps: params.fps,
            audio_muted: false,
            video_pipe,
            audio_pipe,
            portal: portal.take(),
            video_rx,
            audio_rx,
            event_rx,
            pli_notify,
        })
    }

    fn params_from_tui(app: &TuiApp, opus_frame_ms: OpusFrameMs) -> StartParams {
        StartParams {
            codec: app.codec,
            encoder_factory: app.encoder_overrides.get(app.codec.config_key()).cloned(),
            rate_control: app.effective_rate_control(),
            qp: app.qp,
            speed_preset: app.speed_preset,
            bitrate_kbps: app.bitrate_kbps,
            max_width: app.max_width,
            max_height: app.max_height,
            fps: app.fps,
            audio_selection: app.audio_selection.clone(),
            audio_bitrate_bps: app.audio_bitrate_bps,
            opus_frame_ms,
        }
    }

    fn sync_cfg_from_tui(cfg: &mut HostConfig, app: &TuiApp) {
        cfg.codec = app.codec;
        cfg.encoder_overrides = app.encoder_overrides.clone();
        cfg.encoder_profiles = app.encoder_profiles.clone();
        cfg.rate_control = app.rate_control;
        cfg.qp = app.qp;
        cfg.speed_preset = app.speed_preset;
        cfg.bitrate_kbps = app.bitrate_kbps;
        cfg.max_width = app.max_width;
        cfg.max_height = app.max_height;
        cfg.fps = app.fps;
        cfg.audio_bitrate_bps = app.audio_bitrate_bps;
        apply_audio_selection_to_cfg(cfg, &app.audio_selection);
    }

    async fn recv_rx_opt<T>(rx: Option<&mut mpsc::Receiver<T>>) -> Option<T> {
        match rx {
            Some(r) => r.recv().await,
            None => std::future::pending().await,
        }
    }

    async fn wait_pli_opt(pli: Option<&Arc<Notify>>) {
        match pli {
            Some(n) => n.notified().await,
            None => std::future::pending().await,
        }
    }

    async fn recv_tui_ev_opt(rx: &mut Option<mpsc::Receiver<Event>>) -> Option<Event> {
        match rx.as_mut() {
            Some(r) => r.recv().await,
            None => std::future::pending().await,
        }
    }

    async fn recv_portal_opt(
        pending: &mut Option<PendingPortalStart>,
    ) -> Result<ScreenCastSession> {
        match pending.as_mut() {
            Some(p) => match (&mut p.task).await {
                Ok(res) => res,
                Err(err) => Err(anyhow!("portal task failed: {err}")),
            },
            None => std::future::pending().await,
        }
    }

    async fn recv_audio_scan_opt(
        rx: &mut mpsc::Receiver<Vec<qs_sender::audio_pw::AudioTargetNode>>,
    ) -> Option<Vec<qs_sender::audio_pw::AudioTargetNode>> {
        rx.recv().await
    }

    #[allow(clippy::too_many_lines)]
    pub async fn run() -> Result<()> {
        let cli = Cli::parse();
        let use_tui = !cli.no_tui && io::stdin().is_terminal() && io::stdout().is_terminal();

        let log_buffer = LogBuffer::new();
        let console_target = if use_tui {
            HostConsoleTarget::Tui(log_buffer.clone())
        } else {
            HostConsoleTarget::Headless
        };
        init_host_logging(console_target, cli.log_file.as_deref())?;
        tracing::debug!(
            use_tui,
            synthetic = cli.synthetic,
            no_relays = cli.no_relays,
            "Host logging initialized"
        );

        let (mut disk_cfg, mut cfg_load_state) = match HostConfig::load() {
            Ok(c) => (c, ConfigLoadState::Loaded),
            Err(err) => {
                warn!(
                    "Failed to load host config ({err:#}); using defaults without overwriting file"
                );
                (HostConfig::default(), ConfigLoadState::Failed)
            }
        };
        let mut cfg = disk_cfg.clone();
        if let Some(c) = cli.codec {
            cfg.codec = c.into_proto();
        }
        if let Some(ref enc) = cli.encoder {
            cfg.encoder_overrides
                .insert(cfg.codec.config_key().to_string(), enc.clone());
        }
        if let Some(w) = cli.width {
            cfg.max_width = w;
        }
        if let Some(h) = cli.height {
            cfg.max_height = h;
        }
        if let Some(fps) = cli.fps {
            cfg.fps = fps;
        }
        if let Some(br) = cli.bitrate {
            cfg.bitrate_kbps = br;
        }
        if let Some(rc) = cli.rate_control {
            cfg.rate_control = rc.into_cfg();
        }
        if let Some(qp) = cli.qp {
            cfg.qp = Some(qp);
        }
        if let Some(speed) = cli.speed {
            cfg.speed_preset = Some(speed);
        }
        if let Some(abr) = cli.audio_bitrate {
            cfg.audio_bitrate_bps = abr.saturating_mul(1_000);
        }

        let validated = cfg.validate().context("invalid host configuration")?;
        let registry = EncoderRegistry::discover().context("failed to discover video encoders")?;
        let supported = registry.supported_codecs();
        if supported.is_empty() {
            return Err(anyhow!("no supported GStreamer video encoders found"));
        }
        let mut active_codec = validated.codec;
        if !registry.has_codec(active_codec)
            && let Some(&fallback) = supported.first()
        {
            warn!(
                "No encoder for {}; falling back to {}",
                active_codec.display_name(),
                fallback.display_name()
            );
            active_codec = fallback;
        }

        let capture_node_name = default_capture_node_name();
        let initial_audio = resolve_initial_audio(&cli, &validated, &capture_node_name).await?;
        if cli.save_config {
            cfg.codec = active_codec;
            apply_audio_selection_to_cfg(&mut cfg, &initial_audio);
            cfg.save()?;
            disk_cfg = cfg.clone();
            cfg_load_state = ConfigLoadState::Loaded;
        }

        // Bind the persistent-ticket BroadcastServer immediately on startup.
        let (server, mut signals) = BroadcastServer::start(ServerOptions {
            use_relays: !cli.no_relays,
            limits: ServerLimits::default(),
        })
        .await?;
        let ticket_str = server
            .ticket
            .try_encode()
            .context("failed to encode persistent session ticket")?;
        if let Some(ref ticket_path) = cli.ticket_file {
            let content = format!("{ticket_str}\n");
            write_secret_atomic(ticket_path, content.as_bytes()).with_context(|| {
                format!("failed to write ticket file {}", ticket_path.display())
            })?;
        }
        if !use_tui {
            println!("QuicStreamer persistent ticket (Standby/Live): {ticket_str}");
        }

        let terminal_guard = if use_tui {
            let (guard, rx) = TerminalGuard::enter()?;
            Some((guard, rx))
        } else {
            None
        };
        let (mut guard_opt, mut tui_rx_opt) = match terminal_guard {
            Some((g, r)) => (Some(g), Some(r)),
            None => (None, None),
        };

        let mut tui_app = use_tui.then(|| {
            TuiApp::new(TuiInit {
                registry: registry.clone(),
                codec: active_codec,
                encoder_overrides: validated.encoder_overrides.clone(),
                encoder_profiles: validated.encoder_profiles.clone(),
                rate_control: validated.rate_control,
                speed_preset: validated.speed_preset,
                qp: validated.qp,
                bitrate_kbps: validated.bitrate_kbps,
                max_width: validated.max_width,
                max_height: validated.max_height,
                fps: validated.fps,
                audio_selection: initial_audio.clone(),
                audio_label: selection_label(&initial_audio),
                audio_bitrate_bps: validated.audio_bitrate_bps,
                ticket: ticket_str.clone(),
            })
        });

        let (audio_scan_tx, mut audio_scan_rx) = mpsc::channel(4);
        let mut live: Option<LiveSessionHandle> = None;
        let mut pending_portal: Option<PendingPortalStart> = None;
        let mut ui_tick = tokio::time::interval(Duration::from_millis(200));
        let mut stats_tick = tokio::time::interval(Duration::from_secs(1));
        let mut stats_win = StatsWindow::new();
        let mut last_stats_at = Instant::now();
        let mut pending_autostart = !use_tui || cli.auto_start;
        let mut last_video_cfg: Option<VideoConfig> = None;

        let shutdown = shutdown_signal();
        tokio::pin!(shutdown);

        loop {
            if pending_autostart {
                pending_autostart = false;
                let params = if let Some(ref app) = tui_app {
                    params_from_tui(app, validated.opus_frame_ms)
                } else {
                    StartParams {
                        codec: active_codec,
                        encoder_factory: validated
                            .encoder_overrides
                            .get(active_codec.config_key())
                            .cloned(),
                        rate_control: validated.rate_control,
                        qp: validated.qp,
                        speed_preset: validated.speed_preset,
                        bitrate_kbps: validated.bitrate_kbps,
                        max_width: validated.max_width,
                        max_height: validated.max_height,
                        fps: validated.fps,
                        audio_selection: initial_audio.clone(),
                        audio_bitrate_bps: validated.audio_bitrate_bps,
                        opus_frame_ms: validated.opus_frame_ms,
                    }
                };
                if cli.synthetic {
                    match start_live_session(&server, &params, true, None, &capture_node_name).await
                    {
                        Ok(h) => {
                            last_video_cfg = None;
                            live = Some(h);
                            if let Some(app) = tui_app.as_mut() {
                                app.phase = AppPhase::Live;
                                app.audio_muted = false;
                                app.telemetry.reset();
                            }
                        }
                        Err(err) => {
                            warn!("Failed to start live session: {err:#}");
                            if let Some(app) = tui_app.as_mut() {
                                app.phase = AppPhase::Setup;
                                app.set_toast(format!("Start failed: {err}"), ToastKind::Error);
                            } else {
                                break;
                            }
                        }
                    }
                } else {
                    let (cancel_tx, cancel_rx) = watch::channel(false);
                    let restore_tok = if cli.restore {
                        disk_cfg.restore_token.clone()
                    } else {
                        None
                    };
                    let task = tokio::spawn(ScreenCastSession::start(restore_tok, cancel_rx));
                    pending_portal = Some(PendingPortalStart {
                        cancel_tx,
                        task,
                        params,
                    });
                    if let Some(app) = tui_app.as_mut() {
                        app.phase = AppPhase::Starting;
                    }
                }
            }

            if let (Some(guard), Some(app)) = (guard_opt.as_mut(), tui_app.as_mut()) {
                let logs = log_buffer.snapshot();
                let _ = guard.terminal.draw(|f| render(f, app, &logs));
            }

            // Split mutable borrows of `live` inside a nested block so select arms stay disjoint.
            enum LoopAction {
                Continue,
                Quit,
                StartAutostart,
                PortalReady(Result<ScreenCastSession>),
                VideoFrame(EncodedVideoFrame),
                AudioFrame(EncodedAudioFrame),
                PipelineEv(PipelineEvent),
                PliOverflow,
                PliFromViewer,
                StatsTick,
            }
            let action = {
                let (vid_rx, aud_rx, ev_rx, pli_opt) = match live.as_mut() {
                    Some(l) => (
                        Some(&mut l.video_rx),
                        Some(&mut l.audio_rx),
                        Some(&mut l.event_rx),
                        Some(Arc::clone(&l.pli_notify)),
                    ),
                    None => (None, None, None, None),
                };
                tokio::select! {
                    _ = &mut shutdown => LoopAction::Quit,
                    Some(ev) = recv_tui_ev_opt(&mut tui_rx_opt) => {
                        let Some(app) = tui_app.as_mut() else { continue; };
                        let cmd = match ev {
                            Event::Key(k) => app.handle_key(k),
                            Event::Mouse(m) => app.handle_mouse(m),
                            Event::Resize(_, _) | Event::FocusGained | Event::FocusLost | Event::Paste(_) => None,
                        };
                        match cmd {
                            Some(UiCommand::Quit) => LoopAction::Quit,
                            Some(UiCommand::CopyTicket) => {
                                if try_copy_to_clipboard(&ticket_str).await {
                                    app.set_toast("Ticket copied to clipboard", ToastKind::Info);
                                } else {
                                    app.set_toast("wl-copy unavailable; ticket shown in header", ToastKind::Warn);
                                }
                                LoopAction::Continue
                            }
                            Some(UiCommand::SaveConfig) => {
                                sync_cfg_from_tui(&mut cfg, app);
                                cfg.restore_token = disk_cfg.restore_token.clone();
                                match cfg.save() {
                                    Ok(()) => {
                                        disk_cfg = cfg.clone();
                                        cfg_load_state = ConfigLoadState::Loaded;
                                        app.set_toast("Config saved", ToastKind::Info);
                                    }
                                    Err(err) => app.set_toast(format!("Save failed: {err}"), ToastKind::Error),
                                }
                                LoopAction::Continue
                            }
                            Some(UiCommand::RefreshAudioNodes) => {
                                let node = capture_node_name.clone();
                                let tx = audio_scan_tx.clone();
                                tokio::spawn(async move {
                                    let nodes = list_audio_nodes(&node).await.unwrap_or_default();
                                    let _ = tx.send(nodes).await;
                                });
                                LoopAction::Continue
                            }
                            Some(UiCommand::ApplyAudioSelection(sel)) => {
                                let label = selection_label(&sel);
                                app.set_audio_selection(sel, label);
                                app.set_toast("Audio source updated", ToastKind::Info);
                                LoopAction::Continue
                            }
                            Some(UiCommand::StartStreaming) => {
                                if live.is_none() && pending_portal.is_none() {
                                    LoopAction::StartAutostart
                                } else {
                                    LoopAction::Continue
                                }
                            }
                            Some(UiCommand::CancelStarting) => {
                                if let Some(p) = pending_portal.take() {
                                    p.cancel_and_close(PORTAL_CANCEL_TIMEOUT).await;
                                }
                                app.phase = AppPhase::Setup;
                                app.set_toast("Cancelled starting stream", ToastKind::Info);
                                LoopAction::Continue
                            }
                            Some(UiCommand::StopStreaming) => {
                                if let Some(h) = live.take() {
                                    stop_live_session(
                                        &server,
                                        h,
                                        &mut disk_cfg,
                                        &mut cfg,
                                        cfg_load_state,
                                        &mut last_video_cfg,
                                        &mut stats_win,
                                    )
                                    .await;
                                }
                                app.phase = AppPhase::Setup;
                                app.audio_muted = false;
                                app.telemetry.reset();
                                app.set_toast("Stopped — viewers are in Standby on the same ticket", ToastKind::Info);
                                LoopAction::Continue
                            }
                            Some(UiCommand::ToggleAudioMute) => {
                                if let Some(h) = live.as_mut() {
                                    if h.has_active_audio() {
                                        h.audio_muted = !h.audio_muted;
                                        server.set_audio_muted(h.audio_muted).await;
                                        app.audio_muted = h.audio_muted;
                                    } else {
                                        app.set_toast("No active audio stream to mute", ToastKind::Warn);
                                    }
                                }
                                LoopAction::Continue
                            }
                            Some(UiCommand::ForceKeyframe) => {
                                if let Some(h) = live.as_ref() {
                                    h.video_pipe.force_keyframe();
                                    app.set_toast("Requested keyframe", ToastKind::Info);
                                }
                                LoopAction::Continue
                            }
                            None => LoopAction::Continue,
                        }
                    }
                    Some(nodes) = recv_audio_scan_opt(&mut audio_scan_rx) => {
                        if let Some(app) = tui_app.as_mut() {
                            app.update_audio_picker_nodes(nodes);
                        }
                        LoopAction::Continue
                    }
                    portal_res = recv_portal_opt(&mut pending_portal), if pending_portal.is_some() => {
                        LoopAction::PortalReady(portal_res)
                    }
                    Some(_) = signals.pli_rx.recv() => LoopAction::PliFromViewer,
                    _ = wait_pli_opt(pli_opt.as_ref()), if pli_opt.is_some() => LoopAction::PliOverflow,
                    Some(vf) = recv_rx_opt(vid_rx) => LoopAction::VideoFrame(vf),
                    Some(af) = recv_rx_opt(aud_rx) => LoopAction::AudioFrame(af),
                    Some(pe) = recv_rx_opt(ev_rx) => LoopAction::PipelineEv(pe),
                    _ = stats_tick.tick() => LoopAction::StatsTick,
                    _ = ui_tick.tick() => LoopAction::Continue,
                }
            };

            match action {
                LoopAction::Continue => {}
                LoopAction::Quit => break,
                LoopAction::StartAutostart => {
                    pending_autostart = true;
                }
                LoopAction::PortalReady(portal_res) => {
                    let Some(p) = pending_portal.take() else {
                        continue;
                    };
                    match portal_res {
                        Ok(sess) => {
                            match start_live_session(
                                &server,
                                &p.params,
                                false,
                                Some(sess),
                                &capture_node_name,
                            )
                            .await
                            {
                                Ok(h) => {
                                    last_video_cfg = None;
                                    live = Some(h);
                                    if let Some(app) = tui_app.as_mut() {
                                        app.phase = AppPhase::Live;
                                        app.audio_muted = false;
                                        app.telemetry.reset();
                                    }
                                }
                                Err(err) => {
                                    warn!("Failed to start live pipeline: {err:#}");
                                    if let Some(app) = tui_app.as_mut() {
                                        app.phase = AppPhase::Setup;
                                        app.set_toast(
                                            format!("Start failed: {err}"),
                                            ToastKind::Error,
                                        );
                                    } else {
                                        break;
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            warn!("Portal ScreenCast cancelled/failed: {err:#}");
                            if let Some(app) = tui_app.as_mut() {
                                app.phase = AppPhase::Setup;
                                app.set_toast(
                                    format!("ScreenCast cancelled: {err}"),
                                    ToastKind::Warn,
                                );
                            } else {
                                break;
                            }
                        }
                    }
                }
                LoopAction::PliFromViewer => {
                    if let Some(h) = live.as_ref() {
                        h.video_pipe.force_keyframe();
                    }
                }
                LoopAction::PliOverflow => {
                    if let Some(h) = live.as_mut()
                        && h.video_pipe.needs_keyframe()
                    {
                        recover_video_overflow(&h.video_pipe, &mut h.video_rx);
                    }
                }
                LoopAction::VideoFrame(vf) => {
                    let Some(h) = live.as_mut() else {
                        continue;
                    };
                    if vf.session_epoch != h.epoch {
                        continue;
                    }
                    stats_win.video_bytes = stats_win
                        .video_bytes
                        .saturating_add(u64::try_from(vf.data.len()).unwrap_or(0));
                    stats_win.video_frames = stats_win.video_frames.saturating_add(1);
                    if vf.is_keyframe
                        && let Some(app) = tui_app.as_mut()
                    {
                        app.telemetry.keyframes = app.telemetry.keyframes.saturating_add(1);
                        app.telemetry.output_width = Some(vf.width);
                        app.telemetry.output_height = Some(vf.height);
                    }
                    let cfg_opt = if vf.is_keyframe {
                        let candidate = VideoConfig {
                            codec: vf.codec,
                            session_epoch: vf.session_epoch,
                            width: vf.width,
                            height: vf.height,
                            fps: h.fps,
                            codec_string: vf.codec_string,
                        };
                        if last_video_cfg.as_ref() != Some(&candidate) {
                            last_video_cfg = Some(candidate.clone());
                            Some(candidate)
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    server
                        .send_frame(MediaFrame {
                            kind: MediaKind::Video,
                            codec_id: h.codec.id(),
                            session_epoch: vf.session_epoch,
                            is_keyframe: vf.is_keyframe,
                            pts_us: vf.pts_us,
                            data: vf.data,
                            video_config: cfg_opt,
                        })
                        .await;
                }
                LoopAction::AudioFrame(af) => {
                    let Some(h) = live.as_ref() else {
                        continue;
                    };
                    if af.session_epoch != h.epoch || h.audio_muted {
                        continue;
                    }
                    stats_win.audio_bytes = stats_win
                        .audio_bytes
                        .saturating_add(u64::try_from(af.data.len()).unwrap_or(0));
                    server
                        .send_frame(MediaFrame {
                            kind: MediaKind::Audio,
                            codec_id: AudioCodec::Opus.id(),
                            session_epoch: af.session_epoch,
                            is_keyframe: true,
                            pts_us: af.pts_us,
                            data: af.data,
                            video_config: None,
                        })
                        .await;
                }
                LoopAction::PipelineEv(pe) => match pe {
                    PipelineEvent::Error { source, message } => {
                        warn!("Pipeline error on {source:?}: {message}");
                        match source {
                            qs_sender::pipeline::PipelineSource::Video { .. } => {
                                if let Some(h) = live.take() {
                                    stop_live_session(
                                        &server,
                                        h,
                                        &mut disk_cfg,
                                        &mut cfg,
                                        cfg_load_state,
                                        &mut last_video_cfg,
                                        &mut stats_win,
                                    )
                                    .await;
                                }
                                if let Some(app) = tui_app.as_mut() {
                                    app.phase = AppPhase::Setup;
                                    app.audio_muted = false;
                                    app.set_toast(
                                        format!("Video error: {message}"),
                                        ToastKind::Error,
                                    );
                                } else {
                                    break;
                                }
                            }
                            qs_sender::pipeline::PipelineSource::Audio { session_epoch } => {
                                if let Some(h) = live.as_mut()
                                    && h.epoch == session_epoch
                                {
                                    let was_muted = h.stop_audio().await;
                                    if was_muted {
                                        server.set_audio_muted(false).await;
                                    }
                                    if let Some(app) = tui_app.as_mut() {
                                        app.audio_muted = false;
                                        app.set_toast(
                                            format!("Audio stopped: {message}"),
                                            ToastKind::Warn,
                                        );
                                    }
                                }
                            }
                        }
                    }
                    PipelineEvent::Eos { source } => {
                        info!("Pipeline EOS on {source:?}");
                        match source {
                            qs_sender::pipeline::PipelineSource::Video { .. } => {
                                if let Some(h) = live.take() {
                                    stop_live_session(
                                        &server,
                                        h,
                                        &mut disk_cfg,
                                        &mut cfg,
                                        cfg_load_state,
                                        &mut last_video_cfg,
                                        &mut stats_win,
                                    )
                                    .await;
                                }
                                if let Some(app) = tui_app.as_mut() {
                                    app.phase = AppPhase::Setup;
                                    app.audio_muted = false;
                                    app.set_toast(
                                        "Video capture ended — returned to Standby",
                                        ToastKind::Warn,
                                    );
                                } else {
                                    break;
                                }
                            }
                            qs_sender::pipeline::PipelineSource::Audio { session_epoch } => {
                                if let Some(h) = live.as_mut()
                                    && h.epoch == session_epoch
                                {
                                    let was_muted = h.stop_audio().await;
                                    if was_muted {
                                        server.set_audio_muted(false).await;
                                    }
                                    if let Some(app) = tui_app.as_mut() {
                                        app.audio_muted = false;
                                    }
                                }
                            }
                        }
                    }
                },
                LoopAction::StatsTick => {
                    let now = Instant::now();
                    let elapsed_ms =
                        u64::try_from(now.saturating_duration_since(last_stats_at).as_millis())
                            .unwrap_or(1000)
                            .max(100);
                    last_stats_at = now;
                    let v_kbps =
                        u32::try_from(stats_win.video_bytes.saturating_mul(8) / elapsed_ms)
                            .unwrap_or(u32::MAX);
                    let a_kbps =
                        u32::try_from(stats_win.audio_bytes.saturating_mul(8) / elapsed_ms)
                            .unwrap_or(u32::MAX);
                    let fps = u32::try_from(
                        u64::from(stats_win.video_frames).saturating_mul(1000) / elapsed_ms,
                    )
                    .unwrap_or(u32::MAX);
                    stats_win.reset();

                    let viewers = server.viewers_snapshot().await;
                    if let Some(app) = tui_app.as_mut() {
                        app.set_viewers(viewers);
                        app.telemetry.record_sample(v_kbps, a_kbps, fps);
                    }
                    if let Some(h) = live.as_mut()
                        && h.video_pipe.needs_keyframe()
                    {
                        recover_video_overflow(&h.video_pipe, &mut h.video_rx);
                    }
                }
            }
        }

        if let Some(p) = pending_portal.take() {
            p.cancel_and_close(PORTAL_CANCEL_TIMEOUT).await;
        }
        if let Some(h) = live.take() {
            stop_live_session(
                &server,
                h,
                &mut disk_cfg,
                &mut cfg,
                cfg_load_state,
                &mut last_video_cfg,
                &mut stats_win,
            )
            .await;
        }
        server.shutdown().await;
        if let Some(mut g) = guard_opt.take() {
            g.restore();
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests;
}
