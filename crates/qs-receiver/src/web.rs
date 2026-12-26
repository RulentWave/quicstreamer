use std::fmt;
use std::sync::{
    Arc,
    atomic::{AtomicU16, Ordering},
};
use std::time::Duration;

use axum::{
    Router,
    body::Body,
    extract::{
        Request, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use futures::{SinkExt, StreamExt};
use qs_proto::{AudioCodec, KeyframeReason, VideoCodec};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

use crate::iroh_client::{
    ClientEvent, ConnectionCommand, MediaChannels, MediaPayload, SessionOptions,
    run_receiver_session,
};

const INDEX_HTML: &str = include_str!("../ui/index.html");
const STYLE_CSS: &str = include_str!("../ui/style.css");
const PLAYER_JS: &str = include_str!("../ui/player.js");
const AUDIO_WORKLET_JS: &str = include_str!("../ui/audio-worklet.js");
const SHUTDOWN_GRACE: Duration = Duration::from_millis(500);

/// Generous bounded per-track queues for reliable QUIC uni-stream delivery.
pub const VIDEO_QUEUE_CAP: usize = 64;
pub const AUDIO_QUEUE_CAP: usize = 64;

/// Fail-closed three-state parse result for security-sensitive HTTP headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderState<T> {
    Absent,
    Valid(T),
    InvalidOrDuplicate,
}

/// Loopback Host & Origin validation policy for the local control HTTP/WS server.
#[derive(Debug, Clone)]
pub struct LocalOriginPolicy {
    port: u16,
    csp: HeaderValue,
}

/// Allowed loopback hostnames matching `bind_ui_server`'s `127.0.0.1` listener.
const ALLOWED_LOOPBACK_HOSTS: [&str; 2] = ["127.0.0.1", "localhost"];

impl LocalOriginPolicy {
    pub fn try_new(port: u16) -> Result<Self, String> {
        if port == 0 {
            return Err("loopback UI port must be non-zero".into());
        }
        let connect_hosts = ALLOWED_LOOPBACK_HOSTS
            .iter()
            .map(|h| format!("ws://{h}:{port}"))
            .collect::<Vec<_>>()
            .join(" ");
        let csp_str = format!(
            "default-src 'none'; script-src 'self'; style-src 'self'; \
             connect-src 'self' {connect_hosts}; \
             img-src 'self' data:; base-uri 'none'; frame-ancestors 'none'; form-action 'none'"
        );
        let csp = HeaderValue::from_str(&csp_str).map_err(|e| e.to_string())?;
        Ok(Self { port, csp })
    }

    pub const fn port(&self) -> u16 {
        self.port
    }

    /// Parse a single security-sensitive header with strict fail-closed semantics:
    /// missing -> `Absent`, malformed/non-ASCII/duplicate -> `InvalidOrDuplicate`.
    pub fn parse_single_header<'a>(
        headers: &'a HeaderMap,
        name: &header::HeaderName,
    ) -> HeaderState<&'a str> {
        let mut iter = headers.get_all(name).iter();
        let Some(first) = iter.next() else {
            return HeaderState::Absent;
        };
        if iter.next().is_some() {
            return HeaderState::InvalidOrDuplicate;
        }
        match first.to_str() {
            Ok(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    HeaderState::InvalidOrDuplicate
                } else {
                    HeaderState::Valid(trimmed)
                }
            }
            Err(_) => HeaderState::InvalidOrDuplicate,
        }
    }

    /// Parse and validate that `Host` refers to loopback on the bound port.
    pub fn parse_host(&self, headers: &HeaderMap) -> HeaderState<String> {
        let raw = match Self::parse_single_header(headers, &header::HOST) {
            HeaderState::Absent => return HeaderState::Absent,
            HeaderState::InvalidOrDuplicate => return HeaderState::InvalidOrDuplicate,
            HeaderState::Valid(s) => s.to_ascii_lowercase(),
        };
        let allowed = ALLOWED_LOOPBACK_HOSTS.map(|h| format!("{h}:{}", self.port));
        match allowed.into_iter().find(|h| h == &raw) {
            Some(host) => HeaderState::Valid(host),
            None => HeaderState::InvalidOrDuplicate,
        }
    }

    /// Parse `Origin` strictly as `http://<validated_host>`.
    /// Classifies malformed/duplicate/present-without-valid-Host `Origin` as
    /// `HeaderState::InvalidOrDuplicate`.
    pub fn parse_origin(&self, headers: &HeaderMap) -> HeaderState<String> {
        let origin = match Self::parse_single_header(headers, &header::ORIGIN) {
            HeaderState::Absent => return HeaderState::Absent,
            HeaderState::InvalidOrDuplicate => return HeaderState::InvalidOrDuplicate,
            HeaderState::Valid(s) => s.to_ascii_lowercase(),
        };
        let host = match self.parse_host(headers) {
            HeaderState::Valid(h) => h,
            HeaderState::Absent | HeaderState::InvalidOrDuplicate => {
                return HeaderState::InvalidOrDuplicate;
            }
        };
        let expected = format!("http://{host}");
        if origin == expected {
            HeaderState::Valid(origin)
        } else {
            HeaderState::InvalidOrDuplicate
        }
    }

    /// Returns `true` only when `Host` is a valid loopback host and `Origin`
    /// is present exactly once matching `http://<host>`.
    pub fn validate_ws_origin(&self, headers: &HeaderMap) -> bool {
        matches!(self.parse_origin(headers), HeaderState::Valid(_))
    }

    /// Returns `true` only when `Host` is a valid loopback host on the bound port.
    pub fn validate_host(&self, headers: &HeaderMap) -> bool {
        matches!(self.parse_host(headers), HeaderState::Valid(_))
    }
}

#[derive(Debug, Clone)]
pub struct AppState {
    pub default_name: Option<String>,
    pub use_relays: bool,
    pub origin_policy: LocalOriginPolicy,
}

fn apply_security_headers(headers: &mut HeaderMap, csp: &HeaderValue) {
    headers.insert(header::CONTENT_SECURITY_POLICY, csp.clone());
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
}

async fn security_middleware(
    State(state): State<AppState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    if !state.origin_policy.validate_host(req.headers()) {
        let mut resp = (StatusCode::FORBIDDEN, "Forbidden host").into_response();
        apply_security_headers(resp.headers_mut(), &state.origin_policy.csp);
        return resp;
    }
    if req.uri().path() == "/ws" && !state.origin_policy.validate_ws_origin(req.headers()) {
        let mut resp = (StatusCode::FORBIDDEN, "Forbidden WebSocket origin").into_response();
        apply_security_headers(resp.headers_mut(), &state.origin_policy.csp);
        return resp;
    }
    let mut resp = next.run(req).await;
    apply_security_headers(resp.headers_mut(), &state.origin_policy.csp);
    resp
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(serve_index))
        .route("/style.css", get(serve_css))
        .route("/player.js", get(serve_js))
        .route("/audio-worklet.js", get(serve_worklet))
        .route("/ws", get(ws_handler))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security_middleware,
        ))
        .with_state(state)
}

async fn serve_index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

fn static_asset(content_type: &'static str, body: &'static str) -> Response {
    let mut resp = body.into_response();
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    resp
}

async fn serve_css() -> Response {
    static_asset("text/css; charset=utf-8", STYLE_CSS)
}

async fn serve_js() -> Response {
    static_asset("application/javascript; charset=utf-8", PLAYER_JS)
}

async fn serve_worklet() -> Response {
    static_asset("application/javascript; charset=utf-8", AUDIO_WORKLET_JS)
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WsClientMsg {
    Connect {
        ticket: String,
        name: Option<String>,
        #[serde(default)]
        supported_video: Vec<String>,
        #[serde(default)]
        supported_audio: Vec<String>,
    },
    Disconnect,
    RequestKeyframe,
    ClientStats {
        decoded_fps: u16,
    },
}

impl fmt::Debug for WsClientMsg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect {
                ticket: _,
                name,
                supported_video,
                supported_audio,
            } => f
                .debug_struct("Connect")
                .field("ticket", &"[REDACTED]")
                .field("name", name)
                .field("supported_video", supported_video)
                .field("supported_audio", supported_audio)
                .finish(),
            Self::Disconnect => f.write_str("Disconnect"),
            Self::RequestKeyframe => f.write_str("RequestKeyframe"),
            Self::ClientStats { decoded_fps } => f
                .debug_struct("ClientStats")
                .field("decoded_fps", decoded_fps)
                .finish(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WsServerMsg {
    Init {
        default_name: Option<String>,
    },
    Status {
        state: &'static str,
        message: String,
    },
    StreamStandby,
    VideoConfig {
        codec: &'static str,
        session_epoch: u16,
        width: u32,
        height: u32,
        fps: u32,
        codec_string: String,
    },
    AudioConfig {
        enabled: bool,
        sample_rate: u32,
        channels: u8,
        frame_ms: u16,
    },
    AudioMute {
        muted: bool,
    },
    Stats {
        rtt_ms: Option<u32>,
        recv_kbps: u32,
        host_bitrate_kbps: u32,
        dropped_frames: u32,
        viewer_count: u16,
        active_codec: Option<&'static str>,
        audio_muted: bool,
        decoded_fps: u16,
        path_kind: &'static str,
        path_label: String,
    },
    Error {
        message: String,
    },
}

pub fn parse_video_codecs(names: &[String]) -> Vec<VideoCodec> {
    let mut out = Vec::new();
    for n in names {
        match n.to_ascii_lowercase().as_str() {
            "av1" | "av01" if !out.contains(&VideoCodec::Av1) => {
                out.push(VideoCodec::Av1);
            }
            "h265" | "hevc" | "hev1" | "hvc1" if !out.contains(&VideoCodec::H265) => {
                out.push(VideoCodec::H265);
            }
            "h264" | "avc" | "avc1" if !out.contains(&VideoCodec::H264) => {
                out.push(VideoCodec::H264);
            }
            "vp9" | "vp09" if !out.contains(&VideoCodec::Vp9) => {
                out.push(VideoCodec::Vp9);
            }
            _ => {}
        }
    }
    out
}

pub fn parse_audio_codecs(names: &[String]) -> Vec<AudioCodec> {
    if names.iter().any(|n| n.eq_ignore_ascii_case("opus")) {
        vec![AudioCodec::Opus]
    } else {
        vec![]
    }
}

async fn ws_handler(ws: WebSocketUpgrade, State(state): State<AppState>) -> Response {
    ws.on_upgrade(move |socket| handle_ws(socket, state))
}

struct ActiveSession {
    cancel: CancellationToken,
    cmd_tx: mpsc::Sender<ConnectionCommand>,
    decoded_fps: Arc<AtomicU16>,
    event_rx: mpsc::Receiver<ClientEvent>,
    video_rx: mpsc::Receiver<MediaPayload>,
    audio_rx: mpsc::Receiver<MediaPayload>,
    task: JoinHandle<()>,
}

impl ActiveSession {
    fn spawn(opts: SessionOptions) -> Self {
        let cancel = CancellationToken::new();
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let decoded_fps = Arc::new(AtomicU16::new(0));
        let (event_tx, event_rx) = mpsc::channel(64);
        let (video_tx, video_rx) = mpsc::channel(VIDEO_QUEUE_CAP);
        let (audio_tx, audio_rx) = mpsc::channel(AUDIO_QUEUE_CAP);
        let channels = MediaChannels { video_tx, audio_tx };
        let task_cancel = cancel.clone();
        let task_fps = Arc::clone(&decoded_fps);
        let task = tokio::spawn(async move {
            run_receiver_session(opts, cmd_rx, event_tx, channels, task_fps, task_cancel).await;
        });
        Self {
            cancel,
            cmd_tx,
            decoded_fps,
            event_rx,
            video_rx,
            audio_rx,
            task,
        }
    }

    async fn shutdown(mut self) {
        self.cancel.cancel();
        let _ = self.cmd_tx.try_send(ConnectionCommand::Disconnect);
        drop(self.cmd_tx);
        if tokio::time::timeout(SHUTDOWN_GRACE, &mut self.task)
            .await
            .is_err()
        {
            self.task.abort();
            let _ = self.task.await;
        }
    }
}

fn event_to_ws_msg(ev: ClientEvent) -> WsServerMsg {
    match ev {
        ClientEvent::Status { state, message } => WsServerMsg::Status { state, message },
        ClientEvent::StreamStandby => WsServerMsg::StreamStandby,
        ClientEvent::VideoConfig(cfg) => WsServerMsg::VideoConfig {
            codec: cfg.codec.display_name(),
            session_epoch: cfg.session_epoch.0,
            width: cfg.width,
            height: cfg.height,
            fps: cfg.fps,
            codec_string: cfg.codec_string,
        },
        ClientEvent::AudioConfig(Some(cfg)) => WsServerMsg::AudioConfig {
            enabled: true,
            sample_rate: cfg.sample_rate,
            channels: cfg.channels,
            frame_ms: cfg.frame_ms,
        },
        ClientEvent::AudioConfig(None) => WsServerMsg::AudioConfig {
            enabled: false,
            sample_rate: 48_000,
            channels: 2,
            frame_ms: 20,
        },
        ClientEvent::AudioMuteChanged(muted) => WsServerMsg::AudioMute { muted },
        ClientEvent::Stats {
            rtt_ms,
            recv_kbps,
            host_bitrate_kbps,
            dropped_frames,
            viewer_count,
            active_codec,
            audio_muted,
            decoded_fps,
            path,
        } => WsServerMsg::Stats {
            rtt_ms,
            recv_kbps,
            host_bitrate_kbps,
            dropped_frames,
            viewer_count,
            active_codec: active_codec.map(VideoCodec::display_name),
            audio_muted,
            decoded_fps,
            path_kind: path.kind(),
            path_label: path.label(),
        },
        ClientEvent::Error(message) => WsServerMsg::Error { message },
    }
}

async fn recv_rx_opt<T>(rx: &mut Option<&mut mpsc::Receiver<T>>) -> Option<T> {
    match rx.as_mut() {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

async fn handle_ws(socket: WebSocket, state: AppState) {
    let (mut ws_tx, mut ws_rx) = socket.split();

    if let Ok(json) = serde_json::to_string(&WsServerMsg::Init {
        default_name: state.default_name.clone(),
    }) {
        let _ = ws_tx.send(Message::Text(json.into())).await;
    }

    let mut active: Option<ActiveSession> = None;

    loop {
        let mut pending_connect: Option<SessionOptions> = None;
        let mut closed = false;
        let mut disconnect_now = false;
        {
            let (mut ev_rx, mut aud_rx, mut vid_rx, cmd_tx, fps_atom) = match active.as_mut() {
                Some(s) => (
                    Some(&mut s.event_rx),
                    Some(&mut s.audio_rx),
                    Some(&mut s.video_rx),
                    Some(s.cmd_tx.clone()),
                    Some(Arc::clone(&s.decoded_fps)),
                ),
                None => (None, None, None, None, None),
            };

            tokio::select! {
                ev = recv_rx_opt(&mut ev_rx) => {
                    if let Some(ev) = ev {
                        let msg = event_to_ws_msg(ev);
                        if let Ok(json) = serde_json::to_string(&msg)
                            && ws_tx.send(Message::Text(json.into())).await.is_err()
                        {
                            break;
                        }
                    } else {
                        closed = true;
                    }
                }

                incoming = ws_rx.next() => {
                    let Some(Ok(msg)) = incoming else {
                        break;
                    };
                    let Message::Text(text) = msg else {
                        if matches!(msg, Message::Close(_)) {
                            break;
                        }
                        continue;
                    };
                    let parsed: WsClientMsg = match serde_json::from_str(&text) {
                        Ok(m) => m,
                        Err(err) => {
                            debug!("Ignoring malformed WS message: {err}");
                            continue;
                        }
                    };
                    match parsed {
                        WsClientMsg::Connect {
                            ticket,
                            name,
                            supported_video,
                            supported_audio,
                        } => {
                            let parsed_video = parse_video_codecs(&supported_video);
                            if parsed_video.is_empty() {
                                let err_msg = WsServerMsg::Error {
                                    message: "No supported video codecs advertised by browser".into(),
                                };
                                if let Ok(json) = serde_json::to_string(&err_msg) {
                                    let _ = ws_tx.send(Message::Text(json.into())).await;
                                }
                                continue;
                            }
                            let opts = SessionOptions {
                                ticket,
                                viewer_name: name
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(ToOwned::to_owned)
                                    .or_else(|| state.default_name.clone()),
                                supported_video: parsed_video,
                                supported_audio: parse_audio_codecs(&supported_audio),
                                use_relays: state.use_relays,
                            };
                            info!(
                                "Starting receiver session with video caps {:?}",
                                opts.supported_video
                            );
                            pending_connect = Some(opts);
                        }
                        WsClientMsg::Disconnect => {
                            disconnect_now = true;
                        }
                        WsClientMsg::RequestKeyframe => {
                            if let Some(tx) = cmd_tx.as_ref() {
                                let _ = tx.try_send(ConnectionCommand::RequestKeyframe(
                                    KeyframeReason::DecoderReset,
                                ));
                            }
                        }
                        WsClientMsg::ClientStats { decoded_fps } => {
                            if let Some(fps) = fps_atom.as_ref() {
                                fps.store(decoded_fps, Ordering::Relaxed);
                            }
                        }
                    }
                }

                audio = recv_rx_opt(&mut aud_rx) => {
                    if let Some(audio) = audio {
                        if ws_tx.send(Message::Binary(audio.0)).await.is_err() {
                            break;
                        }
                    } else {
                        closed = true;
                    }
                }

                video = recv_rx_opt(&mut vid_rx) => {
                    if let Some(video) = video {
                        if ws_tx.send(Message::Binary(video.0)).await.is_err() {
                            break;
                        }
                    } else {
                        closed = true;
                    }
                }
            }
        }

        if let Some(opts) = pending_connect {
            if let Some(old) = active.take() {
                old.shutdown().await;
            }
            active = Some(ActiveSession::spawn(opts));
        } else if (disconnect_now || closed)
            && let Some(mut old) = active.take()
        {
            if closed {
                // Drain queued terminal events (e.g. host rejection errors) before shutdown.
                for msg in drain_terminal_events(&mut old.event_rx) {
                    if let Ok(json) = serde_json::to_string(&msg)
                        && ws_tx.send(Message::Text(json.into())).await.is_err()
                    {
                        break;
                    }
                }
            }
            old.shutdown().await;
        }
    }

    if let Some(old) = active.take() {
        old.shutdown().await;
    }
}

fn drain_terminal_events(event_rx: &mut mpsc::Receiver<ClientEvent>) -> Vec<WsServerMsg> {
    let mut out = Vec::new();
    while let Ok(ev) = event_rx.try_recv() {
        out.push(event_to_ws_msg(ev));
    }
    out
}

#[cfg(test)]
mod tests;
