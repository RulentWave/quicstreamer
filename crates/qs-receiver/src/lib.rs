pub mod iroh_client;
pub mod web;

use std::net::SocketAddr;

use anyhow::Result;
use tokio::net::TcpListener;

pub use iroh_client::{ClientEvent, ConnectionCommand, MediaPayload, SessionOptions};
pub use web::{AppState, LocalOriginPolicy, build_router};

/// Bind the local receiver HTTP + WebSocket UI server on loopback only.
pub async fn bind_ui_server(
    port: u16,
    default_name: Option<String>,
    use_relays: bool,
) -> Result<(SocketAddr, TcpListener, axum::Router)> {
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    let addr = listener.local_addr()?;
    let state = AppState {
        default_name,
        use_relays,
        origin_policy: LocalOriginPolicy::new(addr.port()),
    };
    let router = build_router(state);
    Ok((addr, listener, router))
}
