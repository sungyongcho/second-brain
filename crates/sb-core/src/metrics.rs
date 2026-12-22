//! Best-effort local observability in `metrics.sqlite` (`synchronous = NORMAL`,
//! `busy_timeout = 100`).
//!
//! - `calls` counts calls per UTC day, transport, bounded client label, tool name and outcome:
//!   `ok`, `empty` for a lookup that found nothing, or `refused` or `error` with its code.
//! - `note_stats` counts reads and writes per Vault path; a move carries a path's counts to its
//!   new path and a removal drops its row.
//! - Nothing here stores a query string, a note body or any free text a caller supplies: tool
//!   names come from the binary's fixed command and tool sets, client labels are normalized to
//!   [`Client`], and paths are Vault paths.
//! - Every write is best effort. Opening `metrics.sqlite` and writing share one 100 ms budget
//!   ([`DEADLINE`]); when it runs out (or any other error occurs), the call returns and a
//!   dropped-event counter grows; the counter is kept per state directory in the process and
//!   folded into `meta.dropped_events` by the next write that succeeds.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::session;
use crate::storage::{self, Db, Storage, with_immediate_tx};

/// How long one metrics write may take before it is dropped.
pub const DEADLINE: Duration = Duration::from_millis(100);

/// The transport a call arrived on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub enum Transport {
    Cli,
    McpStdio,
    Hook,
    Ui,
}

impl Transport {
    pub fn as_str(self) -> &'static str {
        match self {
            Transport::Cli => "cli",
            Transport::McpStdio => "mcp_stdio",
            Transport::Hook => "hook",
            Transport::Ui => "ui",
        }
    }
}

/// The bounded client labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub enum Client {
    ClaudeCode,
    Codex,
    Antigravity,
    Devin,
    Cursor,
    Grok,
    Opencode,
    /// The provider of an audit run, whichever client it is.
    Audit,
    Cli,
    Ui,
    Unknown,
}

impl Client {
    pub const ALL: [Client; 11] = [
        Client::ClaudeCode,
        Client::Codex,
        Client::Antigravity,
        Client::Devin,
        Client::Cursor,
        Client::Grok,
        Client::Opencode,
        Client::Audit,
        Client::Cli,
        Client::Ui,
        Client::Unknown,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Client::ClaudeCode => "claude-code",
            Client::Codex => "codex",
            Client::Antigravity => "antigravity",
            Client::Devin => "devin",
            Client::Cursor => "cursor",
            Client::Grok => "grok",
            Client::Opencode => "opencode",
            Client::Audit => "audit",
            Client::Cli => "cli",
            Client::Ui => "ui",
            Client::Unknown => "unknown",
        }
    }

    /// Normalizes a free-form client name (a `--client` value or an MCP `clientInfo.name`) to
    /// a bounded label; anything unrecognized is [`Client::Unknown`].
    pub fn normalize(label: &str) -> Client {
        let lower: String = label
            .trim()
            .chars()
            .map(|c| match c.to_ascii_lowercase() {
                '_' | ' ' | '.' => '-',
                c => c,
            })
            .collect();
        if let Some(found) = Client::ALL.into_iter().find(|c| c.as_str() == lower) {
            return found;
        }
        let has = |needle: &str| lower.contains(needle);
        if has("claude") {
            Client::ClaudeCode
        } else if has("codex") {
            Client::Codex
        } else if has("antigravity") || has("gemini") {
            Client::Antigravity
        } else if has("devin") {
            Client::Devin
        } else if has("cursor") {
            Client::Cursor
        } else if has("grok") {
            Client::Grok
        } else if has("opencode") {
            Client::Opencode
        } else {
            Client::Unknown
        }
    }
}

/// Whether a tool label is safe to store: a short lower-case identifier.
pub fn valid_tool(tool: &str) -> bool {
    !tool.is_empty()
        && tool.len() <= 32
        && tool
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// What became of a call. A code comes from the binary's own sets, never from a caller's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallOutcome {
    /// The call answered.
    Ok,
    /// A lookup answered that it found nothing.
    Empty,
    /// Second Brain declined the call: a stale revision, a gate, a judged document.
    Refused(String),
    /// The call failed, a request of the wrong shape included.
    Error(String),
}

impl CallOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            CallOutcome::Ok => "ok",
            CallOutcome::Empty => "empty",
            CallOutcome::Refused(_) => "refused",
            CallOutcome::Error(_) => "error",
        }
    }

    /// The code of a refusal or an error, empty when it has none; one that is no short
    /// identifier is stored as `other`.
    fn code(&self) -> &str {
        match self {
            CallOutcome::Ok | CallOutcome::Empty => "",
            CallOutcome::Refused(code) | CallOutcome::Error(code) => {
                if code.is_empty() || valid_tool(code) {
                    code
                } else {
                    "other"
                }
            }
        }
    }
}

/// Moves the counters of `usage_stats`, which earlier builds kept without an outcome, into
/// `calls` and drops the table. A failed call of that time has no code.
pub(crate) fn adopt_usage_stats(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    let old: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'usage_stats')",
        [],
        |r| r.get(0),
    )?;
    if !old {
        return Ok(());
    }
    tx.execute_batch(
        "INSERT INTO calls(day, transport, client, tool, outcome, calls, total_ms) \
             SELECT day, transport, client, tool, 'ok', ok_count, total_ms \
             FROM usage_stats WHERE ok_count > 0 \
             ON CONFLICT DO UPDATE SET calls = calls + excluded.calls, \
                 total_ms = total_ms + excluded.total_ms; \
         INSERT INTO calls(day, transport, client, tool, outcome, calls, total_ms) \
             SELECT day, transport, client, tool, 'error', err_count, \
                 CASE WHEN ok_count = 0 THEN total_ms ELSE 0 END \
             FROM usage_stats WHERE err_count > 0 \
             ON CONFLICT DO UPDATE SET calls = calls + excluded.calls, \
                 total_ms = total_ms + excluded.total_ms; \
         DROP TABLE usage_stats;",
    )
}

fn dropped_map() -> &'static Mutex<HashMap<PathBuf, u64>> {
    static DROPPED: OnceLock<Mutex<HashMap<PathBuf, u64>>> = OnceLock::new();
    DROPPED.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The UTC day of a UNIX timestamp, `YYYY-MM-DD`.
pub fn day_of(at: f64) -> String {
    crate::documents::time::Date::utc(at).to_string()
}

/// The metrics database of one Vault's state directory.
#[derive(Debug, Clone)]
pub struct Metrics {
    storage: Storage,
}

impl Metrics {
    pub fn new(storage: Storage) -> Metrics {
        Metrics { storage }
    }

    /// The metrics of the Vault at `vault_path`, when its Vault id exists (read from files
    /// only: no Git call). `None` before the Vault was ever indexed or written.
    pub fn for_vault(
        state_path: &std::path::Path,
        vault_path: &std::path::Path,
    ) -> Option<Metrics> {
        let (_, common) = crate::view::fs_git_dirs(vault_path)?;
        let vault_id = crate::view::stored_vault_id(&common)?;
        Some(Metrics::new(Storage {
            state_path: state_path.to_owned(),
            vault_id,
        }))
    }

    fn drop_event(&self) {
        if let Ok(mut map) = dropped_map().lock() {
            *map.entry(self.storage.state_path.clone()).or_default() += 1;
        }
    }

    /// Runs one best-effort write; on failure counts a dropped event and returns `false`.
    fn record(
        &self,
        work: impl FnOnce(&rusqlite::Transaction<'_>) -> rusqlite::Result<()>,
    ) -> bool {
        self.record_by(Instant::now() + DEADLINE, work)
    }

    /// [`Metrics::record`] against a fixed deadline: opening `metrics.sqlite` and the write
    /// share one [`DEADLINE`] budget, and the write waits only for what the open left.
    fn record_by(
        &self,
        deadline: Instant,
        work: impl FnOnce(&rusqlite::Transaction<'_>) -> rusqlite::Result<()>,
    ) -> bool {
        let wrote = self
            .storage
            .open_within(Db::Metrics, deadline)
            .and_then(|mut conn| {
                conn.busy_timeout(storage::remaining(deadline)?)?;
                let pending = dropped_map()
                    .lock()
                    .ok()
                    .and_then(|mut m| m.remove(&self.storage.state_path))
                    .unwrap_or(0);
                let result = with_immediate_tx(&mut conn, |tx| {
                    work(tx)?;
                    if pending > 0 {
                        tx.execute(
                            "UPDATE meta SET value = CAST(value AS INTEGER) + ?1 \
                         WHERE key = 'dropped_events'",
                            [pending as i64],
                        )?;
                    }
                    Ok(())
                });
                if result.is_err()
                    && pending > 0
                    && let Ok(mut map) = dropped_map().lock()
                {
                    *map.entry(self.storage.state_path.clone()).or_default() += pending;
                }
                result
            });
        if wrote.is_err() {
            self.drop_event();
            return false;
        }
        true
    }

    /// Counts one call. A tool label that is not a short identifier is stored as `other`.
    pub fn record_call(
        &self,
        transport: Transport,
        client: Client,
        tool: &str,
        outcome: &CallOutcome,
        elapsed: Duration,
    ) -> bool {
        self.record_call_by(
            Instant::now() + DEADLINE,
            transport,
            client,
            tool,
            outcome,
            elapsed,
        )
    }

    /// [`Metrics::record_call`] against a given deadline (tests use a nearly spent one).
    #[doc(hidden)]
    pub fn record_call_by(
        &self,
        deadline: Instant,
        transport: Transport,
        client: Client,
        tool: &str,
        outcome: &CallOutcome,
        elapsed: Duration,
    ) -> bool {
        let tool = if valid_tool(tool) { tool } else { "other" };
        let day = day_of(session::now());
        let ms = elapsed.as_millis().min(i64::MAX as u128) as i64;
        self.record_by(deadline, |tx| {
            tx.execute(
                "INSERT INTO calls(day, transport, client, tool, outcome, code, calls, total_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7) \
                 ON CONFLICT(day, transport, client, tool, outcome, code) DO UPDATE SET \
                     calls = calls + 1, \
                     total_ms = total_ms + excluded.total_ms",
                params![
                    day,
                    transport.as_str(),
                    client.as_str(),
                    tool,
                    outcome.as_str(),
                    outcome.code(),
                    ms
                ],
            )?;
            Ok(())
        })
    }

    /// Counts one read of each path.
    pub fn record_reads(&self, paths: &[String]) -> bool {
        if paths.is_empty() {
            return true;
        }
        let at = session::now();
        self.record(|tx| {
            for path in paths {
                tx.execute(
                    "INSERT INTO note_stats(path, read_count, last_read_at) VALUES (?1, 1, ?2) \
                     ON CONFLICT(path) DO UPDATE SET read_count = read_count + 1, \
                         last_read_at = excluded.last_read_at",
                    params![path, at],
                )?;
            }
            Ok(())
        })
    }

    /// Counts a committed turn: one write per written path, each move's counts carried to its
    /// new path, each removed path's row dropped.
    pub fn record_writes(
        &self,
        written: &[String],
        moves: &BTreeMap<String, String>,
        removed: &[String],
    ) -> bool {
        let at = session::now();
        self.record(|tx| {
            for (from, to) in moves {
                let old: Option<(i64, i64, Option<f64>, Option<f64>)> = tx
                    .query_row(
                        "SELECT read_count, write_count, last_read_at, last_written_at \
                         FROM note_stats WHERE path = ?1",
                        [from],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()?;
                if let Some((reads, writes, read_at, written_at)) = old {
                    tx.execute(
                        "INSERT INTO note_stats(path, read_count, write_count, last_read_at, \
                             last_written_at) VALUES (?1, ?2, ?3, ?4, ?5) \
                         ON CONFLICT(path) DO UPDATE SET \
                             read_count = read_count + excluded.read_count, \
                             write_count = write_count + excluded.write_count, \
                             last_read_at = max(coalesce(last_read_at, 0), coalesce(excluded.last_read_at, 0)), \
                             last_written_at = max(coalesce(last_written_at, 0), coalesce(excluded.last_written_at, 0))",
                        params![to, reads, writes, read_at, written_at],
                    )?;
                    tx.execute("DELETE FROM note_stats WHERE path = ?1", [from])?;
                }
            }
            for path in removed {
                tx.execute("DELETE FROM note_stats WHERE path = ?1", [path])?;
            }
            for path in written {
                tx.execute(
                    "INSERT INTO note_stats(path, write_count, last_written_at) VALUES (?1, 1, ?2) \
                     ON CONFLICT(path) DO UPDATE SET write_count = write_count + 1, \
                         last_written_at = excluded.last_written_at",
                    params![path, at],
                )?;
            }
            Ok(())
        })
    }

    /// Opens `metrics.sqlite` read-only, when it exists and this build has written to it: the
    /// first counted call brings the file of an earlier build up to date.
    pub fn open_read_only(&self) -> Option<Connection> {
        if !self
            .storage
            .state_path
            .join(Db::Metrics.file_name())
            .is_file()
        {
            return None;
        }
        let conn = self.storage.open_read_only(Db::Metrics).ok()?;
        conn.prepare("SELECT outcome FROM calls LIMIT 0").ok()?;
        Some(conn)
    }
}

/// Calls of one client and tool over a window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct UsageRow {
    pub client: String,
    pub tool: String,
    pub transport: String,
    /// Calls that answered, the empty answers among them.
    pub ok: i64,
    /// Lookups that found nothing.
    pub empty: i64,
    pub refused: i64,
    pub errors: i64,
    pub total_ms: i64,
}

impl UsageRow {
    pub fn calls(&self) -> i64 {
        self.ok + self.refused + self.errors
    }
}

/// How often a tool found nothing, was refused or failed, by code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OutcomeRow {
    pub tool: String,
    /// `empty`, `refused` or `error`.
    pub outcome: String,
    pub code: String,
    pub calls: i64,
}

/// One note's counters.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NoteCount {
    pub path: String,
    pub reads: i64,
    pub writes: i64,
}

/// What `metrics.sqlite` holds, for `status`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct UsageSummary {
    pub available: bool,
    pub calls_7d: i64,
    pub calls_30d: i64,
    pub last_7d: Vec<UsageRow>,
    /// The empty answers, refusals and errors of the last seven days, most first.
    pub outcomes_7d: Vec<OutcomeRow>,
    pub last_30d: Vec<UsageRow>,
    pub dropped_events: i64,
    pub top_read: Vec<NoteCount>,
}

fn window(conn: &Connection, since: &str) -> rusqlite::Result<Vec<UsageRow>> {
    let mut stmt = conn.prepare(
        "SELECT client, tool, transport, \
             sum(CASE WHEN outcome IN ('ok', 'empty') THEN calls ELSE 0 END), \
             sum(CASE WHEN outcome = 'empty' THEN calls ELSE 0 END), \
             sum(CASE WHEN outcome = 'refused' THEN calls ELSE 0 END), \
             sum(CASE WHEN outcome = 'error' THEN calls ELSE 0 END), \
             sum(total_ms) \
         FROM calls WHERE day >= ?1 GROUP BY client, tool, transport \
         ORDER BY sum(calls) DESC, client, tool, transport",
    )?;
    stmt.query_map([since], |r| {
        Ok(UsageRow {
            client: r.get(0)?,
            tool: r.get(1)?,
            transport: r.get(2)?,
            ok: r.get(3)?,
            empty: r.get(4)?,
            refused: r.get(5)?,
            errors: r.get(6)?,
            total_ms: r.get(7)?,
        })
    })?
    .collect()
}

fn outcomes(conn: &Connection, since: &str) -> rusqlite::Result<Vec<OutcomeRow>> {
    let mut stmt = conn.prepare(
        "SELECT tool, outcome, code, sum(calls) FROM calls \
         WHERE day >= ?1 AND outcome <> 'ok' GROUP BY tool, outcome, code \
         ORDER BY sum(calls) DESC, tool, outcome, code",
    )?;
    stmt.query_map([since], |r| {
        Ok(OutcomeRow {
            tool: r.get(0)?,
            outcome: r.get(1)?,
            code: r.get(2)?,
            calls: r.get(3)?,
        })
    })?
    .collect()
}

/// Reads the usage of the last 7 and 30 days (UTC days, today included), the dropped-event
/// counter and the most-read notes.
pub fn summary(conn: &Connection, now: f64, top: usize) -> rusqlite::Result<UsageSummary> {
    let since = |days: f64| day_of(now - (days - 1.0) * 86_400.0);
    let last_7d = window(conn, &since(7.0))?;
    let outcomes_7d = outcomes(conn, &since(7.0))?;
    let last_30d = window(conn, &since(30.0))?;
    let dropped_events: i64 = conn
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'dropped_events'",
            [],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0);
    let mut stmt = conn.prepare(
        "SELECT path, read_count, write_count FROM note_stats WHERE read_count > 0 \
         ORDER BY read_count DESC, path LIMIT ?1",
    )?;
    let top_read = stmt
        .query_map([top as i64], |r| {
            Ok(NoteCount {
                path: r.get(0)?,
                reads: r.get(1)?,
                writes: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let total = |rows: &[UsageRow]| rows.iter().map(UsageRow::calls).sum();
    Ok(UsageSummary {
        available: true,
        calls_7d: total(&last_7d),
        calls_30d: total(&last_30d),
        last_7d,
        outcomes_7d,
        last_30d,
        dropped_events,
        top_read,
    })
}

/// The paths `note_stats` has read at least once.
pub fn read_paths(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT path FROM note_stats WHERE read_count > 0")?;
    stmt.query_map([], |r| r.get(0))?.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_labels_are_bounded() {
        assert_eq!(Client::normalize("claude-code"), Client::ClaudeCode);
        assert_eq!(Client::normalize("Claude Code"), Client::ClaudeCode);
        assert_eq!(Client::normalize("codex-mcp-client"), Client::Codex);
        assert_eq!(Client::normalize("OpenCode"), Client::Opencode);
        assert_eq!(Client::normalize("cli"), Client::Cli);
        assert_eq!(Client::normalize("something else"), Client::Unknown);
        assert_eq!(Client::normalize(""), Client::Unknown);
    }

    #[test]
    fn tool_labels_are_short_identifiers() {
        assert!(valid_tool("search_vault"));
        assert!(valid_tool("mcp-docs"));
        assert!(!valid_tool("how does the lock work"));
        assert!(!valid_tool(""));
        assert!(!valid_tool(&"a".repeat(33)));
    }

    #[test]
    fn days_are_utc() {
        assert_eq!(day_of(0.0), "1970-01-01");
        assert_eq!(day_of(86_400.0 * 365.0), "1971-01-01");
    }
}
