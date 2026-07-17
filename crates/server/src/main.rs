//! `fsync-server` binary entry point.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use anyhow::{anyhow, Result};
use clap::Parser;
use server::{run, App};
use tiny_http::Server;

/// The reference fsync server.
#[derive(Parser)]
#[command(name = "fsync-server", version, about)]
struct Args {
    /// Directory for the metadata database and object store.
    #[arg(long, default_value = "./fsync-data")]
    data_dir: PathBuf,

    /// Address to bind, e.g. 127.0.0.1:8080 (use :0 for an ephemeral port).
    #[arg(long, default_value = "127.0.0.1:8080")]
    addr: String,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let server = Server::http(&args.addr).map_err(|e| anyhow!("bind {}: {e}", args.addr))?;
    let bound = server.server_addr().to_ip().ok_or_else(|| anyhow!("non-ip bind address"))?;
    let mut app = App::open(&args.data_dir)?;
    eprintln!("fsync-server listening on http://{bound}  (data: {})", args.data_dir.display());

    // Runs until the process is signalled; there is no in-process shutdown flag
    // for the standalone binary.
    let never = AtomicBool::new(false);
    run(&mut app, &server, &never);
    Ok(())
}
