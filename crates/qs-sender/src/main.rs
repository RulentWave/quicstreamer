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
    use std::io::{self, Write};
    use std::process::Stdio;
    use std::sync::Arc;
    use std::time::Duration;

    use anyhow::{Context, Result};
    use clap::{Parser, ValueEnum};
    use qs_proto::{AudioCodec, AudioConfig, MediaKind, VideoCodec, VideoConfig};
    use qs_sender::audio_pw::{
        AudioNodeKind, AudioSelection, AudioTargetNode, default_capture_node_name,
        find_audio_node_index, list_audio_nodes, resolve_audio_target,
    };
    use qs_sender::config::{AudioMode, HostConfig};
    use qs_sender::pipeline::{
        AudioPipeline, EncodedAudioFrame, EncodedVideoFrame, PipelineEvent, PipelineSource,
        VideoParams, VideoPipeline, has_encoder_for,
    };
    use qs_sender::portal::ScreenCastSession;
    use qs_sender::server::{BroadcastServer, MediaFrame};
    use tokio::io::AsyncWriteExt;
    use tokio::process::Command;
    use tokio::sync::{Notify, mpsc, watch};
    use tracing::{info, warn};
    use tracing_subscriber::{EnvFilter, fmt};

    #[derive(Debug, Clone, Copy, ValueEnum)]
    enum CodecArg {
        Av1,
        H264,
    }

    #[derive(Debug, Parser)]
    #[command(
        name = "quicstreamer-host",
        about = "QuicStreamer Linux host (Portal + PipeWire + VA-API + Iroh)"
    )]
    struct Cli {
        #[arg(long, value_enum)]
        codec: Option<CodecArg>,
        #[arg(long, value_enum)]
        force_codec: Option<CodecArg>,
        #[arg(long)]
        width: Option<u32>,
        #[arg(long)]
        height: Option<u32>,
        #[arg(long)]
        fps: Option<u32>,
        #[arg(long)]
        start_bitrate: Option<u32>,
        #[arg(long)]
        min_bitrate: Option<u32>,
        #[arg(long)]
        max_bitrate: Option<u32>,
        /// PipeWire sink monitor, running app, or source (id, serial, name, or substring).
        #[arg(long, conflicts_with_all = ["audio_default_sink", "no_audio"])]
        audio_target: Option<String>,
        /// Capture the default system output sink monitor without prompting.
        #[arg(long, conflicts_with_all = ["audio_target", "no_audio"])]
        audio_default_sink: bool,
        /// Disable audio (video only) without prompting.
        #[arg(long, conflicts_with_all = ["audio_target", "audio_default_sink"])]
        no_audio: bool,
        #[arg(long)]
        repick: bool,
        #[arg(long)]
        save_config: bool,
    }

    fn apply_audio_selection(cfg: &mut HostConfig, sel: &AudioSelection) {
        match sel {
            AudioSelection::DefaultSinkMonitor => {
                cfg.audio_mode = AudioMode::SystemMonitor;
                cfg.audio_target = None;
            }
            AudioSelection::Target { target_object, .. } => {
                cfg.audio_mode = AudioMode::Target;
                cfg.audio_target = Some(target_object.clone());
            }
            AudioSelection::Disabled => {
                cfg.audio_mode = AudioMode::Disabled;
                cfg.audio_target = None;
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
            AudioSelection::Target { label, .. } => label.clone(),
            AudioSelection::Disabled => "Disabled (video only)".into(),
        }
    }

    async fn interactive_audio_picker(
        capture_node_name: &str,
        cfg: &HostConfig,
    ) -> Result<AudioSelection> {
        let nodes = list_audio_nodes(capture_node_name)
            .await
            .unwrap_or_default();
        let default_opt = cfg
            .audio_target
            .as_deref()
            .and_then(|q| find_audio_node_index(&nodes, q))
            .map(|i| i + 2)
            .unwrap_or_else(|| {
                if cfg.audio_mode == AudioMode::Disabled {
                    0
                } else {
                    1
                }
            });

        println!("\n=== Audio Source Selection ===");
        println!("  [0] No audio (video only)");
        println!("  [1] Default system output sink (monitor)");
        for (i, node) in nodes.iter().enumerate() {
            println!("  [{}] {}", i + 2, format_audio_node_line(node));
        }
        print!("Select option [{default_opt}]: ");
        io::stdout().flush()?;

        let line = tokio::task::spawn_blocking(|| {
            let mut s = String::new();
            let _ = io::stdin().read_line(&mut s);
            s
        })
        .await?;
        let choice = line.trim();
        let selected_idx = if choice.is_empty() {
            default_opt
        } else {
            match choice.parse::<usize>() {
                Ok(n) if n <= nodes.len() + 1 => n,
                _ => {
                    println!("Unrecognized choice; using default option [{default_opt}].");
                    default_opt
                }
            }
        };

        Ok(match selected_idx {
            0 => AudioSelection::Disabled,
            1 => AudioSelection::DefaultSinkMonitor,
            n => AudioSelection::from_node(&nodes[n - 2]),
        })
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

    pub async fn run() -> Result<()> {
        let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
        fmt().with_env_filter(filter).init();

        let cli = Cli::parse();
        let (mut disk_cfg, mut disk_cfg_corrupt) = match HostConfig::load() {
            Ok(c) => (c, false),
            Err(err) => {
                warn!(
                    "Could not load config ({err:#}); using defaults and refusing to overwrite file"
                );
                (HostConfig::default(), true)
            }
        };
        let mut effective = disk_cfg.clone();

        if let Some(c) = cli.codec {
            effective.codec = match c {
                CodecArg::Av1 => VideoCodec::Av1,
                CodecArg::H264 => VideoCodec::H264,
            };
        }
        let force_codec = cli.force_codec.map(|c| match c {
            CodecArg::Av1 => VideoCodec::Av1,
            CodecArg::H264 => VideoCodec::H264,
        });
        if let Some(w) = cli.width {
            effective.max_width = w;
        }
        if let Some(h) = cli.height {
            effective.max_height = h;
        }
        if let Some(fps) = cli.fps {
            effective.fps = fps;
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
        let capture_node_name = default_capture_node_name();
        let audio_selection = if cli.no_audio {
            AudioSelection::Disabled
        } else if cli.audio_default_sink {
            AudioSelection::DefaultSinkMonitor
        } else if let Some(ref query) = cli.audio_target {
            let nodes = list_audio_nodes(&capture_node_name)
                .await
                .context("failed to list PipeWire audio nodes")?;
            resolve_audio_target(&nodes, query).ok_or_else(|| {
                let avail = if nodes.is_empty() {
                    "  (no PipeWire audio nodes found)".to_string()
                } else {
                    nodes
                        .iter()
                        .map(|n| format!("  - {} [id={}]", format_audio_node_line(n), n.id))
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                anyhow::anyhow!("PipeWire audio target '{query}' not found. Available:\n{avail}")
            })?
        } else {
            interactive_audio_picker(&capture_node_name, &effective).await?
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

        println!("\nRequesting screen share from xdg-desktop-portal...");
        let restore_token = if cli.repick {
            None
        } else {
            cfg.restore_token.clone()
        };
        let (portal_cancel_tx, portal_cancel_rx) = watch::channel(false);
        let portal_fut = ScreenCastSession::start(restore_token, portal_cancel_rx);
        tokio::pin!(portal_fut);
        let mut portal = tokio::select! {
            res = &mut portal_fut => res.context("ScreenCast portal session failed")?,
            _ = shutdown_signal() => {
                let _ = portal_cancel_tx.send(true);
                let _ = tokio::time::timeout(Duration::from_secs(3), &mut portal_fut).await;
                println!("\nCancelled before screen share started.");
                return Ok(());
            }
        };
        let dims = match (portal.width, portal.height) {
            (Some(w), Some(h)) => format!("{w}x{h}"),
            _ => "auto".into(),
        };
        info!("Portal granted PipeWire node {} ({dims})", portal.node_id);

        if !disk_cfg_corrupt
            && let Some(path) = HostConfig::config_path()
            && let Err(err) = HostConfig::update_restore_token_at(
                &path,
                &mut disk_cfg,
                portal.restore_token.clone(),
            )
        {
            warn!("Failed to update restore_token: {err:#}");
        }

        let (video_tx, mut video_rx) = mpsc::channel::<EncodedVideoFrame>(32);
        let (pipe_ev_tx, mut pipe_ev_rx) = mpsc::channel::<PipelineEvent>(16);
        let internal_pli = Arc::new(Notify::new());

        let initial_codec = force_codec.unwrap_or(cfg.codec);
        let mut current_gen = 1u64;
        let mut current_bitrate = cfg.abr.start_kbps;
        let mut video_pipe = Some(VideoPipeline::from_pipewire(
            portal.clone_pw_fd()?,
            portal.node_id,
            VideoParams {
                codec: initial_codec,
                codec_generation: current_gen,
                src_width: portal.width,
                src_height: portal.height,
                max_width: cfg.max_width,
                max_height: cfg.max_height,
                fps: cfg.fps,
                bitrate_kbps: current_bitrate,
            },
            video_tx.clone(),
            pipe_ev_tx.clone(),
            Arc::clone(&internal_pli),
        )?);

        let (audio_cfg, mut audio_runtime) = match &audio_selection {
            AudioSelection::Disabled => (None, None),
            sel => {
                let (a_tx, a_rx) = mpsc::channel::<EncodedAudioFrame>(32);
                let pipe = AudioPipeline::from_pipewire(
                    &capture_node_name,
                    sel,
                    cfg.audio_bitrate_bps,
                    cfg.opus_frame_ms,
                    a_tx,
                    pipe_ev_tx.clone(),
                )?;
                (
                    Some(AudioConfig {
                        codec: AudioCodec::Opus,
                        sample_rate: 48_000,
                        channels: 2,
                        frame_ms: cfg.opus_frame_ms.as_u16(),
                    }),
                    Some(AudioRuntime {
                        audio_pipe: Some(pipe),
                        audio_rx: Some(a_rx),
                    }),
                )
            }
        };

        let (server, mut signals) =
            BroadcastServer::start(true, cfg.codec, force_codec, cfg.abr, audio_cfg).await?;

        let ticket_str = server.ticket.encode();
        println!("\n========================================================");
        println!("Session Ticket (paste into quicstreamer-rx):");
        println!("\n  {ticket_str}\n");
        println!("Audio source: {}", selection_label(&audio_selection));
        println!("Press Ctrl+C to stop streaming.");
        println!("========================================================\n");

        if try_copy_to_clipboard(&ticket_str).await {
            println!("(Copied ticket to clipboard via wl-copy)");
        }

        let mut status_tick = tokio::time::interval(Duration::from_secs(5));
        let shutdown = shutdown_signal();
        tokio::pin!(shutdown);

        loop {
            tokio::select! {
                _ = &mut shutdown => {
                    println!("\nStopping stream...");
                    break;
                }
                _ = &mut portal.closed_rx => {
                    println!("\nScreen share ended by portal.");
                    break;
                }
                Some(ev) = pipe_ev_rx.recv() => {
                    match ev {
                        PipelineEvent::Error { source, message } => {
                            match source {
                                PipelineSource::Video { generation } => {
                                    if generation != current_gen {
                                        continue;
                                    }
                                    warn!("Video pipeline (gen {generation}) error: {message}");
                                    break;
                                }
                                PipelineSource::Audio => {
                                    warn!("Audio pipeline error: {message}");
                                    if let Some(mut ar) = audio_runtime.take() {
                                        ar.stop().await;
                                    }
                                    server.set_audio_config(None).await;
                                }
                            }
                        }
                        PipelineEvent::Eos { source } => {
                            match source {
                                PipelineSource::Video { generation } => {
                                    if generation != current_gen {
                                        continue;
                                    }
                                    info!("Video pipeline (gen {generation}) reached EOS");
                                    break;
                                }
                                PipelineSource::Audio => {
                                    info!("Audio pipeline reached EOS");
                                    if let Some(mut ar) = audio_runtime.take() {
                                        ar.stop().await;
                                    }
                                    server.set_audio_config(None).await;
                                }
                            }
                        }
                    }
                }
                _ = internal_pli.notified() => {
                    if let Some(ref p) = video_pipe {
                        p.force_keyframe();
                    }
                }
                Some(vf) = video_rx.recv() => {
                    if vf.codec_generation != current_gen {
                        continue;
                    }
                    let vcfg = if vf.is_keyframe {
                        Some(VideoConfig {
                            codec: vf.codec,
                            width: vf.width,
                            height: vf.height,
                            fps: cfg.fps,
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
                af_opt = recv_audio_opt(&mut audio_runtime) => {
                    match af_opt {
                        Some(af) => {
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
                Some(()) = signals.pli_rx.recv() => {
                    if let Some(ref p) = video_pipe {
                        p.force_keyframe();
                    }
                }
                Ok(()) = signals.bitrate_rx.changed() => {
                    let kbps = *signals.bitrate_rx.borrow_and_update();
                    current_bitrate = kbps;
                    if let Some(ref p) = video_pipe {
                        p.set_bitrate(kbps);
                    }
                }
                Ok(()) = signals.codec_rx.changed() => {
                    let desired = *signals.codec_rx.borrow_and_update();
                    if desired.generation == current_gen {
                        continue;
                    }
                    if !has_encoder_for(desired.codec).unwrap_or(false) {
                        warn!("Requested encoder {:?} unavailable; keeping current codec", desired.codec);
                        if let Some(ref p) = video_pipe {
                            server.restore_running_codec(p.codec, p.codec_generation).await;
                            p.force_keyframe();
                        }
                        continue;
                    }
                    let old_codec = video_pipe.as_ref().map(|p| p.codec);
                    if let Some(old) = video_pipe.take() {
                        old.stop().await;
                    }
                    while video_rx.try_recv().is_ok() {}
                    current_gen = desired.generation;
                    match portal.clone_pw_fd().and_then(|fd| {
                        VideoPipeline::from_pipewire(
                            fd,
                            portal.node_id,
                            VideoParams {
                                codec: desired.codec,
                                codec_generation: current_gen,
                                src_width: portal.width,
                                src_height: portal.height,
                                max_width: cfg.max_width,
                                max_height: cfg.max_height,
                                fps: cfg.fps,
                                bitrate_kbps: current_bitrate,
                            },
                            video_tx.clone(),
                            pipe_ev_tx.clone(),
                            Arc::clone(&internal_pli),
                        )
                        .map_err(io::Error::other)
                    }) {
                        Ok(new_pipe) => {
                            video_pipe = Some(new_pipe);
                        }
                        Err(err) => {
                            warn!("Failed to start {:?} encoder ({err}); attempting rollback", desired.codec);
                            if let Some(prev) = old_codec {
                                let rb = server.force_codec_state(prev).await;
                                current_gen = rb.generation;
                                if let Ok(fd) = portal.clone_pw_fd()
                                    && let Ok(p) = VideoPipeline::from_pipewire(
                                        fd,
                                        portal.node_id,
                                        VideoParams {
                                            codec: prev,
                                            codec_generation: current_gen,
                                            src_width: portal.width,
                                            src_height: portal.height,
                                            max_width: cfg.max_width,
                                            max_height: cfg.max_height,
                                            fps: cfg.fps,
                                            bitrate_kbps: current_bitrate,
                                        },
                                        video_tx.clone(),
                                        pipe_ev_tx.clone(),
                                        Arc::clone(&internal_pli),
                                    )
                                {
                                    p.force_keyframe();
                                    video_pipe = Some(p);
                                }
                            }
                            if video_pipe.is_none() {
                                break;
                            }
                        }
                    }
                }
                _ = status_tick.tick() => {
                    let (viewers, br, cs) = server.status_summary().await;
                    if viewers > 0 {
                        info!(
                            "Streaming {:?} (gen {}) @ {:.2} Mbps to {} viewer(s)",
                            cs.codec,
                            cs.generation,
                            br as f64 / 1000.0,
                            viewers
                        );
                    }
                }
            }
        }

        // Strict shutdown order: audio runtime -> video pipeline -> Iroh server -> portal.
        if let Some(mut ar) = audio_runtime.take() {
            ar.stop().await;
        }
        if let Some(p) = video_pipe.take() {
            p.stop().await;
        }
        server.shutdown().await;
        portal.close().await;
        Ok(())
    }
}
