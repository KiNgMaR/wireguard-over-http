mod cli;
mod client;
mod protocol;
mod server;
mod udp;

use anyhow::Result;
use clap::Parser;
use tokio::signal;
use tracing::{Level, info};

use cli::{Cli, Mode};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(if cli.verbose {
            Level::DEBUG
        } else {
            Level::INFO
        })
        .without_time()
        .init();
    let auth = cli.authorization()?;
    let adapter = async {
        match cli.mode {
            Mode::Client(options) => client::run(options, auth, cli.max_datagram).await,
            Mode::Server(options) => server::run(options, auth, cli.max_datagram).await,
        }
    };
    tokio::select! {
        result = adapter => result,
        result = shutdown() => {
            result?;
            info!("shutting down");
            Ok(())
        }
    }
}

async fn shutdown() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut terminate = signal::unix::signal(signal::unix::SignalKind::terminate())?;
        tokio::select! {
            _ = terminate.recv() => Ok(()),
            result = signal::ctrl_c() => result,
        }
    }
    #[cfg(not(unix))]
    signal::ctrl_c().await
}
