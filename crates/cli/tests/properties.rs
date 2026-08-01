//! Property-based tests: randomized operation sequences must always converge,
//! never lose data, and produce identical state on every replica (design
//! decision Q8 — determinism as a fuzz-tested invariant).
//!
//! Rather than asserting on one hand-written scenario, these generate many
//! sequences of filesystem operations across two replicas and check the
//! invariants hold for all of them.

mod harness;

use harness::{Replica, TestServer};
use proptest::prelude::*;

/// One filesystem operation a replica can perform.
#[derive(Clone, Debug)]
enum Op {
    Write { file: u8, content: u8 },
    Delete { file: u8 },
    Mkdir { file: u8 },
}

fn op_strategy() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (0u8..4, 0u8..6).prop_map(|(file, content)| Op::Write { file, content }),
        1 => (0u8..4).prop_map(|file| Op::Delete { file }),
        1 => (0u8..3).prop_map(|file| Op::Mkdir { file }),
    ]
}

fn name(file: u8) -> String {
    format!("file{file}.txt")
}

fn apply(r: &Replica, op: &Op) {
    match op {
        Op::Write { file, content } => r.write(&name(*file), &format!("content-{content}")),
        Op::Delete { file } => {
            let p = r.path().join(name(*file));
            if p.exists() {
                let _ = std::fs::remove_file(p);
            }
        }
        Op::Mkdir { file } => r.mkdir(&format!("dir{file}")),
    }
}

/// Sync both replicas repeatedly until neither reports a change (or we give up).
fn settle(a: &Replica, b: &Replica) {
    for _ in 0..8 {
        let ca = a.sync().changed;
        let cb = b.sync().changed;
        if !ca && !cb {
            // One more round each to be sure both have seen the other's last work.
            if !a.sync().changed && !b.sync().changed {
                return;
            }
        }
    }
}

proptest! {
    // These spin up real servers and touch the filesystem, so keep the case
    // count modest; each case is a full multi-replica scenario.
    #![proptest_config(ProptestConfig::with_cases(12))]

    /// Whatever operations each side performs, both replicas must end up with
    /// byte-identical trees.
    #[test]
    fn replicas_always_converge(
        ops_a in prop::collection::vec(op_strategy(), 1..6),
        ops_b in prop::collection::vec(op_strategy(), 1..6),
    ) {
        let s = TestServer::start();
        let key = s.workspace();
        let a = Replica::create(&s, &key, "prop");
        a.write("seed.txt", "seed");
        a.sync();
        let b = Replica::join(&s, &key, &a.repo);
        b.sync();

        for op in &ops_a { apply(&a, op); }
        for op in &ops_b { apply(&b, op); }
        settle(&a, &b);

        let files_a = a.files();
        let files_b = b.files();
        prop_assert_eq!(&files_a, &files_b, "replicas must hold the same file set");
        for f in &files_a {
            prop_assert_eq!(
                a.read_bytes(f), b.read_bytes(f),
                "file {} differs between replicas", f
            );
        }
    }

    /// No matter the interleaving, content written on one side is never silently
    /// lost: it is either at its path or preserved as a conflicted copy.
    #[test]
    fn writes_are_never_silently_lost(
        content_a in 0u8..8,
        content_b in 0u8..8,
    ) {
        prop_assume!(content_a != content_b);
        let s = TestServer::start();
        let key = s.workspace();
        let a = Replica::create(&s, &key, "prop");
        a.write("doc.txt", "base");
        a.sync();
        let b = Replica::join(&s, &key, &a.repo);
        b.sync();

        let text_a = format!("A-{content_a}");
        let text_b = format!("B-{content_b}");
        a.write("doc.txt", &text_a);
        b.write("doc.txt", &text_b);
        settle(&a, &b);

        // Both versions must be findable somewhere in the converged tree.
        let all: Vec<String> = a.files().iter().map(|f| a.read(f)).collect();
        prop_assert!(all.contains(&text_a), "A's content vanished: {:?}", all);
        prop_assert!(all.contains(&text_b), "B's content vanished: {:?}", all);
    }

    /// Syncing a converged replica must never produce further changes — the
    /// engine has to reach a fixed point rather than oscillating.
    #[test]
    fn sync_reaches_a_fixed_point(ops in prop::collection::vec(op_strategy(), 1..8)) {
        let s = TestServer::start();
        let key = s.workspace();
        let a = Replica::create(&s, &key, "prop");
        for op in &ops { apply(&a, op); }

        // Sync until quiet, then assert stability.
        for _ in 0..5 { if !a.sync().changed { break; } }
        prop_assert!(!a.sync().changed, "converged replica must not keep changing");
        prop_assert!(!a.sync().changed);
    }
}
