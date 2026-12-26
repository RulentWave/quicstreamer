#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::net::SocketAddr;

use super::*;

/// Representative IPv4 direct socket used across connection-path assertions.
const DIRECT_IPV4: &str = "192.168.1.5:51234";
/// Representative IPv6 direct socket used across connection-path assertions.
const DIRECT_IPV6: &str = "[::1]:4433";
/// Representative relay host URL.
const RELAY_URL: &str = "https://use1-1.relay.n0.iroh.link./";

#[test]
fn connection_path_classifies_direct_relay_custom_and_unknown() {
    let ip4: SocketAddr = DIRECT_IPV4.parse().unwrap();
    let p4 = ConnectionPath::from_transport_addr(&iroh_base::TransportAddr::Ip(ip4));
    assert!(p4.is_direct());
    assert!(!p4.is_relay());
    assert!(!p4.is_degraded());
    assert_eq!(p4.kind(), "direct");
    assert_eq!(p4.label(), "Direct (192.168.1.5:51234)");

    let ip6: SocketAddr = DIRECT_IPV6.parse().unwrap();
    let p6 = ConnectionPath::from_transport_addr(&iroh_base::TransportAddr::Ip(ip6));
    assert!(p6.is_direct());
    assert!(!p6.is_relay());
    assert!(!p6.is_degraded());
    assert_eq!(p6.kind(), "direct");
    assert_eq!(p6.label(), "Direct ([::1]:4433)");

    let relay_cases: &[(&str, &str, &str, bool)] = &[
        (
            RELAY_URL,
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

    let custom =
        iroh_base::TransportAddr::Custom(iroh_base::CustomAddr::from_parts(42, b"test".as_slice()));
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
    let relay = iroh_base::TransportAddr::Relay(RELAY_URL.parse().unwrap());
    let custom =
        iroh_base::TransportAddr::Custom(iroh_base::CustomAddr::from_parts(7, b"abc".as_slice()));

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
        ConnectionPath::Direct(DIRECT_IPV6.into()),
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
