//! Binary entry point: serves the embedded shell on `PORT` (default 3000).
//!
//! Flags: `--heartbeat-ms <n>` (default 30000), `--ws-origin <origin>`
//! (repeatable, default the local `PORT` origins) and `--ws-session <value>`
//! (default `dev-session`, a spike-only placeholder).

use std::{net::SocketAddr, time::Duration};

use s4_prerender_stream::{StreamService, WsPolicy};

const DEFAULT_HEARTBEAT_MS: u64 = 30_000;
const DEFAULT_SESSION: &str = "dev-session";
const USAGE: &str = "usage: s4-prerender-stream [--heartbeat-ms <n>] [--ws-origin <origin>]... [--ws-session <value>]";

struct Args {
    heartbeat: Duration,
    origins: Vec<String>,
    session: String,
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut parsed = Args {
        heartbeat: Duration::from_millis(DEFAULT_HEARTBEAT_MS),
        origins: Vec::new(),
        session: DEFAULT_SESSION.to_owned(),
    };
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--heartbeat-ms" => {
                let millis: u64 = value()?
                    .parse()
                    .map_err(|_| "--heartbeat-ms needs an integer".to_owned())?;
                parsed.heartbeat = Duration::from_millis(millis);
            }
            "--ws-origin" => parsed.origins.push(value()?),
            "--ws-session" => parsed.session = value()?,
            _ => return Err(USAGE.to_owned()),
        }
    }
    Ok(parsed)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = parse(std::env::args().skip(1))?;
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(3000);
    if args.origins.is_empty() {
        args.origins = vec![
            format!("http://127.0.0.1:{port}"),
            format!("http://localhost:{port}"),
        ];
    }
    let service = StreamService::new(args.heartbeat)?;
    let policy = WsPolicy::new(args.origins, args.session)?;
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).await?;
    axum::serve(listener, s4_prerender_stream::app(service, policy)).await?;
    Ok(())
}
