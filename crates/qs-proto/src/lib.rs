pub mod abr;
pub mod codec;
pub mod control;
pub mod media;
pub mod ticket;

/// ALPN identifier negotiated between QuicStreamer host and receivers over Iroh.
pub const ALPN: &[u8] = b"quicstreamer/1";

/// Protocol version encoded in tickets and validated on connection.
pub const PROTOCOL_VERSION: u8 = 1;

pub use abr::{AbrConfig, AbrConfigError, AbrController, PliThrottler, ViewerNetStats};
pub use codec::{
    AudioCodec, AudioConfig, CodecNegotiator, VideoCodec, VideoConfig, av1_codec_string_from_obu,
    ensure_av1_sequence_header, extract_av1_sequence_header, find_av1_sequence_header,
    h264_codec_string_from_annexb,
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

pub(crate) fn decode_exact<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
) -> Result<T, postcard::Error> {
    let (value, rest) = postcard::take_from_bytes(bytes)?;
    if !rest.is_empty() {
        return Err(postcard::Error::DeserializeUnexpectedEnd);
    }
    Ok(value)
}
