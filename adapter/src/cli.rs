use std::{
    env, fs,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
};

use anyhow::{Context, Result, ensure};
use axum::http::HeaderValue;
use clap::{Args, Parser, Subcommand};
use reqwest::Url;

#[derive(Parser)]
#[command(version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub mode: Mode,

    /// File containing the shared bearer token. Defaults to the WG_HTTP_TOKEN environment variable.
    #[arg(long, global = true)]
    token_file: Option<PathBuf>,

    /// Largest UDP payload in bytes, including WireGuard framing (1-65507).
    #[arg(long, visible_alias = "mtu", global = true, default_value_t = 2048,
          value_parser = clap::value_parser!(u16).range(1..=65507))]
    pub max_datagram: u16,

    /// Log batch sizes and dropped packets.
    #[arg(short, long, global = true)]
    pub verbose: bool,

    /// Show live traffic, outbox, drop and transfer statistics on stdout every second.
    #[arg(long, global = true)]
    pub monitoring: bool,
}

#[derive(Subcommand)]
pub enum Mode {
    /// Listen for local WireGuard datagrams and connect to an HTTPS endpoint.
    Client(Client),
    /// Serve HTTP behind a TLS terminator and forward to a single WireGuard endpoint.
    Server(Server),
}

#[derive(Args)]
pub struct Client {
    /// HTTPS base URL. Plain HTTP is allowed only on a literal loopback address.
    #[arg(long, value_parser = parse_server)]
    pub server: Url,

    /// Address to use as the local WireGuard peer's Endpoint.
    #[arg(long, default_value = "127.0.0.1:51821")]
    pub udp_listen: SocketAddr,

    /// Accept only this WireGuard source. Otherwise learn it on loopback.
    #[arg(long)]
    pub udp_peer: Option<SocketAddr>,

    /// Maximum time the server holds each receive request open (1-60 seconds).
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u64).range(1..=60))]
    pub poll_seconds: u64,

    /// Connect to this IP without DNS, keeping the HTTPS hostname for TLS and HTTP.
    #[arg(long, value_name = "IP")]
    pub resolve: Option<IpAddr>,

    /// Bind outbound TCP connections to a network interface, e.g. en0 on macOS.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[arg(long)]
    pub interface: Option<String>,

    /// Trust only this PEM certificate authority for HTTPS (defaults to system trust).
    #[arg(long, value_name = "FILE")]
    pub ca_cert: Option<PathBuf>,
}

#[derive(Args)]
pub struct Server {
    /// HTTP origin listener. Keep it private behind your TLS terminator.
    #[arg(long, default_value = "127.0.0.1:8080")]
    pub http_listen: SocketAddr,

    /// Fixed UDP destination of the WireGuard server.
    #[arg(long, default_value = "127.0.0.1:51820")]
    pub udp_target: SocketAddr,

    /// Local UDP source address. Defaults to an ephemeral port in the target's address family.
    #[arg(long)]
    pub udp_bind: Option<SocketAddr>,
}

impl Cli {
    pub fn authorization(&self) -> Result<HeaderValue> {
        let token = match &self.token_file {
            Some(path) => fs::read_to_string(path)
                .with_context(|| format!("reading token file {}", path.display()))?,
            None => env::var("WG_HTTP_TOKEN")
                .context("supply --token-file or set WG_HTTP_TOKEN on both adapters")?,
        };
        bearer(token.trim())
    }
}

fn bearer(token: &str) -> Result<HeaderValue> {
    ensure!(
        (32..=256).contains(&token.len())
            && token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b)),
        "use a random token of 32 to 256 characters, e.g. from 'openssl rand -hex 32'"
    );
    let mut value = HeaderValue::from_str(&format!("Bearer {token}"))?;
    value.set_sensitive(true);
    Ok(value)
}

fn parse_server(value: &str) -> Result<Url> {
    let url = Url::parse(value)?;
    let loopback = url
        .host_str()
        .and_then(|host| host.trim_matches(['[', ']']).parse::<IpAddr>().ok())
        .is_some_and(|ip| ip.is_loopback());
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && loopback),
        "use HTTPS or a literal HTTP loopback address"
    );
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.port() != Some(0),
        "expected a base URL without credentials, query, fragment or port zero"
    );
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_https_and_only_literal_loopback_for_http() {
        for good in [
            "https://relay.example/wg",
            "http://127.0.0.1:8080",
            "http://[::1]:8080/",
        ] {
            assert!(parse_server(good).is_ok(), "{good}");
        }
        for bad in [
            "http://localhost",
            "http://192.0.2.1:8080",
            "http://127.0.0.1.example",
            "https://name:password@example.org",
            "https://relay.test/?q",
            "https://relay.test/#x",
            "https://relay.test:0",
            "file:///etc/hosts",
        ] {
            assert!(parse_server(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn bearer_is_sensitive_and_rejects_bad_tokens() {
        let value = bearer(&"x".repeat(32)).unwrap();
        assert!(value.is_sensitive());
        assert!(bearer("").is_err());
        assert!(bearer("too-short").is_err());
        assert!(bearer(&"x".repeat(257)).is_err());
        assert!(bearer(&format!("{}\nextra", "x".repeat(32))).is_err());
    }

    #[test]
    fn validates_cli_bounds_and_global_mtu_alias() {
        let args = ["wg-http", "client", "--server", "https://relay.test"];
        for extra in [
            ["--poll-seconds", "0"],
            ["--poll-seconds", "61"],
            ["--mtu", "0"],
            ["--max-datagram", "65508"],
        ] {
            assert!(Cli::try_parse_from(args.into_iter().chain(extra)).is_err());
        }
        let client = Cli::try_parse_from(args.into_iter().chain(["--mtu", "1500"])).unwrap();
        let server = Cli::try_parse_from(["wg-http", "--max-datagram", "1500", "server"]).unwrap();
        assert_eq!(client.max_datagram, 1500);
        assert_eq!(server.max_datagram, 1500);
    }

    #[test]
    fn monitoring_is_opt_in_and_global() {
        assert!(
            !Cli::try_parse_from(["wg-http", "server"])
                .unwrap()
                .monitoring
        );
        let server = Cli::try_parse_from(["wg-http", "--monitoring", "server"]).unwrap();
        let client = Cli::try_parse_from([
            "wg-http",
            "client",
            "--server",
            "https://relay.test",
            "--monitoring",
            "-v",
        ])
        .unwrap();
        assert!(server.monitoring && client.monitoring && client.verbose);
    }
}
