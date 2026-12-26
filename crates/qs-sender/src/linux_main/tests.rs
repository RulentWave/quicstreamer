#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;

#[test]
fn validate_cli_audio_targets_rejects_empty_and_whitespace() {
    assert!(validate_cli_audio_targets(&[]).is_ok());
    assert!(validate_cli_audio_targets(&["Firefox".into()]).is_ok());
    assert!(validate_cli_audio_targets(&["".into()]).is_err());
    assert!(validate_cli_audio_targets(&["   ".into()]).is_err());
    assert!(validate_cli_audio_targets(&["Firefox".into(), "".into()]).is_err());
    assert!(validate_cli_audio_targets(&["Firefox".into(), "  \t ".into()]).is_err());
}

#[test]
fn apply_restore_token_update_keeps_cfg_and_disk_cfg_in_sync() {
    let dir = std::env::temp_dir().join(format!("qs-restore-tok-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let cfg_path = dir.join("config.toml");
    let _ = std::fs::remove_file(&cfg_path);
    let mut disk_cfg = HostConfig {
        restore_token: Some("old_token".into()),
        ..HostConfig::default()
    };
    let mut cfg = disk_cfg.clone();

    // Synthetic session leaves restore_token untouched.
    apply_restore_token_update(
        ConfigLoadState::Loaded,
        &mut disk_cfg,
        &mut cfg,
        RestoreTokenUpdate::Unchanged,
        Some(&cfg_path),
    );
    assert_eq!(disk_cfg.restore_token.as_deref(), Some("old_token"));
    assert_eq!(cfg.restore_token.as_deref(), Some("old_token"));

    // Portal rotation updates both disk_cfg and cfg (and persists to disk).
    apply_restore_token_update(
        ConfigLoadState::Loaded,
        &mut disk_cfg,
        &mut cfg,
        RestoreTokenUpdate::Set(Some("new_token".into())),
        Some(&cfg_path),
    );
    assert_eq!(disk_cfg.restore_token.as_deref(), Some("new_token"));
    assert_eq!(cfg.restore_token.as_deref(), Some("new_token"));
    assert_eq!(
        HostConfig::load_from(&cfg_path)
            .unwrap()
            .restore_token
            .as_deref(),
        Some("new_token")
    );

    // Portal revocation (Set(None)) clears both disk_cfg and cfg.
    apply_restore_token_update(
        ConfigLoadState::Loaded,
        &mut disk_cfg,
        &mut cfg,
        RestoreTokenUpdate::Set(None),
        Some(&cfg_path),
    );
    assert_eq!(disk_cfg.restore_token, None);
    assert_eq!(cfg.restore_token, None);
    assert_eq!(
        HostConfig::load_from(&cfg_path).unwrap().restore_token,
        None
    );
    let _ = std::fs::remove_file(&cfg_path);
    let _ = std::fs::remove_dir(&dir);
}

#[test]
fn validated_config_merges_audio_target_and_audio_targets_without_dropping() {
    let cfg = HostConfig {
        audio_mode: AudioMode::Target,
        audio_target: Some("  AppA  ".into()),
        audio_targets: vec!["AppB".into(), "AppA".into(), "  ".into()],
        ..HostConfig::default()
    };
    let validated = cfg.validate().unwrap();
    assert_eq!(validated.audio_targets, vec!["AppB", "AppA"]);
}

#[test]
fn cli_parses_optional_log_file_flag() {
    let without = Cli::try_parse_from(["quicstreamer-host"]).unwrap();
    assert_eq!(without.log_file, None);

    let with_flag = Cli::try_parse_from([
        "quicstreamer-host",
        "--log-file",
        "/tmp/quicstreamer-host.log",
    ])
    .unwrap();
    assert_eq!(
        with_flag.log_file,
        Some(PathBuf::from("/tmp/quicstreamer-host.log"))
    );
}
