//! `fsync` command-line client.

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use cli::config::Config;
use cli::{client::HttpClient, daemon, engine};
use fsync_core::chunk::ChunkerParams;
use fsync_core::ReplicaId;
use proto::Transport;

/// An open-source file synchronization client.
#[derive(Parser)]
#[command(name = "fsync", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create a new repo for this folder and sync it up.
    Init(InitArgs),
    /// Attach this folder to an existing repo and sync it down.
    Attach(AttachArgs),
    /// Show sync status for this folder.
    Status(PathArg),
    /// Run one reconcile cycle and exit.
    Sync(PathArg),
    /// Run the watch + poll daemon (continuous sync).
    Daemon(PathArg),
}

#[derive(Parser)]
struct InitArgs {
    /// Server base URL, e.g. http://127.0.0.1:8080.
    #[arg(long)]
    server: String,
    /// Account username.
    #[arg(long)]
    user: String,
    /// Account password.
    #[arg(long)]
    password: String,
    /// Repo name (defaults to the folder name).
    #[arg(long)]
    name: Option<String>,
    /// Folder to sync (defaults to the current directory).
    #[arg(long, default_value = ".")]
    path: PathBuf,
}

#[derive(Parser)]
struct AttachArgs {
    /// Server base URL.
    #[arg(long)]
    server: String,
    /// Account username.
    #[arg(long)]
    user: String,
    /// Account password.
    #[arg(long)]
    password: String,
    /// The existing repo id (hex) to attach to.
    #[arg(long)]
    repo: String,
    /// Folder to sync (defaults to the current directory).
    #[arg(long, default_value = ".")]
    path: PathBuf,
}

#[derive(Parser)]
struct PathArg {
    /// Folder to operate on (defaults to the current directory).
    #[arg(long, default_value = ".")]
    path: PathBuf,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Init(a) => cmd_init(a),
        Command::Attach(a) => cmd_attach(a),
        Command::Status(a) => cmd_status(a.path),
        Command::Sync(a) => cmd_sync(a.path),
        Command::Daemon(a) => daemon::run(&a.path),
    }
}

fn cmd_init(a: InitArgs) -> Result<()> {
    let mut rng = rand::thread_rng();
    let params = ChunkerParams::default();
    let mut client = HttpClient::new(&a.server);
    let session = client.login(&a.user, &a.password).map_err(err)?;
    let name = a.name.clone().unwrap_or_else(|| folder_name(&a.path));
    let repo = client.create_repo(&name, params).map_err(err)?;
    let replica = ReplicaId::generate(&mut rng);

    let cfg = Config {
        server_url: a.server.clone(),
        repo_id: repo.to_hex(),
        replica_id: replica.to_hex(),
        token: session.token,
        username: a.user.clone(),
        min_size: params.min_size,
        avg_size: params.avg_size,
        max_size: params.max_size,
    };
    cfg.save(&a.path)?;
    println!("initialized repo {} for {}", repo.to_hex(), a.path.display());
    let summary = engine::sync(&a.path)?;
    report(&summary);
    Ok(())
}

fn cmd_attach(a: AttachArgs) -> Result<()> {
    let mut rng = rand::thread_rng();
    let params = ChunkerParams::default();
    let mut client = HttpClient::new(&a.server);
    let session = client.login(&a.user, &a.password).map_err(err)?;
    let replica = ReplicaId::generate(&mut rng);

    let cfg = Config {
        server_url: a.server.clone(),
        repo_id: a.repo.clone(),
        replica_id: replica.to_hex(),
        token: session.token,
        username: a.user.clone(),
        min_size: params.min_size,
        avg_size: params.avg_size,
        max_size: params.max_size,
    };
    cfg.save(&a.path)?;
    println!("attached {} to repo {}", a.path.display(), a.repo);
    let summary = engine::sync(&a.path)?;
    report(&summary);
    Ok(())
}

fn cmd_status(path: PathBuf) -> Result<()> {
    let cfg = Config::load(&path)?;
    let baseline = cli::baseline::Baseline::open(&Config::baseline_path(&path))?;
    let head = baseline.head()?;
    let entries = baseline.load()?;
    println!("folder:   {}", path.display());
    println!("server:   {}", cfg.server_url);
    println!("repo:     {}", cfg.repo_id);
    println!("replica:  {}", cfg.replica_id);
    println!("head:     {}", head.map(|h| h.to_hex()).unwrap_or_else(|| "(none)".into()));
    println!("tracked:  {} files", entries.len());
    Ok(())
}

fn cmd_sync(path: PathBuf) -> Result<()> {
    let summary = engine::sync(&path)?;
    report(&summary);
    Ok(())
}

fn report(s: &engine::SyncSummary) {
    if s.changed {
        println!(
            "synced: +{} objects, {} downloaded, {} deleted, {} conflicts",
            s.uploaded_objects, s.downloaded_files, s.deleted_files, s.conflicts
        );
    } else {
        println!("already up to date");
    }
}

fn folder_name(path: &std::path::Path) -> String {
    path.canonicalize()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
        .unwrap_or_else(|| "fsync-repo".to_string())
}

fn err(e: proto::TransportError) -> anyhow::Error {
    anyhow::anyhow!(e.to_string())
}
