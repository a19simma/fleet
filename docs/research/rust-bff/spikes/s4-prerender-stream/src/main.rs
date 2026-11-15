//! Binary entry point: serves the embedded shell on `--port` (default 3000).
//!
//! No environment variables are read. Flags: `--port <n>` (default 3000),
//! `--heartbeat-ms <n>` (default 30000).
//! The listener binds `0.0.0.0` so a container port mapping reaches it.

use std::{net::SocketAddr, time::Duration};

use s4_prerender_stream::StreamService;

const DEFAULT_HEARTBEAT_MS: u64 = 30_000;
const DEFAULT_PORT: u16 = 3000;
const USAGE: &str = "usage: s4-prerender-stream [--port <n>] [--heartbeat-ms <n>]";

struct Args {
    port: u16,
    heartbeat: Duration,
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut parsed = Args {
        port: DEFAULT_PORT,
        heartbeat: Duration::from_millis(DEFAULT_HEARTBEAT_MS),
    };
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--port" => {
                parsed.port = value()?
                    .parse()
                    .map_err(|_| "--port needs an integer from 0 to 65535".to_owned())?;
            }
            "--heartbeat-ms" => {
                let millis: u64 = value()?
                    .parse()
                    .map_err(|_| "--heartbeat-ms needs an integer".to_owned())?;
                parsed.heartbeat = Duration::from_millis(millis);
            }
            _ => return Err(USAGE.to_owned()),
        }
    }
    Ok(parsed)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = parse(std::env::args().skip(1))?;
    let service = StreamService::new(args.heartbeat)?;
    let listener =
        tokio::net::TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], args.port))).await?;
    axum::serve(listener, s4_prerender_stream::app(service)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Result<Args, String> {
        parse(list.iter().map(|s| (*s).to_owned()))
    }

    #[test]
    fn port_defaults_to_3000() {
        assert_eq!(args(&[]).expect("parse").port, 3000);
    }

    #[test]
    fn port_flag_sets_the_port() {
        assert_eq!(args(&["--port", "8080"]).expect("parse").port, 8080);
    }

    #[test]
    fn port_flag_rejects_bad_values() {
        assert!(args(&["--port", "70000"]).is_err());
        assert!(args(&["--port", "x"]).is_err());
        assert!(args(&["--port"]).is_err());
    }
}
