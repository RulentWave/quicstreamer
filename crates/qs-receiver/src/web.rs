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
/// Tight per-track queues keeping video latency `<100ms` while giving audio enough headroom
/// to avoid silent drops during brief video-frame WebSocket bursts.
const VIDEO_QUEUE_CAP: usize = 4;
const AUDIO_QUEUE_CAP: usize = 24;

/// Loopback Host & Origin validation policy for the local control HTTP/WS server.
#[derive(Debug, Clone)]
pub struct LocalOriginPolicy {
    port: u16,
    csp: HeaderValue,
}

impl LocalOriginPolicy {
    pub fn new(port: u16) -> Self {
        let csp_str = format!(
            "default-src 'none'; script-src 'self'; style-src 'self'; \
             connect-src 'self' ws://127.0.0.1:{port} ws://localhost:{port} ws://[::1]:{port}; \
             img-src 'self' data:; base-uri 'none'; frame-ancestors 'none'; form-action 'none'"
        );
        Self {
            port,
            csp: HeaderValue::from_str(&csp_str).expect("valid CSP header value"),
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    fn single_header<'a>(headers: &'a HeaderMap, name: &header::HeaderName) -> Option<&'a str> {
        let mut iter = headers.get_all(name).iter();
        let first = iter.next()?.to_str().ok()?.trim();
        if iter.next().is_some() {
            return None;
        }
        Some(first)
    }

    /// Normalize and validate that `Host` refers to loopback on the bound port.
    pub fn validate_host(&self, headers: &HeaderMap) -> Option<String> {
        let lower = Self::single_header(headers, &header::HOST)?.to_ascii_lowercase();
        let allowed = [
            format!("127.0.0.1:{}", self.port),
            format!("localhost:{}", self.port),
            format!("[::1]:{}", self.port),
        ];
        allowed.into_iter().find(|h| h == &lower)
    }

    /// Validate that `Origin` is present exactly once and strictly `http://<validated_host>`.
    pub fn validate_ws_origin(&self, headers: &HeaderMap) -> bool {
        let Some(host) = self.validate_host(headers) else {
            return false;
        };
        let Some(origin) =
            Self::single_header(headers, &header::ORIGIN).map(|s| s.to_ascii_lowercase())
        else {
            return false;
        };
        origin == format!("http://{host}")
    }
}

#[derive(Debug, Clone)]
pub struct AppState {
    pub default_name: Option<String>,
    pub use_relays: bool,
    pub origin_policy: LocalOriginPolicy,
}

async fn security_middleware(
    State(state): State<AppState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    if state.origin_policy.validate_host(req.headers()).is_none() {
        return (StatusCode::FORBIDDEN, "Forbidden host").into_response();
    }
    if req.uri().path() == "/ws" && !state.origin_policy.validate_ws_origin(req.headers()) {
        return (StatusCode::FORBIDDEN, "Forbidden WebSocket origin").into_response();
    }
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        state.origin_policy.csp.clone(),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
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

#[derive(Debug, Deserialize)]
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
    VideoConfig {
        codec: &'static str,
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
    Stats {
        rtt_ms: Option<u32>,
        loss_pct: f32,
        jitter_ms: u16,
        recv_kbps: u32,
        host_bitrate_kbps: u32,
        dropped_frames: u32,
        viewer_count: u16,
        active_codec: Option<&'static str>,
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
    if out.is_empty() {
        out.push(VideoCodec::H264);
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

/// Owned handle encapsulating a single receiver session and its dedicated channels
/// so stale events/media can never cross session boundaries.
struct ActiveSession {
    cmd_tx: mpsc::Sender<ConnectionCommand>,
    event_rx: mpsc::Receiver<ClientEvent>,
    video_rx: mpsc::Receiver<MediaPayload>,
    audio_rx: mpsc::Receiver<MediaPayload>,
    task: JoinHandle<()>,
}

impl ActiveSession {
    fn spawn(opts: SessionOptions) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let (event_tx, event_rx) = mpsc::channel(64);
        let (video_tx, video_rx) = mpsc::channel(VIDEO_QUEUE_CAP);
        let (audio_tx, audio_rx) = mpsc::channel(AUDIO_QUEUE_CAP);
        let channels = MediaChannels { video_tx, audio_tx };
        let task = tokio::spawn(async move {
            run_receiver_session(opts, cmd_rx, event_tx, channels).await;
        });
        Self {
            cmd_tx,
            event_rx,
            video_rx,
            audio_rx,
            task,
        }
    }

    async fn shutdown(mut self) {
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
        ClientEvent::VideoConfig(cfg) => WsServerMsg::VideoConfig {
            codec: cfg.codec.display_name(),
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
        ClientEvent::Stats {
            rtt_ms,
            loss_pct,
            jitter_ms,
            recv_kbps,
            host_bitrate_kbps,
            dropped_frames,
            viewer_count,
            active_codec,
            decoded_fps,
            path,
        } => WsServerMsg::Stats {
            rtt_ms,
            loss_pct,
            jitter_ms,
            recv_kbps,
            host_bitrate_kbps,
            dropped_frames,
            viewer_count,
            active_codec: active_codec.map(|c| c.display_name()),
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
        // Priority: state events -> browser control commands -> audio -> video.
        // Shut down old session completely BEFORE spawning replacement session.
        let mut pending_connect: Option<SessionOptions> = None;
        let mut closed = false;
        let mut disconnect_now = false;
        {
            let (mut ev_rx, mut aud_rx, mut vid_rx, cmd_tx) = match active.as_mut() {
                Some(s) => (
                    Some(&mut s.event_rx),
                    Some(&mut s.audio_rx),
                    Some(&mut s.video_rx),
                    Some(s.cmd_tx.clone()),
                ),
                None => (None, None, None, None),
            };

            tokio::select! {
                biased;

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
                            let opts = SessionOptions {
                                ticket,
                                viewer_name: name
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(ToOwned::to_owned)
                                    .or_else(|| state.default_name.clone()),
                                supported_video: parse_video_codecs(&supported_video),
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
                            if let Some(tx) = cmd_tx.as_ref() {
                                let _ = tx.try_send(ConnectionCommand::DecodedFps(decoded_fps));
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
            && let Some(old) = active.take()
        {
            old.shutdown().await;
        }
    }

    if let Some(old) = active.take() {
        old.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;

    fn test_state(port: u16) -> AppState {
        AppState {
            default_name: Some("Tester".into()),
            use_relays: false,
            origin_policy: LocalOriginPolicy::new(port),
        }
    }

    #[test]
    fn origin_policy_validates_loopback_host_and_exact_origin() {
        let p = LocalOriginPolicy::new(4321);
        let mut h = HeaderMap::new();
        h.insert(header::HOST, "127.0.0.1:4321".parse().unwrap());
        h.insert(header::ORIGIN, "http://127.0.0.1:4321".parse().unwrap());
        assert!(p.validate_ws_origin(&h));

        // Uppercase localhost normalizes cleanly.
        h.insert(header::HOST, "LOCALHOST:4321".parse().unwrap());
        h.insert(header::ORIGIN, "http://localhost:4321".parse().unwrap());
        assert!(p.validate_ws_origin(&h));

        // Cross-hostname loopback mismatch rejected.
        h.insert(header::HOST, "127.0.0.1:4321".parse().unwrap());
        h.insert(header::ORIGIN, "http://localhost:4321".parse().unwrap());
        assert!(!p.validate_ws_origin(&h));

        // Foreign origin rejected.
        h.insert(header::ORIGIN, "https://evil.example".parse().unwrap());
        assert!(!p.validate_ws_origin(&h));

        // Missing origin rejected.
        h.remove(header::ORIGIN);
        assert!(!p.validate_ws_origin(&h));

        // Wrong port rejected.
        h.insert(header::HOST, "127.0.0.1:9999".parse().unwrap());
        h.insert(header::ORIGIN, "http://127.0.0.1:9999".parse().unwrap());
        assert!(!p.validate_ws_origin(&h));

        // Duplicate Origin header must be rejected.
        h.insert(header::HOST, "127.0.0.1:4321".parse().unwrap());
        h.insert(header::ORIGIN, "http://127.0.0.1:4321".parse().unwrap());
        h.append(header::ORIGIN, "https://evil.example".parse().unwrap());
        assert!(!p.validate_ws_origin(&h));

        // DNS rebinding Host rejected.
        h.insert(header::HOST, "evil.example:4321".parse().unwrap());
        h.insert(header::ORIGIN, "http://evil.example:4321".parse().unwrap());
        assert!(!p.validate_ws_origin(&h));
    }

    #[test]
    fn stats_event_serializes_connection_path_fields() {
        use qs_proto::ConnectionPath;
        let cases = [
            (
                ConnectionPath::Direct("192.168.1.5:51234".into()),
                "direct",
                "Direct (192.168.1.5:51234)",
            ),
            (
                ConnectionPath::Relay("use1-1.relay.n0.iroh.link".into()),
                "relay",
                "Relay (use1-1.relay.n0.iroh.link)",
            ),
            (
                ConnectionPath::Custom("id:42".into()),
                "custom",
                "Custom (id:42)",
            ),
            (ConnectionPath::Unknown, "unknown", "Unknown"),
        ];
        for (path, expected_kind, expected_label) in cases {
            let msg = event_to_ws_msg(ClientEvent::Stats {
                rtt_ms: Some(1),
                loss_pct: 0.0,
                jitter_ms: 2,
                recv_kbps: 1000,
                host_bitrate_kbps: 2000,
                dropped_frames: 0,
                viewer_count: 1,
                active_codec: Some(VideoCodec::Av1),
                decoded_fps: 60,
                path,
            });
            let json: serde_json::Value = serde_json::to_value(msg).unwrap();
            assert_eq!(json["type"], "stats");
            assert_eq!(json["path_kind"], expected_kind);
            assert_eq!(json["path_label"], expected_label);
        }
    }

    #[test]
    fn codec_parsing_dedups_and_defaults() {
        assert_eq!(
            parse_video_codecs(&[
                "AV1".into(),
                "av01".into(),
                "hevc".into(),
                "H265".into(),
                "hvc1".into(),
                "H264".into(),
                "vp09".into(),
                "VP9".into(),
            ]),
            vec![
                VideoCodec::Av1,
                VideoCodec::H265,
                VideoCodec::H264,
                VideoCodec::Vp9,
            ]
        );
        assert_eq!(parse_video_codecs(&[]), vec![VideoCodec::H264]);
        assert_eq!(parse_audio_codecs(&["OPUS".into()]), vec![AudioCodec::Opus]);
        assert_eq!(parse_audio_codecs(&["aac".into()]), vec![]);
    }

    #[tokio::test]
    async fn static_routes_set_security_headers_and_reject_bad_host() {
        let app = build_router(test_state(8080));
        for path in ["/", "/style.css", "/player.js", "/audio-worklet.js"] {
            let req = Request::builder()
                .uri(path)
                .header(header::HOST, "127.0.0.1:8080")
                .body(Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "path={path}");
            let csp = resp
                .headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .unwrap()
                .to_str()
                .unwrap();
            assert!(csp.contains("ws://127.0.0.1:8080"));
            assert_eq!(
                resp.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
                "nosniff"
            );
            assert_eq!(
                resp.headers().get(header::CACHE_CONTROL).unwrap(),
                "no-store"
            );
            assert_eq!(
                resp.headers().get(header::REFERRER_POLICY).unwrap(),
                "no-referrer"
            );
        }

        let bad_host = Request::builder()
            .uri("/")
            .header(header::HOST, "evil.example:8080")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.oneshot(bad_host).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn ws_rejects_foreign_missing_cross_host_and_duplicate_origin() {
        let app = build_router(test_state(8080));
        let cases: &[&[&str]] = &[
            &["https://evil.example"],
            &[],
            &["http://localhost:8080"],
            &["http://127.0.0.1:8080", "https://evil.example"],
        ];
        for origins in cases {
            let mut b = Request::builder()
                .uri("/ws")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::CONNECTION, "upgrade")
                .header(header::UPGRADE, "websocket")
                .header(header::SEC_WEBSOCKET_VERSION, "13")
                .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==");
            for o in *origins {
                b = b.header(header::ORIGIN, *o);
            }
            let resp = app
                .clone()
                .oneshot(b.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "origins={origins:?}");
        }
    }
}
