//! `fsync-server` binary entry point.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use clap::Parser;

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

const BANNER: &str = r#"
     __                    __
   / _|___ _  _ _ _  __  / /
  |  _(_-< || | ' \/ _| /_/
  |_| /__/\_, |_||_\__|(_)
          |__/   file sync engine
"#;

fn main() -> Result<()> {
    let args = Args::parse();
    let handle = server::spawn(args.data_dir.clone(), &args.addr)?;

    println!("{BANNER}");
    println!("  version   {}", env!("CARGO_PKG_VERSION"));
    println!("  listening http://{}", handle.addr);
    println!("  data dir  {}", args.data_dir.display());
    println!("  workers   ready — press Ctrl-C to stop\n");

    // The worker pool runs on background threads; keep the process alive.
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}
