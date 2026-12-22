//! Session identity and the `followups` a write turn records, closes and reaps.
//!
//! Identity precedence:
//!
//! 1. an explicit `--session <id>` or `SECOND_BRAIN_SESSION` (`boot_id = 'persistent'`);
//! 2. `CLAUDE_CODE_SESSION_ID` as `claude:<uuid>` (`boot_id = 'persistent'`);
//! 3. the calling process: `proc:<boot_id>:<pid>:<start_time>` from the host boot id and the
//!    parent process's `/proc/<pid>/stat` start time. Where the process cannot be inspected
//!    (no `/proc`, for example on macOS) the identity is `ttl:<uuid>`, drawn once per process,
//!    with no pid and no start time: a reused pid can never keep its followups alive, and the
//!    row is reaped by age alone.
//!
//! Reaping happens only inside write turns: an open followup of a non-persistent session expires
//! when its boot id is not the current boot, its `(pid, start_time)` process is gone, or it is
//! older than `followup_ttl_days`. Reopening a `(session, path)` resets `created_at` and clears
//! `closed_at`.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Transaction, params};

/// The boot id of a session that outlives processes.
pub const PERSISTENT: &str = "persistent";
/// The boot id when the host boot cannot be read.
pub const UNKNOWN_BOOT: &str = "unknown";
/// The longest accepted session id.
pub const MAX_SESSION_CHARS: usize = 256;

/// The variable T3 Code gives every agent of a thread, and since its nightly of 2026-12-22 the
/// terminals a person opens in that thread too.
pub const T3_THREAD: &str = "T3CODE_THREAD_ID";

/// Whether this is a terminal of T3 Code, where a person types. It names itself as the terminal
/// program there and in no shell of an agent it starts.
pub fn in_t3_terminal(env: &dyn Fn(&str) -> Option<String>) -> bool {
    env("TERM_PROGRAM").is_some_and(|name| name == "t3code")
}

/// Who writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionIdentity {
    pub session: String,
    pub boot_id: String,
    pub pid: Option<i64>,
    pub process_start_time: Option<i64>,
}

impl SessionIdentity {
    /// A session that outlives processes.
    pub fn persistent(session: &str) -> SessionIdentity {
        SessionIdentity {
            session: session.to_owned(),
            boot_id: PERSISTENT.to_owned(),
            pid: None,
            process_start_time: None,
        }
    }

    pub fn is_persistent(&self) -> bool {
        self.boot_id == PERSISTENT
    }

    /// Reconstructs a `SessionIdentity` from its stored session string when no live followup row
    /// carries the original process fields.
    pub fn from_stored(session: &str) -> SessionIdentity {
        if let Some(rest) = session.strip_prefix("proc:") {
            let mut parts = rest.rsplitn(3, ':');
            if let (Some(start), Some(pid), Some(boot)) = (parts.next(), parts.next(), parts.next())
                && !boot.is_empty()
                && let (Ok(pid), Ok(start)) = (pid.parse::<i64>(), start.parse::<i64>())
            {
                return SessionIdentity {
                    session: session.to_owned(),
                    boot_id: boot.to_owned(),
                    pid: Some(pid),
                    process_start_time: Some(start),
                };
            }
        }
        if session.starts_with("ttl:") {
            return SessionIdentity {
                session: session.to_owned(),
                boot_id: UNKNOWN_BOOT.to_owned(),
                pid: None,
                process_start_time: None,
            };
        }
        SessionIdentity::persistent(session)
    }
}

/// Where process facts come from (a `/proc` root, swappable in tests).
#[derive(Debug, Clone)]
pub struct ProcSource {
    pub root: PathBuf,
}

impl Default for ProcSource {
    fn default() -> ProcSource {
        ProcSource {
            root: PathBuf::from("/proc"),
        }
    }
}

impl ProcSource {
    /// The host boot id, `None` when it cannot be read.
    pub fn boot_id(&self) -> Option<String> {
        std::fs::read_to_string(self.root.join("sys/kernel/random/boot_id"))
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    fn stat_fields(&self, pid: i64) -> Option<Vec<String>> {
        let text = std::fs::read_to_string(self.root.join(pid.to_string()).join("stat")).ok()?;
        // The command name may hold spaces and parentheses: fields start after the last ')'.
        let (_, rest) = text.rsplit_once(')')?;
        Some(rest.split_whitespace().map(str::to_owned).collect())
    }

    /// A process's start time (`stat` field 22, in clock ticks since boot).
    pub fn start_time(&self, pid: i64) -> Option<i64> {
        self.stat_fields(pid)?.get(19)?.parse().ok()
    }

    /// A process's parent.
    pub fn parent(&self, pid: i64) -> Option<i64> {
        self.stat_fields(pid)?.get(1)?.parse().ok()
    }

    /// A process's name, as the kernel keeps it (at most 15 bytes).
    pub fn name(&self, pid: i64) -> Option<String> {
        let text = std::fs::read_to_string(self.root.join(pid.to_string()).join("stat")).ok()?;
        let (name, _) = text.split_once('(')?.1.rsplit_once(')')?;
        Some(name.to_owned())
    }

    /// Whether the process `pid` still runs with the same start time.
    pub fn alive(&self, pid: i64, start_time: Option<i64>) -> bool {
        match (self.start_time(pid), start_time) {
            (Some(now), Some(then)) => now == then,
            (Some(_), None) => true,
            (None, _) => !self.root.join("self").exists() && process_exists(pid),
        }
    }
}

fn process_exists(pid: i64) -> bool {
    // `kill(0, 0)` and `kill(-n, 0)` address process groups, never one process.
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 only checks the process exists and may be signalled.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn valid_session(text: &str) -> bool {
    !text.is_empty()
        && text.chars().count() <= MAX_SESSION_CHARS
        && !text.chars().any(char::is_control)
}

/// Resolves the session identity by precedence; `explicit` is `--session`, `env` reads the
/// environment, `parent_pid` is the process the identity is anchored to.
pub fn resolve(
    explicit: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
    proc: &ProcSource,
    parent_pid: i64,
) -> SessionIdentity {
    if let Some(id) = explicit
        .map(str::to_owned)
        .or_else(|| env("SECOND_BRAIN_SESSION"))
        .filter(|s| valid_session(s))
    {
        return SessionIdentity::persistent(&id);
    }
    if let Some(id) = env("CLAUDE_CODE_SESSION_ID").filter(|s| {
        !s.is_empty() && s.len() <= 128 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    }) {
        return SessionIdentity::persistent(&format!("claude:{id}"));
    }
    let boot = proc.boot_id();
    let start = proc.start_time(parent_pid);
    match (boot, start) {
        (Some(boot), Some(start)) => SessionIdentity {
            session: format!("proc:{boot}:{parent_pid}:{start}"),
            boot_id: boot,
            pid: Some(parent_pid),
            process_start_time: Some(start),
        },
        (boot, _) => SessionIdentity::ttl_only(boot),
    }
}

impl SessionIdentity {
    /// The identity of a process Core cannot inspect: `ttl:<uuid>`, without a pid or a start
    /// time, so only `followup_ttl_days` reaps its followups.
    /// The uuid is drawn once per process, so a long-running server proposes and withdraws as
    /// one session.
    pub fn ttl_only(boot: Option<String>) -> SessionIdentity {
        static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        let id = ID.get_or_init(|| {
            crate::storage::vault_id::new_uuid().unwrap_or_else(|_| {
                let nanos = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                format!("{nanos:x}-{}", std::process::id())
            })
        });
        SessionIdentity {
            session: format!("ttl:{id}"),
            boot_id: boot.unwrap_or_else(|| UNKNOWN_BOOT.to_owned()),
            pid: None,
            process_start_time: None,
        }
    }
}

/// The identity of the current process's parent, from the real environment and `/proc`.
pub fn current(explicit: Option<&str>) -> SessionIdentity {
    // SAFETY: getppid has no preconditions.
    let parent = i64::from(unsafe { libc::getppid() });
    resolve(
        explicit,
        &|k| std::env::var(k).ok(),
        &ProcSource::default(),
        parent,
    )
}

/// Seconds since the UNIX epoch, with fractions.
pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Opens (or reopens) one followup per path for a refused request.
pub fn record(
    tx: &Transaction<'_>,
    who: &SessionIdentity,
    request_id: &str,
    paths: &[String],
    code: &str,
    next_step: &str,
    at: f64,
) -> rusqlite::Result<()> {
    let mut seen = std::collections::BTreeSet::new();
    for path in paths.iter().filter(|p| seen.insert(p.as_str())) {
        tx.execute(
            "INSERT INTO followups(session, boot_id, pid, process_start_time, path, request_id, \
                 code, next_step, state, reason, created_at, closed_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'open', NULL, ?9, NULL) \
             ON CONFLICT(session, path) DO UPDATE SET boot_id = excluded.boot_id, \
                 pid = excluded.pid, process_start_time = excluded.process_start_time, \
                 request_id = excluded.request_id, code = excluded.code, \
                 next_step = excluded.next_step, state = 'open', reason = NULL, \
                 created_at = excluded.created_at, closed_at = NULL",
            params![
                who.session,
                who.boot_id,
                who.pid,
                who.process_start_time,
                path,
                request_id,
                code,
                next_step,
                at
            ],
        )?;
    }
    Ok(())
}

/// Closes a session's open followups on the paths a commit wrote.
pub fn close(
    tx: &Transaction<'_>,
    session: &str,
    paths: &[String],
    at: f64,
) -> rusqlite::Result<usize> {
    let mut closed = 0;
    for path in paths {
        closed += tx.execute(
            "UPDATE followups SET state = 'closed', reason = 'committed', closed_at = ?3 \
             WHERE session = ?1 AND path = ?2 AND state = 'open'",
            params![session, path, at],
        )?;
    }
    Ok(closed)
}

/// Closes followups of settled proposals, then expires rows past the TTL or belonging to
/// dead processes or earlier boots. Persistent sessions expire only by the TTL.
pub fn reap(
    tx: &Transaction<'_>,
    proc: &ProcSource,
    ttl_days: u32,
    at: f64,
) -> rusqlite::Result<usize> {
    let boot = proc.boot_id().unwrap_or_else(|| UNKNOWN_BOOT.to_owned());
    let cutoff = at - f64::from(ttl_days) * 86_400.0;
    let settled = tx.execute(
        "UPDATE followups SET state = 'closed', reason = 'settled', closed_at = ?1 \
         WHERE state = 'open' AND EXISTS (SELECT 1 FROM proposals p \
             WHERE p.request_id = followups.request_id AND p.session = followups.session \
             AND p.state IN ('refused', 'withdrawn', 'committed'))",
        [at],
    )?;
    let mut expired = tx.execute(
        "UPDATE followups SET state = 'expired', reason = 'ttl', closed_at = ?2 \
         WHERE state = 'open' AND created_at < ?1",
        params![cutoff, at],
    )?;
    type Row = (String, String, String, Option<i64>, Option<i64>);
    let candidates: Vec<Row> = {
        let mut stmt = tx.prepare(
            "SELECT session, path, boot_id, pid, process_start_time FROM followups \
             WHERE state = 'open' AND boot_id != 'persistent'",
        )?;
        stmt.query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<rusqlite::Result<_>>()?
    };
    for (session, path, row_boot, pid, start) in candidates {
        let reason = if row_boot != boot && row_boot != UNKNOWN_BOOT {
            Some("other_boot")
        } else if let Some(pid) = pid {
            (!proc.alive(pid, start)).then_some("process_gone")
        } else {
            None
        };
        if let Some(reason) = reason {
            expired += tx.execute(
                "UPDATE followups SET state = 'expired', reason = ?3, closed_at = ?4 \
                 WHERE session = ?1 AND path = ?2 AND state = 'open'",
                params![session, path, reason, at],
            )?;
        }
    }
    Ok(settled + expired)
}

/// A `/proc`-shaped tree for tests.
pub fn fake_proc(root: &Path, boot: &str, processes: &[(i64, i64, i64)]) -> std::io::Result<()> {
    std::fs::create_dir_all(root.join("sys/kernel/random"))?;
    std::fs::write(root.join("sys/kernel/random/boot_id"), format!("{boot}\n"))?;
    for (pid, ppid, start) in processes {
        let dir = root.join(pid.to_string());
        std::fs::create_dir_all(&dir)?;
        // Fields after the name: state ppid ... with field 22 (index 19 after the name) the start.
        let mut fields = vec!["S".to_owned(), ppid.to_string()];
        fields.extend((0..17).map(|_| "0".to_owned()));
        fields.push(start.to_string());
        fields.extend((0..10).map(|_| "0".to_owned()));
        std::fs::write(
            dir.join("stat"),
            format!("{pid} (a (b) c) {}\n", fields.join(" ")),
        )?;
    }
    std::fs::create_dir_all(root.join("self"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_process_group_counts_as_a_process() {
        assert!(!process_exists(0));
        assert!(!process_exists(-1));
        assert!(!process_exists(-(std::process::id() as i64)));
        assert!(!process_exists(i64::MAX));
        assert!(process_exists(std::process::id() as i64));
    }

    #[test]
    fn precedence() {
        let dir = tempfile::tempdir().unwrap();
        fake_proc(dir.path(), "boot-1", &[(40, 1, 777)]).unwrap();
        let proc = ProcSource {
            root: dir.path().to_owned(),
        };
        let none = |_: &str| None;
        let explicit = resolve(Some("mine"), &none, &proc, 40);
        assert_eq!(explicit, SessionIdentity::persistent("mine"));
        let env = |k: &str| (k == "SECOND_BRAIN_SESSION").then(|| "env-session".to_owned());
        assert_eq!(resolve(None, &env, &proc, 40).session, "env-session");
        let claude = |k: &str| (k == "CLAUDE_CODE_SESSION_ID").then(|| "1234-abcd".to_owned());
        let c = resolve(None, &claude, &proc, 40);
        assert_eq!(c.session, "claude:1234-abcd");
        assert!(c.is_persistent() && c.pid.is_none());
        let p = resolve(None, &none, &proc, 40);
        assert_eq!(p.session, "proc:boot-1:40:777");
        assert_eq!((p.pid, p.process_start_time), (Some(40), Some(777)));
        assert_eq!(p.boot_id, "boot-1");
        // Without process facts the identity is age-reaped only.
        let empty = ProcSource {
            root: dir.path().join("missing"),
        };
        let f = resolve(None, &none, &empty, 40);
        assert_eq!(f.boot_id, UNKNOWN_BOOT);
        assert_eq!(f.process_start_time, None);
        // A pid that cannot be tied to a start time is never recorded: a reused pid would
        // otherwise keep the old process's followups alive.
        assert_eq!(f.pid, None);
        assert!(f.session.starts_with("ttl:"), "{}", f.session);
        assert!(!f.session.contains(":40:"));
        assert_eq!(
            resolve(None, &none, &empty, 40).session,
            f.session,
            "stable per process"
        );
    }

    #[test]
    fn liveness_compares_start_times() {
        let dir = tempfile::tempdir().unwrap();
        fake_proc(dir.path(), "b", &[(7, 1, 100)]).unwrap();
        let proc = ProcSource {
            root: dir.path().to_owned(),
        };
        assert!(proc.alive(7, Some(100)));
        assert!(!proc.alive(7, Some(101)));
        assert!(!proc.alive(8, Some(100)));
        assert_eq!(proc.parent(7), Some(1));
    }
}
