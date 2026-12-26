#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use iroh_base::SecretKey;
use proptest::prelude::*;

use super::*;

/// Placeholder secret key bytes used to construct deterministic test `EndpointAddr`s.
const SAMPLE_KEY_BYTES: [u8; 32] = [7u8; 32];
/// Placeholder token byte pattern used for redaction and roundtrip assertions.
const SAMPLE_TOKEN_BYTE: u8 = 0xAB;

fn sample_addr() -> EndpointAddr {
    let secret = SecretKey::from_bytes(&SAMPLE_KEY_BYTES);
    EndpointAddr::new(secret.public())
}

#[test]
fn roundtrip_ticket_and_redacts_debug() {
    let token = SessionToken::new([SAMPLE_TOKEN_BYTE; 16]);
    let ticket = SessionTicket::new(sample_addr(), token);
    let dbg = format!("{ticket:?}");
    assert!(dbg.contains("[REDACTED]"));
    assert!(!dbg.contains("171"));
    assert!(!dbg.to_ascii_lowercase().contains("abab"));

    let encoded = ticket.try_encode().unwrap();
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
    for idx in 0usize..16 {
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
    raw.push(0x99);
    let encoded = format!("{TICKET_PREFIX}{}", URL_SAFE_NO_PAD.encode(raw));
    assert!(matches!(
        SessionTicket::decode(&encoded),
        Err(TicketError::Postcard(_))
    ));
}

#[test]
fn rejects_wrong_version_before_body_decode() {
    for bad_ver in [1u8, 3u8, 99u8] {
        let raw = vec![bad_ver, 0xFF, 0xFE, 0xFD];
        let encoded = format!("{TICKET_PREFIX}{}", URL_SAFE_NO_PAD.encode(raw));
        assert!(matches!(
            SessionTicket::decode(&encoded),
            Err(TicketError::UnsupportedVersion(v)) if v == bad_ver
        ));

        let mut bad_ticket = SessionTicket::new(sample_addr(), SessionToken::new([1u8; 16]));
        bad_ticket.version = bad_ver;
        assert!(matches!(
            bad_ticket.try_encode(),
            Err(TicketError::UnsupportedVersion(v)) if v == bad_ver
        ));
    }

    // Exact MAX_TICKET_CHARS encoded payload passes length guard (may fail payload decode).
    let exact_len = format!("{TICKET_PREFIX}{}", "A".repeat(MAX_TICKET_CHARS));
    assert!(!matches!(
        SessionTicket::decode(&exact_len),
        Err(TicketError::TooLong { .. })
    ));
}

proptest! {
    #[test]
    fn ticket_decode_never_panics_on_arbitrary_input(s in "\\PC{0,128}") {
        let _ = SessionTicket::decode(&s);
    }

    #[test]
    fn token_verify_iff_equal_bytes(a in any::<[u8; 16]>(), b in any::<[u8; 16]>()) {
        let ta = SessionToken::new(a);
        let tb = SessionToken::new(b);
        prop_assert_eq!(ta.verify(&tb), a == b);
    }
}
