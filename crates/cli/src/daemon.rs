//! The sync daemon: a filesystem watcher plus a periodic poll, both driving the
//! one-shot [`crate::engine::sync`]. The watcher gives low latency for local
//! edits; the poll (milestone-1 stand-in for server long-poll) picks up remote
//! changes. Watcher events are only a hint — every wake runs a full reconcile,
//! which is self-correcting even when events are missed.

use std::path::Path;
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::Duration;

use anyhow::{Context, Result};
use notify::{RecursiveMode, Watcher};

use crate::engine::sync;

/// Poll interval when idle (stand-in for server long-poll).
const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Debounce window after a filesystem event before syncing.
const DEBOUNCE: Duration = Duration::from_millis(300);

/// Run the daemon for `root` until the process is stopped.
pub fn run(root: &Path) -> Result<()> {
    let (tx, rx) = channel::<()>();
    let mut watcher = notify::recommended_watcher(move |_res| {
        let _ = tx.send(());
    })
    .context("create filesystem watcher")?;
    watcher.watch(root, RecursiveMode::Recursive).context("watch root")?;

    eprintln!("fsync daemon watching {}", root.display());
    loop {
        match sync(root) {
            Ok(s) if s.changed => eprintln!(
                "synced: +{} objects, {} downloaded, {} deleted, {} conflicts",
                s.uploaded_objects, s.downloaded_files, s.deleted_files, s.conflicts
            ),
            Ok(_) => {}
            Err(e) => eprintln!("sync error: {e:#}"),
        }

        match rx.recv_timeout(POLL_INTERVAL) {
            Ok(()) => {
                // Debounce a burst of events, then loop to sync.
                std::thread::sleep(DEBOUNCE);
                while rx.try_recv().is_ok() {}
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}
