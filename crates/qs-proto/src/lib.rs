#![forbid(unsafe_code)]

pub mod codec;
pub mod control;
pub mod media;
pub mod pli;
pub mod ticket;

/// ALPN identifier negotiated between QuicStreamer host and receivers over Iroh.
pub const ALPN: &[u8] = b"quicstreamer/2";

/// Protocol version encoded in tickets and validated on connection.
pub const PROTOCOL_VERSION: u8 = 2;

pub use codec::{
    AudioCodec, AudioConfig, IncompatibleCodecError, VideoCodec, VideoConfig,
    av1_codec_string_from_obu, check_viewer_codec_compatibility, ensure_av1_sequence_header,
    extract_av1_sequence_header, find_av1_sequence_header, h264_codec_string_from_annexb,
    h265_codec_string_from_annexb,
};
pub use control::{
    ClientControl, ControlValidationError, KeyframeReason, MAX_CONTROL_MSG_BYTES, ServerControl,
    StreamWelcome, ValidateControl, read_control_msg, write_control_msg,
};
pub use media::{
    DropReason, EpochOrder, EpochUpdate, FLAG_KEYFRAME, GateDecision, MAX_AUDIO_FRAME_BYTES,
    MAX_VIDEO_FRAME_BYTES, MEDIA_FRAME_HEADER_LEN, MEDIA_MAGIC, MediaError, MediaFrame,
    MediaFrameHeader, MediaIoError, MediaKind, MediaStatsWindow, SessionEpoch,
    UNI_STREAM_PREFACE_LEN, VideoSessionGate, decode_uni_stream_preface, encode_uni_stream_preface,
    read_media_frame, write_media_frame,
};
pub use pli::PliThrottler;
pub use ticket::{MAX_TICKET_CHARS, SessionTicket, SessionToken, TicketError};

/// Classified Iroh QUIC path currently used for a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionPath {
    Direct(String),
    Relay(String),
    Custom(String),
    Unknown,
}

/// Exhaustive counts of connected viewers grouped by [`ConnectionPath`] variant.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PathCounts {
    pub direct: usize,
    pub relay: usize,
    pub custom: usize,
    pub unknown: usize,
}

impl PathCounts {
    pub fn from_paths<'a>(paths: impl IntoIterator<Item = &'a ConnectionPath>) -> Self {
        let mut counts = Self::default();
        for path in paths {
            match path {
                ConnectionPath::Direct(_) => counts.direct = counts.direct.saturating_add(1),
                ConnectionPath::Relay(_) => counts.relay = counts.relay.saturating_add(1),
                ConnectionPath::Custom(_) => counts.custom = counts.custom.saturating_add(1),
                ConnectionPath::Unknown => counts.unknown = counts.unknown.saturating_add(1),
            }
        }
        counts
    }

    pub const fn total(&self) -> usize {
        self.direct
            .saturating_add(self.relay)
            .saturating_add(self.custom)
            .saturating_add(self.unknown)
    }

    pub fn summary(&self) -> String {
        let mut parts = vec![
            format!("direct: {}", self.direct),
            format!("relay: {}", self.relay),
        ];
        if self.custom > 0 {
            parts.push(format!("custom: {}", self.custom));
        }
        if self.unknown > 0 {
            parts.push(format!("unknown: {}", self.unknown));
        }
        parts.join(", ")
    }
}

fn format_relay_host(url: &iroh_base::RelayUrl) -> Option<String> {
    let raw_host = url.host_str()?;
    let host = if raw_host.starts_with('[') {
        raw_host
    } else {
        let stripped = raw_host.strip_suffix('.').unwrap_or(raw_host);
        if stripped.is_empty() || stripped.ends_with('.') {
            return None;
        }
        stripped
    };
    match url.port() {
        Some(port) => Some(format!("{host}:{port}")),
        None => Some(host.to_owned()),
    }
}

impl ConnectionPath {
    pub fn from_transport_addr(addr: &iroh_base::TransportAddr) -> Self {
        match addr {
            iroh_base::TransportAddr::Ip(sock) => Self::Direct(sock.to_string()),
            iroh_base::TransportAddr::Relay(url) => {
                format_relay_host(url).map_or(Self::Unknown, Self::Relay)
            }
            iroh_base::TransportAddr::Custom(c) => Self::Custom(c.to_string()),
            // `iroh_base::TransportAddr` is an external `#[non_exhaustive]` enum.
            #[allow(clippy::wildcard_enum_match_arm)]
            _ => Self::Unknown,
        }
    }

    /// Select the active path strictly from entries marked `is_selected == true`
    /// (picking the first selected entry if more than one is marked selected).
    /// Returns [`ConnectionPath::Unknown`] when no path is currently selected so
    /// unvalidated candidate paths are never reported as active.
    pub fn select_from<A: std::borrow::Borrow<iroh_base::TransportAddr>>(
        paths: impl IntoIterator<Item = (bool, A)>,
    ) -> Self {
        paths
            .into_iter()
            .find_map(|(is_selected, addr)| {
                is_selected.then(|| Self::from_transport_addr(addr.borrow()))
            })
            .unwrap_or(Self::Unknown)
    }

    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Direct(_) => "direct",
            Self::Relay(_) => "relay",
            Self::Custom(_) => "custom",
            Self::Unknown => "unknown",
        }
    }

    pub const fn is_direct(&self) -> bool {
        matches!(self, Self::Direct(_))
    }

    pub const fn is_relay(&self) -> bool {
        matches!(self, Self::Relay(_))
    }

    pub const fn is_degraded(&self) -> bool {
        matches!(self, Self::Relay(_) | Self::Unknown)
    }

    pub fn label(&self) -> String {
        match self {
            Self::Direct(addr) => format!("Direct ({addr})"),
            Self::Relay(host) => format!("Relay ({host})"),
            Self::Custom(addr) => format!("Custom ({addr})"),
            Self::Unknown => "Unknown".to_string(),
        }
    }
}

pub(crate) fn decode_exact<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
) -> Result<T, postcard::Error> {
    let (value, rest) = postcard::take_from_bytes(bytes)?;
    if !rest.is_empty() {
        return Err(postcard::Error::DeserializeUnexpectedEnd);
    }
    Ok(value)
}

#[cfg(test)]
mod tests;
