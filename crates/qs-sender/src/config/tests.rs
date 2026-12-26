#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use proptest::prelude::*;

use super::*;

/// Placeholder restore token used in persistence tests.
const INITIAL_RESTORE_TOKEN: &str = "tok123";
/// Updated restore token used to verify atomic replacement.
const UPDATED_RESTORE_TOKEN: &str = "tok456";

#[test]
fn config_toml_roundtrip_atomic_0600_and_oversized_rejected() {
    let mut encoder_overrides = BTreeMap::new();
    encoder_overrides.insert("h264".into(), "vah264enc".into());
    let mut encoder_profiles = BTreeMap::new();
    encoder_profiles.insert(
        "vah264enc".into(),
        EncoderProfile {
            rate_control: Some(RateControlMode::Vbr),
            qp: Some(24),
            speed_preset: Some(5),
        },
    );
    let mut cfg = HostConfig {
        codec: VideoCodec::H264,
        max_width: 2560,
        max_height: 1440,
        fps: 60,
        bitrate_kbps: 12_000,
        encoder_overrides,
        encoder_profiles,
        rate_control: RateControlMode::Vbr,
        qp: Some(24),
        speed_preset: Some(5),
        audio_mode: AudioMode::Target,
        audio_target: Some("easyeffects_sink".into()),
        audio_targets: vec!["easyeffects_sink".into()],
        audio_bitrate_bps: 160_000,
        opus_frame_ms: 20,
        restore_token: Some(INITIAL_RESTORE_TOKEN.into()),
    };
    let encoded = toml::to_string_pretty(&cfg).unwrap();
    let decoded: HostConfig = toml::from_str(&encoded).unwrap();
    assert_eq!(decoded, cfg);

    let dir = std::env::temp_dir().join(format!("qs_cfg_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("config.toml");
    cfg.save_atomic_to(&path).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "config must be saved with 0o600 permissions");
    }

    HostConfig::update_restore_token_at(&path, &mut cfg, Some(UPDATED_RESTORE_TOKEN.into()))
        .unwrap();
    let reloaded = HostConfig::load_from(&path).unwrap();
    assert_eq!(
        reloaded.restore_token.as_deref(),
        Some(UPDATED_RESTORE_TOKEN)
    );
    assert_eq!(reloaded.max_width, 2560);

    // Oversized config file is rejected before parsing.
    let huge_path = dir.join("huge.toml");
    let huge_len = usize::try_from(MAX_CONFIG_BYTES).unwrap() + 1;
    std::fs::write(&huge_path, vec![b'#'; huge_len]).unwrap();
    assert!(HostConfig::load_from(&huge_path).is_err());

    // Unwritable path must not mutate disk_cfg.restore_token.
    let mut unchanged = reloaded.clone();
    let bad_path = dir.join("as_file");
    std::fs::write(&bad_path, b"block").unwrap();
    let impossible = bad_path.join("config.toml");
    assert!(
        HostConfig::update_restore_token_at(&impossible, &mut unchanged, Some("nope".into()))
            .is_err()
    );
    assert_eq!(
        unchanged.restore_token.as_deref(),
        Some(UPDATED_RESTORE_TOKEN)
    );

    // [TUI-3] Debug redacts restore_token.
    let cfg_dbg = format!("{reloaded:?}");
    assert!(cfg_dbg.contains("[REDACTED]"));
    assert!(!cfg_dbg.contains(UPDATED_RESTORE_TOKEN));
    let val_dbg = format!("{:?}", reloaded.validate().unwrap());
    assert!(val_dbg.contains("[REDACTED]"));
    assert!(!val_dbg.contains(UPDATED_RESTORE_TOKEN));

    // [TUI-1] Pre-existing symlink at a secret path is not followed when replacing atomically.
    #[cfg(unix)]
    {
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, b"untouched").unwrap();
        let link = dir.join("link.toml");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        write_secret_atomic(&link, b"replacement").unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
        assert_eq!(std::fs::read(&link).unwrap(), b"replacement");
        // Overwriting an existing 0o644 file sets 0o600.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&link, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_secret_atomic(&link, b"secret2").unwrap();
        let mode = std::fs::metadata(&link).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // [TUI-2] load_from distinguishes missing (Default) vs directory/invalid UTF-8/invalid TOML.
    assert_eq!(
        HostConfig::load_from(&dir.join("missing.toml")).unwrap(),
        HostConfig::default()
    );
    assert!(HostConfig::load_from(&dir).is_err());
    let bad_utf8 = dir.join("bad_utf8.toml");
    std::fs::write(&bad_utf8, [0xFF, 0xFE]).unwrap();
    assert!(HostConfig::load_from(&bad_utf8).is_err());
    let bad_toml = dir.join("bad.toml");
    std::fs::write(&bad_toml, b"fps = \"not_a_number\"").unwrap();
    assert!(HostConfig::load_from(&bad_toml).is_err());

    // [TUI-12] audio_targets trim, dedup, and prepend single target.
    let mut tcfg = HostConfig {
        audio_mode: AudioMode::Target,
        audio_target: Some("  app_one  ".into()),
        audio_targets: vec!["  ".into(), "app_two".into(), "app_two".into()],
        ..HostConfig::default()
    };
    let tv = tcfg.validate().unwrap();
    assert_eq!(tv.audio_targets, vec!["app_one", "app_two"]);
    tcfg.audio_targets.push("app_one".into());
    let tv2 = tcfg.validate().unwrap();
    assert_eq!(tv2.audio_targets, vec!["app_two", "app_one"]);

    // Concurrent write_secret_atomic calls succeed cleanly without temp-file collisions.
    let conc_path = dir.join("concurrent.toml");
    std::thread::scope(|s| {
        for i in 0..8u32 {
            let p = conc_path.clone();
            s.spawn(move || {
                write_secret_atomic(&p, format!("val-{i}").as_bytes()).unwrap();
            });
        }
    });
    assert!(
        std::fs::read_to_string(&conc_path)
            .unwrap()
            .starts_with("val-")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn validate_rejects_out_of_range_and_tolerates_legacy_abr_keys() {
    let d = HostConfig::default();
    assert!(d.validate().is_ok());

    for (fps, ok) in [(0, false), (1, true), (240, true), (241, false)] {
        let mut c = d.clone();
        c.fps = fps;
        assert_eq!(c.validate().is_ok(), ok, "fps={fps}");
    }
    for (w, h, ok) in [
        (0, 720, false),
        (127, 720, false),
        (1920, 127, false),
        (128, 128, true),
        (8192, 4352, true),
        (8193, 1080, false),
        (1920, 4353, false),
    ] {
        let mut c = d.clone();
        c.max_width = w;
        c.max_height = h;
        assert_eq!(c.validate().is_ok(), ok, "{w}x{h}");
    }
    for (br, ok) in [
        (MIN_VIDEO_BITRATE_KBPS - 1, false),
        (MIN_VIDEO_BITRATE_KBPS, true),
        (MAX_VIDEO_BITRATE_KBPS, true),
        (MAX_VIDEO_BITRATE_KBPS + 1, false),
    ] {
        let mut c = d.clone();
        c.bitrate_kbps = br;
        assert_eq!(c.validate().is_ok(), ok, "br={br}");
    }
    for (abr, ok) in [
        (MIN_AUDIO_BITRATE_BPS - 1, false),
        (MIN_AUDIO_BITRATE_BPS, true),
        (MAX_AUDIO_BITRATE_BPS, true),
        (MAX_AUDIO_BITRATE_BPS + 1, false),
    ] {
        let mut c = d.clone();
        c.audio_bitrate_bps = abr;
        assert_eq!(c.validate().is_ok(), ok, "abr={abr}");
    }
    for (ms, ok) in [
        (0, false),
        (5, true),
        (10, true),
        (15, false),
        (20, true),
        (40, true),
        (60, true),
        (100, false),
    ] {
        let mut c = d.clone();
        c.opus_frame_ms = ms;
        assert_eq!(c.validate().is_ok(), ok, "ms={ms}");
    }
    let mut bad_qp = d.clone();
    bad_qp.qp = Some(MAX_QP + 1);
    assert_eq!(
        bad_qp.validate(),
        Err(ConfigValidationError::InvalidQp(256))
    );

    let mut bad_profile_qp = d.clone();
    bad_profile_qp.encoder_profiles.insert(
        "vaav1enc".into(),
        EncoderProfile {
            qp: Some(MAX_QP + 1),
            ..EncoderProfile::default()
        },
    );
    assert_eq!(
        bad_profile_qp.validate(),
        Err(ConfigValidationError::InvalidQp(256))
    );

    let mut missing_target = d;
    missing_target.audio_mode = AudioMode::Target;
    missing_target.audio_target = Some("   ".into());
    assert_eq!(
        missing_target.validate(),
        Err(ConfigValidationError::MissingAudioTarget)
    );

    // Legacy TOML keys (`bitrate_mode`, `min_bitrate_kbps`, `max_bitrate_kbps`, `fixed_bitrate_kbps`, `exclude_apps`).
    let legacy_toml = r#"
        audio_mode = "exclude_apps"
        bitrate_mode = "abr"
        start_bitrate_kbps = 6000
        min_bitrate_kbps = 1500
        max_bitrate_kbps = 14000
        fixed_bitrate_kbps = 9500
    "#;
    let legacy: HostConfig = toml::from_str(legacy_toml).unwrap();
    assert_eq!(legacy.audio_mode, AudioMode::Prompt);
    assert_eq!(legacy.bitrate_kbps, 9_500);
    assert!(legacy.validate().is_ok());

    let legacy_single: HostConfig = toml::from_str("audio_mode = \"single_app\"\n").unwrap();
    assert_eq!(legacy_single.audio_mode, AudioMode::Prompt);
}

proptest! {
    #[test]
    fn bitrate_and_fps_validation_matches_exact_bounds(
        fps in any::<u32>(),
        br in any::<u32>(),
    ) {
        let cfg = HostConfig {
            fps,
            bitrate_kbps: br,
            ..HostConfig::default()
        };
        let expected_ok = (MIN_FPS..=MAX_FPS).contains(&fps)
            && (MIN_VIDEO_BITRATE_KBPS..=MAX_VIDEO_BITRATE_KBPS).contains(&br);
        prop_assert_eq!(cfg.validate().is_ok(), expected_ok);
    }
}

#[cfg(unix)]
#[test]
fn load_from_rejects_fifo_without_blocking() {
    let dir = std::env::temp_dir().join(format!("qs-fifo-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let fifo = dir.join("config.fifo");
    let _ = std::fs::remove_file(&fifo);
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo binary available");
    assert!(status.success(), "mkfifo failed: {status}");
    let err = HostConfig::load_from(&fifo).unwrap_err();
    let _ = std::fs::remove_file(&fifo);
    let _ = std::fs::remove_dir(&dir);
    assert!(err.to_string().contains("not a regular file"));
}
