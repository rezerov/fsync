//! The sync daemon: a filesystem watcher for local edits, a server long-poll
//! thread for remote edits, and a fallback timer — all driving the one-shot
//! [`crate::engine::sync`]. Watcher and long-poll events are only hints; every
//! wake runs a full reconcile, which is self-correcting even if events are missed.
//!
//! If the synced root or its config disappears, the daemon stops cleanly rather
//! than looping on errors (it must be re-initialized to resume).

use std::path::Path;
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::Duration;

use anyhow::{bail, Result};
use notify::{RecursiveMode, Watcher};
use proto::Transport;

use crate::client::HttpClient;
use crate::config::Config;
use crate::engine::sync;

/// Fallback safety-net interval when no watcher or long-poll event arrives.
const FALLBACK_INTERVAL: Duration = Duration::from_secs(30);
/// Debounce window after an event before syncing.
const DEBOUNCE: Duration = Duration::from_millis(300);

/// Run the daemon for `root` until stopped or the root disappears.
pub fn run(root: &Path) -> Result<()> {
    if !Config::exists(root) {
        bail!("{} is not initialized (run `fsync init` or `fsync track` first)", root.display());
    }
    let cfg = Config::load(root)?;
    let repo = cfg.repo()?;

    let (tx, rx) = channel::<()>();

    // Local edits: filesystem watcher.
    let tx_fs = tx.clone();
    let mut watcher = notify::recommended_watcher(move |_res| {
        let _ = tx_fs.send(());
    })?;
    watcher.watch(root, RecursiveMode::Recursive)?;

    // Remote edits: long-poll the server's change feed on a background thread.
    let tx_poll = tx;
    let server_url = cfg.server_url.clone();
    let key = cfg.workspace_key.clone();
    std::thread::spawn(move || {
        let client = HttpClient::new(&server_url).with_key(key);
        let mut cursor = 0u64;
        loop {
            match client.changes_longpoll(repo, cursor) {
                Ok(entries) => {
                    if let Some(max) = entries.iter().map(|e| e.seq).max() {
                        cursor = max;
                    }
                    if !entries.is_empty() && tx_poll.send(()).is_err() {
                        break; // receiver gone: daemon stopped
                    }
                }
                Err(_) => std::thread::sleep(Duration::from_secs(2)),
            }
        }
    });

    eprintln!("fsync daemon watching {}", root.display());
    loop {
        // Stop if the folder or its config was removed.
        if !root.exists() || !Config::exists(root) {
            eprintln!("root folder or config is gone — stopping. Re-initialize to resume.");
            return Ok(());
        }

        match sync(root) {
            Ok(s) if s.changed => eprintln!(
                "synced: +{} objects, {} downloaded, {} deleted, {} conflicts",
                s.uploaded_objects, s.downloaded_files, s.deleted_files, s.conflicts
            ),
            Ok(_) => {}
            Err(e) => eprintln!("sync error: {e:#}"),
        }

        match rx.recv_timeout(FALLBACK_INTERVAL) {
            Ok(()) => {
                std::thread::sleep(DEBOUNCE);
                while rx.try_recv().is_ok() {}
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}
