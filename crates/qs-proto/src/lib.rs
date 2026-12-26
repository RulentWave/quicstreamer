pub mod abr;
pub mod codec;
pub mod control;
pub mod media;
pub mod ticket;

/// ALPN identifier negotiated between QuicStreamer host and receivers over Iroh.
pub const ALPN: &[u8] = b"quicstreamer/1";

/// Protocol version encoded in tickets and validated on connection.
pub const PROTOCOL_VERSION: u8 = 1;

pub use abr::{
    AbrConfig, AbrConfigError, AbrController, BitrateMode, PliThrottler, ViewerNetStats,
};
pub use codec::{
    AudioCodec, AudioConfig, CodecAvailability, CodecNegotiator, VideoCodec, VideoConfig,
    av1_codec_string_from_obu, codec_availability, ensure_av1_sequence_header,
    extract_av1_sequence_header, find_av1_sequence_header, h264_codec_string_from_annexb,
    h265_codec_string_from_annexb,
};
pub use control::{
    ClientControl, ControlValidationError, KeyframeReason, MAX_CONTROL_MSG_BYTES, ServerControl,
    ValidateControl, read_control_msg, write_control_msg,
};
pub use media::{
    CompleteFrame, FLAG_KEYFRAME, FragmentError, FrameReassembler, FrameSeq, MAX_AUDIO_FRAGS,
    MAX_PARTIAL_FRAME_BYTES, MAX_TOTAL_INFLIGHT_BYTES, MAX_VIDEO_FRAGS, MEDIA_HEADER_LEN,
    MEDIA_MAGIC, MediaError, MediaHeader, MediaKind, MediaStatsWindow, ReassembleOutcome,
    fragment_frame,
};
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
                ConnectionPath::Direct(_) => counts.direct += 1,
                ConnectionPath::Relay(_) => counts.relay += 1,
                ConnectionPath::Custom(_) => counts.custom += 1,
                ConnectionPath::Unknown => counts.unknown += 1,
            }
        }
        counts
    }

    pub const fn total(&self) -> usize {
        self.direct + self.relay + self.custom + self.unknown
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
mod tests {
    use super::*;
    use std::net::SocketAddr;

    #[test]
    fn connection_path_classifies_direct_and_relay_addrs() {
        let ip4: SocketAddr = "192.168.1.5:51234".parse().unwrap();
        let p4 = ConnectionPath::from_transport_addr(&iroh_base::TransportAddr::Ip(ip4));
        assert!(p4.is_direct());
        assert!(!p4.is_relay());
        assert!(!p4.is_degraded());
        assert_eq!(p4.kind(), "direct");
        assert_eq!(p4.label(), "Direct (192.168.1.5:51234)");

        let ip6: SocketAddr = "[::1]:4433".parse().unwrap();
        let p6 = ConnectionPath::from_transport_addr(&iroh_base::TransportAddr::Ip(ip6));
        assert!(p6.is_direct());
        assert!(!p6.is_relay());
        assert!(!p6.is_degraded());
        assert_eq!(p6.kind(), "direct");
        assert_eq!(p6.label(), "Direct ([::1]:4433)");

        let relay_cases: &[(&str, &str, &str, bool)] = &[
            (
                "https://use1-1.relay.n0.iroh.link./",
                "relay",
                "Relay (use1-1.relay.n0.iroh.link)",
                true,
            ),
            (
                "https://user:secret@relay.example.com./path?q=1#frag",
                "relay",
                "Relay (relay.example.com)",
                true,
            ),
            (
                "https://relay.example.com.:8443/relay",
                "relay",
                "Relay (relay.example.com:8443)",
                true,
            ),
            (
                "https://relay.example.com:443/",
                "relay",
                "Relay (relay.example.com)",
                true,
            ),
            (
                "https://[::1]:8443/?foo=bar",
                "relay",
                "Relay ([::1]:8443)",
                true,
            ),
            (
                "https://bad..example./",
                "relay",
                "Relay (bad..example)",
                true,
            ),
            ("https://bad.../", "unknown", "Unknown", true),
        ];
        for &(raw, expected_kind, expected_label, expected_degraded) in relay_cases {
            let url: iroh_base::RelayUrl = raw.parse().unwrap();
            let got = ConnectionPath::from_transport_addr(&iroh_base::TransportAddr::Relay(url));
            assert_eq!(got.kind(), expected_kind, "raw={raw}");
            assert_eq!(got.label(), expected_label, "raw={raw}");
            assert_eq!(got.is_degraded(), expected_degraded, "raw={raw}");
        }

        let custom = iroh_base::TransportAddr::Custom(iroh_base::CustomAddr::from_parts(
            42,
            b"test".as_slice(),
        ));
        let pc = ConnectionPath::from_transport_addr(&custom);
        assert_eq!(pc.kind(), "custom");
        assert!(!pc.is_direct());
        assert!(!pc.is_relay());
        assert!(!pc.is_degraded());
        assert!(pc.label().starts_with("Custom ("));

        assert_eq!(ConnectionPath::Unknown.kind(), "unknown");
        assert!(ConnectionPath::Unknown.is_degraded());
        assert_eq!(ConnectionPath::Unknown.label(), "Unknown");
    }

    #[test]
    fn connection_path_select_from_matrix_never_guesses_unselected_paths() {
        let ip = iroh_base::TransportAddr::Ip("127.0.0.1:4433".parse().unwrap());
        let relay =
            iroh_base::TransportAddr::Relay("https://use1-1.relay.n0.iroh.link./".parse().unwrap());
        let custom = iroh_base::TransportAddr::Custom(iroh_base::CustomAddr::from_parts(
            7,
            b"abc".as_slice(),
        ));

        assert_eq!(
            ConnectionPath::select_from([] as [(bool, &iroh_base::TransportAddr); 0]),
            ConnectionPath::Unknown
        );
        assert_eq!(
            ConnectionPath::select_from([(false, &ip)]),
            ConnectionPath::Unknown
        );
        assert_eq!(
            ConnectionPath::select_from([(false, &relay)]),
            ConnectionPath::Unknown
        );
        assert_eq!(
            ConnectionPath::select_from([(false, &relay), (false, &ip)]),
            ConnectionPath::Unknown
        );
        assert_eq!(
            ConnectionPath::select_from([(true, &relay), (false, &ip)]),
            ConnectionPath::Relay("use1-1.relay.n0.iroh.link".into())
        );
        assert_eq!(
            ConnectionPath::select_from([(false, &relay), (true, &ip)]),
            ConnectionPath::Direct("127.0.0.1:4433".into())
        );
        assert_eq!(
            ConnectionPath::select_from([(false, &ip), (true, &custom)]),
            ConnectionPath::from_transport_addr(&custom)
        );
        // When multiple entries are marked selected, pick the first selected entry.
        assert_eq!(
            ConnectionPath::select_from([(true, &relay), (true, &ip)]),
            ConnectionPath::Relay("use1-1.relay.n0.iroh.link".into())
        );
    }

    #[test]
    fn path_counts_tallies_all_variants_and_formats_summary() {
        let paths = [
            ConnectionPath::Direct("127.0.0.1:4433".into()),
            ConnectionPath::Relay("use1-1.relay.n0.iroh.link".into()),
            ConnectionPath::Custom("id:42".into()),
            ConnectionPath::Unknown,
            ConnectionPath::Direct("[::1]:4433".into()),
        ];
        let counts = PathCounts::from_paths(&paths);
        assert_eq!(counts.direct, 2);
        assert_eq!(counts.relay, 1);
        assert_eq!(counts.custom, 1);
        assert_eq!(counts.unknown, 1);
        assert_eq!(counts.total(), paths.len());
        assert_eq!(
            counts.summary(),
            "direct: 2, relay: 1, custom: 1, unknown: 1"
        );

        let basic = PathCounts::from_paths(&paths[..2]);
        assert_eq!(basic.summary(), "direct: 1, relay: 1");
    }
}
