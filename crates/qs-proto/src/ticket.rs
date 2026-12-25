use std::fmt;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use iroh_base::EndpointAddr;
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use thiserror::Error;

use crate::{PROTOCOL_VERSION, decode_exact};

pub const TICKET_PREFIX: &str = "qst1_";
pub const MAX_TICKET_CHARS: usize = 2048;

/// Secret 16-byte ephemeral session token with redacted `Debug` output and
/// constant-time verification (intentionally omits `PartialEq`).
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionToken([u8; 16]);

impl SessionToken {
    pub const fn new(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// Compare two session tokens in constant time.
    pub fn verify(&self, candidate: &SessionToken) -> bool {
        bool::from(self.0.ct_eq(&candidate.0))
    }
}

impl fmt::Debug for SessionToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SessionToken([REDACTED])")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionTicket {
    pub version: u8,
    pub addr: EndpointAddr,
    pub session_token: SessionToken,
}

#[derive(Debug, Error)]
pub enum TicketError {
    #[error("missing ticket prefix '{TICKET_PREFIX}'")]
    MissingPrefix,
    #[error("ticket exceeds maximum length ({len} > {MAX_TICKET_CHARS})")]
    TooLong { len: usize },
    #[error("invalid base64url encoding: {0}")]
    Base64(#[from] base64::DecodeError),
    #[error("invalid ticket payload: {0}")]
    Postcard(#[from] postcard::Error),
    #[error("empty ticket payload")]
    EmptyPayload,
    #[error("unsupported ticket version {0} (expected {PROTOCOL_VERSION})")]
    UnsupportedVersion(u8),
}

impl SessionTicket {
    pub fn new(addr: EndpointAddr, session_token: SessionToken) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            addr,
            session_token,
        }
    }

    pub fn try_encode(&self) -> Result<String, TicketError> {
        let raw = postcard::to_allocvec(self)?;
        let mut out = String::with_capacity(TICKET_PREFIX.len() + raw.len() * 4 / 3 + 4);
        out.push_str(TICKET_PREFIX);
        URL_SAFE_NO_PAD.encode_string(raw, &mut out);
        let encoded_len = out.len() - TICKET_PREFIX.len();
        if encoded_len > MAX_TICKET_CHARS {
            return Err(TicketError::TooLong { len: encoded_len });
        }
        Ok(out)
    }

    pub fn encode(&self) -> String {
        self.try_encode()
            .expect("SessionTicket fits within MAX_TICKET_CHARS")
    }

    pub fn decode(input: &str) -> Result<Self, TicketError> {
        let trimmed = input.trim();
        let encoded = trimmed
            .strip_prefix(TICKET_PREFIX)
            .ok_or(TicketError::MissingPrefix)?;
        if encoded.len() > MAX_TICKET_CHARS {
            return Err(TicketError::TooLong { len: encoded.len() });
        }
        let raw = URL_SAFE_NO_PAD.decode(encoded)?;
        let Some(&version) = raw.first() else {
            return Err(TicketError::EmptyPayload);
        };
        if version != PROTOCOL_VERSION {
            return Err(TicketError::UnsupportedVersion(version));
        }
        let ticket: Self = decode_exact(&raw)?;
        if ticket.version != PROTOCOL_VERSION {
            return Err(TicketError::UnsupportedVersion(ticket.version));
        }
        Ok(ticket)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh_base::SecretKey;

    fn sample_addr() -> EndpointAddr {
        let secret = SecretKey::from_bytes(&[7u8; 32]);
        EndpointAddr::new(secret.public())
    }

    #[test]
    fn roundtrip_ticket_and_redacts_debug() {
        let token = SessionToken::new([0xAB; 16]);
        let ticket = SessionTicket::new(sample_addr(), token);
        let dbg = format!("{ticket:?}");
        assert!(dbg.contains("[REDACTED]"));
        assert!(!dbg.contains("171")); // 0xAB decimal
        assert!(!dbg.to_ascii_lowercase().contains("abab"));

        let encoded = ticket.encode();
        assert!(encoded.starts_with(TICKET_PREFIX));
        let decoded = SessionTicket::decode(&format!("  {encoded}\n")).unwrap();
        assert_eq!(decoded.version, ticket.version);
        assert_eq!(decoded.addr, ticket.addr);
        assert!(decoded.session_token.verify(&token));
    }

    #[test]
    fn constant_time_token_verify_rejects_single_bit_flips() {
        let base = SessionToken::new([0x5A; 16]);
        assert!(base.verify(&SessionToken::new([0x5A; 16])));
        for idx in [0usize, 7, 15] {
            let mut flipped = [0x5A; 16];
            flipped[idx] ^= 0x01;
            assert!(!base.verify(&SessionToken::new(flipped)));
        }
    }

    #[test]
    fn rejects_missing_prefix_oversized_empty_and_trailing_bytes() {
        assert!(matches!(
            SessionTicket::decode("bad_prefix"),
            Err(TicketError::MissingPrefix)
        ));
        assert!(matches!(
            SessionTicket::decode(TICKET_PREFIX),
            Err(TicketError::EmptyPayload)
        ));
        let huge = format!("{TICKET_PREFIX}{}", "A".repeat(MAX_TICKET_CHARS + 1));
        assert!(matches!(
            SessionTicket::decode(&huge),
            Err(TicketError::TooLong { .. })
        ));

        let ticket = SessionTicket::new(sample_addr(), SessionToken::new([1u8; 16]));
        let mut raw = postcard::to_allocvec(&ticket).unwrap();
        raw.push(0x99); // trailing garbage
        let encoded = format!("{TICKET_PREFIX}{}", URL_SAFE_NO_PAD.encode(raw));
        assert!(matches!(
            SessionTicket::decode(&encoded),
            Err(TicketError::Postcard(_))
        ));
    }

    #[test]
    fn rejects_wrong_version_before_body_decode() {
        let raw = vec![99u8, 0xFF, 0xFE, 0xFD]; // incompatible v99 layout
        let encoded = format!("{TICKET_PREFIX}{}", URL_SAFE_NO_PAD.encode(raw));
        assert!(matches!(
            SessionTicket::decode(&encoded),
            Err(TicketError::UnsupportedVersion(99))
        ));
    }
}
