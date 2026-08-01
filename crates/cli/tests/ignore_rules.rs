//! Sync-scope tests: the default denylist and `.fsyncignore` must keep heavy,
//! regenerable artifacts out of the synced set while still syncing things git
//! ignores but developers need (notably `.env`).

mod harness;

use harness::{Replica, TestServer};

#[test]
fn default_denylist_excludes_heavy_artifacts() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");

    a.write("src/main.rs", "fn main() {}");
    a.write("node_modules/react/index.js", "module.exports = {}");
    a.write("target/debug/binary", "ELF...");
    a.write("dist/bundle.js", "bundled");
    a.write(".next/cache/x", "cache");
    a.write("__pycache__/mod.pyc", "pyc");
    a.write("app.log", "log line");
    a.write(".DS_Store", "junk");
    a.sync();

    let b = Replica::join(&s, &key, &a.repo);
    b.sync();

    assert_eq!(b.files(), vec!["src/main.rs"], "only real source should sync");
    assert!(!b.exists("node_modules/react/index.js"));
    assert!(!b.exists("target/debug/binary"));
    assert!(!b.exists("dist/bundle.js"));
    assert!(!b.exists("app.log"));
    assert!(!b.exists(".DS_Store"));
}

#[test]
fn env_files_do_sync_even_though_git_ignores_them() {
    // The whole point of a separate scope system: .env is gitignored but is part
    // of the shared project state.
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write(".env", "SECRET=abc123");
    a.write(".env.local", "LOCAL=1");
    a.write(".gitignore", ".env\n.env.local\n");
    a.sync();

    let b = Replica::join(&s, &key, &a.repo);
    b.sync();
    assert_eq!(b.read(".env"), "SECRET=abc123");
    assert_eq!(b.read(".env.local"), "LOCAL=1");
    assert_eq!(b.read(".gitignore"), ".env\n.env.local\n");
}

#[test]
fn fsyncignore_file_adds_rules() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write(".fsyncignore", "secret-notes.txt\n*.bak\nprivate/\n");
    a.write("public.txt", "ok");
    a.write("secret-notes.txt", "hide me");
    a.write("draft.bak", "backup");
    a.write("private/keys.txt", "hidden");
    a.sync();

    let b = Replica::join(&s, &key, &a.repo);
    b.sync();

    assert!(b.exists("public.txt"));
    assert!(!b.exists("secret-notes.txt"));
    assert!(!b.exists("draft.bak"));
    assert!(!b.exists("private/keys.txt"));
}

#[test]
fn fsyncignore_negation_reincludes_a_default_denied_path() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    // `dist/` is denied by default; re-include it explicitly.
    a.write(".fsyncignore", "!dist/\n");
    a.write("dist/wanted.js", "keep me");
    a.write("node_modules/still/excluded.js", "no");
    a.sync();

    let b = Replica::join(&s, &key, &a.repo);
    b.sync();
    assert_eq!(b.read("dist/wanted.js"), "keep me", "negation must re-include");
    assert!(!b.exists("node_modules/still/excluded.js"));
}

#[test]
fn ignored_files_do_not_trigger_syncs() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("real.txt", "content");
    a.sync();
    assert!(!a.sync().changed);

    // Writing only ignored files must leave the project converged.
    a.write("target/artifact.bin", "build output");
    a.write("debug.log", "noise");
    assert!(!a.sync().changed, "ignored churn must not produce a new snapshot");
}

#[test]
fn the_control_directory_is_never_synced() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("file.txt", "x");
    a.sync();

    let b = Replica::join(&s, &key, &a.repo);
    b.sync();
    let synced = b.files();
    assert!(
        synced.iter().all(|f| !f.starts_with(".fsync")),
        "control dir must not appear in the synced set: {synced:?}"
    );
}

#[test]
fn ignore_rules_apply_to_incoming_and_outgoing_alike() {
    // A file ignored on one replica should not be resurrected by another.
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write(".fsyncignore", "local-only.txt\n");
    a.write("shared.txt", "shared");
    a.sync();

    let b = Replica::join(&s, &key, &a.repo);
    b.sync();
    // B writes a file that A's rules (now synced to B) exclude.
    b.write("local-only.txt", "should stay local");
    b.sync();
    a.sync();

    assert!(!a.exists("local-only.txt"), "ignored path must not cross replicas");
    assert!(a.exists("shared.txt"));
}

#[test]
fn nested_ignored_directories_are_pruned_entirely() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("pkg/node_modules/dep/index.js", "dep");
    a.write("pkg/src/app.ts", "app");
    a.write("pkg/sub/target/out.bin", "bin");
    a.sync();

    let b = Replica::join(&s, &key, &a.repo);
    b.sync();
    assert_eq!(b.files(), vec!["pkg/src/app.ts"]);
}
