use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use qs_proto::{AbrConfig, BitrateMode, VideoCodec};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const MIN_FPS: u32 = 1;
pub const MAX_FPS: u32 = 240;
pub const MIN_VIDEO_BITRATE_KBPS: u32 = 100;
pub const MAX_VIDEO_BITRATE_KBPS: u32 = 2_048_000;
pub const MIN_AUDIO_BITRATE_BPS: u32 = 4_000;
pub const MAX_AUDIO_BITRATE_BPS: u32 = 650_000;
pub const MIN_DIM: u32 = 128;
pub const MAX_AV1_WIDTH: u32 = 8192;
pub const MAX_AV1_HEIGHT: u32 = 4352;
pub const MAX_H264_DIM: u32 = 4096;
pub const MAX_QP: u32 = 255;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RateControlMode {
    #[default]
    Cbr,
    Vbr,
    Cqp,
    Qvbr,
}

impl RateControlMode {
    pub const ALL: [RateControlMode; 4] = [Self::Cbr, Self::Vbr, Self::Cqp, Self::Qvbr];

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Cbr => "CBR",
            Self::Vbr => "VBR",
            Self::Cqp => "CQP",
            Self::Qvbr => "QVBR",
        }
    }

    pub const fn gst_nick(self) -> &'static str {
        match self {
            Self::Cbr => "cbr",
            Self::Vbr => "vbr",
            Self::Cqp => "cqp",
            Self::Qvbr => "qvbr",
        }
    }

    pub const fn uses_qp(self) -> bool {
        matches!(self, Self::Cqp | Self::Qvbr)
    }

    pub const fn uses_bitrate(self) -> bool {
        !matches!(self, Self::Cqp)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioMode {
    #[serde(alias = "exclude_apps", alias = "single_app")]
    Prompt,
    SystemMonitor,
    Target,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum OpusFrameMs {
    Ms5 = 5,
    Ms10 = 10,
    Ms20 = 20,
    Ms40 = 40,
    Ms60 = 60,
}

impl OpusFrameMs {
    pub fn try_from_u16(v: u16) -> Result<Self, ConfigValidationError> {
        match v {
            5 => Ok(Self::Ms5),
            10 => Ok(Self::Ms10),
            20 => Ok(Self::Ms20),
            40 => Ok(Self::Ms40),
            60 => Ok(Self::Ms60),
            other => Err(ConfigValidationError::InvalidOpusFrameMs(other)),
        }
    }

    pub const fn as_u16(self) -> u16 {
        self as u16
    }

    pub const fn gst_nick(self) -> &'static str {
        match self {
            Self::Ms5 => "5",
            Self::Ms10 => "10",
            Self::Ms20 => "20",
            Self::Ms40 => "40",
            Self::Ms60 => "60",
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigValidationError {
    #[error("fps ({0}) must be in {MIN_FPS}..={MAX_FPS}")]
    InvalidFps(u32),
    #[error(
        "dimensions ({w}x{h}) must be at least {MIN_DIM}x{MIN_DIM} and at most {MAX_AV1_WIDTH}x{MAX_AV1_HEIGHT}"
    )]
    InvalidDimensions { w: u32, h: u32 },
    #[error(
        "min_bitrate_kbps ({0}) must be in {MIN_VIDEO_BITRATE_KBPS}..={MAX_VIDEO_BITRATE_KBPS}"
    )]
    InvalidMinBitrate(u32),
    #[error(
        "max_bitrate_kbps ({0}) must be in {MIN_VIDEO_BITRATE_KBPS}..={MAX_VIDEO_BITRATE_KBPS}"
    )]
    InvalidMaxBitrate(u32),
    #[error("min_bitrate_kbps ({min}) exceeds max_bitrate_kbps ({max})")]
    BitrateRangeInverted { min: u32, max: u32 },
    #[error(
        "fixed_bitrate_kbps ({0}) must be in {MIN_VIDEO_BITRATE_KBPS}..={MAX_VIDEO_BITRATE_KBPS}"
    )]
    InvalidFixedBitrate(u32),
    #[error("qp ({0}) must be in 0..={MAX_QP}")]
    InvalidQp(u32),
    #[error("audio_bitrate_bps ({0}) must be in {MIN_AUDIO_BITRATE_BPS}..={MAX_AUDIO_BITRATE_BPS}")]
    InvalidAudioBitrate(u32),
    #[error("opus_frame_ms ({0}) must be one of 5, 10, 20, 40, 60")]
    InvalidOpusFrameMs(u16),
    #[error("audio_mode 'target' requires a non-empty audio_target")]
    MissingAudioTarget,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostConfig {
    pub codec: VideoCodec,
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    pub bitrate_mode: BitrateMode,
    pub fixed_bitrate_kbps: u32,
    pub start_bitrate_kbps: u32,
    pub min_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub encoder_overrides: BTreeMap<String, String>,
    pub rate_control: RateControlMode,
    pub qp: Option<u32>,
    pub speed_preset: Option<u32>,
    pub audio_mode: AudioMode,
    pub audio_target: Option<String>,
    pub audio_targets: Vec<String>,
    pub audio_bitrate_bps: u32,
    pub opus_frame_ms: u16,
    pub restore_token: Option<String>,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            codec: VideoCodec::Av1,
            max_width: 1920,
            max_height: 1080,
            fps: 60,
            bitrate_mode: BitrateMode::Abr,
            fixed_bitrate_kbps: 6_000,
            start_bitrate_kbps: 6_000,
            min_bitrate_kbps: 1_500,
            max_bitrate_kbps: 14_000,
            encoder_overrides: BTreeMap::new(),
            rate_control: RateControlMode::Cbr,
            qp: None,
            speed_preset: None,
            audio_mode: AudioMode::Prompt,
            audio_target: None,
            audio_targets: Vec::new(),
            audio_bitrate_bps: 128_000,
            opus_frame_ms: 20,
            restore_token: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedHostConfig {
    pub codec: VideoCodec,
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    pub bitrate_mode: BitrateMode,
    pub fixed_bitrate_kbps: u32,
    pub abr: AbrConfig,
    pub encoder_overrides: BTreeMap<String, String>,
    pub rate_control: RateControlMode,
    pub qp: Option<u32>,
    pub speed_preset: Option<u32>,
    pub audio_mode: AudioMode,
    pub audio_target: Option<String>,
    pub audio_targets: Vec<String>,
    pub audio_bitrate_bps: u32,
    pub opus_frame_ms: OpusFrameMs,
    pub restore_token: Option<String>,
}

impl HostConfig {
    pub fn validate(&self) -> Result<ValidatedHostConfig, ConfigValidationError> {
        if !(MIN_FPS..=MAX_FPS).contains(&self.fps) {
            return Err(ConfigValidationError::InvalidFps(self.fps));
        }
        if self.max_width < MIN_DIM
            || self.max_height < MIN_DIM
            || self.max_width > MAX_AV1_WIDTH
            || self.max_height > MAX_AV1_HEIGHT
        {
            return Err(ConfigValidationError::InvalidDimensions {
                w: self.max_width,
                h: self.max_height,
            });
        }
        if !(MIN_VIDEO_BITRATE_KBPS..=MAX_VIDEO_BITRATE_KBPS).contains(&self.min_bitrate_kbps) {
            return Err(ConfigValidationError::InvalidMinBitrate(
                self.min_bitrate_kbps,
            ));
        }
        if !(MIN_VIDEO_BITRATE_KBPS..=MAX_VIDEO_BITRATE_KBPS).contains(&self.max_bitrate_kbps) {
            return Err(ConfigValidationError::InvalidMaxBitrate(
                self.max_bitrate_kbps,
            ));
        }
        if self.min_bitrate_kbps > self.max_bitrate_kbps {
            return Err(ConfigValidationError::BitrateRangeInverted {
                min: self.min_bitrate_kbps,
                max: self.max_bitrate_kbps,
            });
        }
        if !(MIN_VIDEO_BITRATE_KBPS..=MAX_VIDEO_BITRATE_KBPS).contains(&self.fixed_bitrate_kbps) {
            return Err(ConfigValidationError::InvalidFixedBitrate(
                self.fixed_bitrate_kbps,
            ));
        }
        if let Some(qp) = self.qp
            && qp > MAX_QP
        {
            return Err(ConfigValidationError::InvalidQp(qp));
        }
        if !(MIN_AUDIO_BITRATE_BPS..=MAX_AUDIO_BITRATE_BPS).contains(&self.audio_bitrate_bps) {
            return Err(ConfigValidationError::InvalidAudioBitrate(
                self.audio_bitrate_bps,
            ));
        }
        let opus_frame_ms = OpusFrameMs::try_from_u16(self.opus_frame_ms)?;
        let audio_target = self
            .audio_target
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let mut audio_targets = Vec::new();
        for raw in &self.audio_targets {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && !audio_targets.iter().any(|s: &String| s == trimmed) {
                audio_targets.push(trimmed.to_string());
            }
        }
        if let Some(ref single) = audio_target
            && !audio_targets.iter().any(|s| s == single)
        {
            audio_targets.insert(0, single.clone());
        }
        if self.audio_mode == AudioMode::Target && audio_targets.is_empty() {
            return Err(ConfigValidationError::MissingAudioTarget);
        }

        let abr = AbrConfig::new(
            self.min_bitrate_kbps,
            self.max_bitrate_kbps,
            self.start_bitrate_kbps,
        )
        .expect("validated bitrate range");

        Ok(ValidatedHostConfig {
            codec: self.codec,
            max_width: self.max_width,
            max_height: self.max_height,
            fps: self.fps,
            bitrate_mode: self.bitrate_mode,
            fixed_bitrate_kbps: self.fixed_bitrate_kbps,
            abr,
            encoder_overrides: self.encoder_overrides.clone(),
            rate_control: self.rate_control,
            qp: self.qp,
            speed_preset: self.speed_preset,
            audio_mode: self.audio_mode,
            audio_target,
            audio_targets,
            audio_bitrate_bps: self.audio_bitrate_bps,
            opus_frame_ms,
            restore_token: self.restore_token.clone(),
        })
    }

    pub fn config_path() -> Option<PathBuf> {
        dirs::config_dir().map(|d| d.join("quicstreamer").join("config.toml"))
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config {}", path.display()))?;
        let cfg: Self = toml::from_str(&text)
            .with_context(|| format!("failed to parse config {}", path.display()))?;
        Ok(cfg)
    }

    pub fn load() -> Result<Self> {
        let Some(path) = Self::config_path() else {
            return Ok(Self::default());
        };
        Self::load_from(&path)
    }

    pub fn save_atomic_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create dir {}", parent.display()))?;
        }
        let text = toml::to_string_pretty(self).context("failed to serialize config")?;
        let tmp_name = format!(
            ".{}.tmp.{}",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("config"),
            std::process::id()
        );
        let tmp_path = path.with_file_name(tmp_name);
        let write_res = (|| -> Result<()> {
            use std::io::Write;
            let mut file = std::fs::File::create(&tmp_path)
                .with_context(|| format!("failed to create temp file {}", tmp_path.display()))?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            std::fs::rename(&tmp_path, path)
                .with_context(|| format!("failed to replace config {}", path.display()))?;
            Ok(())
        })();
        if write_res.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
        write_res
    }

    pub fn save(&self) -> Result<()> {
        let Some(path) = Self::config_path() else {
            return Ok(());
        };
        self.save_atomic_to(&path)
    }

    /// Update only `restore_token` on disk without leaking one-shot CLI overrides
    /// or mutating `disk_cfg` when persistence fails.
    pub fn update_restore_token_at(
        path: &Path,
        disk_cfg: &mut Self,
        new_token: Option<String>,
    ) -> Result<()> {
        if disk_cfg.restore_token == new_token {
            return Ok(());
        }
        let mut staged = disk_cfg.clone();
        staged.restore_token = new_token;
        staged.save_atomic_to(path)?;
        disk_cfg.restore_token = staged.restore_token;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_toml_roundtrip_and_atomic_token_update() {
        let mut encoder_overrides = BTreeMap::new();
        encoder_overrides.insert("h264".into(), "vah264enc".into());
        let mut cfg = HostConfig {
            codec: VideoCodec::H264,
            max_width: 2560,
            max_height: 1440,
            fps: 60,
            bitrate_mode: BitrateMode::Fixed,
            fixed_bitrate_kbps: 12_000,
            start_bitrate_kbps: 8000,
            min_bitrate_kbps: 2000,
            max_bitrate_kbps: 18000,
            encoder_overrides,
            rate_control: RateControlMode::Vbr,
            qp: Some(24),
            speed_preset: Some(5),
            audio_mode: AudioMode::Target,
            audio_target: Some("easyeffects_sink".into()),
            audio_targets: vec!["easyeffects_sink".into()],
            audio_bitrate_bps: 160_000,
            opus_frame_ms: 20,
            restore_token: Some("tok123".into()),
        };
        let encoded = toml::to_string_pretty(&cfg).unwrap();
        let decoded: HostConfig = toml::from_str(&encoded).unwrap();
        assert_eq!(decoded, cfg);

        let dir = std::env::temp_dir().join(format!("qs_cfg_test_{}", std::process::id()));
        let path = dir.join("config.toml");
        cfg.save_atomic_to(&path).unwrap();
        HostConfig::update_restore_token_at(&path, &mut cfg, Some("tok456".into())).unwrap();
        let reloaded = HostConfig::load_from(&path).unwrap();
        assert_eq!(reloaded.restore_token.as_deref(), Some("tok456"));
        assert_eq!(reloaded.max_width, 2560);

        // Unwritable path must not mutate disk_cfg.restore_token.
        let mut unchanged = reloaded.clone();
        let bad_path = dir.join("as_file");
        std::fs::write(&bad_path, b"block").unwrap();
        let impossible = bad_path.join("config.toml");
        assert!(
            HostConfig::update_restore_token_at(&impossible, &mut unchanged, Some("nope".into()))
                .is_err()
        );
        assert_eq!(unchanged.restore_token.as_deref(), Some("tok456"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_rejects_out_of_range_encoder_and_audio_params() {
        let d = HostConfig::default();
        assert!(d.validate().is_ok());

        for bad_fps in [0, 241, u32::MAX] {
            let mut c = d.clone();
            c.fps = bad_fps;
            assert!(c.validate().is_err(), "fps={bad_fps}");
        }
        for (w, h) in [
            (0, 720),
            (127, 720),
            (1920, 127),
            (8193, 1080),
            (1920, 4353),
        ] {
            let mut c = d.clone();
            c.max_width = w;
            c.max_height = h;
            assert!(c.validate().is_err(), "{w}x{h}");
        }
        {
            let mut c = d.clone();
            c.min_bitrate_kbps = 50;
            assert!(c.validate().is_err());
        }
        {
            let mut c = d.clone();
            c.max_bitrate_kbps = MAX_VIDEO_BITRATE_KBPS + 1;
            assert!(c.validate().is_err());
        }
        {
            let mut c = d.clone();
            c.min_bitrate_kbps = 8000;
            c.max_bitrate_kbps = 4000;
            assert!(c.validate().is_err());
        }
        for bad_abr in [3_999, 650_001, u32::MAX] {
            let mut c = d.clone();
            c.audio_bitrate_bps = bad_abr;
            assert!(c.validate().is_err(), "audio_bitrate={bad_abr}");
        }
        for bad_ms in [0, 15, 25, 100] {
            let mut c = d.clone();
            c.opus_frame_ms = bad_ms;
            assert!(c.validate().is_err(), "opus_frame_ms={bad_ms}");
        }
        {
            let mut c = d.clone();
            c.audio_mode = AudioMode::Target;
            c.audio_target = Some("   ".into());
            assert!(c.validate().is_err());
        }
        // Legacy configs with `exclude_apps` or `single_app` deserialize cleanly to `Prompt`,
        // and omit new bitrate/encoder fields cleanly using defaults.
        let legacy: HostConfig = toml::from_str("audio_mode = \"exclude_apps\"\n").unwrap();
        assert_eq!(legacy.audio_mode, AudioMode::Prompt);
        assert_eq!(legacy.bitrate_mode, BitrateMode::Abr);
        assert_eq!(legacy.rate_control, RateControlMode::Cbr);
        assert!(legacy.encoder_overrides.is_empty());
        assert_eq!(legacy.qp, None);
        assert_eq!(legacy.speed_preset, None);
        let legacy_single: HostConfig = toml::from_str("audio_mode = \"single_app\"\n").unwrap();
        assert_eq!(legacy_single.audio_mode, AudioMode::Prompt);
        let fixed_cfg: HostConfig = toml::from_str("bitrate_mode = \"fixed\"\n").unwrap();
        assert_eq!(fixed_cfg.bitrate_mode, BitrateMode::Fixed);
        let abr_cfg: HostConfig = toml::from_str("bitrate_mode = \"abr\"\n").unwrap();
        assert_eq!(abr_cfg.bitrate_mode, BitrateMode::Abr);
        {
            let mut c = d.clone();
            c.fixed_bitrate_kbps = 50;
            assert!(c.validate().is_err());
        }
        {
            let mut c = d.clone();
            c.qp = Some(256);
            assert!(c.validate().is_err());
        }
    }
}
