use std::io;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::codec::{AudioCodec, AudioConfig, VideoCodec, VideoConfig};
use crate::decode_exact;
use crate::ticket::SessionToken;

pub const MAX_CONTROL_MSG_BYTES: usize = 64 * 1024;
pub const MAX_VIEWER_NAME_CHARS: usize = 64;
pub const MAX_VIEWER_NAME_BYTES: usize = 256;
pub const MAX_CODEC_LIST_LEN: usize = 8;
pub const MAX_REJECT_REASON_BYTES: usize = 256;
pub const MAX_CODEC_STRING_BYTES: usize = 64;

#[derive(Debug, Error)]
pub enum ControlValidationError {
    #[error("viewer_name exceeds limits")]
    InvalidViewerName,
    #[error("codec capability list is empty or too long")]
    InvalidCodecList,
    #[error("loss_permille {0} exceeds 1000")]
    InvalidLossPermille(u16),
    #[error("invalid VideoConfig field: {0}")]
    InvalidVideoConfig(&'static str),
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
                ..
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
        active_video: Option<VideoConfig>,
        active_audio: Option<AudioConfig>,
        viewer_count: u16,
    },
    Rejected {
        reason: String,
    },
    VideoConfigChanged(VideoConfig),
    AudioConfigChanged(Option<AudioConfig>),
    Pong {
        nonce: u64,
        client_time_us: u64,
        server_time_us: u64,
    },
    HostStats {
        active_bitrate_kbps: u32,
        viewer_count: u16,
        active_codec: VideoCodec,
    },
}

impl ValidateControl for ServerControl {
    fn validate(&self) -> Result<(), ControlValidationError> {
        match self {
            Self::Welcome {
                active_video,
                active_audio,
                ..
            } => {
                if let Some(v) = active_video {
                    validate_video_config(v)?;
                }
                if let Some(a) = active_audio {
                    validate_audio_config(a)?;
                }
                Ok(())
            }
            Self::Rejected { reason } => {
                if reason.len() > MAX_REJECT_REASON_BYTES {
                    return Err(ControlValidationError::ReasonTooLong);
                }
                Ok(())
            }
            Self::VideoConfigChanged(v) => validate_video_config(v),
            Self::AudioConfigChanged(Some(a)) => validate_audio_config(a),
            Self::AudioConfigChanged(None) | Self::Pong { .. } | Self::HostStats { .. } => Ok(()),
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
    let len = (payload.len() as u32).to_be_bytes();
    writer.write_all(&len).await?;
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
    let len = u32::from_be_bytes(len_buf) as usize;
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
mod tests {
    use super::*;

    #[tokio::test]
    async fn control_msg_roundtrip() {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let msg = ClientControl::Hello {
            session_token: SessionToken::new([9u8; 16]),
            viewer_name: Some("Alice".into()),
            supported_video: vec![VideoCodec::Av1, VideoCodec::H264],
            supported_audio: vec![AudioCodec::Opus],
        };
        write_control_msg(&mut client, &msg).await.unwrap();
        let got: ClientControl = read_control_msg(&mut server).await.unwrap();
        match got {
            ClientControl::Hello {
                session_token,
                viewer_name,
                supported_video,
                supported_audio,
            } => {
                assert!(session_token.verify(&SessionToken::new([9u8; 16])));
                assert_eq!(viewer_name.as_deref(), Some("Alice"));
                assert_eq!(supported_video, vec![VideoCodec::Av1, VideoCodec::H264]);
                assert_eq!(supported_audio, vec![AudioCodec::Opus]);
            }
            _ => panic!("unexpected variant"),
        }
    }

    #[tokio::test]
    async fn rejects_oversized_zero_trailing_and_invalid_control_msgs() {
        // Zero length
        let (mut c, mut s) = tokio::io::duplex(64);
        c.write_all(&0u32.to_be_bytes()).await.unwrap();
        assert_eq!(
            read_control_msg::<_, ServerControl>(&mut s)
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );

        // Oversized length
        let (mut c, mut s) = tokio::io::duplex(64);
        c.write_all(&((MAX_CONTROL_MSG_BYTES as u32) + 1).to_be_bytes())
            .await
            .unwrap();
        assert_eq!(
            read_control_msg::<_, ServerControl>(&mut s)
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );

        // Trailing garbage byte
        let (mut c, mut s) = tokio::io::duplex(128);
        let mut raw = postcard::to_allocvec(&ClientControl::Ping {
            nonce: 1,
            client_time_us: 2,
        })
        .unwrap();
        raw.push(0xAA);
        c.write_all(&(raw.len() as u32).to_be_bytes())
            .await
            .unwrap();
        c.write_all(&raw).await.unwrap();
        assert_eq!(
            read_control_msg::<_, ClientControl>(&mut s)
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );

        // Invalid semantic bounds
        let bad_stats = ClientControl::ReceiverStats {
            rtt_ms: Some(10),
            loss_permille: 1001,
            jitter_ms: 0,
            recv_kbps: 0,
            dropped_frames: 0,
            decoded_fps: 0,
        };
        assert!(bad_stats.validate().is_err());

        let bad_hello = ClientControl::Hello {
            session_token: SessionToken::new([1u8; 16]),
            viewer_name: Some("x".repeat(MAX_VIEWER_NAME_CHARS + 1)),
            supported_video: vec![VideoCodec::Av1],
            supported_audio: vec![],
        };
        assert!(bad_hello.validate().is_err());

        let empty_video_hello = ClientControl::Hello {
            session_token: SessionToken::new([1u8; 16]),
            viewer_name: None,
            supported_video: vec![],
            supported_audio: vec![],
        };
        assert!(empty_video_hello.validate().is_err());

        let bad_vcfg = ServerControl::VideoConfigChanged(VideoConfig {
            codec: VideoCodec::Av1,
            width: 0,
            height: 720,
            fps: 60,
            codec_string: "av01.0.08M.08".into(),
        });
        assert!(bad_vcfg.validate().is_err());
    }
}
