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
    use std::io::{self, IsTerminal, Read, Write};
    use std::process::Stdio;
    use std::sync::Arc;
    use std::time::Duration;

    use anyhow::{Context, Result};
    use clap::{Parser, ValueEnum};
    use qs_proto::{AudioCodec, AudioConfig, MediaKind, PathCounts, VideoCodec, VideoConfig};
    use qs_sender::audio_pw::{
        AudioNodeKind, AudioSelection, AudioTargetNode, default_capture_node_name,
        find_audio_node_index, list_audio_nodes, resolve_audio_targets,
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
        /// PipeWire sink monitor, running app, or source (id, serial, name, or substring). Repeat to mix multiple streams.
        #[arg(long, conflicts_with_all = ["audio_default_sink", "no_audio"])]
        audio_target: Vec<String>,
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

    struct TermRawGuard {
        saved_state: String,
    }

    impl TermRawGuard {
        fn enter() -> Option<Self> {
            let out = std::process::Command::new("stty")
                .arg("-g")
                .stdin(Stdio::inherit())
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let saved_state = String::from_utf8(out.stdout).ok()?.trim().to_string();
            let status = std::process::Command::new("stty")
                .args(["raw", "-echo"])
                .stdin(Stdio::inherit())
                .status()
                .ok()?;
            if !status.success() {
                return None;
            }
            Some(Self { saved_state })
        }
    }

    impl Drop for TermRawGuard {
        fn drop(&mut self) {
            let _ = std::process::Command::new("stty")
                .arg(&self.saved_state)
                .stdin(Stdio::inherit())
                .status();
            let mut out = io::stdout();
            let _ = write!(out, "\x1b[?25h");
            let _ = out.flush();
        }
    }

    enum PickerKey {
        Up,
        Down,
        Toggle,
        ToggleAll,
        Confirm,
        Cancel,
        Other,
    }

    fn read_picker_key(stdin: &mut io::StdinLock<'_>) -> io::Result<PickerKey> {
        let mut b = [0u8; 1];
        if stdin.read(&mut b)? == 0 {
            return Ok(PickerKey::Confirm);
        }
        match b[0] {
            0x03 => Ok(PickerKey::Cancel), // Ctrl+C
            b'\r' | b'\n' => Ok(PickerKey::Confirm),
            b' ' => Ok(PickerKey::Toggle),
            b'k' | b'K' => Ok(PickerKey::Up),
            b'j' | b'J' => Ok(PickerKey::Down),
            b'a' | b'A' => Ok(PickerKey::ToggleAll),
            b'q' | b'Q' => Ok(PickerKey::Cancel),
            0x1b => {
                let mut seq = [0u8; 2];
                if stdin.read(&mut seq[0..1])? == 0 {
                    return Ok(PickerKey::Other);
                }
                if seq[0] == b'[' || seq[0] == b'O' {
                    if stdin.read(&mut seq[1..2])? == 0 {
                        return Ok(PickerKey::Other);
                    }
                    match seq[1] {
                        b'A' => Ok(PickerKey::Up),
                        b'B' => Ok(PickerKey::Down),
                        _ => Ok(PickerKey::Other),
                    }
                } else {
                    Ok(PickerKey::Other)
                }
            }
            _ => Ok(PickerKey::Other),
        }
    }

    fn run_tui_audio_picker(
        nodes: &[AudioTargetNode],
        default_opts: &[usize],
    ) -> Result<Option<AudioSelection>> {
        let _guard = match TermRawGuard::enter() {
            Some(g) => g,
            None => return Ok(None),
        };

        let total = nodes.len() + 2;
        let mut selected = vec![false; total];
        for &idx in default_opts {
            if idx < total {
                selected[idx] = true;
            }
        }
        if !selected.iter().any(|&v| v) {
            selected[1] = true;
        }
        let mut cursor = selected.iter().position(|&v| v).unwrap_or(0);

        let mut stdout = io::stdout();
        let mut stdin = io::stdin().lock();
        let _ = write!(stdout, "\x1b[?25l");
        let _ = stdout.flush();

        let render = |out: &mut io::Stdout, cursor: usize, selected: &[bool], first: bool| {
            let lines = total + 2; // header + items + help line
            if !first {
                let _ = write!(out, "\x1b[{lines}A");
            }
            let _ = write!(out, "\r\x1b[2K=== Audio Source Selection ===\r\n");
            for (i, &is_selected) in selected.iter().enumerate().take(total) {
                let arrow = if i == cursor { ">" } else { " " };
                let mark = if is_selected { "x" } else { " " };
                let label = match i {
                    0 => "No audio (video only)".to_string(),
                    1 => "Default system output sink (monitor)".to_string(),
                    n => format_audio_node_line(&nodes[n - 2]),
                };
                if i == cursor {
                    let _ = write!(out, "\r\x1b[2K\x1b[1m{arrow} [{mark}] {label}\x1b[0m\r\n");
                } else {
                    let _ = write!(out, "\r\x1b[2K{arrow} [{mark}] {label}\r\n");
                }
            }
            let _ = write!(
                out,
                "\r\x1b[2K↑/↓ move · Space toggle · a all nodes · Enter confirm · q cancel\r\n"
            );
            let _ = out.flush();
        };

        render(&mut stdout, cursor, &selected, true);

        loop {
            match read_picker_key(&mut stdin)? {
                PickerKey::Up => {
                    cursor = if cursor == 0 { total - 1 } else { cursor - 1 };
                }
                PickerKey::Down => {
                    cursor = (cursor + 1) % total;
                }
                PickerKey::Toggle => match cursor {
                    0 => {
                        selected.fill(false);
                        selected[0] = true;
                    }
                    1 => {
                        selected.fill(false);
                        selected[1] = true;
                    }
                    n => {
                        selected[0] = false;
                        selected[1] = false;
                        selected[n] = !selected[n];
                    }
                },
                PickerKey::ToggleAll => {
                    if !nodes.is_empty() {
                        let all_on = selected[2..].iter().all(|&v| v);
                        selected[0] = false;
                        selected[1] = false;
                        for v in &mut selected[2..] {
                            *v = !all_on;
                        }
                        if all_on {
                            selected[0] = true;
                        }
                    }
                }
                PickerKey::Confirm => {
                    let chosen: Vec<&AudioTargetNode> = selected
                        .iter()
                        .enumerate()
                        .filter(|&(i, &on)| on && i >= 2)
                        .map(|(i, _)| &nodes[i - 2])
                        .collect();
                    let sel = if !chosen.is_empty() {
                        AudioSelection::from_nodes(&chosen)
                    } else if selected[1] {
                        AudioSelection::DefaultSinkMonitor
                    } else {
                        AudioSelection::Disabled
                    };
                    return Ok(Some(sel));
                }
                PickerKey::Cancel => {
                    return Err(anyhow::anyhow!("audio selection cancelled"));
                }
                PickerKey::Other => continue,
            }
            render(&mut stdout, cursor, &selected, false);
        }
    }

    async fn interactive_audio_picker(
        capture_node_name: &str,
        cfg: &HostConfig,
    ) -> Result<AudioSelection> {
        let nodes = list_audio_nodes(capture_node_name)
            .await
            .unwrap_or_default();
        let mut default_opts = Vec::new();
        for q in &cfg.audio_targets {
            if let Some(i) = find_audio_node_index(&nodes, q) {
                let opt = i + 2;
                if !default_opts.contains(&opt) {
                    default_opts.push(opt);
                }
            }
        }
        if let Some(q) = cfg.audio_target.as_deref()
            && let Some(i) = find_audio_node_index(&nodes, q)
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

        if io::stdin().is_terminal() && io::stdout().is_terminal() {
            let nodes_cloned = nodes.clone();
            let defaults_cloned = default_opts.clone();
            if let Some(sel) = tokio::task::spawn_blocking(move || {
                run_tui_audio_picker(&nodes_cloned, &defaults_cloned)
            })
            .await??
            {
                return Ok(sel);
            }
        }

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
                biased;

                // 1. Lifecycle & pipeline events.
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
                // 2. Control signals & telemetry (must never be starved by video).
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
                            "Streaming {:?} (gen {}) @ {:.2} Mbps to {} viewer(s) [{}] ({details})",
                            snap.codec_state.codec,
                            snap.codec_state.generation,
                            snap.bitrate_kbps as f64 / 1000.0,
                            snap.viewers.len(),
                            counts.summary()
                        );
                    }
                }
                // 3. Media plane (audio strictly prioritized ahead of video).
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
