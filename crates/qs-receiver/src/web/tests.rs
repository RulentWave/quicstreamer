#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use qs_proto::ConnectionPath;
use tower::ServiceExt;

use super::*;

/// Loopback port used across `LocalOriginPolicy` and router unit tests.
const TEST_PORT: u16 = 4321;
/// Router HTTP test port.
const ROUTER_PORT: u16 = 8080;

fn test_state(port: u16) -> AppState {
    AppState {
        default_name: Some("Tester".into()),
        use_relays: false,
        origin_policy: LocalOriginPolicy::try_new(port).unwrap(),
    }
}

#[test]
fn header_state_three_state_matrix_for_host_and_origin() {
    let policy = LocalOriginPolicy::try_new(TEST_PORT).unwrap();

    // Absent Host -> Absent.
    let empty = HeaderMap::new();
    assert_eq!(policy.parse_host(&empty), HeaderState::Absent);
    assert_eq!(policy.parse_origin(&empty), HeaderState::Absent);
    assert!(!policy.validate_host(&empty));
    assert!(!policy.validate_ws_origin(&empty));

    // Valid Host with Absent Origin -> Host valid, Origin Absent (WS rejected).
    let mut host_only = HeaderMap::new();
    host_only.insert(header::HOST, "127.0.0.1:4321".parse().unwrap());
    assert_eq!(
        policy.parse_host(&host_only),
        HeaderState::Valid("127.0.0.1:4321".into())
    );
    assert_eq!(policy.parse_origin(&host_only), HeaderState::Absent);
    assert!(policy.validate_host(&host_only));
    assert!(!policy.validate_ws_origin(&host_only));

    // Duplicate Host -> InvalidOrDuplicate (fails closed).
    // With no Origin header, parse_origin returns Absent; with Origin present, InvalidOrDuplicate.
    let mut dup_host = host_only.clone();
    dup_host.append(header::HOST, "127.0.0.1:4321".parse().unwrap());
    assert_eq!(
        policy.parse_host(&dup_host),
        HeaderState::InvalidOrDuplicate
    );
    assert_eq!(policy.parse_origin(&dup_host), HeaderState::Absent);
    assert!(!policy.validate_ws_origin(&dup_host));
    let mut dup_host_with_origin = dup_host.clone();
    dup_host_with_origin.insert(header::ORIGIN, "http://127.0.0.1:4321".parse().unwrap());
    assert_eq!(
        policy.parse_origin(&dup_host_with_origin),
        HeaderState::InvalidOrDuplicate
    );

    // Exhaustive allowed loopback hosts with exact matching origin.
    for (host, expected_norm) in [
        ("127.0.0.1:4321", "127.0.0.1:4321"),
        ("LOCALHOST:4321", "localhost:4321"),
    ] {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, host.parse().unwrap());
        h.insert(
            header::ORIGIN,
            format!("http://{expected_norm}").parse().unwrap(),
        );
        assert_eq!(
            policy.parse_origin(&h),
            HeaderState::Valid(format!("http://{expected_norm}"))
        );
        assert!(policy.validate_ws_origin(&h));
    }

    // Port 0 rejected; IPv6 loopback rejected to match IPv4-only 127.0.0.1 listener.
    assert!(LocalOriginPolicy::try_new(0).is_err());

    // Absent Host + foreign/duplicate/non-ASCII Origin must be InvalidOrDuplicate.
    let mut absent_host_foreign = HeaderMap::new();
    absent_host_foreign.insert(header::ORIGIN, "https://evil.example".parse().unwrap());
    assert_eq!(
        policy.parse_origin(&absent_host_foreign),
        HeaderState::InvalidOrDuplicate
    );
    let mut absent_host_dup = HeaderMap::new();
    absent_host_dup.append(header::ORIGIN, "http://127.0.0.1:4321".parse().unwrap());
    absent_host_dup.append(header::ORIGIN, "http://127.0.0.1:4321".parse().unwrap());
    assert_eq!(
        policy.parse_origin(&absent_host_dup),
        HeaderState::InvalidOrDuplicate
    );
    let mut non_ascii_origin = HeaderMap::new();
    non_ascii_origin.insert(header::HOST, "127.0.0.1:4321".parse().unwrap());
    non_ascii_origin.insert(
        header::ORIGIN,
        HeaderValue::from_bytes(&[0xFF, 0xFE]).unwrap(),
    );
    assert_eq!(
        policy.parse_origin(&non_ascii_origin),
        HeaderState::InvalidOrDuplicate
    );

    // Cross-host loopback, IPv6 loopback, scheme mismatch, path suffix, foreign origin, wrong port, duplicate origin, DNS rebinding.
    let invalid_cases: &[(&[&str], &[&str])] = &[
        (&["[::1]:4321"], &["http://[::1]:4321"]),
        (&["127.0.0.1:4321"], &["http://localhost:4321"]),
        (&["127.0.0.1:4321"], &["https://127.0.0.1:4321"]),
        (&["127.0.0.1:4321"], &["http://127.0.0.1:4321/foo"]),
        (&["127.0.0.1:4321"], &["https://evil.example"]),
        (&["127.0.0.1:9999"], &["http://127.0.0.1:9999"]),
        (
            &["127.0.0.1:4321"],
            &["http://127.0.0.1:4321", "https://evil.example"],
        ),
        (&["evil.example:4321"], &["http://evil.example:4321"]),
        (&["   "], &["http://127.0.0.1:4321"]),
        (&[""], &["http://127.0.0.1:4321"]),
        (&["127.0.0.1:4321"], &[""]),
    ];
    for (hosts, origins) in invalid_cases {
        let mut h = HeaderMap::new();
        for hv in *hosts {
            h.append(header::HOST, hv.parse().unwrap());
        }
        for ov in *origins {
            h.append(header::ORIGIN, ov.parse().unwrap());
        }
        assert_eq!(
            policy.parse_origin(&h),
            HeaderState::InvalidOrDuplicate,
            "hosts={hosts:?} origins={origins:?}"
        );
        assert!(!policy.validate_ws_origin(&h));
    }
}

#[test]
fn stats_standby_and_mute_events_serialize_cleanly() {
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
            recv_kbps: 1000,
            host_bitrate_kbps: 2000,
            dropped_frames: 0,
            viewer_count: 1,
            active_codec: Some(VideoCodec::Av1),
            audio_muted: true,
            decoded_fps: 60,
            path,
        });
        let json: serde_json::Value = serde_json::to_value(msg).unwrap();
        assert_eq!(json["type"], "stats");
        assert_eq!(json["audio_muted"], true);
        assert_eq!(json["path_kind"], expected_kind);
        assert_eq!(json["path_label"], expected_label);
    }

    let standby = serde_json::to_value(event_to_ws_msg(ClientEvent::StreamStandby)).unwrap();
    assert_eq!(standby["type"], "stream_standby");

    let muted = serde_json::to_value(event_to_ws_msg(ClientEvent::AudioMuteChanged(true))).unwrap();
    assert_eq!(muted["type"], "audio_mute");
    assert_eq!(muted["muted"], true);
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
    assert_eq!(parse_video_codecs(&[]), Vec::<VideoCodec>::new());
    assert_eq!(
        parse_video_codecs(&["unknown".into()]),
        Vec::<VideoCodec>::new()
    );
    assert_eq!(parse_audio_codecs(&[]), vec![]);
    assert_eq!(
        parse_audio_codecs(&["aac".into(), "OPUS".into()]),
        vec![AudioCodec::Opus]
    );
    assert_eq!(parse_audio_codecs(&["aac".into()]), vec![]);
    let connect_dbg = format!(
        "{:?}",
        WsClientMsg::Connect {
            ticket: "qst1_secret_token_value".into(),
            name: Some("Alice".into()),
            supported_video: vec!["h264".into()],
            supported_audio: vec!["opus".into()],
        }
    );
    assert!(connect_dbg.contains("[REDACTED]"));
    assert!(!connect_dbg.contains("qst1_secret_token_value"));
}

#[tokio::test]
async fn static_routes_set_security_headers_and_reject_bad_host() {
    let app = build_router(test_state(ROUTER_PORT));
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
    let bad_resp = app.clone().oneshot(bad_host).await.unwrap();
    assert_eq!(bad_resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        bad_resp
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .unwrap(),
        "nosniff"
    );
    assert_eq!(
        bad_resp.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );
    assert_eq!(
        bad_resp.headers().get(header::REFERRER_POLICY).unwrap(),
        "no-referrer"
    );

    // Absent Host and duplicate Host on static route must be 403.
    let absent_host = Request::builder().uri("/").body(Body::empty()).unwrap();
    assert_eq!(
        app.clone().oneshot(absent_host).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let dup_host = Request::builder()
        .uri("/")
        .header(header::HOST, "127.0.0.1:8080")
        .header(header::HOST, "127.0.0.1:8080")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.oneshot(dup_host).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn ws_rejects_foreign_missing_cross_host_and_duplicate_origin() {
    let app = build_router(test_state(ROUTER_PORT));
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
        assert_eq!(
            resp.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
            "nosniff"
        );
        assert!(resp.headers().contains_key(header::CONTENT_SECURITY_POLICY));
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        assert_eq!(
            resp.headers().get(header::REFERRER_POLICY).unwrap(),
            "no-referrer"
        );
    }

    // Absent and duplicate Host headers on /ws must return 403.
    for hosts in [&[][..], &["127.0.0.1:8080", "localhost:8080"][..]] {
        let mut b = Request::builder()
            .uri("/ws")
            .header(header::ORIGIN, "http://127.0.0.1:8080")
            .header(header::CONNECTION, "upgrade")
            .header(header::UPGRADE, "websocket")
            .header(header::SEC_WEBSOCKET_VERSION, "13")
            .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==");
        for h in hosts {
            b = b.header(header::HOST, *h);
        }
        let resp = app
            .clone()
            .oneshot(b.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "hosts={hosts:?}");
    }

    // Matching Host + Origin passes origin middleware.
    let ok_req = Request::builder()
        .uri("/ws")
        .header(header::HOST, "127.0.0.1:8080")
        .header(header::ORIGIN, "http://127.0.0.1:8080")
        .header(header::CONNECTION, "upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
        .body(Body::empty())
        .unwrap();
    let ok_resp = app.oneshot(ok_req).await.unwrap();
    assert_ne!(ok_resp.status(), StatusCode::FORBIDDEN);
}

proptest::proptest! {
    #[test]
    fn origin_policy_never_panics_and_rejects_non_loopback(
        host in ".*",
        origin in ".*",
        dup_origin in proptest::bool::ANY,
    ) {
        let policy = LocalOriginPolicy::try_new(TEST_PORT).unwrap();
        let mut h = HeaderMap::new();
        if let Ok(hv) = HeaderValue::from_str(&host) {
            h.insert(header::HOST, hv);
        }
        if let Ok(ov) = HeaderValue::from_str(&origin) {
            h.insert(header::ORIGIN, ov.clone());
            if dup_origin {
                h.append(header::ORIGIN, ov);
            }
        }
        if policy.validate_ws_origin(&h) {
            proptest::prop_assert!(!dup_origin);
            let hl = host.trim().to_ascii_lowercase();
            let ol = origin.trim().to_ascii_lowercase();
            proptest::prop_assert!(hl == "127.0.0.1:4321" || hl == "localhost:4321");
            proptest::prop_assert_eq!(ol, format!("http://{hl}"));
        }
    }
}

#[test]
fn drain_terminal_events_flushes_queued_error_after_media_close() {
    let (tx, mut rx) = mpsc::channel(4);
    tx.try_send(ClientEvent::Status {
        state: "error",
        message: "Rejected by host".into(),
    })
    .unwrap();
    tx.try_send(ClientEvent::Error("Invalid ticket".into()))
        .unwrap();
    drop(tx);
    let msgs = drain_terminal_events(&mut rx);
    assert_eq!(msgs.len(), 2);
    assert!(matches!(
        &msgs[0],
        WsServerMsg::Status { state: "error", message } if message == "Rejected by host"
    ));
    assert!(matches!(
        &msgs[1],
        WsServerMsg::Error { message } if message == "Invalid ticket"
    ));
    assert!(drain_terminal_events(&mut rx).is_empty());
}
