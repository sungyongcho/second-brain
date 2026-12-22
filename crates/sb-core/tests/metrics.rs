//! `metrics.sqlite`: best effort under contention, dropped-event accounting, and `note_stats`
//! following moves and removals.

mod support;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use sb_core::metrics::{self, CallOutcome, Client, Metrics, Transport};
use sb_core::storage::Db;
use support::*;

/// Time enough for a call whose row is asserted: within the budget of a real call, 100 ms, a slow
/// disk may drop it by design.
fn patient() -> Instant {
    Instant::now() + Duration::from_secs(30)
}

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
    assert!(metrics.record_call(
        Transport::Cli,
        Client::Cli,
        "health",
        &CallOutcome::Ok,
        Duration::ZERO
    ));
    let holder = fx.db(Db::Metrics);
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let began = Instant::now();
    let wrote = metrics.record_call(
        Transport::McpStdio,
        Client::Codex,
        "search_vault",
        &CallOutcome::Ok,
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
    assert!(metrics.record_call(
        Transport::Cli,
        Client::Cli,
        "health",
        &CallOutcome::Error("io".into()),
        Duration::ZERO
    ));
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
        &CallOutcome::Ok,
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
        .prepare("SELECT client, tool FROM calls")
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
    assert!(metrics.record_call(
        Transport::Cli,
        Client::Cli,
        "health",
        &CallOutcome::Ok,
        Duration::ZERO
    ));
    // A spent budget writes nothing and counts the drop, even with no contention.
    let spent = Instant::now();
    assert!(!metrics.record_call_by(
        spent,
        Transport::Cli,
        Client::Cli,
        "rules",
        &CallOutcome::Ok,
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
                &CallOutcome::Ok,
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
    assert!(metrics.record_call(
        Transport::Cli,
        Client::Cli,
        "health",
        &CallOutcome::Ok,
        Duration::ZERO
    ));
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

/// What a call came to is kept beside its count, so one query tells how many searches found
/// nothing, which code refused the writes and which calls were the audit's.
#[test]
fn outcomes_and_the_audits_own_calls_are_counted_apart() {
    let fx = Fixture::corpus(&[]);
    let conn = fx.db(Db::Metrics);
    let metrics = Metrics::new(fx.core().storage().unwrap());
    let call = |client, tool, outcome: CallOutcome| {
        assert!(metrics.record_call_by(
            patient(),
            Transport::McpStdio,
            client,
            tool,
            &outcome,
            Duration::ZERO
        ));
    };
    let refused = |code: &str| CallOutcome::Refused(code.into());
    call(Client::Codex, "search_vault", CallOutcome::Ok);
    call(Client::Codex, "search_vault", CallOutcome::Empty);
    call(Client::Codex, "write", refused("stale"));
    call(Client::Codex, "write", refused("stale"));
    call(Client::Codex, "write", refused("judged"));
    call(Client::Audit, "search_vault", CallOutcome::Empty);
    // A code that is no short identifier could hold a caller's words.
    call(
        Client::Codex,
        "write",
        CallOutcome::Error("no such file: a".into()),
    );

    let counted = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
    let recent = "SELECT sum(calls) FROM calls WHERE day > date('now', '-7 days')";
    assert_eq!(
        counted(&format!(
            "{recent} AND tool = 'search_vault' AND outcome = 'empty'"
        )),
        2
    );
    assert_eq!(
        counted(&format!("{recent} AND tool = 'write' AND code = 'stale'")),
        2
    );
    assert_eq!(counted(&format!("{recent} AND client = 'audit'")), 1);
    assert_eq!(counted(&format!("{recent} AND code = 'other'")), 1);

    let summary = metrics::summary(&conn, sb_core::session::now(), 5).unwrap();
    assert_eq!(summary.calls_7d, 7);
    let row = |tool: &str| {
        let row = summary
            .last_7d
            .iter()
            .find(|r| r.tool == tool && r.client == "codex");
        let row = row.unwrap();
        (row.ok, row.empty, row.refused, row.errors)
    };
    assert_eq!(row("search_vault"), (2, 1, 0, 0));
    assert_eq!(row("write"), (0, 0, 3, 1));
    let outcomes: Vec<String> = summary
        .outcomes_7d
        .iter()
        .map(|o| format!("{} {} {} {}", o.tool, o.outcome, o.code, o.calls))
        .collect();
    assert_eq!(
        outcomes,
        [
            "search_vault empty  2",
            "write refused stale 2",
            "write error other 1",
            "write refused judged 1",
        ]
    );
}

/// The counters of an earlier build carry over on the first call this build counts; until then a
/// reader finds no counters rather than an error.
#[test]
fn the_counters_of_an_earlier_build_carry_over() {
    let fx = Fixture::corpus(&[]);
    let conn = fx.db(Db::Metrics);
    let day = metrics::day_of(sb_core::session::now());
    conn.execute_batch(&format!(
        "DROP TABLE calls;
         CREATE TABLE usage_stats (day TEXT NOT NULL, transport TEXT NOT NULL, client TEXT NOT NULL,
             tool TEXT NOT NULL, ok_count INTEGER NOT NULL DEFAULT 0,
             err_count INTEGER NOT NULL DEFAULT 0, total_ms INTEGER NOT NULL DEFAULT 0,
             PRIMARY KEY (day, transport, client, tool));
         INSERT INTO usage_stats VALUES ('{day}', 'cli', 'cli', 'search', 5, 2, 70),
                                        ('{day}', 'cli', 'cli', 'write', 0, 3, 30);"
    ))
    .unwrap();
    drop(conn);
    let metrics = Metrics::new(fx.core().storage().unwrap());
    assert!(metrics.open_read_only().is_none());
    assert!(metrics.record_call_by(
        patient(),
        Transport::Cli,
        Client::Cli,
        "search",
        &CallOutcome::Ok,
        Duration::ZERO
    ));
    let conn = metrics.open_read_only().unwrap();
    let summary = metrics::summary(&conn, sb_core::session::now(), 5).unwrap();
    let rows: Vec<_> = summary
        .last_7d
        .iter()
        .map(|r| (&*r.tool, r.ok, r.errors, r.total_ms))
        .collect();
    assert_eq!(rows, [("search", 6, 2, 70), ("write", 0, 3, 30)]);
    let left: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name = 'usage_stats'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(left, 0);
}
