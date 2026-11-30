//! `metrics.sqlite`: best effort under contention, dropped-event accounting, and `note_stats`
//! following moves and removals.

mod support;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use sb_core::metrics::{self, Client, Metrics, Transport};
use sb_core::storage::Db;
use support::*;

fn dropped(fx: &Fixture) -> i64 {
    fx.db(Db::Metrics)
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'dropped_events'",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn a_locked_metrics_database_drops_the_event_without_failing() {
    let fx = Fixture::corpus(&[]);
    let conn = fx.db(Db::Metrics);
    let metrics = Metrics::new(fx.core().storage().unwrap());
    assert!(metrics.record_call(Transport::Cli, Client::Cli, "health", true, Duration::ZERO));
    let holder = fx.db(Db::Metrics);
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let began = Instant::now();
    let wrote = metrics.record_call(
        Transport::McpStdio,
        Client::Codex,
        "search_vault",
        true,
        Duration::from_millis(3),
    );
    assert!(!wrote);
    assert!(
        began.elapsed() < Duration::from_secs(2),
        "best effort must not block: {:?}",
        began.elapsed()
    );
    holder.execute_batch("COMMIT").unwrap();
    drop(holder);
    assert_eq!(
        dropped(&fx),
        0,
        "the drop is held in the process until a write succeeds"
    );
    assert!(metrics.record_call(Transport::Cli, Client::Cli, "health", false, Duration::ZERO));
    assert_eq!(dropped(&fx), 1);
    let summary = metrics::summary(&conn, sb_core::session::now(), 5).unwrap();
    assert_eq!(summary.dropped_events, 1);
    assert_eq!(summary.calls_7d, 2);
    let health = summary.last_7d.iter().find(|r| r.tool == "health").unwrap();
    assert_eq!((health.ok, health.errors), (1, 1));
    assert!(summary.last_7d.iter().all(|r| r.tool != "search_vault"));
}

#[test]
fn note_stats_follow_moves_and_removals_and_free_text_never_lands() {
    let fx = Fixture::corpus(&[]);
    let conn = fx.db(Db::Metrics);
    let metrics = Metrics::new(fx.core().storage().unwrap());
    let a = "Notes/a.md".to_owned();
    let b = "Notes/b.md".to_owned();
    assert!(metrics.record_reads(&[a.clone(), a.clone(), b.clone()]));
    assert!(metrics.record_writes(
        &["Notes/c.md".to_owned()],
        &BTreeMap::from([(a.clone(), "Notes/moved.md".to_owned())]),
        std::slice::from_ref(&b),
    ));
    // A free-form tool label is never stored.
    assert!(metrics.record_call(
        Transport::Cli,
        Client::normalize("my private client"),
        "how does the writer lock work",
        true,
        Duration::ZERO
    ));
    let rows: Vec<(String, i64, i64)> = conn
        .prepare("SELECT path, read_count, write_count FROM note_stats ORDER BY path")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![
            ("Notes/c.md".to_owned(), 0, 1),
            ("Notes/moved.md".to_owned(), 2, 0)
        ]
    );
    let usage: Vec<(String, String)> = conn
        .prepare("SELECT client, tool FROM usage_stats")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(usage, vec![("unknown".to_owned(), "other".to_owned())]);
}

#[test]
fn opening_and_writing_share_one_deadline() {
    let fx = Fixture::corpus(&[]);
    let conn = fx.db(Db::Metrics);
    let metrics = Metrics::new(fx.core().storage().unwrap());
    assert!(metrics.record_call(Transport::Cli, Client::Cli, "health", true, Duration::ZERO));
    // A spent budget writes nothing and counts the drop, even with no contention.
    let spent = Instant::now();
    assert!(!metrics.record_call_by(
        spent,
        Transport::Cli,
        Client::Cli,
        "rules",
        true,
        Duration::ZERO
    ));
    // Under contention the write waits only for what is left of the budget, not a fresh
    // 100 ms timeout after the open. A loaded machine can stall any one attempt for longer than
    // that, so the fastest of a few attempts is held to the bound: a fresh timeout would slow
    // every one of them.
    const ATTEMPTS: u32 = 5;
    let holder = fx.db(Db::Metrics);
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let waits: Vec<Duration> = (0..ATTEMPTS)
        .map(|_| {
            let began = Instant::now();
            let deadline = began + Duration::from_millis(15);
            assert!(!metrics.record_call_by(
                deadline,
                Transport::Cli,
                Client::Cli,
                "context",
                true,
                Duration::ZERO
            ));
            began.elapsed()
        })
        .collect();
    let fastest = waits.iter().min().unwrap();
    assert!(
        *fastest < metrics::DEADLINE - Duration::from_millis(30),
        "the remaining budget bounds the wait: {waits:?}"
    );
    holder.execute_batch("COMMIT").unwrap();
    drop(holder);
    assert!(metrics.record_call(Transport::Cli, Client::Cli, "health", true, Duration::ZERO));
    // The spent budget and every contended attempt were dropped and counted.
    assert_eq!(dropped(&fx), 1 + i64::from(ATTEMPTS));
    let summary = metrics::summary(&conn, sb_core::session::now(), 5).unwrap();
    assert!(
        summary
            .last_7d
            .iter()
            .all(|r| r.tool != "rules" && r.tool != "context")
    );
}
