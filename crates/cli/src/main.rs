//! `fsync` command-line client.

use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use cli::config::Config;
use cli::{client::HttpClient, daemon, engine};
use dialoguer::FuzzySelect;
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
    /// Manage workspaces.
    #[command(subcommand)]
    Workspace(WorkspaceCmd),
    /// Create a new project (repo) for this folder and sync it up.
    Init(InitArgs),
    /// Attach this folder to an existing project by id and sync it down.
    Attach(AttachArgs),
    /// Pick a project from your workspace (fuzzy finder) and track it here.
    Track(TrackArgs),
    /// Show sync status for this folder.
    Status(PathArg),
    /// Run one reconcile cycle and exit.
    Sync(PathArg),
    /// Run the watch + long-poll daemon (continuous sync).
    Daemon(PathArg),
}

#[derive(Subcommand)]
enum WorkspaceCmd {
    /// Create a new workspace and print its private key.
    Create {
        /// Server base URL.
        #[arg(long, env = "FSYNC_SERVER")]
        server: String,
    },
}

#[derive(Args)]
struct InitArgs {
    #[command(flatten)]
    auth: Auth,
    /// Project name (defaults to the folder name).
    #[arg(long)]
    name: Option<String>,
    /// Folder to sync (defaults to the current directory).
    #[arg(long, default_value = ".")]
    path: PathBuf,
}

#[derive(Args)]
struct AttachArgs {
    #[command(flatten)]
    auth: Auth,
    /// The existing project (repo) id to attach to.
    #[arg(long)]
    repo: String,
    /// Folder to sync (defaults to the current directory).
    #[arg(long, default_value = ".")]
    path: PathBuf,
}

#[derive(Args)]
struct TrackArgs {
    #[command(flatten)]
    auth: Auth,
    /// Folder to sync (defaults to the current directory).
    #[arg(long, default_value = ".")]
    path: PathBuf,
}

/// Shared server + workspace-key options (also read from the environment).
#[derive(Args)]
struct Auth {
    /// Server base URL.
    #[arg(long, env = "FSYNC_SERVER")]
    server: String,
    /// Workspace private key.
    #[arg(long, env = "FSYNC_WORKSPACE_KEY")]
    key: String,
}

#[derive(Args)]
struct PathArg {
    /// Folder to operate on (defaults to the current directory).
    #[arg(long, default_value = ".")]
    path: PathBuf,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Workspace(WorkspaceCmd::Create { server }) => cmd_workspace_create(&server),
        Command::Init(a) => cmd_init(a),
        Command::Attach(a) => cmd_attach(a),
        Command::Track(a) => cmd_track(a),
        Command::Status(a) => cmd_status(a.path),
        Command::Sync(a) => cmd_sync(a.path),
        Command::Daemon(a) => daemon::run(&a.path),
    }
}

fn cmd_workspace_create(server: &str) -> Result<()> {
    let client = HttpClient::new(server);
    let key = client.create_workspace().map_err(err)?;
    println!("workspace created. Save this key — it is your credential:\n");
    println!("  {key}\n");
    println!("Use it with:  fsync init --server {server} --key {key} --name <project>");
    println!("or export:    export FSYNC_SERVER={server} FSYNC_WORKSPACE_KEY={key}");
    Ok(())
}

fn cmd_init(a: InitArgs) -> Result<()> {
    let client = HttpClient::new(&a.auth.server).with_key(a.auth.key.clone());
    let name = a.name.clone().unwrap_or_else(|| folder_name(&a.path));
    let repo = client.create_repo(&name, ChunkerParams::default()).map_err(err)?;
    println!("created project '{}' ({})", name, repo.to_hex());
    save_config(&a.auth, &repo.to_hex(), &a.path)?;
    let summary = engine::sync(&a.path)?;
    report(&summary);
    Ok(())
}

fn cmd_attach(a: AttachArgs) -> Result<()> {
    save_config(&a.auth, &a.repo, &a.path)?;
    println!("attached {} to project {}", a.path.display(), a.repo);
    let summary = engine::sync(&a.path)?;
    report(&summary);
    Ok(())
}

fn cmd_track(a: TrackArgs) -> Result<()> {
    let client = HttpClient::new(&a.auth.server).with_key(a.auth.key.clone());
    let repos = client.list_repos().map_err(err)?;
    if repos.is_empty() {
        println!("no projects in this workspace yet — use `fsync init` to create one");
        return Ok(());
    }
    let items: Vec<String> =
        repos.iter().map(|r| format!("{}  ({})", r.name, &r.id.to_hex()[..8])).collect();
    let selection = FuzzySelect::new()
        .with_prompt("Select a project to track")
        .items(&items)
        .interact()?;
    let chosen = &repos[selection];
    println!("tracking '{}' into {}", chosen.name, a.path.display());
    save_config(&a.auth, &chosen.id.to_hex(), &a.path)?;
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
    println!("project:  {}", cfg.repo_id);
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

/// Build and persist per-folder config with a fresh replica id.
fn save_config(auth: &Auth, repo_hex: &str, path: &Path) -> Result<()> {
    let mut rng = rand::thread_rng();
    let params = ChunkerParams::default();
    let cfg = Config {
        server_url: auth.server.clone(),
        repo_id: repo_hex.to_string(),
        replica_id: ReplicaId::generate(&mut rng).to_hex(),
        workspace_key: auth.key.clone(),
        min_size: params.min_size,
        avg_size: params.avg_size,
        max_size: params.max_size,
    };
    cfg.save(path)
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

fn folder_name(path: &Path) -> String {
    path.canonicalize()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
        .unwrap_or_else(|| "fsync-project".to_string())
}

fn err(e: proto::TransportError) -> anyhow::Error {
    anyhow::anyhow!(e.to_string())
}
