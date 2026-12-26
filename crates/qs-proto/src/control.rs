use std::io;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::codec::{AudioCodec, AudioConfig, VideoCodec, VideoConfig};
use crate::decode_exact;
use crate::media::SessionEpoch;
use crate::ticket::SessionToken;

pub const MAX_CONTROL_MSG_BYTES: usize = 64 * 1024;
pub const MAX_VIEWER_NAME_CHARS: usize = 64;
pub const MAX_VIEWER_NAME_BYTES: usize = 256;
pub const MAX_CODEC_LIST_LEN: usize = 8;
pub const MAX_REJECT_REASON_BYTES: usize = 256;
pub const MAX_CODEC_STRING_BYTES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ControlValidationError {
    #[error("viewer_name exceeds limits")]
    InvalidViewerName,
    #[error("codec capability list is empty or too long")]
    InvalidCodecList,
    #[error("loss_permille {0} exceeds 1000")]
    InvalidLossPermille(u16),
    #[error("invalid VideoConfig field: {0}")]
    InvalidVideoConfig(&'static str),
    #[error("VideoConfig does not match StreamWelcome::Live header field: {0}")]
    MismatchedVideoConfig(&'static str),
    #[error("invalid AudioConfig field: {0}")]
    InvalidAudioConfig(&'static str),
    #[error("rejection reason exceeds {MAX_REJECT_REASON_BYTES} bytes")]
    ReasonTooLong,
}

pub trait ValidateControl {
    fn validate(&self) -> Result<(), ControlValidationError>;
}

fn validate_video_config(cfg: &VideoConfig) -> Result<(), ControlValidationError> {
    if cfg.width == 0 || cfg.height == 0 {
        return Err(ControlValidationError::InvalidVideoConfig("dimensions"));
    }
    if cfg.fps == 0 {
        return Err(ControlValidationError::InvalidVideoConfig("fps"));
    }
    if cfg.codec_string.is_empty() || cfg.codec_string.len() > MAX_CODEC_STRING_BYTES {
        return Err(ControlValidationError::InvalidVideoConfig("codec_string"));
    }
    Ok(())
}

fn validate_audio_config(cfg: &AudioConfig) -> Result<(), ControlValidationError> {
    if cfg.sample_rate == 0 {
        return Err(ControlValidationError::InvalidAudioConfig("sample_rate"));
    }
    if cfg.channels == 0 {
        return Err(ControlValidationError::InvalidAudioConfig("channels"));
    }
    if cfg.frame_ms == 0 {
        return Err(ControlValidationError::InvalidAudioConfig("frame_ms"));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyframeReason {
    PacketLoss,
    DecoderReset,
    Initial,
    Manual,
}

/// Host streaming state delivered inside [`ServerControl::Welcome`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamWelcome {
    Standby,
    Live {
        session_epoch: SessionEpoch,
        video_codec: VideoCodec,
        video_config: Option<VideoConfig>,
        audio: Option<AudioConfig>,
        audio_muted: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ClientControl {
    Hello {
        session_token: SessionToken,
        viewer_name: Option<String>,
        supported_video: Vec<VideoCodec>,
        supported_audio: Vec<AudioCodec>,
    },
    RequestKeyframe {
        last_good_frame_id: Option<u32>,
        reason: KeyframeReason,
    },
    ReceiverStats {
        rtt_ms: Option<u32>,
        loss_permille: u16,
        jitter_ms: u16,
        recv_kbps: u32,
        dropped_frames: u32,
        decoded_fps: u16,
    },
    Ping {
        nonce: u64,
        client_time_us: u64,
    },
}

impl ValidateControl for ClientControl {
    fn validate(&self) -> Result<(), ControlValidationError> {
        match self {
            Self::Hello {
                viewer_name,
                supported_video,
                supported_audio,
                session_token: _,
            } => {
                if let Some(name) = viewer_name
                    && (name.len() > MAX_VIEWER_NAME_BYTES
                        || name.chars().count() > MAX_VIEWER_NAME_CHARS)
                {
                    return Err(ControlValidationError::InvalidViewerName);
                }
                if supported_video.is_empty() || supported_video.len() > MAX_CODEC_LIST_LEN {
                    return Err(ControlValidationError::InvalidCodecList);
                }
                if supported_audio.len() > MAX_CODEC_LIST_LEN {
                    return Err(ControlValidationError::InvalidCodecList);
                }
                Ok(())
            }
            Self::ReceiverStats { loss_permille, .. } => {
                if *loss_permille > 1000 {
                    return Err(ControlValidationError::InvalidLossPermille(*loss_permille));
                }
                Ok(())
            }
            Self::RequestKeyframe { .. } | Self::Ping { .. } => Ok(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerControl {
    Welcome {
        viewer_id: u32,
        state: StreamWelcome,
        viewer_count: u16,
    },
    Rejected {
        reason: String,
    },
    StreamStarted {
        session_epoch: SessionEpoch,
        video_codec: VideoCodec,
        audio: Option<AudioConfig>,
        audio_muted: bool,
    },
    VideoConfigReady(VideoConfig),
    StreamStandby {
        viewer_count: u16,
    },
    AudioMuteChanged {
        muted: bool,
    },
    Pong {
        nonce: u64,
        client_time_us: u64,
        server_time_us: u64,
    },
    HostStats {
        active_bitrate_kbps: u32,
        viewer_count: u16,
        active_codec: Option<VideoCodec>,
        audio_muted: bool,
    },
}

impl ValidateControl for ServerControl {
    fn validate(&self) -> Result<(), ControlValidationError> {
        match self {
            Self::Welcome {
                state,
                viewer_id: _,
                viewer_count: _,
            } => match state {
                StreamWelcome::Standby => Ok(()),
                StreamWelcome::Live {
                    video_config,
                    audio,
                    session_epoch,
                    video_codec,
                    audio_muted: _,
                } => {
                    if let Some(v) = video_config {
                        validate_video_config(v)?;
                        if v.codec != *video_codec {
                            return Err(ControlValidationError::MismatchedVideoConfig("codec"));
                        }
                        if v.session_epoch != *session_epoch {
                            return Err(ControlValidationError::MismatchedVideoConfig(
                                "session_epoch",
                            ));
                        }
                    }
                    if let Some(a) = audio {
                        validate_audio_config(a)?;
                    }
                    Ok(())
                }
            },
            Self::Rejected { reason } => {
                if reason.len() > MAX_REJECT_REASON_BYTES {
                    return Err(ControlValidationError::ReasonTooLong);
                }
                Ok(())
            }
            Self::StreamStarted {
                audio,
                session_epoch: _,
                video_codec: _,
                audio_muted: _,
            } => {
                if let Some(a) = audio {
                    validate_audio_config(a)?;
                }
                Ok(())
            }
            Self::VideoConfigReady(v) => validate_video_config(v),
            Self::StreamStandby { .. }
            | Self::AudioMuteChanged { .. }
            | Self::Pong { .. }
            | Self::HostStats { .. } => Ok(()),
        }
    }
}

pub async fn write_control_msg<W, T>(writer: &mut W, msg: &T) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload =
        postcard::to_allocvec(msg).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if payload.len() > MAX_CONTROL_MSG_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "control message exceeds maximum size",
        ));
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "control message length overflow",
        )
    })?;
    writer.write_all(&len_u32.to_be_bytes()).await?;
    writer.write_all(&payload).await?;
    writer.flush().await
}

pub async fn read_control_msg<R, T>(reader: &mut R) -> io::Result<T>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned + ValidateControl,
{
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let len = usize::try_from(u32::from_be_bytes(len_buf)).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "control message length overflow",
        )
    })?;
    if len == 0 || len > MAX_CONTROL_MSG_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid control message length: {len}"),
        ));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    let msg: T = decode_exact(&buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    msg.validate()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(msg)
}

#[cfg(test)]
mod tests;
