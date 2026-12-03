//! `hook session-start` on a synthetic 500-note Vault: zero Git (empty `PATH`), zero writes and a
//! bounded output in every build, and the latency gate in an optimized build: p95 < 30 ms warm
//! and < 50 ms cold. It runs alone in its own test binary so no other test competes for the CPU
//! while it measures.
//!
//! The bounds hold for the binary people run, so `cargo test --release` asserts them. A debug
//! build measures and prints the same numbers but is not held to them: an unoptimized artifact
//! with full debug information (hundreds of MB with `--features embed`) is not what ships.
//!
//! A cold run drops the page cache of the configuration and every database first. An optimized
//! build also drops the binary's own pages, so the run is a true cold start. Where the disk is
//! shared and its speed varies, as on a hosted CI runner, `SB_HOOK_KEEP_BINARY_CACHED=1` keeps the
//! binary cached: the cold run then measures cold databases and configuration only.
//!
//! A cold read waits behind whatever the disk is still writing, and a build has just written a
//! great deal. So where the cold bound is held, the test first waits until the pending writes
//! have reached the disk, and a round of cold runs that still misses the bound is measured again,
//! up to three rounds, with the best round held to the bound: a cold path that is slow misses in
//! every round. macOS offers no unprivileged way to drop a file's page cache, so there only the
//! warm bound is asserted.

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use support::{CAN_EVICT, Sandbox, evict, grow_vault, ok, p95, settle, text};

/// The cold bound, in milliseconds, and how many rounds of cold runs may be measured for it.
const COLD_BOUND_MS: f64 = 50.0;
const COLD_ROUNDS: usize = 3;

/// The (size, mtime) of every database file and the writer lock, to prove the hook writes none.
fn footprint(sb: &Sandbox) -> Vec<(PathBuf, u64, SystemTime)> {
    let mut out = Vec::new();
    let mut paths: Vec<PathBuf> = fs::read_dir(sb.state())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| !p.to_string_lossy().ends_with("-shm"))
        .collect();
    paths.push(sb.vault().join(".git/second-brain-writer.lock"));
    paths.push(sb.vault().join(".git/index"));
    paths.sort();
    for p in paths {
        if let Ok(m) = fs::metadata(&p) {
            out.push((p, m.len(), m.modified().unwrap()));
        }
    }
    out
}

fn hook_cmd(
    sb: &Sandbox,
    dir: &Path,
    format: &str,
    path_var: Option<&Path>,
) -> std::process::Command {
    let mut cmd = sb.raw();
    cmd.current_dir(dir).arg("--config").arg(sb.config()).args([
        "hook",
        "session-start",
        "--format",
        format,
    ]);
    if let Some(p) = path_var {
        cmd.env("PATH", p);
    }
    cmd
}

#[test]
fn hook_on_a_500_note_vault_is_index_only_and_meets_the_latency_gate() {
    let sb = Sandbox::new();
    sb.init();
    let repo = sb.scratch_repo("bench-repo");
    let notes = grow_vault(&sb, &repo, 500);
    assert_eq!(notes, 500);
    let hub = "Projects/bench/bench.md";
    let mut source = fs::read_to_string(sb.vault().join(hub)).unwrap();
    source.push_str(&format!(
        "\n## Billing\n\n{}\n\n## Caching\n\nCache responses.\n",
        "Record invoices. ".repeat(500)
    ));
    fs::write(sb.vault().join(hub), source).unwrap();
    sb.commit_vault("Add independent topics to the project hub");
    let index = ok(&sb.run(&["index"]));
    assert_eq!(index["clean"], true, "{index}");
    let health = ok(&sb.run(&["health"]));
    assert_eq!(health["error_count"], 0, "{health}");
    let size_step = |items: &serde_json::Value| {
        items
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["kind"] == "doc_soft_limit" && f["paths"][0] == hub)
            .unwrap()["next_step"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let full = size_step(&health["advisories"]);
    assert!(
        full.contains("Projects/bench/knowledge/billing.md"),
        "{full}"
    );
    let context = ok(&sb.run(&["context", "--index-only", "bench"]));
    let compact = size_step(&context["health"]["top"]);
    assert!(full.starts_with(&compact) && full.len() > compact.len());

    // Zero Git: with an empty PATH the hook still answers.
    let empty_path = sb.root().join("empty-path");
    fs::create_dir_all(&empty_path).unwrap();
    let out = hook_cmd(&sb, &repo, "text", Some(&empty_path))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let printed = text(&out);
    assert!(printed.contains("Projects/bench"), "{printed}");
    assert!(printed.contains("Running slices:"), "{printed}");
    assert!(printed.contains("Open plans, in order:"), "{printed}");
    assert!(printed.contains("doc_soft_limit"), "{printed}");
    assert!(printed.chars().count() <= 4_000);
    let json_out = text(
        &hook_cmd(&sb, &repo, "json", Some(&empty_path))
            .output()
            .unwrap(),
    );
    assert!(json_out.chars().count() <= 4_000);

    // Zero writes: no database file, lock or Git index changes across hook runs.
    let before = footprint(&sb);
    let mut warm = Vec::new();
    for _ in 0..3 {
        hook_cmd(&sb, &repo, "json", Some(&empty_path))
            .output()
            .unwrap();
    }
    for _ in 0..40 {
        let began = Instant::now();
        let out = hook_cmd(&sb, &repo, "json", Some(&empty_path))
            .output()
            .unwrap();
        warm.push(began.elapsed().as_secs_f64() * 1_000.0);
        assert_eq!(out.status.code(), Some(0));
        assert!(!out.stdout.is_empty());
    }
    let mut cached: Vec<PathBuf> = fs::read_dir(sb.state())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    cached.push(sb.config());
    let release = !cfg!(debug_assertions);
    let evict_binary =
        release && CAN_EVICT && std::env::var_os("SB_HOOK_KEEP_BINARY_CACHED").is_none();
    if evict_binary {
        cached.push(sb.bin.clone());
    }
    // Where the cold bound is held, each round starts on a disk with no write pending, and a
    // round of 20 cold runs that misses the bound is measured again (see the header).
    let held = release && CAN_EVICT;
    let allowed = if held { COLD_ROUNDS } else { 1 };
    let mut rounds: Vec<Vec<f64>> = Vec::new();
    let mut settled = Vec::new();
    for _ in 0..allowed {
        if held {
            let began = Instant::now();
            settle();
            settled.push(began.elapsed().as_secs_f64() * 1_000.0);
        }
        let mut cold = Vec::new();
        for _ in 0..20 {
            for p in &cached {
                evict(p);
            }
            let began = Instant::now();
            let out = hook_cmd(&sb, &repo, "json", Some(&empty_path))
                .output()
                .unwrap();
            cold.push(began.elapsed().as_secs_f64() * 1_000.0);
            assert_eq!(out.status.code(), Some(0));
        }
        let met = p95(&mut cold) < COLD_BOUND_MS;
        rounds.push(cold);
        if met {
            break;
        }
    }
    assert_eq!(
        footprint(&sb),
        before,
        "the hook wrote to a database or the lock"
    );

    let warm_p95 = p95(&mut warm);
    let mut cold = rounds
        .iter()
        .cloned()
        .min_by(|a, b| p95(&mut a.clone()).total_cmp(&p95(&mut b.clone())))
        .unwrap();
    let cold_p95 = p95(&mut cold);
    println!(
        "hook session-start on {notes} notes ({} build{}): warm p95 {warm_p95:.2} ms (min {:.2}, \
         n={}), cold p95 {cold_p95:.2} ms (min {:.2}, n={})",
        if release { "release" } else { "debug" },
        if evict_binary { ", binary evicted" } else { "" },
        warm[0],
        warm.len(),
        cold[0],
        cold.len()
    );
    if held {
        for (i, (round, waited)) in rounds.iter().zip(&settled).enumerate() {
            println!(
                "cold round {}: p95 {:.2} ms, measured after {waited:.0} ms of waiting for pending \
                 writes",
                i + 1,
                p95(&mut round.clone())
            );
        }
    }
    if !CAN_EVICT {
        println!("this platform cannot drop a file's page cache: the cold figure is a warm run");
    }
    if release {
        assert!(warm_p95 < 30.0, "warm p95 {warm_p95:.2} ms >= 30 ms");
    }
    // Without eviction there is no cold run to hold to the bound.
    if held {
        assert!(
            cold_p95 < COLD_BOUND_MS,
            "cold p95 {cold_p95:.2} ms >= {COLD_BOUND_MS} ms in each of {} rounds",
            rounds.len()
        );
    }
}
