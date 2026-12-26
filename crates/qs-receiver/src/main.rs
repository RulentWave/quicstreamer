#![forbid(unsafe_code)]

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;
use qs_proto::SessionTicket;

#[derive(Debug, Parser)]
#[command(
    name = "quicstreamer-rx",
    about = "QuicStreamer low-latency P2P receiver"
)]
struct Cli {
    /// Ephemeral session ticket printed by the host (qst1_...)
    ticket: Option<String>,

    /// Localhost port for the WebCodecs player UI (0 = pick a free port)
    #[arg(long, default_value_t = 0)]
    port: u16,

    /// Do not automatically open the default browser
    #[arg(long)]
    no_open: bool,

    /// Display name sent to the host on connect (max 64 chars)
    #[arg(long)]
    name: Option<String>,

    /// Disable Iroh relay servers (direct/local loopback QA only)
    #[arg(long)]
    no_relays: bool,

    /// Append debug logs to a file (uses RUST_LOG if set; keeps terminal at info)
    #[arg(long)]
    log_file: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    qs_receiver::logging::init_receiver_logging(cli.log_file.as_deref())?;
    tracing::debug!(
        port = cli.port,
        no_open = cli.no_open,
        no_relays = cli.no_relays,
        "Receiver logging initialized"
    );
    let name = qs_receiver::iroh_client::validate_viewer_name(cli.name.as_deref())
        .map_err(anyhow::Error::msg)?;
    let validated_ticket = match cli.ticket.as_deref() {
        Some(t) if !t.trim().is_empty() => {
            let trimmed = t.trim();
            let parsed = SessionTicket::decode(trimmed)
                .context("invalid session ticket passed on command line")?;
            Some(
                parsed
                    .try_encode()
                    .context("failed to re-encode validated session ticket")?,
            )
        }
        Some(_) | None => None,
    };

    let (addr, listener, router) =
        qs_receiver::bind_ui_server(cli.port, name, !cli.no_relays).await?;

    let url = match validated_ticket {
        Some(encoded) => format!("http://{addr}/#ticket={encoded}"),
        None => format!("http://{addr}/"),
    };

    println!("QuicStreamer receiver UI listening at: {url}");
    if !cli.no_open
        && let Err(err) = webbrowser::open(&url)
    {
        tracing::warn!("Could not open browser automatically: {err}");
        println!("Open the URL above manually in your browser (Chrome, Edge, Safari, or Firefox).");
    }

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    Ok(())
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("Shutting down receiver...");
}

#[cfg(test)]
mod main_tests;
