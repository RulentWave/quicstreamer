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
    use std::io::{self, IsTerminal, Write};
    use std::path::PathBuf;
    use std::process::Stdio;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result};
    use clap::{Parser, ValueEnum};
    use qs_proto::{
        AudioCodec, AudioConfig, BitrateMode, MediaKind, PathCounts, VideoCodec, VideoConfig,
    };
    use qs_sender::audio_pw::{
        AudioNodeKind, AudioSelection, AudioTargetNode, default_capture_node_name,
        find_audio_node_index, list_audio_nodes, resolve_audio_targets,
    };
    use qs_sender::config::{AudioMode, HostConfig, RateControlMode, ValidatedHostConfig};
    use qs_sender::encoder::EncoderRegistry;
    use qs_sender::pipeline::{
        AudioPipeline, EncodedAudioFrame, EncodedVideoFrame, LiveUpdate, PipelineEvent,
        PipelineSource, VideoParams, VideoPipeline,
    };
    use qs_sender::portal::ScreenCastSession;
    use qs_sender::server::{
        BitrateState, BroadcastServer, CodecChangeOutcome, CodecState, MediaFrame, RollbackOutcome,
        ServerLimits, ServerOptions,
    };
    use qs_sender::tui::{
        AppPhase, AudioPickerSelection, LogBuffer, Modal, TerminalGuard, ToastKind, TuiApp,
        UiCommand, render,
    };
    use ratatui::crossterm::event::Event;
    use tokio::io::AsyncWriteExt;
    use tokio::process::Command;
    use tokio::sync::{Notify, mpsc, watch};
    use tracing::{info, warn};
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::{EnvFilter, fmt};

    #[derive(Debug, Clone, Copy, ValueEnum)]
    enum CodecArg {
        Av1,
        #[value(alias = "hevc")]
        H265,
        H264,
        Vp9,
    }

    impl CodecArg {
        fn into_proto(self) -> VideoCodec {
            match self {
                Self::Av1 => VideoCodec::Av1,
                Self::H265 => VideoCodec::H265,
                Self::H264 => VideoCodec::H264,
                Self::Vp9 => VideoCodec::Vp9,
            }
        }
    }

    #[derive(Debug, Clone, Copy, ValueEnum)]
    enum BitrateModeArg {
        Abr,
        Fixed,
    }

    impl BitrateModeArg {
        fn into_proto(self) -> BitrateMode {
            match self {
                Self::Abr => BitrateMode::Abr,
                Self::Fixed => BitrateMode::Fixed,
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
        fn into_cfg(self) -> RateControlMode {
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
        about = "QuicStreamer Linux host (Portal + PipeWire + HW/SW encoders + Iroh)"
    )]
    struct Cli {
        #[arg(long, value_enum)]
        codec: Option<CodecArg>,
        #[arg(long, value_enum)]
        force_codec: Option<CodecArg>,
        /// Preferred GStreamer video encoder factory name (e.g. vaav1enc, vah265enc, vah264enc, vulkanh264enc, svtav1enc, vp9enc).
        #[arg(long)]
        encoder: Option<String>,
        #[arg(long)]
        width: Option<u32>,
        #[arg(long)]
        height: Option<u32>,
        #[arg(long)]
        fps: Option<u32>,
        #[arg(long, value_enum)]
        bitrate_mode: Option<BitrateModeArg>,
        /// Manual fixed bitrate in kbps (implies --bitrate-mode fixed when passed without --bitrate-mode).
        #[arg(long)]
        bitrate: Option<u32>,
        #[arg(long)]
        start_bitrate: Option<u32>,
        #[arg(long)]
        min_bitrate: Option<u32>,
        #[arg(long)]
        max_bitrate: Option<u32>,
        #[arg(long, value_enum)]
        rate_control: Option<RateControlArg>,
        /// Quantizer / quality value used in CQP / QVBR modes.
        #[arg(long)]
        qp: Option<u32>,
        /// Encoder speed/quality preset value (target-usage / preset / cpu-used).
        #[arg(long)]
        speed: Option<u32>,
        /// Opus audio bitrate in kbps (4..=650).
        #[arg(long)]
        audio_bitrate: Option<u32>,
        /// PipeWire sink monitor, running app, or source (id, serial, name, or substring). Repeat to mix multiple streams.
        #[arg(long, conflicts_with_all = ["audio_default_sink", "no_audio"])]
        audio_target: Vec<String>,
        /// Capture the default system output sink monitor without prompting.
        #[arg(long, conflicts_with_all = ["audio_target", "no_audio"])]
        audio_default_sink: bool,
        /// Disable audio (video only) without prompting.
        #[arg(long, conflicts_with_all = ["audio_target", "audio_default_sink"])]
        no_audio: bool,
        /// Use synthetic videotestsrc + audiotestsrc instead of Portal/PipeWire (for automated QA).
        #[arg(long)]
        synthetic: bool,
        /// Write the active session ticket (qst1_...) to this file once the host server starts.
        #[arg(long)]
        ticket_file: Option<PathBuf>,
        /// Disable Iroh relay servers (direct/local loopback QA only).
        #[arg(long)]
        no_relays: bool,
        /// Always open the xdg-desktop-portal screen/window picker (default).
        #[arg(long)]
        repick: bool,
        /// Reuse the saved xdg-desktop-portal restore token instead of prompting.
        #[arg(long, conflicts_with = "repick")]
        restore: bool,
        #[arg(long)]
        save_config: bool,
        /// Disable the Ratatui interface and run with plain CLI logs.
        #[arg(long, visible_alias = "headless")]
        no_tui: bool,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum EnabledAudioSelection {
        DefaultSinkMonitor,
        Targets(Vec<qs_sender::audio_pw::AudioTargetSpec>),
    }

    impl EnabledAudioSelection {
        fn try_from_selection(sel: &AudioSelection) -> Option<Self> {
            match sel {
                AudioSelection::Disabled => None,
                AudioSelection::DefaultSinkMonitor => Some(Self::DefaultSinkMonitor),
                AudioSelection::Targets(targets) if !targets.is_empty() => {
                    Some(Self::Targets(targets.clone()))
                }
                AudioSelection::Targets(_) => None,
            }
        }

        fn to_audio_selection(&self) -> AudioSelection {
            match self {
                Self::DefaultSinkMonitor => AudioSelection::DefaultSinkMonitor,
                Self::Targets(targets) => AudioSelection::Targets(targets.clone()),
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum HostAudioState {
        Disabled,
        Active(EnabledAudioSelection),
        Muted(EnabledAudioSelection),
        Stopped {
            reason: String,
            last: EnabledAudioSelection,
        },
    }

    impl HostAudioState {
        fn selection_for_save(&self) -> AudioSelection {
            match self {
                Self::Active(sel) | Self::Muted(sel) => sel.to_audio_selection(),
                Self::Disabled | Self::Stopped { .. } => AudioSelection::Disabled,
            }
        }
    }

    /// Transition `HostAudioState::Active` to `Stopped` only when the bus event's
    /// generation matches `current_gen`, advancing `current_gen` on match so queued
    /// duplicate events (e.g. Error followed by Eos) cannot overwrite state.
    fn handle_audio_pipeline_event(
        state: &mut HostAudioState,
        current_gen: &mut u64,
        event_gen: u64,
        reason: &str,
    ) -> bool {
        if event_gen != *current_gen {
            return false;
        }
        let HostAudioState::Active(last) = state.clone() else {
            return false;
        };
        *current_gen = current_gen.wrapping_add(1);
        *state = HostAudioState::Stopped {
            reason: reason.to_string(),
            last,
        };
        true
    }

    fn sync_audio_ui(state: &HostAudioState, tui_app: &mut Option<TuiApp>) {
        let Some(app) = tui_app.as_mut() else {
            return;
        };
        match state {
            HostAudioState::Disabled => {
                app.audio_disabled = true;
                app.audio_muted = false;
                app.audio_label = "Off (video only)".into();
                app.active_audio_selection = AudioPickerSelection::Disabled;
            }
            HostAudioState::Active(sel) => {
                let raw = sel.to_audio_selection();
                app.audio_disabled = false;
                app.audio_muted = false;
                app.audio_label = selection_label(&raw);
                app.active_audio_selection = AudioPickerSelection::from_audio_selection(&raw);
            }
            HostAudioState::Muted(sel) => {
                let raw = sel.to_audio_selection();
                app.audio_disabled = false;
                app.audio_muted = true;
                app.audio_label = selection_label(&raw);
                app.active_audio_selection = AudioPickerSelection::from_audio_selection(&raw);
            }
            HostAudioState::Stopped { reason, last } => {
                let raw = last.to_audio_selection();
                app.audio_disabled = true;
                app.audio_muted = false;
                app.audio_label = reason.clone();
                app.active_audio_selection = AudioPickerSelection::from_audio_selection(&raw);
            }
        }
    }

    struct ActiveRepick {
        id: u64,
        cancel_tx: watch::Sender<bool>,
    }

    enum RebuildOutcome {
        Applied {
            state: CodecState,
            built_cfg: RunningVideoConfig,
        },
        RolledBack {
            message: String,
            state: CodecState,
            built_cfg: RunningVideoConfig,
        },
        Superseded {
            message: String,
            state: CodecState,
            built_cfg: RunningVideoConfig,
        },
        Fatal(String),
    }

    /// Exhaustive commit helper so every video/bitrate rebuild site updates `run_cfg`
    /// from the actually started pipeline config and never swallows rollbacks or switches.
    fn apply_rebuild_outcome(
        outcome: RebuildOutcome,
        run_cfg: &mut RunningVideoConfig,
        info_toast: Option<&str>,
        rollback_prefix: &str,
        tui_app: &mut Option<TuiApp>,
        video_pipe: &Option<VideoPipeline>,
        eff_overrides: &std::collections::BTreeMap<String, String>,
    ) -> Result<Option<(CodecState, bool)>, String> {
        let res = match outcome {
            RebuildOutcome::Applied { state, built_cfg } => {
                *run_cfg = built_cfg;
                if let (Some(msg), Some(app)) = (info_toast, tui_app.as_mut()) {
                    app.set_toast(msg.to_string(), ToastKind::Info);
                }
                Ok(Some((state, true)))
            }
            RebuildOutcome::RolledBack {
                message,
                state,
                built_cfg,
            } => {
                *run_cfg = built_cfg;
                warn!("{rollback_prefix} rolled back: {message}");
                if let Some(app) = tui_app.as_mut() {
                    app.set_toast(
                        format!("{rollback_prefix} failed ({message}); rolled back"),
                        ToastKind::Error,
                    );
                }
                Ok(Some((state, false)))
            }
            RebuildOutcome::Superseded {
                message,
                state,
                built_cfg,
            } => {
                *run_cfg = built_cfg;
                warn!(
                    "{rollback_prefix} failed ({message}); concurrent viewer switched codec (gen {})",
                    state.generation
                );
                if let Some(app) = tui_app.as_mut() {
                    app.set_toast(
                        format!(
                            "{rollback_prefix} failed ({message}); switched to {}",
                            run_cfg.codec.display_name()
                        ),
                        ToastKind::Warn,
                    );
                }
                Ok(None)
            }
            RebuildOutcome::Fatal(msg) => return Err(msg),
        };
        if let Some(app) = tui_app.as_mut() {
            app.active_codec = run_cfg.codec;
            app.encoder_overrides = eff_overrides.clone();
            app.active_encoder = video_pipe.as_ref().map(|p| p.encoder_info.clone());
            app.rate_control = run_cfg.rate_control;
            app.speed_preset = run_cfg.speed_preset;
            app.qp = run_cfg.qp;
            app.max_width = run_cfg.max_width;
            app.max_height = run_cfg.max_height;
            app.fps = run_cfg.fps;
        }
        res
    }

    fn validate_cli_codec_and_encoder(
        effective_codec: &mut VideoCodec,
        cli_codec: Option<VideoCodec>,
        force_codec: Option<VideoCodec>,
        cli_encoder: Option<&str>,
        registry: &EncoderRegistry,
    ) -> Result<Option<(VideoCodec, String)>> {
        let host_codecs = registry.supported_codecs();
        if host_codecs.is_empty() {
            return Err(anyhow::anyhow!(
                "No supported GStreamer video encoders found (need VA-API, Vulkan, NVENC, SVT-AV1, x264, x265, or VP9)"
            ));
        }
        if let Some(forced) = force_codec
            && !registry.has_codec(forced)
        {
            return Err(anyhow::anyhow!(
                "Requested --force-codec {} has no installed GStreamer encoder",
                forced.display_name()
            ));
        }
        if !registry.has_codec(*effective_codec) {
            let fallback = host_codecs[0];
            warn!(
                "No encoder found for {}; falling back to {}",
                effective_codec.display_name(),
                fallback.display_name()
            );
            *effective_codec = fallback;
        }
        if let Some(factory) = cli_encoder {
            let enc = registry
                .find_factory(factory)
                .ok_or_else(|| anyhow::anyhow!("Encoder factory '{factory}' not found"))?;
            if let Some(forced) = force_codec {
                if enc.codec != forced {
                    return Err(anyhow::anyhow!(
                        "Encoder '{}' produces {}, which conflicts with --force-codec {}",
                        enc.factory_name,
                        enc.codec.display_name(),
                        forced.display_name()
                    ));
                }
            } else if let Some(explicit_codec) = cli_codec {
                if enc.codec != explicit_codec {
                    return Err(anyhow::anyhow!(
                        "Encoder '{}' produces {}, which conflicts with --codec {}",
                        enc.factory_name,
                        enc.codec.display_name(),
                        explicit_codec.display_name()
                    ));
                }
            } else {
                *effective_codec = enc.codec;
            }
            return Ok(Some((enc.codec, enc.factory_name.clone())));
        }
        Ok(None)
    }

    fn apply_audio_selection(cfg: &mut HostConfig, sel: &AudioSelection) {
        match sel {
            AudioSelection::DefaultSinkMonitor => {
                cfg.audio_mode = AudioMode::SystemMonitor;
                cfg.audio_target = None;
                cfg.audio_targets.clear();
            }
            AudioSelection::Targets(targets) if !targets.is_empty() => {
                cfg.audio_mode = AudioMode::Target;
                cfg.audio_target = if targets.len() == 1 {
                    Some(targets[0].target_object.clone())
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

    struct AudioRuntime {
        audio_pipe: Option<AudioPipeline>,
        audio_rx: Option<mpsc::Receiver<EncodedAudioFrame>>,
    }

    impl AudioRuntime {
        async fn stop(&mut self) {
            if let Some(pipe) = self.audio_pipe.take() {
                pipe.stop().await;
            }
            self.audio_rx = None;
        }
    }

    fn format_audio_node_line(node: &AudioTargetNode) -> String {
        match node.kind {
            AudioNodeKind::App => {
                let bin = node
                    .binary
                    .as_deref()
                    .map(|b| format!(" [{b}]"))
                    .unwrap_or_default();
                format!("[{}] {}{}", node.kind.label(), node.display_name, bin)
            }
            AudioNodeKind::Sink | AudioNodeKind::Source => {
                format!(
                    "[{}] {} ({})",
                    node.kind.label(),
                    node.display_name,
                    node.name
                )
            }
        }
    }

    fn selection_label(sel: &AudioSelection) -> String {
        match sel {
            AudioSelection::DefaultSinkMonitor => "Default system output sink (monitor)".into(),
            AudioSelection::Targets(targets) => targets
                .iter()
                .map(|t| t.label.as_str())
                .collect::<Vec<_>>()
                .join(" + "),
            AudioSelection::Disabled => "Disabled (video only)".into(),
        }
    }

    fn compute_default_audio_opts(nodes: &[AudioTargetNode], cfg: &HostConfig) -> Vec<usize> {
        let mut default_opts = Vec::new();
        for q in &cfg.audio_targets {
            if let Some(i) = find_audio_node_index(nodes, q) {
                let opt = i + 2;
                if !default_opts.contains(&opt) {
                    default_opts.push(opt);
                }
            }
        }
        if let Some(q) = cfg.audio_target.as_deref()
            && let Some(i) = find_audio_node_index(nodes, q)
        {
            let opt = i + 2;
            if !default_opts.contains(&opt) {
                default_opts.push(opt);
            }
        }
        if default_opts.is_empty() {
            default_opts.push(if cfg.audio_mode == AudioMode::Disabled {
                0
            } else {
                1
            });
        }
        default_opts
    }

    fn parse_audio_picker_choice(
        choice: &str,
        nodes: &[AudioTargetNode],
        default_opts: &[usize],
    ) -> AudioSelection {
        let indices: Vec<usize> = if choice.trim().is_empty() {
            default_opts.to_vec()
        } else {
            let mut parsed = Vec::new();
            let mut valid = true;
            for tok in choice.split([',', ' ', '\t']).filter(|s| !s.is_empty()) {
                match tok.parse::<usize>() {
                    Ok(n) if n <= nodes.len() + 1 => {
                        if !parsed.contains(&n) {
                            parsed.push(n);
                        }
                    }
                    _ => {
                        valid = false;
                        break;
                    }
                }
            }
            if !valid || parsed.is_empty() {
                let def_str = default_opts
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(",");
                println!("Unrecognized choice; using default option(s) [{def_str}].");
                default_opts.to_vec()
            } else {
                parsed
            }
        };

        if indices.len() == 1 && indices[0] == 0 {
            return AudioSelection::Disabled;
        }
        if indices.len() == 1 && indices[0] == 1 {
            return AudioSelection::DefaultSinkMonitor;
        }
        let chosen: Vec<&AudioTargetNode> = indices
            .into_iter()
            .filter(|&n| n >= 2)
            .map(|n| &nodes[n - 2])
            .collect();
        AudioSelection::from_nodes(&chosen)
    }

    async fn headless_audio_picker(
        capture_node_name: &str,
        cfg: &HostConfig,
    ) -> Result<AudioSelection> {
        let nodes = list_audio_nodes(capture_node_name)
            .await
            .unwrap_or_default();
        let default_opts = compute_default_audio_opts(&nodes, cfg);
        let default_str = default_opts
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");

        println!("\n=== Audio Source Selection ===");
        println!("  [0] No audio (video only)");
        println!("  [1] Default system output sink (monitor)");
        for (i, node) in nodes.iter().enumerate() {
            println!("  [{}] {}", i + 2, format_audio_node_line(node));
        }
        print!("Select option(s), comma-separated to mix (e.g. 2,3) [{default_str}]: ");
        io::stdout().flush()?;

        let line = tokio::task::spawn_blocking(|| {
            let mut s = String::new();
            let _ = io::stdin().read_line(&mut s);
            s
        })
        .await?;
        Ok(parse_audio_picker_choice(
            line.trim(),
            &nodes,
            &default_opts,
        ))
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
        let bytes = text.as_bytes().to_vec();
        let fut = async move {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(&bytes).await;
                drop(stdin);
            }
            child.wait().await
        };
        matches!(
            tokio::time::timeout(Duration::from_secs(1), fut).await,
            Ok(Ok(status)) if status.success()
        )
    }

    async fn recv_audio_opt(audio: &mut Option<AudioRuntime>) -> Option<EncodedAudioFrame> {
        match audio.as_mut().and_then(|a| a.audio_rx.as_mut()) {
            Some(rx) => rx.recv().await,
            None => std::future::pending().await,
        }
    }

    async fn recv_tui_ev_opt(rx: &mut Option<mpsc::Receiver<Event>>) -> Option<Event> {
        match rx.as_mut() {
            Some(r) => r.recv().await,
            None => std::future::pending().await,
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
                        Some(s) => { s.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    }

    enum CaptureSource {
        Portal(ScreenCastSession),
        Synthetic { width: u32, height: u32 },
    }

    impl CaptureSource {
        fn dims(&self) -> (Option<u32>, Option<u32>) {
            match self {
                Self::Portal(p) => (p.width, p.height),
                Self::Synthetic { width, height } => (Some(*width), Some(*height)),
            }
        }

        fn restore_token(&self) -> Option<String> {
            match self {
                Self::Portal(p) => p.restore_token.clone(),
                Self::Synthetic { .. } => None,
            }
        }

        fn is_synthetic(&self) -> bool {
            matches!(self, Self::Synthetic { .. })
        }

        fn label(&self) -> String {
            match self {
                Self::Portal(p) => format!("PipeWire node {}", p.node_id),
                Self::Synthetic { width, height } => format!("synthetic {width}x{height}"),
            }
        }

        fn start_video_pipeline(
            &self,
            params: VideoParams,
            video_tx: mpsc::Sender<EncodedVideoFrame>,
            pipe_ev_tx: mpsc::Sender<PipelineEvent>,
            internal_pli: Arc<Notify>,
        ) -> io::Result<VideoPipeline> {
            match self {
                Self::Portal(p) => p.clone_pw_fd().and_then(|fd| {
                    VideoPipeline::from_pipewire(
                        fd,
                        p.node_id,
                        params,
                        video_tx,
                        pipe_ev_tx,
                        internal_pli,
                    )
                    .map_err(io::Error::other)
                }),
                Self::Synthetic { .. } => {
                    VideoPipeline::synthetic(params, video_tx, pipe_ev_tx, internal_pli)
                        .map_err(io::Error::other)
                }
            }
        }

        async fn wait_closed(&mut self) {
            match self {
                Self::Portal(p) => {
                    let _ = (&mut p.closed_rx).await;
                }
                Self::Synthetic { .. } => std::future::pending::<()>().await,
            }
        }

        async fn close(self) {
            if let Self::Portal(p) = self {
                p.close().await;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn make_video_params(
        capture: &CaptureSource,
        codec: VideoCodec,
        codec_generation: u64,
        max_width: u32,
        max_height: u32,
        fps: u32,
        bitrate_kbps: u32,
        encoder_factory: Option<String>,
        rate_control: RateControlMode,
        qp: Option<u32>,
        speed_preset: Option<u32>,
    ) -> VideoParams {
        let (src_width, src_height) = capture.dims();
        VideoParams {
            codec,
            codec_generation,
            src_width,
            src_height,
            max_width,
            max_height,
            fps,
            bitrate_kbps,
            encoder_factory,
            rate_control,
            qp,
            speed_preset,
        }
    }

    fn start_audio_runtime(
        capture_node_name: &str,
        sel: &AudioSelection,
        bitrate_bps: u32,
        frame_ms: qs_sender::config::OpusFrameMs,
        audio_gen: u64,
        pipe_ev_tx: &mpsc::Sender<PipelineEvent>,
        synthetic_audio: bool,
    ) -> Result<(Option<AudioConfig>, Option<AudioRuntime>)> {
        match sel {
            AudioSelection::Disabled => Ok((None, None)),
            sel => {
                let (a_tx, a_rx) = mpsc::channel::<EncodedAudioFrame>(32);
                let pipe = if synthetic_audio {
                    AudioPipeline::synthetic_with_generation(
                        bitrate_bps,
                        frame_ms,
                        audio_gen,
                        a_tx,
                        pipe_ev_tx.clone(),
                    )?
                } else {
                    AudioPipeline::from_pipewire(
                        capture_node_name,
                        sel,
                        bitrate_bps,
                        frame_ms,
                        audio_gen,
                        a_tx,
                        pipe_ev_tx.clone(),
                    )?
                };
                Ok((
                    Some(AudioConfig {
                        codec: AudioCodec::Opus,
                        sample_rate: 48_000,
                        channels: 2,
                        frame_ms: frame_ms.as_u16(),
                    }),
                    Some(AudioRuntime {
                        audio_pipe: Some(pipe),
                        audio_rx: Some(a_rx),
                    }),
                ))
            }
        }
    }

    async fn run_startup_audio_tui(
        term: &mut TerminalGuard,
        ev_rx: &mut mpsc::Receiver<Event>,
        app: &mut TuiApp,
        log_buf: &LogBuffer,
        capture_node_name: String,
        effective: &HostConfig,
    ) -> Result<Option<AudioSelection>> {
        let initial_nodes = list_audio_nodes(&capture_node_name)
            .await
            .unwrap_or_default();
        let defaults = compute_default_audio_opts(&initial_nodes, effective);
        app.open_audio_picker(initial_nodes, &defaults, true);

        let (nodes_tx, mut nodes_rx) = mpsc::channel::<(u64, Vec<AudioTargetNode>)>(4);
        let mut active_refresh_id = 0u64;
        let mut draw_tick = tokio::time::interval(Duration::from_millis(100));
        let shutdown = shutdown_signal();
        tokio::pin!(shutdown);

        loop {
            let logs = log_buf.snapshot();
            term.terminal.draw(|f| render(f, app, &logs))?;

            tokio::select! {
                _ = &mut shutdown => return Ok(None),
                Some((id, nodes)) = nodes_rx.recv() => {
                    if id == active_refresh_id {
                        app.update_audio_picker_nodes(nodes);
                    }
                }
                Some(ev) = ev_rx.recv() => {
                    if let Event::Key(k) = ev
                        && let Some(cmd) = app.handle_key(k)
                    {
                        match cmd {
                            UiCommand::StartupAudioSelected(sel) => return Ok(Some(sel)),
                            UiCommand::RefreshAudioNodes => {
                                active_refresh_id = active_refresh_id.wrapping_add(1);
                                let id = active_refresh_id;
                                let name = capture_node_name.clone();
                                let tx = nodes_tx.clone();
                                tokio::spawn(async move {
                                    let list = list_audio_nodes(&name).await.unwrap_or_default();
                                    let _ = tx.send((id, list)).await;
                                });
                            }
                            UiCommand::Quit => return Ok(None),
                            _ => {}
                        }
                    }
                }
                _ = draw_tick.tick() => {}
            }
        }
    }

    async fn run_portal_wait_tui(
        term: &mut TerminalGuard,
        ev_rx: &mut mpsc::Receiver<Event>,
        app: &mut TuiApp,
        log_buf: &LogBuffer,
        restore_token: Option<String>,
    ) -> Result<Option<ScreenCastSession>> {
        app.phase = AppPhase::StartupPortalWait;
        let (portal_cancel_tx, portal_cancel_rx) = watch::channel(false);
        let portal_fut = ScreenCastSession::start(restore_token, portal_cancel_rx);
        tokio::pin!(portal_fut);
        let mut draw_tick = tokio::time::interval(Duration::from_millis(100));
        let shutdown = shutdown_signal();
        tokio::pin!(shutdown);

        loop {
            let logs = log_buf.snapshot();
            term.terminal.draw(|f| render(f, app, &logs))?;

            tokio::select! {
                res = &mut portal_fut => {
                    return res.context("ScreenCast portal session failed").map(Some);
                }
                _ = &mut shutdown => {
                    let _ = portal_cancel_tx.send(true);
                    let _ = tokio::time::timeout(Duration::from_secs(3), &mut portal_fut).await;
                    return Ok(None);
                }
                Some(ev) = ev_rx.recv() => {
                    if let Event::Key(k) = ev
                        && matches!(app.handle_key(k), Some(UiCommand::Quit))
                    {
                        let _ = portal_cancel_tx.send(true);
                        let _ = tokio::time::timeout(Duration::from_secs(3), &mut portal_fut).await;
                        return Ok(None);
                    }
                }
                _ = draw_tick.tick() => {}
            }
        }
    }

    #[derive(Clone)]
    struct RunningVideoConfig {
        codec: VideoCodec,
        max_width: u32,
        max_height: u32,
        fps: u32,
        encoder_factory: Option<String>,
        rate_control: RateControlMode,
        qp: Option<u32>,
        speed_preset: Option<u32>,
    }

    impl RunningVideoConfig {
        fn from_validated(cfg: &ValidatedHostConfig, codec: VideoCodec) -> Self {
            Self {
                codec,
                max_width: cfg.max_width,
                max_height: cfg.max_height,
                fps: cfg.fps,
                encoder_factory: cfg.encoder_overrides.get(codec.config_key()).cloned(),
                rate_control: cfg.rate_control,
                qp: cfg.qp,
                speed_preset: cfg.speed_preset,
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn rebuild_video_pipeline(
        video_pipe: &mut Option<VideoPipeline>,
        video_rx: &mut mpsc::Receiver<EncodedVideoFrame>,
        video_tx: &mpsc::Sender<EncodedVideoFrame>,
        pipe_ev_tx: &mpsc::Sender<PipelineEvent>,
        internal_pli: &Arc<Notify>,
        portal: &CaptureSource,
        server: &BroadcastServer,
        current_gen: &mut u64,
        existing_state: Option<CodecState>,
        current_bitrate: u32,
        next_cfg: &RunningVideoConfig,
        fallback_cfg: &RunningVideoConfig,
        revert_preferred: Option<(VideoCodec, VideoCodec)>,
        effective_overrides: &std::collections::BTreeMap<String, String>,
    ) -> RebuildOutcome {
        let target_state = match existing_state {
            Some(st) => st,
            None => server.bump_video_generation().await,
        };
        if let Some(old) = video_pipe.take() {
            old.stop().await;
        }
        while video_rx.try_recv().is_ok() {}
        *current_gen = target_state.generation;

        // Always use the server's authoritative codec for `target_state.generation`
        // so frames are never dropped due to a concurrent viewer switch.
        let build_codec = target_state.codec;
        let build_factory = if build_codec == next_cfg.codec {
            next_cfg.encoder_factory.clone()
        } else {
            effective_overrides.get(build_codec.config_key()).cloned()
        };

        let res = portal.start_video_pipeline(
            make_video_params(
                portal,
                build_codec,
                *current_gen,
                next_cfg.max_width,
                next_cfg.max_height,
                next_cfg.fps,
                current_bitrate,
                build_factory.clone(),
                next_cfg.rate_control,
                next_cfg.qp,
                next_cfg.speed_preset,
            ),
            video_tx.clone(),
            pipe_ev_tx.clone(),
            Arc::clone(internal_pli),
        );

        match res {
            Ok(p) => {
                *video_pipe = Some(p);
                let mut built_cfg = next_cfg.clone();
                built_cfg.codec = build_codec;
                built_cfg.encoder_factory = build_factory;
                RebuildOutcome::Applied {
                    state: target_state,
                    built_cfg,
                }
            }
            Err(err) => {
                let err_msg = format!("{err}");
                warn!("Failed to rebuild video pipeline ({err_msg}); attempting safe rollback");
                let rb_outcome = server
                    .rollback_codec_if_current(target_state.generation, revert_preferred)
                    .await;
                let (superseded, rb_state) = match rb_outcome {
                    RollbackOutcome::RolledBack(cs) => (false, cs),
                    RollbackOutcome::Superseded(cs) => (true, cs),
                };
                *current_gen = rb_state.generation;
                let rb_factory = if rb_state.codec == fallback_cfg.codec {
                    fallback_cfg.encoder_factory.clone()
                } else {
                    effective_overrides
                        .get(rb_state.codec.config_key())
                        .cloned()
                };
                match portal.start_video_pipeline(
                    make_video_params(
                        portal,
                        rb_state.codec,
                        *current_gen,
                        fallback_cfg.max_width,
                        fallback_cfg.max_height,
                        fallback_cfg.fps,
                        current_bitrate,
                        rb_factory.clone(),
                        fallback_cfg.rate_control,
                        fallback_cfg.qp,
                        fallback_cfg.speed_preset,
                    ),
                    video_tx.clone(),
                    pipe_ev_tx.clone(),
                    Arc::clone(internal_pli),
                ) {
                    Ok(p) => {
                        p.force_keyframe();
                        *video_pipe = Some(p);
                        let mut built_cfg = fallback_cfg.clone();
                        built_cfg.codec = rb_state.codec;
                        built_cfg.encoder_factory = rb_factory;
                        if superseded {
                            RebuildOutcome::Superseded {
                                message: err_msg,
                                state: rb_state,
                                built_cfg,
                            }
                        } else {
                            RebuildOutcome::RolledBack {
                                message: err_msg,
                                state: rb_state,
                                built_cfg,
                            }
                        }
                    }
                    Err(rb_err) => RebuildOutcome::Fatal(format!(
                        "rebuild failed ({err_msg}); rollback failed ({rb_err})"
                    )),
                }
            }
        }
    }

    fn startup_restore_token(restore: bool, saved: Option<&str>) -> Option<String> {
        if restore {
            saved.map(ToOwned::to_owned)
        } else {
            None
        }
    }

    pub async fn run() -> Result<()> {
        let cli = Cli::parse();
        let use_tui = !cli.no_tui && io::stdin().is_terminal() && io::stdout().is_terminal();
        let log_buf = LogBuffer::new();
        let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
        if use_tui {
            tracing_subscriber::registry()
                .with(filter)
                .with(log_buf.layer())
                .init();
        } else {
            fmt().with_env_filter(filter).init();
        }

        let (mut disk_cfg, mut disk_cfg_corrupt) = match HostConfig::load() {
            Ok(c) => (c, false),
            Err(err) => {
                warn!(
                    "Could not load config ({err:#}); using defaults and refusing automatic overwrite until saved explicitly"
                );
                (HostConfig::default(), true)
            }
        };
        let mut effective = disk_cfg.clone();

        let cli_codec = cli.codec.map(CodecArg::into_proto);
        if let Some(c) = cli_codec {
            effective.codec = c;
        }
        let force_codec = cli.force_codec.map(CodecArg::into_proto);
        if let Some(w) = cli.width {
            effective.max_width = w;
        }
        if let Some(h) = cli.height {
            effective.max_height = h;
        }
        if let Some(fps) = cli.fps {
            effective.fps = fps;
        }
        if let Some(mode) = cli.bitrate_mode {
            effective.bitrate_mode = mode.into_proto();
        }
        if let Some(b) = cli.bitrate {
            effective.fixed_bitrate_kbps = b;
            if cli.bitrate_mode.is_none() {
                effective.bitrate_mode = BitrateMode::Fixed;
            }
        }
        if let Some(b) = cli.start_bitrate {
            effective.start_bitrate_kbps = b;
        }
        if let Some(b) = cli.min_bitrate {
            effective.min_bitrate_kbps = b;
        }
        if let Some(b) = cli.max_bitrate {
            effective.max_bitrate_kbps = b;
        }
        if let Some(rc) = cli.rate_control {
            effective.rate_control = rc.into_cfg();
        }
        if let Some(qp) = cli.qp {
            effective.qp = Some(qp);
        }
        if let Some(speed) = cli.speed {
            effective.speed_preset = Some(speed);
        }
        if let Some(audio_kbps) = cli.audio_bitrate {
            effective.audio_bitrate_bps = audio_kbps.saturating_mul(1_000);
        }

        let registry = EncoderRegistry::discover().context("failed to discover video encoders")?;
        if let Some((enc_codec, factory)) = validate_cli_codec_and_encoder(
            &mut effective.codec,
            cli_codec,
            force_codec,
            cli.encoder.as_deref(),
            &registry,
        )? {
            effective
                .encoder_overrides
                .insert(enc_codec.config_key().to_string(), factory);
        }
        let host_codecs = registry.supported_codecs();

        let capture_node_name = default_capture_node_name();
        let mut tui_guard: Option<TerminalGuard> = None;
        let mut tui_ev_rx: Option<mpsc::Receiver<Event>> = None;
        let mut tui_app: Option<TuiApp> = None;

        if use_tui {
            let (guard, rx) = TerminalGuard::enter()?;
            tui_guard = Some(guard);
            tui_ev_rx = Some(rx);
            let mut app = TuiApp::new(
                AppPhase::StartupAudioPicker,
                registry.clone(),
                force_codec.unwrap_or(effective.codec),
                effective.encoder_overrides.clone(),
                effective.rate_control,
                effective.speed_preset,
                effective.qp,
                effective.bitrate_mode,
                if effective.bitrate_mode == BitrateMode::Fixed {
                    effective.fixed_bitrate_kbps
                } else {
                    effective.start_bitrate_kbps
                },
                effective.fixed_bitrate_kbps,
                effective.min_bitrate_kbps,
                effective.max_bitrate_kbps,
                effective.max_width,
                effective.max_height,
                effective.fps,
                "Default system output sink".into(),
                effective.audio_bitrate_bps,
                false,
            );
            app.force_codec = force_codec;
            tui_app = Some(app);
        }

        let audio_selection = if cli.no_audio {
            AudioSelection::Disabled
        } else if cli.synthetic || cli.audio_default_sink {
            AudioSelection::DefaultSinkMonitor
        } else if !cli.audio_target.is_empty() {
            let nodes = list_audio_nodes(&capture_node_name)
                .await
                .context("failed to list PipeWire audio nodes")?;
            resolve_audio_targets(&nodes, &cli.audio_target).map_err(|missing| {
                let avail = if nodes.is_empty() {
                    "  (no PipeWire audio nodes found)".to_string()
                } else {
                    nodes
                        .iter()
                        .map(|n| format!("  - {} [id={}]", format_audio_node_line(n), n.id))
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                anyhow::anyhow!("PipeWire audio target '{missing}' not found. Available:\n{avail}")
            })?
        } else if let (Some(term), Some(ev_rx), Some(app)) =
            (tui_guard.as_mut(), tui_ev_rx.as_mut(), tui_app.as_mut())
        {
            match run_startup_audio_tui(
                term,
                ev_rx,
                app,
                &log_buf,
                capture_node_name.clone(),
                &effective,
            )
            .await?
            {
                Some(sel) => sel,
                None => return Ok(()),
            }
        } else {
            headless_audio_picker(&capture_node_name, &effective).await?
        };
        apply_audio_selection(&mut effective, &audio_selection);

        let cfg = effective.validate().context("invalid host configuration")?;

        if cli.save_config {
            if let Err(err) = effective.save() {
                warn!("Failed to save config: {err:#}");
            } else {
                disk_cfg = effective.clone();
                disk_cfg_corrupt = false;
            }
        }

        let restore_token = startup_restore_token(cli.restore, cfg.restore_token.as_deref());
        let mut portal = if cli.synthetic {
            CaptureSource::Synthetic {
                width: cfg.max_width.min(1280),
                height: cfg.max_height.min(720),
            }
        } else if let (Some(term), Some(ev_rx), Some(app)) =
            (tui_guard.as_mut(), tui_ev_rx.as_mut(), tui_app.as_mut())
        {
            match run_portal_wait_tui(term, ev_rx, app, &log_buf, restore_token).await? {
                Some(p) => CaptureSource::Portal(p),
                None => return Ok(()),
            }
        } else {
            println!("\nRequesting screen share from xdg-desktop-portal...");
            let (portal_cancel_tx, portal_cancel_rx) = watch::channel(false);
            let portal_fut = ScreenCastSession::start(restore_token, portal_cancel_rx);
            tokio::pin!(portal_fut);
            let session = tokio::select! {
                res = &mut portal_fut => res.context("ScreenCast portal session failed")?,
                _ = shutdown_signal() => {
                    let _ = portal_cancel_tx.send(true);
                    let _ = tokio::time::timeout(Duration::from_secs(3), &mut portal_fut).await;
                    println!("\nCancelled before screen share started.");
                    return Ok(());
                }
            };
            CaptureSource::Portal(session)
        };

        let (pw_w, pw_h) = portal.dims();
        let dims = match (pw_w, pw_h) {
            (Some(w), Some(h)) => format!("{w}x{h}"),
            _ => "auto".into(),
        };
        info!("Capture source ready: {} ({dims})", portal.label());

        if !portal.is_synthetic()
            && !disk_cfg_corrupt
            && let Some(path) = HostConfig::config_path()
            && let Err(err) =
                HostConfig::update_restore_token_at(&path, &mut disk_cfg, portal.restore_token())
        {
            warn!("Failed to update restore_token: {err:#}");
        }

        let (video_tx, mut video_rx) = mpsc::channel::<EncodedVideoFrame>(32);
        let (pipe_ev_tx, mut pipe_ev_rx) = mpsc::channel::<PipelineEvent>(16);
        let internal_pli = Arc::new(Notify::new());

        let initial_codec = force_codec.unwrap_or(cfg.codec);
        let mut run_cfg = RunningVideoConfig::from_validated(&cfg, initial_codec);
        let mut current_gen = 1u64;
        let mut current_bitrate_gen = 1u64;
        let mut current_audio_gen = 1u64;
        let mut current_bitrate = if cfg.bitrate_mode == BitrateMode::Fixed {
            cfg.fixed_bitrate_kbps
        } else {
            cfg.abr.start_kbps
        };
        let mut audio_bitrate_bps = cfg.audio_bitrate_bps;

        let mut video_pipe = Some(portal.start_video_pipeline(
            make_video_params(
                &portal,
                run_cfg.codec,
                current_gen,
                run_cfg.max_width,
                run_cfg.max_height,
                run_cfg.fps,
                current_bitrate,
                run_cfg.encoder_factory.clone(),
                run_cfg.rate_control,
                run_cfg.qp,
                run_cfg.speed_preset,
            ),
            video_tx.clone(),
            pipe_ev_tx.clone(),
            Arc::clone(&internal_pli),
        )?);

        let synthetic_audio = cli.synthetic;
        let (audio_cfg, mut audio_runtime) = start_audio_runtime(
            &capture_node_name,
            &audio_selection,
            audio_bitrate_bps,
            cfg.opus_frame_ms,
            current_audio_gen,
            &pipe_ev_tx,
            synthetic_audio,
        )?;
        let mut audio_state = match EnabledAudioSelection::try_from_selection(&audio_selection) {
            Some(enabled) => HostAudioState::Active(enabled),
            None => HostAudioState::Disabled,
        };

        let (server, mut signals) = BroadcastServer::start_with_options(ServerOptions {
            use_relays: !cli.no_relays,
            preferred_codec: cfg.codec,
            force_codec,
            host_supported_codecs: host_codecs.clone(),
            abr_config: cfg.abr,
            bitrate_mode: cfg.bitrate_mode,
            fixed_bitrate_kbps: cfg.fixed_bitrate_kbps,
            active_audio: audio_cfg,
            limits: ServerLimits::default(),
        })
        .await?;

        let ticket_str = server.ticket.encode();
        if let Some(ref ticket_path) = cli.ticket_file {
            if let Some(parent) = ticket_path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(ticket_path, format!("{ticket_str}\n")).with_context(|| {
                format!("failed to write ticket file {}", ticket_path.display())
            })?;
        }
        let copied_initial = if cli.synthetic {
            false
        } else {
            try_copy_to_clipboard(&ticket_str).await
        };

        if let Some(app) = tui_app.as_mut() {
            app.phase = AppPhase::Dashboard;
            app.ticket = ticket_str.clone();
            app.active_codec = run_cfg.codec;
            app.preferred_codec = cfg.codec;
            app.active_encoder = video_pipe.as_ref().map(|p| p.encoder_info.clone());
            let (cap_w, cap_h) = portal.dims();
            app.telemetry.capture_width = cap_w;
            app.telemetry.capture_height = cap_h;
            app.telemetry.started_at = Instant::now();
            if copied_initial {
                app.set_toast(
                    "Session ticket copied to clipboard via wl-copy",
                    ToastKind::Info,
                );
            }
            info!("Streaming started (multiple viewers can connect via ticket)");
        } else {
            println!("\n========================================================");
            println!("Session Ticket (paste into quicstreamer-rx):");
            println!("\n  {ticket_str}\n");
            println!(
                "Audio source: {}",
                selection_label(&audio_state.selection_for_save())
            );
            println!("Press Ctrl+C to stop streaming.");
            println!("========================================================\n");
            if copied_initial {
                println!("(Copied ticket to clipboard via wl-copy)");
            }
        }
        sync_audio_ui(&audio_state, &mut tui_app);

        // Correlated async channels for non-blocking AudioPicker refresh and portal screen repick.
        let (audio_nodes_tx, mut audio_nodes_rx) = mpsc::channel::<(u64, Vec<AudioTargetNode>)>(4);
        let mut active_audio_refresh_id = 0u64;
        let (repick_tx, mut repick_rx) = mpsc::channel::<(u64, Result<ScreenCastSession>)>(2);
        let mut next_repick_id = 0u64;
        let mut active_repick: Option<ActiveRepick> = None;
        let mut portal_tasks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();

        let mut status_tick = tokio::time::interval(Duration::from_secs(5));
        let mut telemetry_tick = tokio::time::interval(Duration::from_secs(1));
        let mut tui_draw_tick = tokio::time::interval(Duration::from_millis(120));
        let mut win_video_bytes = 0u64;
        let mut win_audio_bytes = 0u64;
        let mut win_video_frames = 0u32;
        let mut last_telemetry = Instant::now();

        let shutdown = shutdown_signal();
        tokio::pin!(shutdown);

        let sync_video_ui =
            |app_opt: &mut Option<TuiApp>,
             rc: &RunningVideoConfig,
             pipe: &Option<VideoPipeline>,
             eff_overrides: &std::collections::BTreeMap<String, String>| {
                if let Some(app) = app_opt.as_mut() {
                    app.active_codec = rc.codec;
                    app.encoder_overrides = eff_overrides.clone();
                    app.active_encoder = pipe.as_ref().map(|p| p.encoder_info.clone());
                    app.rate_control = rc.rate_control;
                    app.speed_preset = rc.speed_preset;
                    app.qp = rc.qp;
                    app.max_width = rc.max_width;
                    app.max_height = rc.max_height;
                    app.fps = rc.fps;
                }
            };

        let apply_bitrate_update =
            |st: BitrateState, cur_gen: &mut u64, cur_br: &mut u32| -> bool {
                if st.generation < *cur_gen {
                    return false;
                }
                *cur_gen = st.generation;
                *cur_br = st.kbps;
                true
            };

        loop {
            if let (Some(term), Some(app)) = (tui_guard.as_mut(), tui_app.as_mut()) {
                let logs = log_buf.snapshot();
                let _ = term.terminal.draw(|f| render(f, app, &logs));
            }

            tokio::select! {
                biased;

                // 1. Lifecycle & pipeline events.
                _ = &mut shutdown => {
                    if !use_tui {
                        println!("\nStopping stream...");
                    }
                    break;
                }
                _ = portal.wait_closed() => {
                    warn!("Screen share ended by portal.");
                    break;
                }
                Some(ev) = pipe_ev_rx.recv() => {
                    match ev {
                        PipelineEvent::Error { source, message } => match source {
                            PipelineSource::Video { generation } => {
                                if generation != current_gen {
                                    continue;
                                }
                                warn!("Video pipeline (gen {generation}) error: {message}");
                                break;
                            }
                            PipelineSource::Audio { generation } => {
                                if !handle_audio_pipeline_event(
                                    &mut audio_state,
                                    &mut current_audio_gen,
                                    generation,
                                    "Stopped (pipeline error)",
                                ) {
                                    continue;
                                }
                                warn!("Audio pipeline (gen {generation}) error: {message}");
                                if let Some(mut ar) = audio_runtime.take() {
                                    ar.stop().await;
                                }
                                server.set_audio_config(None).await;
                                sync_audio_ui(&audio_state, &mut tui_app);
                                if let Some(app) = tui_app.as_mut() {
                                    app.set_toast("Audio pipeline stopped on error", ToastKind::Warn);
                                }
                            }
                        },
                        PipelineEvent::Eos { source } => match source {
                            PipelineSource::Video { generation } => {
                                if generation != current_gen {
                                    continue;
                                }
                                info!("Video pipeline (gen {generation}) reached EOS");
                                break;
                            }
                            PipelineSource::Audio { generation } => {
                                if !handle_audio_pipeline_event(
                                    &mut audio_state,
                                    &mut current_audio_gen,
                                    generation,
                                    "Ended (EOS)",
                                ) {
                                    continue;
                                }
                                info!("Audio pipeline (gen {generation}) reached EOS");
                                if let Some(mut ar) = audio_runtime.take() {
                                    ar.stop().await;
                                }
                                server.set_audio_config(None).await;
                                sync_audio_ui(&audio_state, &mut tui_app);
                            }
                        },
                    }
                }
                // 2. Background UI results (correlated audio node refresh, screen repick).
                Some((id, nodes)) = audio_nodes_rx.recv() => {
                    if id == active_audio_refresh_id
                        && let Some(app) = tui_app.as_mut()
                    {
                        app.update_audio_picker_nodes(nodes);
                    }
                }
                Some((id, res)) = repick_rx.recv() => {
                    while portal_tasks.try_join_next().is_some() {}
                    let is_active = active_repick.as_ref().is_some_and(|r| r.id == id);
                    if !is_active {
                        // Stale repick completed after cancel or replacement: close portal off-loop (tracked).
                        if let Ok(stale_portal) = res {
                            portal_tasks.spawn(stale_portal.close());
                        }
                        continue;
                    }
                    active_repick = None;
                    if let Some(app) = tui_app.as_mut()
                        && matches!(app.modal, Modal::RepickPortalWait)
                    {
                        app.modal = Modal::None;
                    }
                    match res {
                        Ok(new_portal) => {
                            let old_portal = std::mem::replace(&mut portal, CaptureSource::Portal(new_portal));
                            let target_state = server.bump_video_generation().await;
                            if let Some(old_pipe) = video_pipe.take() {
                                old_pipe.stop().await;
                            }
                            while video_rx.try_recv().is_ok() {}
                            current_gen = target_state.generation;
                            let build_codec = target_state.codec;
                            let build_factory = effective
                                .encoder_overrides
                                .get(build_codec.config_key())
                                .cloned();
                            match portal.start_video_pipeline(
                                make_video_params(
                                    &portal,
                                    build_codec,
                                    current_gen,
                                    run_cfg.max_width,
                                    run_cfg.max_height,
                                    run_cfg.fps,
                                    current_bitrate,
                                    build_factory.clone(),
                                    run_cfg.rate_control,
                                    run_cfg.qp,
                                    run_cfg.speed_preset,
                                ),
                                video_tx.clone(),
                                pipe_ev_tx.clone(),
                                Arc::clone(&internal_pli),
                            ) {
                                Ok(new_pipe) => {
                                    video_pipe = Some(new_pipe);
                                    run_cfg.codec = build_codec;
                                    run_cfg.encoder_factory = build_factory;
                                    // Persist restore_token only after new pipeline succeeds.
                                    if !portal.is_synthetic()
                                        && !disk_cfg_corrupt
                                        && let Some(path) = HostConfig::config_path()
                                        && let Err(err) = HostConfig::update_restore_token_at(
                                            &path,
                                            &mut disk_cfg,
                                            portal.restore_token(),
                                        )
                                    {
                                        warn!("Failed to update restore_token: {err:#}");
                                    }
                                    // Close old portal on tracked JoinSet so shutdown waits cleanly.
                                    portal_tasks.spawn(old_portal.close());
                                    sync_video_ui(&mut tui_app, &run_cfg, &video_pipe, &effective.encoder_overrides);
                                    if let Some(app) = tui_app.as_mut() {
                                        let (cap_w, cap_h) = portal.dims();
                                        app.telemetry.capture_width = cap_w;
                                        app.telemetry.capture_height = cap_h;
                                        app.set_toast("Switched captured screen/window", ToastKind::Info);
                                    }
                                    info!("Screen repicked to {}", portal.label());
                                }
                                Err(err) => {
                                    warn!("Failed to start video pipeline on repicked portal ({err}); attempting rollback to previous portal");
                                    let rejected_portal = std::mem::replace(&mut portal, old_portal);
                                    portal_tasks.spawn(rejected_portal.close());
                                    let rb_state = server.bump_video_generation().await;
                                    current_gen = rb_state.generation;
                                    let rb_codec = rb_state.codec;
                                    let rb_factory = effective
                                        .encoder_overrides
                                        .get(rb_codec.config_key())
                                        .cloned();
                                    match portal.start_video_pipeline(
                                        make_video_params(
                                            &portal,
                                            rb_codec,
                                            current_gen,
                                            run_cfg.max_width,
                                            run_cfg.max_height,
                                            run_cfg.fps,
                                            current_bitrate,
                                            rb_factory.clone(),
                                            run_cfg.rate_control,
                                            run_cfg.qp,
                                            run_cfg.speed_preset,
                                        ),
                                        video_tx.clone(),
                                        pipe_ev_tx.clone(),
                                        Arc::clone(&internal_pli),
                                    ) {
                                        Ok(rb_pipe) => {
                                            rb_pipe.force_keyframe();
                                            video_pipe = Some(rb_pipe);
                                            run_cfg.codec = rb_codec;
                                            run_cfg.encoder_factory = rb_factory;
                                            sync_video_ui(&mut tui_app, &run_cfg, &video_pipe, &effective.encoder_overrides);
                                            if let Some(app) = tui_app.as_mut() {
                                                app.set_toast(
                                                    format!("Repick failed ({err}); kept previous screen"),
                                                    ToastKind::Warn,
                                                );
                                            }
                                        }
                                        Err(rb_err) => {
                                            warn!("Fatal: repick rollback failed ({rb_err})");
                                            if let Some(app) = tui_app.as_mut() {
                                                app.set_toast(
                                                    format!("Repick failed ({err}); rollback failed ({rb_err})"),
                                                    ToastKind::Error,
                                                );
                                            }
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            info!("Screen repick cancelled/failed: {err:#}");
                            if let Some(app) = tui_app.as_mut() {
                                app.set_toast("Screen repick cancelled", ToastKind::Info);
                            }
                        }
                    }
                }
                // 3. Control signals & telemetry.
                _ = internal_pli.notified() => {
                    if let Some(ref p) = video_pipe {
                        p.force_keyframe();
                    }
                }
                Some(()) = signals.pli_rx.recv() => {
                    if let Some(ref p) = video_pipe {
                        p.force_keyframe();
                    }
                }
                Ok(()) = signals.bitrate_rx.changed() => {
                    let st = *signals.bitrate_rx.borrow_and_update();
                    if st.generation <= current_bitrate_gen {
                        continue;
                    }
                    current_bitrate_gen = st.generation;
                    current_bitrate = st.kbps;
                    if let Some(ref mut p) = video_pipe
                        && p.set_bitrate(st.kbps) == LiveUpdate::NeedsRebuild
                    {
                        let prev = run_cfg.clone();
                        let outcome = rebuild_video_pipeline(
                            &mut video_pipe,
                            &mut video_rx,
                            &video_tx,
                            &pipe_ev_tx,
                            &internal_pli,
                            &portal,
                            &server,
                            &mut current_gen,
                            None,
                            current_bitrate,
                            &run_cfg.clone(),
                            &prev,
                            None,
                            &effective.encoder_overrides,
                        )
                        .await;
                        if let Err(msg) = apply_rebuild_outcome(
                            outcome,
                            &mut run_cfg,
                            None,
                            "Bitrate rebuild",
                            &mut tui_app,
                            &video_pipe,
                            &effective.encoder_overrides,
                        ) {
                            warn!("Fatal video pipeline error: {msg}");
                            break;
                        }
                    }
                    if let Some(app) = tui_app.as_mut() {
                        app.current_target_kbps = st.kbps;
                    }
                }
                Ok(()) = signals.codec_rx.changed() => {
                    let desired = *signals.codec_rx.borrow_and_update();
                    if desired.generation <= current_gen {
                        continue;
                    }
                    if !registry.has_codec(desired.codec) {
                        warn!("Requested encoder {:?} unavailable; keeping current codec", desired.codec);
                        if let Some(ref mut p) = video_pipe
                            && let Some(cs) = server
                                .restore_running_codec(p.codec, desired.generation)
                                .await
                        {
                            current_gen = cs.generation;
                            p.set_codec_generation(cs.generation);
                            p.force_keyframe();
                        }
                        continue;
                    }
                    let prev = run_cfg.clone();
                    let mut candidate = run_cfg.clone();
                    candidate.codec = desired.codec;
                    candidate.encoder_factory = effective
                        .encoder_overrides
                        .get(desired.codec.config_key())
                        .cloned();
                    let outcome = rebuild_video_pipeline(
                        &mut video_pipe,
                        &mut video_rx,
                        &video_tx,
                        &pipe_ev_tx,
                        &internal_pli,
                        &portal,
                        &server,
                        &mut current_gen,
                        Some(desired),
                        current_bitrate,
                        &candidate,
                        &prev,
                        None,
                        &effective.encoder_overrides,
                    )
                    .await;
                    if let Err(msg) = apply_rebuild_outcome(
                        outcome,
                        &mut run_cfg,
                        None,
                        "Codec switch",
                        &mut tui_app,
                        &video_pipe,
                        &effective.encoder_overrides,
                    ) {
                        warn!("Fatal codec switch error: {msg}");
                        break;
                    }
                }
                // 4. TUI input events.
                Some(ev) = recv_tui_ev_opt(&mut tui_ev_rx) => {
                    let cmd = tui_app.as_mut().and_then(|app| match ev {
                        Event::Key(k) => app.handle_key(k),
                        Event::Mouse(m) => app.handle_mouse(m),
                        _ => None,
                    });
                    if let Some(cmd) = cmd {
                        match cmd {
                            UiCommand::Quit => break,
                            UiCommand::CancelRepick => {
                                if let Some(repick) = active_repick.take() {
                                    let _ = repick.cancel_tx.send(true);
                                }
                                if let Some(app) = tui_app.as_mut() {
                                    app.set_toast("Screen repick cancelled", ToastKind::Info);
                                }
                            }
                            UiCommand::ForceKeyframe => {
                                server.trigger_keyframe();
                                if let Some(ref p) = video_pipe {
                                    p.force_keyframe();
                                }
                                if let Some(app) = tui_app.as_mut() {
                                    app.set_toast("Forced keyframe (PLI)", ToastKind::Info);
                                }
                            }
                            UiCommand::CopyTicket => {
                                let ok = try_copy_to_clipboard(&ticket_str).await;
                                if let Some(app) = tui_app.as_mut() {
                                    if ok {
                                        app.set_toast("Copied session ticket to clipboard", ToastKind::Info);
                                    } else {
                                        app.set_toast("wl-copy not available; copy ticket from top bar", ToastKind::Warn);
                                    }
                                }
                            }
                            UiCommand::SaveConfig => {
                                effective.max_width = run_cfg.max_width;
                                effective.max_height = run_cfg.max_height;
                                effective.fps = run_cfg.fps;
                                effective.rate_control = run_cfg.rate_control;
                                effective.qp = run_cfg.qp;
                                effective.speed_preset = run_cfg.speed_preset;
                                effective.audio_bitrate_bps = audio_bitrate_bps;
                                if !portal.is_synthetic() {
                                    effective.restore_token = portal.restore_token();
                                }
                                apply_audio_selection(&mut effective, &audio_state.selection_for_save());
                                let replaced_corrupt = disk_cfg_corrupt;
                                match effective.save() {
                                    Ok(()) => {
                                        disk_cfg = effective.clone();
                                        disk_cfg_corrupt = false;
                                        let msg = if replaced_corrupt {
                                            "Replaced unreadable config.toml with current settings"
                                        } else {
                                            "Saved settings to config.toml"
                                        };
                                        info!("{msg}");
                                        if let Some(app) = tui_app.as_mut() {
                                            app.set_toast(msg, ToastKind::Info);
                                        }
                                    }
                                    Err(err) => {
                                        warn!("Failed to save config: {err:#}");
                                        if let Some(app) = tui_app.as_mut() {
                                            app.set_toast(format!("Save failed: {err}"), ToastKind::Error);
                                        }
                                    }
                                }
                            }
                            UiCommand::SelectCodec(codec) => {
                                let prev_preferred = effective.codec;
                                match server.set_preferred_codec(codec).await {
                                    Ok(CodecChangeOutcome::Switched(next)) => {
                                        let prev = run_cfg.clone();
                                        let mut candidate = run_cfg.clone();
                                        candidate.codec = next.codec;
                                        candidate.encoder_factory = effective
                                            .encoder_overrides
                                            .get(next.codec.config_key())
                                            .cloned();
                                        let outcome = rebuild_video_pipeline(
                                            &mut video_pipe,
                                            &mut video_rx,
                                            &video_tx,
                                            &pipe_ev_tx,
                                            &internal_pli,
                                            &portal,
                                            &server,
                                            &mut current_gen,
                                            Some(next),
                                            current_bitrate,
                                            &candidate,
                                            &prev,
                                            Some((codec, prev_preferred)),
                                            &effective.encoder_overrides,
                                        )
                                        .await;
                                        let toast = format!("Switched codec to {}", next.codec.display_name());
                                        match apply_rebuild_outcome(
                                            outcome,
                                            &mut run_cfg,
                                            Some(&toast),
                                            "Codec switch",
                                            &mut tui_app,
                                            &video_pipe,
                                            &effective.encoder_overrides,
                                        ) {
                                            Ok(Some((st, true))) => {
                                                effective.codec = codec;
                                                if let Some(app) = tui_app.as_mut() {
                                                    app.preferred_codec = codec;
                                                    app.set_toast(
                                                        format!("Switched codec to {}", st.codec.display_name()),
                                                        ToastKind::Info,
                                                    );
                                                }
                                            }
                                            Ok(Some((_, false))) => {
                                                if let Some(app) = tui_app.as_mut() {
                                                    app.preferred_codec = prev_preferred;
                                                }
                                            }
                                            Ok(None) => {
                                                let snap = server.status_snapshot().await;
                                                effective.codec = snap.preferred_codec;
                                                if let Some(app) = tui_app.as_mut() {
                                                    app.preferred_codec = snap.preferred_codec;
                                                }
                                            }
                                            Err(msg) => {
                                                warn!("Fatal codec switch error: {msg}");
                                                break;
                                            }
                                        }
                                    }
                                    Ok(CodecChangeOutcome::AlreadyActive) => {
                                        effective.codec = codec;
                                        if let Some(app) = tui_app.as_mut() {
                                            app.preferred_codec = codec;
                                        }
                                    }
                                    Ok(CodecChangeOutcome::PinnedByForceCodec(forced)) => {
                                        if let Some(app) = tui_app.as_mut() {
                                            app.set_toast(
                                                format!("Codec pinned to {} via --force-codec", forced.display_name()),
                                                ToastKind::Warn,
                                            );
                                        }
                                    }
                                    Err(_) => {
                                        if let Some(app) = tui_app.as_mut() {
                                            app.set_toast(format!("{} unavailable", codec.display_name()), ToastKind::Warn);
                                        }
                                    }
                                }
                            }
                            UiCommand::SelectEncoder(factory_opt) => {
                                let prev = run_cfg.clone();
                                let mut staged_overrides = effective.encoder_overrides.clone();
                                match factory_opt.clone() {
                                    Some(f) => {
                                        staged_overrides.insert(run_cfg.codec.config_key().to_string(), f);
                                    }
                                    None => {
                                        staged_overrides.remove(run_cfg.codec.config_key());
                                    }
                                }
                                let mut candidate = run_cfg.clone();
                                candidate.encoder_factory = factory_opt;
                                let outcome = rebuild_video_pipeline(
                                    &mut video_pipe,
                                    &mut video_rx,
                                    &video_tx,
                                    &pipe_ev_tx,
                                    &internal_pli,
                                    &portal,
                                    &server,
                                    &mut current_gen,
                                    None,
                                    current_bitrate,
                                    &candidate,
                                    &prev,
                                    None,
                                    &staged_overrides,
                                )
                                .await;
                                let commit_overrides = matches!(
                                    &outcome,
                                    RebuildOutcome::Applied { state, .. } if state.codec == candidate.codec
                                );
                                if commit_overrides {
                                    effective.encoder_overrides = staged_overrides;
                                }
                                match apply_rebuild_outcome(
                                    outcome,
                                    &mut run_cfg,
                                    None,
                                    "Encoder switch",
                                    &mut tui_app,
                                    &video_pipe,
                                    &effective.encoder_overrides,
                                ) {
                                    Ok(Some((_, true))) => {
                                        if let Some(app) = tui_app.as_mut() {
                                            let name = app.active_encoder.as_ref().map(|e| e.factory_name.as_str()).unwrap_or("?");
                                            app.set_toast(format!("Active encoder: {name}"), ToastKind::Info);
                                        }
                                    }
                                    Ok(_) => {}
                                    Err(msg) => {
                                        warn!("Fatal encoder switch error: {msg}");
                                        break;
                                    }
                                }
                            }
                            UiCommand::SelectRateControl(mode) => {
                                let prev = run_cfg.clone();
                                let mut candidate = run_cfg.clone();
                                candidate.rate_control = mode;
                                let qp = candidate.qp.unwrap_or_else(|| {
                                    video_pipe
                                        .as_ref()
                                        .and_then(|p| p.encoder_info.default_qp())
                                        .unwrap_or(26)
                                });
                                let upd = video_pipe
                                    .as_mut()
                                    .map(|p| p.set_rate_control(mode, qp))
                                    .unwrap_or(LiveUpdate::NeedsRebuild);
                                match upd {
                                    LiveUpdate::Applied | LiveUpdate::Deferred => {
                                        run_cfg = candidate;
                                        if let Some(app) = tui_app.as_mut() {
                                            app.rate_control = run_cfg.rate_control;
                                            app.set_toast(format!("Rate control: {}", run_cfg.rate_control.display_name()), ToastKind::Info);
                                        }
                                    }
                                    LiveUpdate::NeedsRebuild => {
                                        let outcome = rebuild_video_pipeline(
                                            &mut video_pipe,
                                            &mut video_rx,
                                            &video_tx,
                                            &pipe_ev_tx,
                                            &internal_pli,
                                            &portal,
                                            &server,
                                            &mut current_gen,
                                            None,
                                            current_bitrate,
                                            &candidate,
                                            &prev,
                                            None,
                                            &effective.encoder_overrides,
                                        )
                                        .await;
                                        let toast = format!("Rate control: {}", candidate.rate_control.display_name());
                                        if let Err(msg) = apply_rebuild_outcome(
                                            outcome,
                                            &mut run_cfg,
                                            Some(&toast),
                                            "Rate control",
                                            &mut tui_app,
                                            &video_pipe,
                                            &effective.encoder_overrides,
                                        ) {
                                            warn!("Fatal rate-control error: {msg}");
                                            break;
                                        }
                                    }
                                }
                            }
                            UiCommand::SetSpeedPreset(val) => {
                                let prev = run_cfg.clone();
                                let mut candidate = run_cfg.clone();
                                candidate.speed_preset = Some(val);
                                let upd = video_pipe
                                    .as_ref()
                                    .map(|p| p.set_speed_preset(val))
                                    .unwrap_or(LiveUpdate::NeedsRebuild);
                                match upd {
                                    LiveUpdate::Applied | LiveUpdate::Deferred => {
                                        run_cfg = candidate;
                                        if let Some(app) = tui_app.as_mut() {
                                            app.speed_preset = run_cfg.speed_preset;
                                        }
                                    }
                                    LiveUpdate::NeedsRebuild => {
                                        let outcome = rebuild_video_pipeline(
                                            &mut video_pipe,
                                            &mut video_rx,
                                            &video_tx,
                                            &pipe_ev_tx,
                                            &internal_pli,
                                            &portal,
                                            &server,
                                            &mut current_gen,
                                            None,
                                            current_bitrate,
                                            &candidate,
                                            &prev,
                                            None,
                                            &effective.encoder_overrides,
                                        )
                                        .await;
                                        if let Err(msg) = apply_rebuild_outcome(
                                            outcome,
                                            &mut run_cfg,
                                            None,
                                            "Speed preset",
                                            &mut tui_app,
                                            &video_pipe,
                                            &effective.encoder_overrides,
                                        ) {
                                            warn!("Fatal speed-preset error: {msg}");
                                            break;
                                        }
                                    }
                                }
                            }
                            UiCommand::SetQp(val) => {
                                let prev = run_cfg.clone();
                                let mut candidate = run_cfg.clone();
                                candidate.qp = Some(val);
                                let upd = video_pipe
                                    .as_mut()
                                    .map(|p| p.set_qp(val))
                                    .unwrap_or(LiveUpdate::NeedsRebuild);
                                match upd {
                                    LiveUpdate::Applied | LiveUpdate::Deferred => {
                                        run_cfg = candidate;
                                        if let Some(app) = tui_app.as_mut() {
                                            app.qp = run_cfg.qp;
                                        }
                                    }
                                    LiveUpdate::NeedsRebuild => {
                                        let outcome = rebuild_video_pipeline(
                                            &mut video_pipe,
                                            &mut video_rx,
                                            &video_tx,
                                            &pipe_ev_tx,
                                            &internal_pli,
                                            &portal,
                                            &server,
                                            &mut current_gen,
                                            None,
                                            current_bitrate,
                                            &candidate,
                                            &prev,
                                            None,
                                            &effective.encoder_overrides,
                                        )
                                        .await;
                                        if let Err(msg) = apply_rebuild_outcome(
                                            outcome,
                                            &mut run_cfg,
                                            None,
                                            "QP update",
                                            &mut tui_app,
                                            &video_pipe,
                                            &effective.encoder_overrides,
                                        ) {
                                            warn!("Fatal QP error: {msg}");
                                            break;
                                        }
                                    }
                                }
                            }
                            UiCommand::SetBitrateMode(mode) => {
                                effective.bitrate_mode = mode;
                                let br_state = server.set_bitrate_mode(mode).await;
                                let _ = apply_bitrate_update(br_state, &mut current_bitrate_gen, &mut current_bitrate);
                                if let Some(app) = tui_app.as_mut() {
                                    app.set_bitrate_mode(mode);
                                    app.current_target_kbps = current_bitrate;
                                    app.set_toast(format!("Bitrate mode: {}", mode.display_name()), ToastKind::Info);
                                }
                                if let Some(ref mut p) = video_pipe
                                    && p.set_bitrate(current_bitrate) == LiveUpdate::NeedsRebuild
                                {
                                    let prev = run_cfg.clone();
                                    let outcome = rebuild_video_pipeline(
                                        &mut video_pipe,
                                        &mut video_rx,
                                        &video_tx,
                                        &pipe_ev_tx,
                                        &internal_pli,
                                        &portal,
                                        &server,
                                        &mut current_gen,
                                        None,
                                        current_bitrate,
                                        &run_cfg.clone(),
                                        &prev,
                                        None,
                                        &effective.encoder_overrides,
                                    )
                                    .await;
                                    if let Err(msg) = apply_rebuild_outcome(
                                        outcome,
                                        &mut run_cfg,
                                        None,
                                        "Bitrate-mode rebuild",
                                        &mut tui_app,
                                        &video_pipe,
                                        &effective.encoder_overrides,
                                    ) {
                                        warn!("Fatal bitrate-mode rebuild error: {msg}");
                                        break;
                                    }
                                }
                            }
                            UiCommand::SetFixedBitrate(kbps) => {
                                effective.bitrate_mode = BitrateMode::Fixed;
                                effective.fixed_bitrate_kbps = kbps;
                                let br_state = server.set_fixed_bitrate(kbps).await;
                                let _ = apply_bitrate_update(br_state, &mut current_bitrate_gen, &mut current_bitrate);
                                if let Some(app) = tui_app.as_mut() {
                                    app.set_bitrate_mode(BitrateMode::Fixed);
                                    app.fixed_bitrate_kbps = current_bitrate;
                                    app.current_target_kbps = current_bitrate;
                                }
                                if let Some(ref mut p) = video_pipe
                                    && p.set_bitrate(current_bitrate) == LiveUpdate::NeedsRebuild
                                {
                                    let prev = run_cfg.clone();
                                    let outcome = rebuild_video_pipeline(
                                        &mut video_pipe,
                                        &mut video_rx,
                                        &video_tx,
                                        &pipe_ev_tx,
                                        &internal_pli,
                                        &portal,
                                        &server,
                                        &mut current_gen,
                                        None,
                                        current_bitrate,
                                        &run_cfg.clone(),
                                        &prev,
                                        None,
                                        &effective.encoder_overrides,
                                    )
                                    .await;
                                    if let Err(msg) = apply_rebuild_outcome(
                                        outcome,
                                        &mut run_cfg,
                                        None,
                                        "Fixed-bitrate rebuild",
                                        &mut tui_app,
                                        &video_pipe,
                                        &effective.encoder_overrides,
                                    ) {
                                        warn!("Fatal fixed-bitrate rebuild error: {msg}");
                                        break;
                                    }
                                }
                            }
                            UiCommand::SetAbrBounds { min_kbps, max_kbps } => {
                                match server.set_abr_bounds(min_kbps, max_kbps).await {
                                    Ok(br_state) => {
                                        effective.min_bitrate_kbps = min_kbps;
                                        effective.max_bitrate_kbps = max_kbps;
                                        let _ = apply_bitrate_update(br_state, &mut current_bitrate_gen, &mut current_bitrate);
                                        if let Some(app) = tui_app.as_mut() {
                                            app.abr_min_kbps = min_kbps;
                                            app.abr_max_kbps = max_kbps;
                                            app.current_target_kbps = current_bitrate;
                                        }
                                        if let Some(ref mut p) = video_pipe
                                            && p.set_bitrate(current_bitrate) == LiveUpdate::NeedsRebuild
                                        {
                                            let prev = run_cfg.clone();
                                            let outcome = rebuild_video_pipeline(
                                                &mut video_pipe,
                                                &mut video_rx,
                                                &video_tx,
                                                &pipe_ev_tx,
                                                &internal_pli,
                                                &portal,
                                                &server,
                                                &mut current_gen,
                                                None,
                                                current_bitrate,
                                                &run_cfg.clone(),
                                                &prev,
                                                None,
                                                &effective.encoder_overrides,
                                            )
                                            .await;
                                            if let Err(msg) = apply_rebuild_outcome(
                                                outcome,
                                                &mut run_cfg,
                                                None,
                                                "ABR-bounds rebuild",
                                                &mut tui_app,
                                                &video_pipe,
                                                &effective.encoder_overrides,
                                            ) {
                                                warn!("Fatal ABR-bounds rebuild error: {msg}");
                                                break;
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        if let Some(app) = tui_app.as_mut() {
                                            app.set_toast(err.to_string(), ToastKind::Warn);
                                        }
                                    }
                                }
                            }
                            UiCommand::SetResolution { max_width, max_height } => {
                                let prev = run_cfg.clone();
                                let mut candidate = run_cfg.clone();
                                candidate.max_width = max_width;
                                candidate.max_height = max_height;
                                let outcome = rebuild_video_pipeline(
                                    &mut video_pipe,
                                    &mut video_rx,
                                    &video_tx,
                                    &pipe_ev_tx,
                                    &internal_pli,
                                    &portal,
                                    &server,
                                    &mut current_gen,
                                    None,
                                    current_bitrate,
                                    &candidate,
                                    &prev,
                                    None,
                                    &effective.encoder_overrides,
                                )
                                .await;
                                let toast = format!("Resolution cap: {}x{}", candidate.max_width, candidate.max_height);
                                if let Err(msg) = apply_rebuild_outcome(
                                    outcome,
                                    &mut run_cfg,
                                    Some(&toast),
                                    "Resolution change",
                                    &mut tui_app,
                                    &video_pipe,
                                    &effective.encoder_overrides,
                                ) {
                                    warn!("Fatal resolution rebuild error: {msg}");
                                    break;
                                }
                            }
                            UiCommand::SetFps(fps) => {
                                let prev = run_cfg.clone();
                                let mut candidate = run_cfg.clone();
                                candidate.fps = fps;
                                let outcome = rebuild_video_pipeline(
                                    &mut video_pipe,
                                    &mut video_rx,
                                    &video_tx,
                                    &pipe_ev_tx,
                                    &internal_pli,
                                    &portal,
                                    &server,
                                    &mut current_gen,
                                    None,
                                    current_bitrate,
                                    &candidate,
                                    &prev,
                                    None,
                                    &effective.encoder_overrides,
                                )
                                .await;
                                let toast = format!("FPS cap: {} fps", candidate.fps);
                                if let Err(msg) = apply_rebuild_outcome(
                                    outcome,
                                    &mut run_cfg,
                                    Some(&toast),
                                    "FPS change",
                                    &mut tui_app,
                                    &video_pipe,
                                    &effective.encoder_overrides,
                                ) {
                                    warn!("Fatal FPS rebuild error: {msg}");
                                    break;
                                }
                            }
                            UiCommand::RefreshAudioNodes => {
                                active_audio_refresh_id = active_audio_refresh_id.wrapping_add(1);
                                let id = active_audio_refresh_id;
                                let name = capture_node_name.clone();
                                let tx = audio_nodes_tx.clone();
                                tokio::spawn(async move {
                                    let list = list_audio_nodes(&name).await.unwrap_or_default();
                                    let _ = tx.send((id, list)).await;
                                });
                            }
                            UiCommand::ApplyAudioSelection(sel) => {
                                if let Some(mut ar) = audio_runtime.take() {
                                    ar.stop().await;
                                }
                                current_audio_gen = current_audio_gen.wrapping_add(1);
                                match start_audio_runtime(
                                    &capture_node_name,
                                    &sel,
                                    audio_bitrate_bps,
                                    cfg.opus_frame_ms,
                                    current_audio_gen,
                                    &pipe_ev_tx,
                                    synthetic_audio,
                                ) {
                                    Ok((new_acfg, new_rt)) => {
                                        audio_runtime = new_rt;
                                        server.set_audio_config(new_acfg).await;
                                        audio_state = match EnabledAudioSelection::try_from_selection(&sel) {
                                            Some(enabled) => HostAudioState::Active(enabled),
                                            None => HostAudioState::Disabled,
                                        };
                                        sync_audio_ui(&audio_state, &mut tui_app);
                                        if let Some(app) = tui_app.as_mut() {
                                            app.set_toast(format!("Audio: {}", app.audio_label), ToastKind::Info);
                                        }
                                    }
                                    Err(err) => {
                                        warn!("Failed to switch audio source: {err:#}");
                                        server.set_audio_config(None).await;
                                        audio_state = match EnabledAudioSelection::try_from_selection(&sel) {
                                            Some(enabled) => HostAudioState::Stopped {
                                                reason: "Stopped (switch failed)".into(),
                                                last: enabled,
                                            },
                                            None => HostAudioState::Disabled,
                                        };
                                        sync_audio_ui(&audio_state, &mut tui_app);
                                        if let Some(app) = tui_app.as_mut() {
                                            app.set_toast(format!("Audio switch failed: {err}"), ToastKind::Error);
                                        }
                                    }
                                }
                            }
                            UiCommand::ToggleAudioMute => {
                                match audio_state.clone() {
                                    HostAudioState::Disabled => {
                                        if let Some(app) = tui_app.as_mut() {
                                            app.set_toast("Audio disabled (press [a] to choose source)", ToastKind::Info);
                                        }
                                    }
                                    HostAudioState::Active(sel) => {
                                        current_audio_gen = current_audio_gen.wrapping_add(1);
                                        if let Some(mut ar) = audio_runtime.take() {
                                            ar.stop().await;
                                        }
                                        server.set_audio_config(None).await;
                                        audio_state = HostAudioState::Muted(sel);
                                        sync_audio_ui(&audio_state, &mut tui_app);
                                        if let Some(app) = tui_app.as_mut() {
                                            app.set_toast("Audio muted", ToastKind::Info);
                                        }
                                    }
                                    HostAudioState::Muted(sel) | HostAudioState::Stopped { last: sel, .. } => {
                                        current_audio_gen = current_audio_gen.wrapping_add(1);
                                        let raw_sel = sel.to_audio_selection();
                                        match start_audio_runtime(
                                            &capture_node_name,
                                            &raw_sel,
                                            audio_bitrate_bps,
                                            cfg.opus_frame_ms,
                                            current_audio_gen,
                                            &pipe_ev_tx,
                                            synthetic_audio,
                                        ) {
                                            Ok((new_acfg, new_rt)) => {
                                                audio_runtime = new_rt;
                                                server.set_audio_config(new_acfg).await;
                                                audio_state = HostAudioState::Active(sel);
                                                sync_audio_ui(&audio_state, &mut tui_app);
                                                if let Some(app) = tui_app.as_mut() {
                                                    app.set_toast("Audio active", ToastKind::Info);
                                                }
                                            }
                                            Err(err) => {
                                                warn!("Failed to start audio: {err:#}");
                                                audio_state = HostAudioState::Stopped {
                                                    reason: "Stopped (restart failed)".into(),
                                                    last: sel,
                                                };
                                                sync_audio_ui(&audio_state, &mut tui_app);
                                                if let Some(app) = tui_app.as_mut() {
                                                    app.set_toast(format!("Audio restart failed: {err}"), ToastKind::Error);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            UiCommand::SetAudioBitrateBps(bps) => {
                                audio_bitrate_bps = bps;
                                effective.audio_bitrate_bps = bps;
                                if let Some(ref ar) = audio_runtime
                                    && let Some(ref pipe) = ar.audio_pipe
                                {
                                    pipe.set_bitrate(bps);
                                }
                                if let Some(app) = tui_app.as_mut() {
                                    app.audio_bitrate_bps = bps;
                                }
                            }
                            UiCommand::RepickScreen => {
                                if portal.is_synthetic() {
                                    if let Some(app) = tui_app.as_mut() {
                                        app.set_toast(
                                            "Screen repick unavailable in --synthetic mode",
                                            ToastKind::Warn,
                                        );
                                    }
                                    continue;
                                }
                                while portal_tasks.try_join_next().is_some() {}
                                if let Some(old) = active_repick.take() {
                                    let _ = old.cancel_tx.send(true);
                                }
                                next_repick_id = next_repick_id.wrapping_add(1);
                                let id = next_repick_id;
                                let (cancel_tx, cancel_rx) = watch::channel(false);
                                active_repick = Some(ActiveRepick { id, cancel_tx });
                                let tx = repick_tx.clone();
                                portal_tasks.spawn(async move {
                                    let res = ScreenCastSession::start(None, cancel_rx).await;
                                    if let Err(err) = tx.send((id, res)).await
                                        && let Ok(late_portal) = err.0.1
                                    {
                                        late_portal.close().await;
                                    }
                                });
                            }
                            UiCommand::StartupAudioSelected(_) => {}
                        }
                    }
                }
                // 5. Periodic telemetry & status.
                _ = telemetry_tick.tick() => {
                    let elapsed = last_telemetry.elapsed().as_secs_f64().max(0.001);
                    last_telemetry = Instant::now();
                    let v_kbps = ((win_video_bytes as f64 * 8.0) / (elapsed * 1000.0)).round() as u32;
                    let a_kbps = ((win_audio_bytes as f64 * 8.0) / (elapsed * 1000.0)).round() as u32;
                    let enc_fps = ((win_video_frames as f64) / elapsed).round() as u32;
                    win_video_bytes = 0;
                    win_audio_bytes = 0;
                    win_video_frames = 0;
                    if let Some(app) = tui_app.as_mut() {
                        let snap = server.status_snapshot().await;
                        app.current_target_kbps = snap.bitrate_kbps;
                        app.set_bitrate_mode(snap.bitrate_mode);
                        app.abr_min_kbps = snap.abr_config.min_kbps;
                        app.abr_max_kbps = snap.abr_config.max_kbps;
                        app.preferred_codec = snap.preferred_codec;
                        app.set_viewers(snap.viewers);
                        app.telemetry.record_sample(v_kbps, a_kbps, enc_fps);
                    }
                }
                _ = status_tick.tick(), if !use_tui => {
                    let snap = server.status_snapshot().await;
                    if !snap.viewers.is_empty() {
                        let counts = PathCounts::from_paths(snap.viewers.iter().map(|v| &v.path));
                        let details = snap
                            .viewers
                            .iter()
                            .map(|v| {
                                format!(
                                    "#{} {}: {}",
                                    v.id,
                                    v.name.as_deref().unwrap_or("anonymous"),
                                    v.path.label()
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(", ");
                        info!(
                            "Streaming {} (gen {}) @ {:.2} Mbps to {} viewer(s) [{}] ({details})",
                            snap.codec_state.codec.display_name(),
                            snap.codec_state.generation,
                            snap.bitrate_kbps as f64 / 1000.0,
                            snap.viewers.len(),
                            counts.summary()
                        );
                    }
                }
                _ = tui_draw_tick.tick(), if use_tui => {}
                // 6. Media plane (audio strictly prioritized ahead of video).
                af_opt = recv_audio_opt(&mut audio_runtime) => {
                    match af_opt {
                        Some(af) => {
                            win_audio_bytes = win_audio_bytes.saturating_add(af.data.len() as u64);
                            server.send_frame(MediaFrame {
                                kind: MediaKind::Audio,
                                codec_id: AudioCodec::Opus.id(),
                                codec_generation: 0,
                                is_keyframe: true,
                                pts_us: af.pts_us,
                                data: af.data,
                                video_config: None,
                            }).await;
                        }
                        None => {
                            if let Some(ar) = audio_runtime.as_mut() {
                                ar.audio_rx = None;
                            }
                        }
                    }
                }
                Some(vf) = video_rx.recv() => {
                    if vf.codec_generation != current_gen {
                        continue;
                    }
                    win_video_bytes = win_video_bytes.saturating_add(vf.data.len() as u64);
                    win_video_frames = win_video_frames.saturating_add(1);
                    if let Some(app) = tui_app.as_mut() {
                        app.telemetry.output_width = Some(vf.width);
                        app.telemetry.output_height = Some(vf.height);
                        if vf.is_keyframe {
                            app.telemetry.keyframes = app.telemetry.keyframes.saturating_add(1);
                        }
                    }
                    let vcfg = if vf.is_keyframe {
                        Some(VideoConfig {
                            codec: vf.codec,
                            width: vf.width,
                            height: vf.height,
                            fps: run_cfg.fps,
                            codec_string: vf.codec_string,
                        })
                    } else {
                        None
                    };
                    server.send_frame(MediaFrame {
                        kind: MediaKind::Video,
                        codec_id: vf.codec.id(),
                        codec_generation: vf.codec_generation,
                        is_keyframe: vf.is_keyframe,
                        pts_us: vf.pts_us,
                        data: vf.data,
                        video_config: vcfg,
                    }).await;
                }
            }
        }

        // Signal any in-flight repick dialog to close before tearing down resources.
        if let Some(repick) = active_repick.take() {
            let _ = repick.cancel_tx.send(true);
        }

        // Strict shutdown order: TUI terminal -> audio runtime -> video pipeline -> Iroh server -> portal tasks -> portal.
        if let Some(mut guard) = tui_guard.take() {
            guard.restore();
        }
        if let Some(mut ar) = audio_runtime.take() {
            ar.stop().await;
        }
        if let Some(p) = video_pipe.take() {
            p.stop().await;
        }
        server.shutdown().await;
        // Close `repick_rx` before draining so any concurrent permitted sends commit
        // and are received cleanly without risking a `try_recv` -> `drop` portal leak.
        repick_rx.close();
        let _ = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some((_, res)) = repick_rx.recv().await {
                if let Ok(stale_portal) = res {
                    portal_tasks.spawn(stale_portal.close());
                }
            }
            drop(repick_rx);
            while portal_tasks.join_next().await.is_some() {}
        })
        .await;
        portal_tasks.abort_all();
        portal.close().await;
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use qs_sender::encoder::{
            BitrateSpec, BitrateUnit, DiscoveredEncoder, EncoderBackendKind, RateControlStrategy,
        };

        fn test_reg() -> EncoderRegistry {
            EncoderRegistry::from_entries(vec![DiscoveredEncoder {
                codec: VideoCodec::H264,
                factory_name: "vah264enc".into(),
                display_name: "VA H264".into(),
                kind: EncoderBackendKind::VaApi,
                priority: 10,
                rate_control_modes: vec![RateControlMode::Cbr],
                rc_strategy: RateControlStrategy::Fixed,
                rate_control_live: false,
                bitrate_spec: Some(BitrateSpec {
                    property: "bitrate",
                    unit: BitrateUnit::Kbps,
                    signed: false,
                    min: 100,
                    max: 2_048_000,
                    live: true,
                }),
                speed_spec: None,
                qp_spec: None,
                va_postproc_factory: None,
                raw_format: "NV12",
            }])
        }

        #[test]
        fn cli_validation_rejects_unavailable_force_codec_and_encoder_mismatch() {
            let reg = test_reg();
            let mut eff = VideoCodec::Av1;
            // Unsupported --force-codec rejected immediately.
            assert!(
                validate_cli_codec_and_encoder(&mut eff, None, Some(VideoCodec::Av1), None, &reg)
                    .is_err()
            );
            // Mismatched --codec and --encoder rejected immediately.
            assert!(
                validate_cli_codec_and_encoder(
                    &mut eff,
                    Some(VideoCodec::Av1),
                    None,
                    Some("vah264enc"),
                    &reg,
                )
                .is_err()
            );
            // Mismatched --force-codec and --encoder rejected immediately.
            let reg2 = EncoderRegistry::from_entries(vec![
                test_reg().find_factory("vah264enc").unwrap().clone(),
                DiscoveredEncoder {
                    codec: VideoCodec::Av1,
                    factory_name: "vaav1enc".into(),
                    display_name: "VA AV1".into(),
                    kind: EncoderBackendKind::VaApi,
                    priority: 10,
                    rate_control_modes: vec![RateControlMode::Cbr],
                    rc_strategy: RateControlStrategy::Fixed,
                    rate_control_live: false,
                    bitrate_spec: None,
                    speed_spec: None,
                    qp_spec: None,
                    va_postproc_factory: None,
                    raw_format: "NV12",
                },
            ]);
            assert!(
                validate_cli_codec_and_encoder(
                    &mut eff,
                    None,
                    Some(VideoCodec::H264),
                    Some("vaav1enc"),
                    &reg2,
                )
                .is_err()
            );
            assert!(
                validate_cli_codec_and_encoder(
                    &mut eff,
                    None,
                    Some(VideoCodec::H264),
                    Some("vah264enc"),
                    &reg2,
                )
                .is_ok()
            );
            // Matching --encoder auto-selects its codec when --codec is omitted.
            let got = validate_cli_codec_and_encoder(&mut eff, None, None, Some("vah264enc"), &reg)
                .unwrap();
            assert_eq!(got, Some((VideoCodec::H264, "vah264enc".into())));
            assert_eq!(eff, VideoCodec::H264);
        }

        #[test]
        fn host_audio_state_selection_for_save_never_persists_dead_target() {
            assert!(EnabledAudioSelection::try_from_selection(&AudioSelection::Disabled).is_none());
            assert!(
                EnabledAudioSelection::try_from_selection(&AudioSelection::Targets(vec![]))
                    .is_none()
            );
            let sel = AudioSelection::DefaultSinkMonitor;
            let enabled = EnabledAudioSelection::try_from_selection(&sel).unwrap();
            assert_eq!(
                HostAudioState::Active(enabled.clone()).selection_for_save(),
                sel
            );
            assert_eq!(
                HostAudioState::Muted(enabled.clone()).selection_for_save(),
                sel
            );
            assert_eq!(
                HostAudioState::Stopped {
                    reason: "err".into(),
                    last: enabled
                }
                .selection_for_save(),
                AudioSelection::Disabled
            );
            assert_eq!(
                HostAudioState::Disabled.selection_for_save(),
                AudioSelection::Disabled
            );
        }

        #[test]
        fn apply_rebuild_outcome_syncs_built_cfg_and_reports_rollback() {
            let mut run_cfg = RunningVideoConfig {
                codec: VideoCodec::Av1,
                max_width: 1920,
                max_height: 1080,
                fps: 60,
                encoder_factory: Some("vaav1enc".into()),
                rate_control: RateControlMode::Cbr,
                qp: None,
                speed_preset: None,
            };
            let built_h264 = RunningVideoConfig {
                codec: VideoCodec::H264,
                encoder_factory: Some("vah264enc".into()),
                ..run_cfg.clone()
            };
            let mut app = Some(TuiApp::new(
                AppPhase::Dashboard,
                test_reg(),
                VideoCodec::Av1,
                std::collections::BTreeMap::new(),
                RateControlMode::Cbr,
                None,
                None,
                BitrateMode::Abr,
                8_000,
                8_000,
                1_500,
                25_000,
                1920,
                1080,
                60,
                "Off".into(),
                128_000,
                true,
            ));
            let overrides = std::collections::BTreeMap::new();
            let res = apply_rebuild_outcome(
                RebuildOutcome::Applied {
                    state: CodecState {
                        codec: VideoCodec::H264,
                        generation: 2,
                    },
                    built_cfg: built_h264.clone(),
                },
                &mut run_cfg,
                None,
                "Bitrate rebuild",
                &mut app,
                &None,
                &overrides,
            );
            assert!(matches!(res, Ok(Some((cs, true))) if cs.codec == VideoCodec::H264));
            assert_eq!(run_cfg.codec, VideoCodec::H264);
            assert_eq!(run_cfg.encoder_factory.as_deref(), Some("vah264enc"));
            assert_eq!(app.as_ref().unwrap().active_codec, VideoCodec::H264);

            let res_rb = apply_rebuild_outcome(
                RebuildOutcome::RolledBack {
                    message: "boom".into(),
                    state: CodecState {
                        codec: VideoCodec::H264,
                        generation: 3,
                    },
                    built_cfg: built_h264,
                },
                &mut run_cfg,
                None,
                "Bitrate rebuild",
                &mut app,
                &None,
                &overrides,
            );
            assert!(matches!(res_rb, Ok(Some((_, false)))));
            assert!(app.as_ref().unwrap().toast.is_some());
        }

        #[test]
        fn cli_parses_qa_synthetic_ticket_file_and_no_relays_flags() {
            let cli = Cli::try_parse_from([
                "quicstreamer-host",
                "--synthetic",
                "--no-relays",
                "--ticket-file",
                "/tmp/qs-test.ticket",
                "--width",
                "640",
                "--height",
                "360",
                "--fps",
                "30",
            ])
            .unwrap();
            assert!(cli.synthetic);
            assert!(cli.no_relays);
            assert_eq!(
                cli.ticket_file.as_deref(),
                Some(std::path::Path::new("/tmp/qs-test.ticket"))
            );
            assert_eq!(cli.width, Some(640));
            assert_eq!(cli.height, Some(360));
            assert_eq!(cli.fps, Some(30));
        }

        #[test]
        fn cli_defaults_to_repick_and_supports_opt_in_restore() {
            let default_cli = Cli::try_parse_from(["quicstreamer-host"]).unwrap();
            assert!(!default_cli.restore);
            assert!(!default_cli.repick);
            assert_eq!(
                startup_restore_token(default_cli.restore, Some("tok")),
                None
            );

            let repick_cli = Cli::try_parse_from(["quicstreamer-host", "--repick"]).unwrap();
            assert!(repick_cli.repick);
            assert!(!repick_cli.restore);
            assert_eq!(startup_restore_token(repick_cli.restore, Some("tok")), None);

            let restore_cli = Cli::try_parse_from(["quicstreamer-host", "--restore"]).unwrap();
            assert!(restore_cli.restore);
            assert_eq!(
                startup_restore_token(restore_cli.restore, Some("tok")),
                Some("tok".into())
            );
            assert_eq!(startup_restore_token(restore_cli.restore, None), None);

            assert!(Cli::try_parse_from(["quicstreamer-host", "--restore", "--repick"]).is_err());
        }

        #[test]
        fn handle_audio_pipeline_event_ignores_stale_and_non_active_states() {
            let enabled = EnabledAudioSelection::DefaultSinkMonitor;
            let mut cur_gen = 5u64;

            let mut muted = HostAudioState::Muted(enabled.clone());
            assert!(!handle_audio_pipeline_event(
                &mut muted,
                &mut cur_gen,
                5,
                "err"
            ));
            assert_eq!(muted, HostAudioState::Muted(enabled.clone()));
            assert_eq!(cur_gen, 5);

            let mut disabled = HostAudioState::Disabled;
            assert!(!handle_audio_pipeline_event(
                &mut disabled,
                &mut cur_gen,
                5,
                "err"
            ));
            assert_eq!(disabled, HostAudioState::Disabled);

            let mut stopped = HostAudioState::Stopped {
                reason: "Stopped (pipeline error)".into(),
                last: enabled.clone(),
            };
            assert!(!handle_audio_pipeline_event(
                &mut stopped,
                &mut cur_gen,
                5,
                "Ended (EOS)"
            ));
            assert_eq!(
                stopped,
                HostAudioState::Stopped {
                    reason: "Stopped (pipeline error)".into(),
                    last: enabled.clone(),
                }
            );

            let mut active = HostAudioState::Active(enabled.clone());
            assert!(!handle_audio_pipeline_event(
                &mut active,
                &mut cur_gen,
                4,
                "err"
            ));
            assert_eq!(active, HostAudioState::Active(enabled.clone()));
            assert_eq!(cur_gen, 5);

            assert!(handle_audio_pipeline_event(
                &mut active,
                &mut cur_gen,
                5,
                "err"
            ));
            assert_eq!(cur_gen, 6);
            assert_eq!(
                active,
                HostAudioState::Stopped {
                    reason: "err".into(),
                    last: enabled,
                }
            );
            // Queued duplicate event for same old gen is rejected.
            assert!(!handle_audio_pipeline_event(
                &mut active,
                &mut cur_gen,
                5,
                "Ended (EOS)"
            ));
        }
    }
}
