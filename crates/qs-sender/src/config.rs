use std::collections::BTreeMap;
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, anyhow};
use qs_proto::VideoCodec;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const MIN_FPS: u32 = 1;
pub const MAX_FPS: u32 = 240;
pub const MIN_VIDEO_BITRATE_KBPS: u32 = 100;
pub const MAX_VIDEO_BITRATE_KBPS: u32 = 2_048_000;
pub const DEFAULT_VIDEO_BITRATE_KBPS: u32 = 8_000;
pub const MIN_AUDIO_BITRATE_BPS: u32 = 4_000;
pub const MAX_AUDIO_BITRATE_BPS: u32 = 650_000;
pub const MIN_DIM: u32 = 128;
pub const MAX_AV1_WIDTH: u32 = 8192;
pub const MAX_AV1_HEIGHT: u32 = 4352;
pub const MAX_H264_DIM: u32 = 4096;
pub const MAX_QP: u32 = 255;
/// Hard upper bound on config file size read from disk (256 KiB).
pub const MAX_CONFIG_BYTES: u64 = 256 * 1024;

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
    pub const fn try_from_u16(v: u16) -> Result<Self, ConfigValidationError> {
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
    #[error("bitrate_kbps ({0}) must be in {MIN_VIDEO_BITRATE_KBPS}..={MAX_VIDEO_BITRATE_KBPS}")]
    InvalidBitrate(u32),
    #[error("qp ({0}) must be in 0..={MAX_QP}")]
    InvalidQp(u32),
    #[error("audio_bitrate_bps ({0}) must be in {MIN_AUDIO_BITRATE_BPS}..={MAX_AUDIO_BITRATE_BPS}")]
    InvalidAudioBitrate(u32),
    #[error("opus_frame_ms ({0}) must be one of 5, 10, 20, 40, 60")]
    InvalidOpusFrameMs(u16),
    #[error("audio_mode 'target' requires a non-empty audio_target")]
    MissingAudioTarget,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct EncoderProfile {
    pub rate_control: Option<RateControlMode>,
    pub qp: Option<u32>,
    pub speed_preset: Option<u32>,
}

/// Host configuration persisted to TOML. Unknown legacy ABR keys are tolerated
/// on deserialization so upgrading from older configs never fails.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostConfig {
    pub codec: VideoCodec,
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    #[serde(alias = "fixed_bitrate_kbps")]
    pub bitrate_kbps: u32,
    pub encoder_overrides: BTreeMap<String, String>,
    pub encoder_profiles: BTreeMap<String, EncoderProfile>,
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

fn redacted_opt(v: &Option<String>) -> Option<&'static str> {
    v.as_ref().map(|_| "[REDACTED]")
}

impl fmt::Debug for HostConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostConfig")
            .field("codec", &self.codec)
            .field("max_width", &self.max_width)
            .field("max_height", &self.max_height)
            .field("fps", &self.fps)
            .field("bitrate_kbps", &self.bitrate_kbps)
            .field("encoder_overrides", &self.encoder_overrides)
            .field("encoder_profiles", &self.encoder_profiles)
            .field("rate_control", &self.rate_control)
            .field("qp", &self.qp)
            .field("speed_preset", &self.speed_preset)
            .field("audio_mode", &self.audio_mode)
            .field("audio_target", &self.audio_target)
            .field("audio_targets", &self.audio_targets)
            .field("audio_bitrate_bps", &self.audio_bitrate_bps)
            .field("opus_frame_ms", &self.opus_frame_ms)
            .field("restore_token", &redacted_opt(&self.restore_token))
            .finish()
    }
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            codec: VideoCodec::Av1,
            max_width: 1920,
            max_height: 1080,
            fps: 60,
            bitrate_kbps: DEFAULT_VIDEO_BITRATE_KBPS,
            encoder_overrides: BTreeMap::new(),
            encoder_profiles: BTreeMap::new(),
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

#[derive(Clone, PartialEq, Eq)]
pub struct ValidatedHostConfig {
    pub codec: VideoCodec,
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub encoder_overrides: BTreeMap<String, String>,
    pub encoder_profiles: BTreeMap<String, EncoderProfile>,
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

impl fmt::Debug for ValidatedHostConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ValidatedHostConfig")
            .field("codec", &self.codec)
            .field("max_width", &self.max_width)
            .field("max_height", &self.max_height)
            .field("fps", &self.fps)
            .field("bitrate_kbps", &self.bitrate_kbps)
            .field("encoder_overrides", &self.encoder_overrides)
            .field("encoder_profiles", &self.encoder_profiles)
            .field("rate_control", &self.rate_control)
            .field("qp", &self.qp)
            .field("speed_preset", &self.speed_preset)
            .field("audio_mode", &self.audio_mode)
            .field("audio_target", &self.audio_target)
            .field("audio_targets", &self.audio_targets)
            .field("audio_bitrate_bps", &self.audio_bitrate_bps)
            .field("opus_frame_ms", &self.opus_frame_ms)
            .field("restore_token", &redacted_opt(&self.restore_token))
            .finish()
    }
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
        if !(MIN_VIDEO_BITRATE_KBPS..=MAX_VIDEO_BITRATE_KBPS).contains(&self.bitrate_kbps) {
            return Err(ConfigValidationError::InvalidBitrate(self.bitrate_kbps));
        }
        if let Some(qp) = self.qp
            && qp > MAX_QP
        {
            return Err(ConfigValidationError::InvalidQp(qp));
        }
        for profile in self.encoder_profiles.values() {
            if let Some(qp) = profile.qp
                && qp > MAX_QP
            {
                return Err(ConfigValidationError::InvalidQp(qp));
            }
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

        Ok(ValidatedHostConfig {
            codec: self.codec,
            max_width: self.max_width,
            max_height: self.max_height,
            fps: self.fps,
            bitrate_kbps: self.bitrate_kbps,
            encoder_overrides: self.encoder_overrides.clone(),
            encoder_profiles: self.encoder_profiles.clone(),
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

    /// Read and parse a config file bounded to [`MAX_CONFIG_BYTES`].
    pub fn load_from(path: &Path) -> Result<Self> {
        // Pre-check metadata so FIFOs (named pipes) fail closed without blocking in open(2).
        match std::fs::metadata(path) {
            Ok(pre_meta) => {
                if !pre_meta.is_file() {
                    return Err(anyhow!(
                        "config path {} is not a regular file",
                        path.display()
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to stat config {}", path.display()));
            }
        }
        let file = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to open config {}", path.display()));
            }
        };
        let meta = file
            .metadata()
            .with_context(|| format!("failed to stat config {}", path.display()))?;
        if !meta.is_file() {
            return Err(anyhow!(
                "config path {} is not a regular file",
                path.display()
            ));
        }
        let mut buf = Vec::new();
        file.take(MAX_CONFIG_BYTES.saturating_add(1))
            .read_to_end(&mut buf)
            .with_context(|| format!("failed to read config {}", path.display()))?;
        if u64::try_from(buf.len()).unwrap_or(u64::MAX) > MAX_CONFIG_BYTES {
            return Err(anyhow!(
                "config file {} exceeds maximum size ({MAX_CONFIG_BYTES} bytes)",
                path.display()
            ));
        }
        let text = String::from_utf8(buf)
            .with_context(|| format!("config file {} is not valid UTF-8", path.display()))?;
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

    /// Write config atomically with `0o600` permissions on Unix so `restore_token`
    /// is never world-readable.
    pub fn save_atomic_to(&self, path: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self).context("failed to serialize config")?;
        write_secret_atomic(path, text.as_bytes())
    }

    pub fn save(&self) -> Result<()> {
        let Some(path) = Self::config_path() else {
            return Ok(());
        };
        self.save_atomic_to(&path)
    }

    /// Update only `restore_token` on disk without mutating `disk_cfg` when persistence fails.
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

static SECRET_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct OwnedTempFile {
    path: PathBuf,
    persisted: bool,
}

impl Drop for OwnedTempFile {
    fn drop(&mut self) {
        if !self.persisted {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Write secret bytes atomically with `0o600` permissions on Unix using
/// exclusive creation (`create_new(true)` / `O_CREAT | O_EXCL`), preventing
/// symlink following and concurrent temp-file collisions.
pub fn write_secret_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create dir {}", parent.display()))?;
    }
    let base = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("secret");
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();

    let mut opened: Option<(std::fs::File, OwnedTempFile)> = None;
    for _ in 0..32u32 {
        let seq = SECRET_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".{base}.tmp.{pid}.{nanos}.{seq}");
        let tmp_path = path.with_file_name(tmp_name);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&tmp_path) {
            Ok(file) => {
                opened = Some((
                    file,
                    OwnedTempFile {
                        path: tmp_path,
                        persisted: false,
                    },
                ));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to create temp file {}", tmp_path.display()));
            }
        }
    }
    let (mut file, mut guard) = opened
        .ok_or_else(|| anyhow!("failed to allocate unique temp file for {}", path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to chmod temp file {}", guard.path.display()))?;
    }
    file.write_all(bytes)
        .with_context(|| format!("failed to write temp file {}", guard.path.display()))?;
    file.sync_all()
        .with_context(|| format!("failed to sync temp file {}", guard.path.display()))?;
    drop(file);
    std::fs::rename(&guard.path, path)
        .with_context(|| format!("failed to atomically replace {}", path.display()))?;
    guard.persisted = true;
    #[cfg(unix)]
    {
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            Some(_) | None => Path::new("."),
        };
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
