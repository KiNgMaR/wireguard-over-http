use std::{env, path::PathBuf, process::Command};

use anyhow::{Context, Result, ensure};
use clap::Parser;

/// Compare direct WireGuard and wg-http using local WireGuard peers and a TLS proxy.
#[derive(Parser)]
#[command(bin_name = "cargo bench --bench wireguard --")]
struct Options {
    /// One or more cases from docs/benchmarks.md, or "all" for the full suite.
    #[arg(value_name = "CASE", default_value = "warm")]
    cases: Vec<String>,

    /// New or empty output directory, relative to the workspace root.
    #[arg(long, value_name = "DIR")]
    out: Option<PathBuf>,

    /// Simultaneous TCP streams for each bulk transfer (1-64).
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u16).range(1..=64))]
    streams: u16,

    /// Print both adapters' monitoring snapshots during the run.
    #[arg(long)]
    monitoring: bool,

    #[arg(long, hide = true)]
    bench: bool,
}

fn main() -> Result<()> {
    // Cargo also invokes custom benchmark binaries during 'test --all-targets'.
    if !env::args_os().any(|arg| arg == "--bench") {
        return Ok(());
    }
    let options = Options::parse();
    let mut go = Command::new("go");
    go.current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/interop"))
        .env("WG_HTTP_BIN", env!("CARGO_BIN_EXE_wg-http"))
        .args([
            "test",
            "-mod=readonly",
            "-count=1",
            "-timeout=45m",
            "-v",
            "-run",
            "^TestBenchmarks$",
            ".",
            "-args",
            "-wg-bench",
            "-wg-streams",
        ])
        .arg(options.streams.to_string());
    if options.monitoring {
        go.arg("-wg-monitoring");
    }
    if let Some(dir) = options.out {
        let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
        go.arg("-wg-out").arg(workspace.join(dir));
    }
    let status = go
        .args(options.cases)
        .status()
        .context("running the WireGuard benchmarks requires Go")?;
    ensure!(status.success(), "WireGuard benchmark failed");
    Ok(())
}
