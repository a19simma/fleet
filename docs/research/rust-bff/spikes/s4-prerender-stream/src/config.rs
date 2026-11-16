//! Command-line configuration, validated once into [`Config`].

use std::{fmt, path::PathBuf};

use url::Url;

const DEFAULT_PORT: u16 = 3000;
const PORT: &str = "--port";
const ORIGIN: &str = "--origin";
const GRPC_URL: &str = "--grpc-url";
const WEB_URL: &str = "--web-url";
pub(crate) const CLIENT_TOKEN_FILE: &str = "--client-token-file";

/// Usage line printed for an unknown flag.
pub(crate) const USAGE: &str = "usage: s4-prerender-stream [--port <n>] --origin <url> --grpc-url <url> --web-url <url> --client-token-file <path>";

/// Validated server configuration. Built only by [`Config::parse`].
#[derive(Debug)]
pub(crate) struct Config {
    port: u16,
    origin: Url,
    grpc_url: Url,
    web_url: Url,
    client_token_file: PathBuf,
}

/// Why the flags were refused. Messages never repeat a flag value.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ConfigError {
    Usage,
    MissingValue(&'static str),
    Duplicate(&'static str),
    Required(&'static str),
    BadPort,
    NotAbsolute(&'static str),
    NotHttp(&'static str),
    Userinfo(&'static str),
    QueryOrFragment(&'static str),
    OriginPath,
    NotPlainHttp(&'static str),
    UpstreamPath(&'static str),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage => f.write_str(USAGE),
            Self::MissingValue(flag) => write!(f, "{flag} needs a value"),
            Self::Duplicate(flag) => write!(f, "{flag} given more than once"),
            Self::Required(flag) => write!(f, "{flag} is required"),
            Self::BadPort => write!(f, "{PORT} needs an integer from 0 to 65535"),
            Self::NotAbsolute(flag) => write!(f, "{flag} needs an absolute URL"),
            Self::NotHttp(flag) => write!(f, "{flag} needs an http or https URL"),
            Self::Userinfo(flag) => write!(f, "{flag} must not carry userinfo"),
            Self::QueryOrFragment(flag) => write!(f, "{flag} must not carry a query or fragment"),
            Self::OriginPath => write!(f, "{ORIGIN} must be a bare origin with no path"),
            Self::NotPlainHttp(flag) => write!(f, "{flag} needs an http URL"),
            Self::UpstreamPath(flag) => write!(f, "{flag} must have no path"),
        }
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    /// Parses flags (program name already skipped). Every flag but `--port` is required.
    ///
    /// A relative `--client-token-file` is made absolute against the working directory here, once.
    pub(crate) fn parse(args: impl Iterator<Item = String>) -> Result<Self, ConfigError> {
        let mut args = args;
        let mut port = None;
        let mut origin = None;
        let mut grpc_url = None;
        let mut web_url = None;
        let mut client_token_file = None;
        while let Some(flag) = args.next() {
            let (name, slot) = match flag.as_str() {
                PORT => (PORT, &mut port),
                ORIGIN => (ORIGIN, &mut origin),
                GRPC_URL => (GRPC_URL, &mut grpc_url),
                WEB_URL => (WEB_URL, &mut web_url),
                CLIENT_TOKEN_FILE => (CLIENT_TOKEN_FILE, &mut client_token_file),
                _ => return Err(ConfigError::Usage),
            };
            let value = args.next().ok_or(ConfigError::MissingValue(name))?;
            if slot.replace(value).is_some() {
                return Err(ConfigError::Duplicate(name));
            }
        }
        let port = match port {
            Some(raw) => raw.parse().map_err(|_| ConfigError::BadPort)?,
            None => DEFAULT_PORT,
        };
        let origin = http_url(ORIGIN, origin)?;
        if origin.path() != "/" {
            return Err(ConfigError::OriginPath);
        }
        Ok(Self {
            port,
            origin,
            grpc_url: upstream_url(GRPC_URL, grpc_url)?,
            web_url: upstream_url(WEB_URL, web_url)?,
            client_token_file: file_path(CLIENT_TOKEN_FILE, client_token_file)?,
        })
    }

    /// Listen port.
    pub(crate) const fn port(&self) -> u16 {
        self.port
    }

    /// Public origin of this server.
    pub(crate) const fn origin(&self) -> &Url {
        &self.origin
    }

    /// fleet-server internal gRPC URL.
    pub(crate) const fn grpc_url(&self) -> &Url {
        &self.grpc_url
    }

    /// fleet-server web listener URL.
    pub(crate) const fn web_url(&self) -> &Url {
        &self.web_url
    }

    /// Absolute path of the projected service account token file.
    pub(crate) fn client_token_file(&self) -> &std::path::Path {
        &self.client_token_file
    }
}

fn file_path(flag: &'static str, raw: Option<String>) -> Result<PathBuf, ConfigError> {
    let raw = raw.ok_or(ConfigError::Required(flag))?;
    std::path::absolute(raw).map_err(|_| ConfigError::MissingValue(flag))
}

/// An [`http_url`] with scheme `http`: the tonic channel has no TLS feature
/// and [`WebProxy`](s4_prerender_stream::WebProxy) speaks plain HTTP only.
fn plain_http(flag: &'static str, raw: Option<String>) -> Result<Url, ConfigError> {
    let url = http_url(flag, raw)?;
    if url.scheme() != "http" {
        return Err(ConfigError::NotPlainHttp(flag));
    }
    Ok(url)
}

fn upstream_url(flag: &'static str, raw: Option<String>) -> Result<Url, ConfigError> {
    let url = plain_http(flag, raw)?;
    if url.path() != "/" {
        return Err(ConfigError::UpstreamPath(flag));
    }
    Ok(url)
}

fn http_url(flag: &'static str, raw: Option<String>) -> Result<Url, ConfigError> {
    let raw = raw.ok_or(ConfigError::Required(flag))?;
    if raw.is_empty() || raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(ConfigError::NotAbsolute(flag));
    }
    let url = Url::parse(&raw).map_err(|_| ConfigError::NotAbsolute(flag))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ConfigError::NotHttp(flag));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ConfigError::Userinfo(flag));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(ConfigError::QueryOrFragment(flag));
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD_ORIGIN: &str = "https://poc.example.test";
    const GOOD_GRPC: &str = "http://fleet.example.test:7071";
    const GOOD_WEB: &str = "http://fleet.example.test:7070";
    const GOOD_TOKEN_FILE: &str = "/var/run/fleet-client/token";

    fn parse(list: &[&str]) -> Result<Config, ConfigError> {
        Config::parse(list.iter().map(|s| (*s).to_owned()))
    }

    fn with(flag: &str, value: &str) -> Vec<String> {
        let mut out = Vec::new();
        for (name, good) in [
            (ORIGIN, GOOD_ORIGIN),
            (GRPC_URL, GOOD_GRPC),
            (WEB_URL, GOOD_WEB),
            (CLIENT_TOKEN_FILE, GOOD_TOKEN_FILE),
        ] {
            out.push(name.to_owned());
            out.push(if name == flag { value } else { good }.to_owned());
        }
        out
    }

    fn refusal(flag: &str, value: &str) -> String {
        match Config::parse(with(flag, value).into_iter()) {
            Ok(_) => format!("accepted {flag} {value:?}"),
            Err(err) => err.to_string(),
        }
    }

    #[test]
    fn all_flags_valid_parse_into_config() {
        let config = Config::parse(with(ORIGIN, GOOD_ORIGIN).into_iter()).unwrap();
        assert_eq!(config.port(), 3000);
        assert_eq!(config.origin().as_str(), "https://poc.example.test/");
        assert_eq!(
            config.grpc_url().as_str(),
            "http://fleet.example.test:7071/"
        );
        assert_eq!(config.web_url().as_str(), "http://fleet.example.test:7070/");
        assert_eq!(
            config.client_token_file(),
            std::path::Path::new(GOOD_TOKEN_FILE)
        );
    }

    #[test]
    fn relative_client_token_file_is_made_absolute_once() {
        let config = Config::parse(with(CLIENT_TOKEN_FILE, "run/token").into_iter()).unwrap();
        let cwd = std::env::current_dir().unwrap();
        assert!(config.client_token_file().is_absolute());
        assert_eq!(config.client_token_file(), cwd.join("run/token"));
    }

    #[test]
    fn empty_client_token_file_is_refused() {
        assert_eq!(
            refusal(CLIENT_TOKEN_FILE, ""),
            "--client-token-file needs a value"
        );
    }

    #[test]
    fn port_flag_sets_the_port() {
        let mut list = with(ORIGIN, GOOD_ORIGIN);
        list.push(PORT.to_owned());
        list.push("8080".to_owned());
        assert_eq!(Config::parse(list.into_iter()).unwrap().port(), 8080);
    }

    #[test]
    fn port_flag_refuses_bad_values() {
        for bad in ["70000", "x", "-1", ""] {
            let mut list = with(ORIGIN, GOOD_ORIGIN);
            list.push(PORT.to_owned());
            list.push(bad.to_owned());
            assert_eq!(
                Config::parse(list.into_iter()).err(),
                Some(ConfigError::BadPort),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn accepted_url_shapes() {
        for flag in [ORIGIN, GRPC_URL, WEB_URL] {
            for good in [
                "http://[::1]:7071",
                "HTTP://Example.test:7071",
                "http://127.0.0.1:7070/",
            ] {
                assert!(
                    Config::parse(with(flag, good).into_iter()).is_ok(),
                    "{flag} {good:?}"
                );
            }
        }
        assert!(Config::parse(with(ORIGIN, "https://example.test").into_iter()).is_ok());
    }

    #[test]
    fn upstream_urls_refuse_what_their_clients_cannot_speak() {
        let rows: &[(&str, &str, &str)] = &[
            (
                GRPC_URL,
                "https://fleet.example.test",
                "--grpc-url needs an http URL",
            ),
            (
                GRPC_URL,
                "HTTPS://fleet.example.test:7071/",
                "--grpc-url needs an http URL",
            ),
            (
                GRPC_URL,
                "http://fleet.example.test/rpc",
                "--grpc-url must have no path",
            ),
            (
                GRPC_URL,
                "http://fleet.example.test//",
                "--grpc-url must have no path",
            ),
            (
                GRPC_URL,
                "https://fleet.example.test/rpc",
                "--grpc-url needs an http URL",
            ),
            (
                WEB_URL,
                "https://fleet.example.test",
                "--web-url needs an http URL",
            ),
            (
                WEB_URL,
                "HTTPS://fleet.example.test:7070/",
                "--web-url needs an http URL",
            ),
        ];
        for (flag, value, want) in rows {
            assert_eq!(refusal(flag, value), *want, "{flag} {value:?}");
            assert!(!want.contains("example"), "{want}");
        }
    }

    #[test]
    fn web_url_with_a_path_is_refused_like_grpc_url() {
        for value in [
            "http://fleet.example.test/web",
            "http://fleet.example.test:7070/web/",
            "http://fleet.example.test//",
            "http://fleet.example.test/%2F",
            "http://fleet.example.test/;x",
            "http://fleet.example.test/\u{e9}",
        ] {
            assert_eq!(
                refusal(WEB_URL, value),
                "--web-url must have no path",
                "{value:?}"
            );
        }
        for value in [
            "http://fleet.example.test",
            "http://fleet.example.test:7070/",
            "http://fleet.example.test/.",
        ] {
            assert_eq!(
                refusal(WEB_URL, value),
                format!("accepted {WEB_URL} {value:?}")
            );
        }
    }

    #[test]
    fn refusal_table() {
        let rows: &[(&str, &str, &str)] = &[
            (ORIGIN, "/relative", "--origin needs an absolute URL"),
            (GRPC_URL, "/relative", "--grpc-url needs an absolute URL"),
            (WEB_URL, "/relative", "--web-url needs an absolute URL"),
            (ORIGIN, "relative/path", "--origin needs an absolute URL"),
            (GRPC_URL, "", "--grpc-url needs an absolute URL"),
            (WEB_URL, " ", "--web-url needs an absolute URL"),
            (
                ORIGIN,
                " https://poc.example.test",
                "--origin needs an absolute URL",
            ),
            (
                GRPC_URL,
                "http://fleet.example.test:7071\r\n",
                "--grpc-url needs an absolute URL",
            ),
            (
                WEB_URL,
                "http://fleet.exa\nmple.test",
                "--web-url needs an absolute URL",
            ),
            (
                ORIGIN,
                "https://poc.example.test\u{2028}",
                "--origin needs an absolute URL",
            ),
            (
                GRPC_URL,
                "fleet.example.test:7071",
                "--grpc-url needs an http or https URL",
            ),
            (
                GRPC_URL,
                "ftp://fleet.example.test",
                "--grpc-url needs an http or https URL",
            ),
            (
                GRPC_URL,
                "ws://fleet.example.test",
                "--grpc-url needs an http or https URL",
            ),
            (
                GRPC_URL,
                "unix:/run/fleet.sock",
                "--grpc-url needs an http or https URL",
            ),
            (
                ORIGIN,
                "ws://poc.example.test",
                "--origin needs an http or https URL",
            ),
            (
                WEB_URL,
                "ftp://fleet.example.test",
                "--web-url needs an http or https URL",
            ),
            (
                ORIGIN,
                "http://u:p@poc.example.test",
                "--origin must not carry userinfo",
            ),
            (
                GRPC_URL,
                "http://u:p@fleet.example.test",
                "--grpc-url must not carry userinfo",
            ),
            (
                WEB_URL,
                "http://u@fleet.example.test",
                "--web-url must not carry userinfo",
            ),
            (
                ORIGIN,
                "https://poc.example.test/app",
                "--origin must be a bare origin with no path",
            ),
            (
                ORIGIN,
                "https://poc.example.test/?a=1",
                "--origin must not carry a query or fragment",
            ),
            (
                GRPC_URL,
                "http://fleet.example.test/#x",
                "--grpc-url must not carry a query or fragment",
            ),
            (
                WEB_URL,
                "http://fleet.example.test/?",
                "--web-url must not carry a query or fragment",
            ),
        ];
        for (flag, value, want) in rows {
            assert_eq!(refusal(flag, value), *want, "{flag} {value:?}");
        }
    }

    #[test]
    fn each_required_flag_missing_is_refused() {
        for (missing, want) in [
            (ORIGIN, "--origin is required"),
            (GRPC_URL, "--grpc-url is required"),
            (WEB_URL, "--web-url is required"),
            (CLIENT_TOKEN_FILE, "--client-token-file is required"),
        ] {
            let full = with(ORIGIN, GOOD_ORIGIN);
            let list = full
                .chunks(2)
                .filter(|pair| pair[0] != missing)
                .flatten()
                .cloned();
            let got = Config::parse(list).err().map(|e| e.to_string());
            assert_eq!(got.as_deref(), Some(want));
        }
        assert_eq!(
            parse(&[]).err().map(|e| e.to_string()).as_deref(),
            Some("--origin is required")
        );
    }

    #[test]
    fn duplicate_flags_are_refused() {
        for (flag, value, want) in [
            (ORIGIN, GOOD_ORIGIN, "--origin given more than once"),
            (GRPC_URL, GOOD_GRPC, "--grpc-url given more than once"),
            (WEB_URL, GOOD_WEB, "--web-url given more than once"),
            (
                CLIENT_TOKEN_FILE,
                GOOD_TOKEN_FILE,
                "--client-token-file given more than once",
            ),
            (PORT, "8080", "--port given more than once"),
        ] {
            let mut list = with(ORIGIN, GOOD_ORIGIN);
            list.extend([PORT.to_owned(), "8080".to_owned()]);
            list.extend([flag.to_owned(), value.to_owned()]);
            let got = Config::parse(list.into_iter()).err().map(|e| e.to_string());
            assert_eq!(got.as_deref(), Some(want));
        }
    }

    #[test]
    fn unknown_flag_is_refused_without_echo() {
        let mut list = with(ORIGIN, GOOD_ORIGIN);
        list.push("--heartbeat-ms".to_owned());
        list.push("400000".to_owned());
        let got = Config::parse(list.into_iter()).err();
        assert_eq!(got, Some(ConfigError::Usage));
        assert_eq!(ConfigError::Usage.to_string(), USAGE);
        assert!(!USAGE.contains("heartbeat"));
    }

    #[test]
    fn flag_without_value_is_refused() {
        for (flag, want) in [
            (ORIGIN, "--origin needs a value"),
            (GRPC_URL, "--grpc-url needs a value"),
            (WEB_URL, "--web-url needs a value"),
            (CLIENT_TOKEN_FILE, "--client-token-file needs a value"),
            (PORT, "--port needs a value"),
        ] {
            let mut list = with(ORIGIN, GOOD_ORIGIN);
            list.push(flag.to_owned());
            let got = Config::parse(list.into_iter()).err().map(|e| e.to_string());
            assert_eq!(got.as_deref(), Some(want));
        }
    }

    #[test]
    fn errors_never_echo_the_value() {
        let secret = "http://hunter2:hunter2@poc.example.test/zz-marker?zz-marker";
        for flag in [ORIGIN, GRPC_URL, WEB_URL] {
            let message = refusal(flag, secret);
            assert!(
                !message.contains("hunter2") && !message.contains("zz-marker"),
                "{message}"
            );
        }
    }
}
