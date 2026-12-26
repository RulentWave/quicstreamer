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

#[derive(Serialize, Deserialize)]
struct SessionTicketBody {
    addr: EndpointAddr,
    session_token: SessionToken,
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
        if self.version != PROTOCOL_VERSION {
            return Err(TicketError::UnsupportedVersion(self.version));
        }
        let body = SessionTicketBody {
            addr: self.addr.clone(),
            session_token: self.session_token,
        };
        let mut raw = Vec::with_capacity(64);
        raw.push(self.version);
        raw.extend_from_slice(&postcard::to_allocvec(&body)?);
        let estimated = TICKET_PREFIX
            .len()
            .saturating_add(raw.len().saturating_mul(4) / 3)
            .saturating_add(4);
        let mut out = String::with_capacity(estimated);
        out.push_str(TICKET_PREFIX);
        URL_SAFE_NO_PAD.encode_string(raw, &mut out);
        let encoded_len = out.len().saturating_sub(TICKET_PREFIX.len());
        if encoded_len > MAX_TICKET_CHARS {
            return Err(TicketError::TooLong { len: encoded_len });
        }
        Ok(out)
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
        let Some((&version, body_bytes)) = raw.split_first() else {
            return Err(TicketError::EmptyPayload);
        };
        if version != PROTOCOL_VERSION {
            return Err(TicketError::UnsupportedVersion(version));
        }
        let body: SessionTicketBody = decode_exact(body_bytes)?;
        Ok(Self {
            version,
            addr: body.addr,
            session_token: body.session_token,
        })
    }
}

#[cfg(test)]
mod tests;
