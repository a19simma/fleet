//! Binary entry point: serves the embedded shell and the Connect stream.
//!
//! No environment variables are read. Flags: `--port <n>` (default 3000),
//! `--origin <url>`, `--grpc-url <url>` and `--web-url <url>`, all three
//! required absolute http or https URLs. The stream heartbeat default is
//! [`HEARTBEAT_MS`]. The listener binds `0.0.0.0` so a container port
//! mapping reaches it.

mod config;

use std::{net::SocketAddr, time::Duration};

use s4_prerender_stream::{HEARTBEAT_MS, StreamService};

use crate::config::Config;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = Config::parse(std::env::args().skip(1))?;
    let service = StreamService::new(Duration::from_millis(HEARTBEAT_MS))?;
    let listener =
        tokio::net::TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], config.port()))).await?;
    axum::serve(listener, s4_prerender_stream::app(service)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_is_30_s_and_under_the_gateway_idle_cut() {
        assert_eq!(HEARTBEAT_MS, 30_000);
        assert!(Duration::from_millis(HEARTBEAT_MS) < Duration::from_secs(300));
    }
}
