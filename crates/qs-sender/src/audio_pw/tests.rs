#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use super::*;

/// Synthetic PipeWire node name filtered out to prevent audio feedback loops.
const SELF_CAPTURE_NODE: &str = "qs-cap-self";

#[test]
fn parses_sinks_apps_sources_filters_self_sorts_and_skips_overflow_ids() {
    let sample = serde_json::json!([
        {
            "id": 4294967297u64,
            "type": "PipeWire:Interface:Node",
            "info": { "props": { "media.class": "Audio/Sink", "node.name": "overflow" } }
        },
        {
            "id": 77,
            "type": "PipeWire:Interface:Node",
            "info": { "props": {
                "media.class": "Audio/Source/Virtual",
                "node.name": "easyeffects_source",
                "node.description": "Easy Effects Source",
                "object.serial": 177
            }}
        },
        {
            "id": 54,
            "type": "PipeWire:Interface:Node",
            "info": { "props": {
                "media.class": "Audio/Sink",
                "node.name": "alsa_output.headset",
                "node.description": "BlackShark V3 Pro",
                "object.serial": 154
            }}
        },
        {
            "id": 76,
            "type": "PipeWire:Interface:Node",
            "info": { "props": {
                "media.class": "Audio/Sink",
                "node.name": "easyeffects_sink",
                "node.description": "Easy Effects Sink",
                "object.serial": 176
            }}
        },
        {
            "id": 213,
            "type": "PipeWire:Interface:Node",
            "info": { "props": {
                "media.class": "Stream/Output/Audio",
                "node.name": "PengVIn",
                "application.name": "PengVIn",
                "application.process.binary": "pengvin-bin",
                "object.serial": 913
            }}
        },
        {
            "id": 126,
            "type": "PipeWire:Interface:Node",
            "info": { "props": {
                "media.class": "Stream/Output/Audio",
                "node.name": "ringrtc",
                "application.name": "ringrtc",
                "application.process.binary": "signal-desktop",
                "object.serial": 826
            }}
        },
        {
            "id": 999,
            "type": "PipeWire:Interface:Node",
            "info": { "props": {
                "media.class": "Audio/Source",
                "node.name": SELF_CAPTURE_NODE
            }}
        },
        {
            "id": 1002,
            "type": "PipeWire:Interface:Node",
            "info": { "props": {
                "media.class": "Audio/Sink",
                "node.name": "   "
            }}
        },
        {
            "id": 1003,
            "type": "PipeWire:Interface:Node",
            "info": { "props": {
                "media.class": "Audio/Source"
            }}
        },
        {
            "id": 1004,
            "type": "PipeWire:Interface:Node",
            "info": { "props": {
                "media.class": "Stream/Output/Audio",
                "application.name": "NoSerialNoName"
            }}
        },
        {
            "id": 1005,
            "type": "PipeWire:Interface:Node",
            "info": { "props": {
                "media.class": "Stream/Output/Audio",
                "application.name": "SerialOnlyApp",
                "object.serial": 555
            }}
        },
        {
            "id": 1000,
            "type": "PipeWire:Interface:Node",
            "info": { "props": {
                "media.class": "Audio/Sink",
                "node.name": "quicstreamer-temp-sink"
            }}
        },
        {
            "id": 1001,
            "type": "PipeWire:Interface:Port",
            "info": { "props": { "node.id": 54 } }
        }
    ])
    .to_string();

    let nodes = parse_pw_audio_nodes(&sample, SELF_CAPTURE_NODE).unwrap();
    assert_eq!(nodes.len(), 6);
    assert_eq!(nodes[0].id, 54);
    assert_eq!(nodes[0].kind, AudioNodeKind::Sink);
    assert_eq!(nodes[1].id, 76);
    assert_eq!(nodes[2].id, 213);
    assert_eq!(nodes[2].kind, AudioNodeKind::App);
    assert_eq!(nodes[3].id, 126);
    assert_eq!(nodes[4].id, 1005);
    assert_eq!(nodes[4].pipewire_target(), "555");
    assert_eq!(nodes[5].id, 77);
    assert_eq!(nodes[5].kind, AudioNodeKind::Source);

    assert_eq!(nodes[0].pipewire_target(), "alsa_output.headset");
    assert_eq!(nodes[2].pipewire_target(), "913");
    assert_eq!(nodes[5].pipewire_target(), "easyeffects_source");
}

#[test]
fn resolves_audio_target_by_exact_id_serial_name_and_substring() {
    let nodes = vec![
        AudioTargetNode {
            id: 54,
            serial: Some(154),
            kind: AudioNodeKind::Sink,
            name: "alsa_output.headset".into(),
            display_name: "BlackShark V3 Pro".into(),
            binary: None,
        },
        AudioTargetNode {
            id: 213,
            serial: Some(913),
            kind: AudioNodeKind::App,
            name: "PengVIn".into(),
            display_name: "PengVIn".into(),
            binary: Some("pengvin-game".into()),
        },
        AudioTargetNode {
            id: 77,
            serial: Some(177),
            kind: AudioNodeKind::Source,
            name: "easyeffects_source".into(),
            display_name: "Easy Effects Source".into(),
            binary: None,
        },
    ];

    assert_eq!(resolve_audio_target(&nodes, "   "), None);
    assert_eq!(resolve_audio_target(&nodes, "missing"), None);
    assert_eq!(
        resolve_audio_target(&nodes, "54"),
        Some(AudioSelection::Targets(vec![AudioTargetSpec {
            target_object: "alsa_output.headset".into(),
            capture_sink: true,
            label: "[Sink monitor] BlackShark V3 Pro".into(),
        }]))
    );
    assert_eq!(
        resolve_audio_targets(&nodes, &["54".into(), "pengvin-game".into(), "913".into()]),
        Ok(AudioSelection::Targets(vec![
            AudioTargetSpec {
                target_object: "alsa_output.headset".into(),
                capture_sink: true,
                label: "[Sink monitor] BlackShark V3 Pro".into(),
            },
            AudioTargetSpec {
                target_object: "913".into(),
                capture_sink: false,
                label: "[App] PengVIn".into(),
            },
        ]))
    );
    assert_eq!(
        resolve_audio_targets(&nodes, &["54".into(), "missing".into()]),
        Err("missing".into())
    );
}

#[tokio::test]
async fn read_bounded_rejects_output_exceeding_limit() {
    let data = vec![b'x'; 16];
    assert_eq!(read_bounded(data.as_slice(), 16).await.unwrap().len(), 16);
    assert!(read_bounded(data.as_slice(), 15).await.is_err());

    // Oversized stdout kills & reaps child immediately with limit error instead of timing out.
    let t0 = tokio::time::Instant::now();
    let err = run_command_bounded_with_limit(
        "sh",
        &["-c", "head -c 1024 /dev/zero; sleep 5"],
        64,
        Duration::from_secs(3),
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("byte limit"),
        "expected byte-limit error, got: {err}"
    );
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "oversized stdout should abort well before timeout, elapsed={:?}",
        t0.elapsed()
    );

    // Oversized stderr kills & reaps child immediately.
    let t1 = tokio::time::Instant::now();
    let err_stderr = run_command_bounded_with_limit(
        "sh",
        &["-c", "head -c 1024 /dev/zero >&2; sleep 5"],
        64,
        Duration::from_secs(3),
    )
    .await
    .unwrap_err();
    assert!(err_stderr.to_string().contains("byte limit"));
    assert!(t1.elapsed() < Duration::from_secs(2));

    // Single shared deadline: child closes stdout/stderr immediately then hangs past timeout.
    let t2 = tokio::time::Instant::now();
    let err_wait = run_command_bounded_with_limit(
        "sh",
        &["-c", "exec >&- 2>&-; sleep 5"],
        64,
        Duration::from_millis(250),
    )
    .await
    .unwrap_err();
    assert!(err_wait.to_string().contains("timed out"));
    assert!(
        t2.elapsed() < Duration::from_millis(750),
        "expected single shared deadline near 250ms, elapsed={:?}",
        t2.elapsed()
    );

    // Non-zero exit status propagates cleanly.
    let (status, _out, err_bytes) = run_command_bounded_with_limit(
        "sh",
        &["-c", "echo boom >&2; exit 7"],
        64,
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    assert_eq!(status.code(), Some(7));
    assert!(String::from_utf8_lossy(&err_bytes).contains("boom"));
}
