//! Binary entry point: serves the embedded shell and the Connect log stream.
//!
//! No environment variables are read. Flags: `--port <n>` (default 3000),
//! `--origin <url>`, `--grpc-url <url>` and `--web-url <url>`, all three
//! required absolute URLs: `--origin` http or https, `--grpc-url` and
//! `--web-url` plain http with no path. HSTS is sent only
//! under an https `--origin`. The log stream runs under
//! [`LogLimits::default`], with a heartbeat every [`HEARTBEAT_MS`]. One lazily connecting upstream channel to `--grpc-url`
//! is built at startup and shared by every handler. Paths of the
//! fleet-server web router are proxied to `--web-url`. The listener binds
//! `0.0.0.0` so a container port mapping reaches it and speaks HTTP/1.1 and
//! h2c prior knowledge through [`s4_prerender_stream::serve`].

#[expect(clippy::redundant_pub_crate, reason = "unreachable_pub conflicts")]
mod config;

use std::{net::SocketAddr, process::ExitCode};

#[cfg(doc)]
use s4_prerender_stream::HEARTBEAT_MS;
use s4_prerender_stream::{LogLimits, Upstream, WebProxy};

use crate::config::Config;

/// Parses the flags, mapping a refusal to its Display text.
fn load(args: impl Iterator<Item = String>) -> Result<Config, String> {
    Config::parse(args).map_err(|error| error.to_string())
}

#[tokio::main]
async fn main() -> ExitCode {
    let config = match load(std::env::args().skip(1)) {
        Ok(config) => config,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
    match serve(config).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

async fn serve(config: Config) -> Result<(), Box<dyn std::error::Error>> {
    let upstream = Upstream::lazy(config.grpc_url().as_str())?;
    let proxy = WebProxy::new(config.origin(), config.web_url())?;
    let listener =
        tokio::net::TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], config.port()))).await?;
    let app = s4_prerender_stream::app(LogLimits::default(), upstream, proxy);
    s4_prerender_stream::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Method, Request, StatusCode, header},
    };
    use std::time::Duration;
    use tower::ServiceExt;

    type BoxError = Box<dyn std::error::Error>;

    #[test]
    fn refusal_is_the_display_text() {
        assert_eq!(
            load(std::iter::empty()).err().as_deref(),
            Some("--origin is required")
        );
    }

    #[test]
    fn unknown_flag_refusal_is_the_usage_line() {
        let got = load(["--bogus".to_owned()].into_iter()).err();
        assert_eq!(got, Some(config::ConfigError::Usage.to_string()));
    }

    async fn post_with_origin(config: &Config, origin: &str) -> Result<StatusCode, BoxError> {
        let app = s4_prerender_stream::app(
            LogLimits::default(),
            Upstream::lazy(config.grpc_url().as_str())?,
            WebProxy::new(config.origin(), config.web_url())?,
        );
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/nope")
            .header(header::ORIGIN, origin)
            .header(header::CONTENT_TYPE, s4_prerender_stream::JSON_CONTENT_TYPE)
            .header(s4_prerender_stream::CSRF_TOKEN_HEADER, "tok")
            .body(Body::empty())?;
        let res = tokio::time::timeout(Duration::from_secs(10), app.oneshot(req)).await??;
        Ok(res.status())
    }

    #[tokio::test]
    async fn parsed_origin_is_what_the_csrf_guard_compares() -> Result<(), BoxError> {
        let args = [
            "--origin",
            "https://FLEET.Example:443",
            "--grpc-url",
            "http://127.0.0.1:1",
            "--web-url",
            "http://127.0.0.1:1",
        ]
        .map(str::to_owned);
        let config = load(args.into_iter())?;
        assert_eq!(config.origin().as_str(), "https://fleet.example/");
        assert_eq!(
            post_with_origin(&config, "https://fleet.example").await?,
            StatusCode::METHOD_NOT_ALLOWED
        );
        for refused in [
            "https://fleet.example/",
            "https://FLEET.Example:443",
            "https://fleet.example:443",
        ] {
            assert_eq!(
                post_with_origin(&config, refused).await?,
                StatusCode::FORBIDDEN,
                "{refused}"
            );
        }
        Ok(())
    }

    #[test]
    fn default_heartbeat_is_under_the_gateway_idle_cut() {
        let heartbeat = LogLimits::default().heartbeat();
        assert_eq!(
            heartbeat,
            Duration::from_millis(s4_prerender_stream::HEARTBEAT_MS)
        );
        assert!(heartbeat * 10 <= Duration::from_secs(300));
    }
}
