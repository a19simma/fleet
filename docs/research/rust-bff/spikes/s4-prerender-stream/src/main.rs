//! Binary entry point: serves the embedded shell on `PORT` (default 3000).
//!
//! The heartbeat interval comes from `--heartbeat-ms <n>` (default 30000).

use std::{net::SocketAddr, time::Duration};

use s4_prerender_stream::StreamService;

const DEFAULT_HEARTBEAT_MS: u64 = 30_000;

fn heartbeat_from_args(mut args: impl Iterator<Item = String>) -> Result<Duration, String> {
    let mut millis = DEFAULT_HEARTBEAT_MS;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--heartbeat-ms" => {
                let value = args.next().ok_or("--heartbeat-ms needs a value")?;
                millis = value
                    .parse()
                    .map_err(|_| "--heartbeat-ms needs an integer".to_owned())?;
            }
            _ => return Err("usage: s4-prerender-stream [--heartbeat-ms <n>]".to_owned()),
        }
    }
    Ok(Duration::from_millis(millis))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let heartbeat = heartbeat_from_args(std::env::args().skip(1))?;
    let service = StreamService::new(heartbeat)?;
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(3000);
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).await?;
    axum::serve(listener, s4_prerender_stream::app(service)).await?;
    Ok(())
}
