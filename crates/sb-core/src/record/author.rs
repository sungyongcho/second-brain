//! Which session made a commit, and which one acknowledged it.
//!
//! Git names the person behind a commit, never the agent session. Two hooks that `second-brain
//! hook install` writes fill the gap: `post-commit` notes each new commit with what identifies the
//! session that made it, and `post-rewrite` notes which commit an amended or rebased one replaces.
//! A write that acknowledges a commit notes itself too. The notes of one repository, all its work
//! trees together, are the lines of one file under `<state_path>/authors/`.
//!
//! With them the stop gate asks a session for its own commits and for no other's, and one
//! session's record never answers for another's commit. They are a local aid: the acknowledgement
//! itself is the trailer in the Vault, and a repository without notes is judged by checkout.
//!
//! A session is known by three things, each kept as a digest ([`Caller`]). A client started from
//! another client's shell inherits the other's variables, so a variable counts only when its
//! client is the innermost one above the process.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::marks::Mark;
use super::probe::{self, GitEnv, ProbeError};
use super::registry::common_dir;
use super::standing::{CommitLine, NAMED};
use super::trailer::is_commit_id;
use crate::session::{self, ProcSource};
use crate::view::fs_git_dirs;

/// The directory of the notes, under the state directory.
pub const AUTHORS_DIR: &str = "authors";
/// A file longer than this loses its older half at the next note.
const MAX_BYTES: u64 = 1024 * 1024;
/// How far above a process its client is looked for.
const MAX_DEPTH: usize = 24;
/// The most commits a session is asked about, or a write acknowledges, by their own notes.
const MAX_OWN: usize = 200;
/// The most unacknowledged commits one look at a repository lists.
pub(super) const WALKED: usize = 2_000;

/// A client whose sessions can be told apart: its process names, and the variables its shell
/// carries, the one that also names a subagent's root first.
struct Client {
    processes: &'static [&'static str],
    variables: &'static [&'static str],
}

const CLIENTS: &[Client] = &[
    Client {
        processes: &["claude"],
        variables: &["CLAUDE_CODE_SESSION_ID"],
    },
    Client {
        processes: &["codex"],
        variables: &["CODEX_THREAD_ID", "CODEX_SESSION_ID"],
    },
    Client {
        processes: &["agy", "language_server"],
        variables: &[
            "ANTIGRAVITY_ROOT_CONVERSATION_ID",
            "ANTIGRAVITY_CONVERSATION_ID",
        ],
    },
    // Its shell names no session: the process tells its sessions apart.
    Client {
        processes: &["devin"],
        variables: &[],
    },
    Client {
        processes: &["opencode"],
        variables: &[],
    },
    Client {
        processes: &["cursor-agent"],
        variables: &[],
    },
    Client {
        processes: &["grok"],
        variables: &[],
    },
];

/// The variable T3 Code gives every process of a thread.
const THREAD: &str = "T3CODE_THREAD_ID";

/// What identifies the session a process belongs to; all of it unknown for a person's own shell.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Caller {
    /// The session id its client gives it: in the input of a hook, in the environment of a shell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    /// The outermost process of that client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<String>,
    /// The T3 Code thread that started the client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
}

fn digest(kind: &str, value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(kind.as_bytes());
    hasher.update([0]);
    hasher.update(value.as_bytes());
    hasher.finalize()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Caller {
    /// The session above the process `pid`. `env` reads this process's environment.
    pub fn resolve(env: &dyn Fn(&str) -> Option<String>, proc: &ProcSource, pid: i64) -> Caller {
        let set = |name: &str| env(name).filter(|v| !v.is_empty());
        let mut caller = Caller {
            thread: set(THREAD).map(|id| digest("thread", &id)),
            ..Caller::default()
        };
        let mut inner: Option<(&Client, i64)> = None;
        let mut at = pid;
        for _ in 0..MAX_DEPTH {
            let Some(name) = proc.name(at) else { break };
            match inner {
                // The same client directly above itself is one session of several processes.
                Some((client, _)) if client.processes.contains(&name.as_str()) => {
                    inner = Some((client, at));
                }
                Some(_) => break,
                None => {
                    let known = |c: &&Client| c.processes.contains(&name.as_str());
                    inner = CLIENTS.iter().find(known).map(|c| (c, at));
                }
            }
            match proc.parent(at) {
                Some(up) if up > 1 => at = up,
                _ => break,
            }
        }
        let first = |client: &Client| client.variables.iter().find_map(|name| set(name));
        let id = match inner {
            Some((client, top)) => {
                if let (Some(boot), Some(start)) = (proc.boot_id(), proc.start_time(top)) {
                    caller.process = Some(digest("process", &format!("{boot}:{top}:{start}")));
                }
                first(client)
            }
            // No client is in sight (no `/proc`, another process name): the variables of one
            // client alone still name the session, those of several do not say which is inner.
            None => {
                let mut named = CLIENTS.iter().filter_map(first);
                named.next().filter(|_| named.next().is_none())
            }
        };
        caller.client = id.map(|id| digest("client", &id));
        caller
    }

    /// The session above this process. `explicit` is `--session`; it and `SECOND_BRAIN_SESSION`
    /// name the session over anything the client says.
    pub fn current(explicit: Option<&str>) -> Caller {
        // SAFETY: getppid has no preconditions.
        let parent = i64::from(unsafe { libc::getppid() });
        let env = |name: &str| std::env::var(name).ok();
        let caller = Caller::resolve(&env, &ProcSource::default(), parent);
        match explicit
            .map(str::to_owned)
            .or_else(|| env("SECOND_BRAIN_SESSION").filter(|id| !id.is_empty()))
        {
            Some(id) => caller.named(&id),
            None => caller,
        }
    }

    /// This session under the id a hook's input gives it.
    pub fn named(mut self, id: &str) -> Caller {
        self.client = Some(digest("client", id));
        self
    }

    /// Whether two processes belong to one session; `None` when nothing tells.
    pub fn same(&self, other: &Caller) -> Option<bool> {
        if let (Some(a), Some(b)) = (&self.client, &other.client) {
            return Some(a == b);
        }
        let threads = self.thread.as_ref().zip(other.thread.as_ref());
        if threads.is_some_and(|(a, b)| a != b) {
            return Some(false);
        }
        if let (Some(a), Some(b)) = (&self.process, &other.process) {
            return Some(a == b);
        }
        threads.map(|_| true)
    }
}

/// One line of a repository's file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Note {
    /// A session made `commit`, `at` seconds after the UNIX epoch.
    Made { commit: String, by: Caller, at: i64 },
    /// `commit` replaces `from`: an amend or a rebase.
    Rewrote { from: String, commit: String },
    /// The Vault commit `vault_commit` acknowledges `commit` for the session `by`.
    Acknowledged {
        commit: String,
        vault_commit: String,
        by: Caller,
    },
}

fn file_of(state_path: &Path, checkout: &Path) -> Option<PathBuf> {
    let common = common_dir(checkout)?;
    let name = digest("repository", &common.to_string_lossy());
    Some(state_path.join(AUTHORS_DIR).join(format!("{name}.jsonl")))
}

/// Appends notes to the file of the repository `checkout` belongs to.
fn append(state_path: &Path, checkout: &Path, notes: &[Note]) -> io::Result<()> {
    let Some(file) = file_of(state_path, checkout).filter(|_| !notes.is_empty()) else {
        return Ok(());
    };
    let dir = file.parent().expect("a notes file has a directory");
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(dir.join(".lock"))?;
    let until = Instant::now() + Duration::from_millis(500);
    // SAFETY: the descriptor is open for the whole call.
    let held = loop {
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            break true;
        }
        if Instant::now() >= until {
            break false;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    if held && fs::metadata(&file).is_ok_and(|m| m.len() > MAX_BYTES) {
        let text = fs::read_to_string(&file)?;
        let half = text.len() / 2;
        let from = text
            .match_indices('\n')
            .map(|(at, _)| at + 1)
            .find(|at| *at >= half)
            .unwrap_or(0);
        let shorter = file.with_extension("tmp");
        fs::write(&shorter, &text[from..])?;
        fs::set_permissions(&shorter, fs::Permissions::from_mode(0o600))?;
        fs::rename(&shorter, &file)?;
    }
    let mut lines = String::new();
    for note in notes {
        lines.push_str(&serde_json::to_string(note).expect("a note serializes"));
        lines.push('\n');
    }
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&file)?
        .write_all(lines.as_bytes())
}

/// Whether a rebase is under way in a checkout: `post-commit` runs for every commit it copies.
fn rebasing(checkout: &Path) -> bool {
    fs_git_dirs(checkout).is_some_and(|(git_dir, _)| {
        ["rebase-merge", "rebase-apply"]
            .iter()
            .any(|dir| git_dir.join(dir).is_dir())
    })
}

/// `post-commit`: notes that `by` made the commit `HEAD` names. A commit a rebase copies is left
/// to `post-rewrite`, which knows the original.
pub fn note_commit(
    env: &GitEnv,
    state_path: &Path,
    checkout: &Path,
    by: &Caller,
    deadline: Instant,
) -> Result<(), ProbeError> {
    if rebasing(checkout) {
        return Ok(());
    }
    let Some(commit) = probe::head(env, checkout, deadline)? else {
        return Ok(());
    };
    let note = Note::Made {
        commit,
        by: by.clone(),
        at: session::now() as i64,
    };
    append(state_path, checkout, &[note]).map_err(|e| ProbeError::Invalid(e.to_string()))
}

/// `post-rewrite`: notes which commits an amend or a rebase replaced. `pairs` is what Git writes
/// to the hook: `<old> <new>` on each line, perhaps with more after them.
pub fn note_rewrites(state_path: &Path, checkout: &Path, pairs: &str) -> io::Result<()> {
    let notes: Vec<Note> = pairs
        .lines()
        .filter_map(|line| {
            let mut ids = line.split_whitespace();
            let (from, commit) = (ids.next()?, ids.next()?);
            (is_commit_id(from) && is_commit_id(commit) && from != commit).then(|| Note::Rewrote {
                from: from.to_owned(),
                commit: commit.to_owned(),
            })
        })
        .collect();
    append(state_path, checkout, &notes)
}

/// Whether the hooks note the commits of the repository `checkout` belongs to, from the file
/// system alone.
pub fn noted(state_path: &Path, checkout: &Path) -> bool {
    file_of(state_path, checkout).is_some_and(|file| file.is_file())
}

/// Notes that the Vault commit `vault_commit` acknowledges `commits` for the session `by`. Before
/// the first commit is noted this answers no question, so it starts no file.
pub fn note_acknowledged(
    state_path: &Path,
    repository: &Path,
    vault_commit: &str,
    commits: &[String],
    by: &Caller,
) -> io::Result<()> {
    if !noted(state_path, repository) {
        return Ok(());
    }
    let notes: Vec<Note> = commits
        .iter()
        .map(|commit| Note::Acknowledged {
            commit: commit.clone(),
            vault_commit: vault_commit.to_owned(),
            by: by.clone(),
        })
        .collect();
    append(state_path, repository, &notes)
}

/// What the notes of a repository say.
#[derive(Debug, Clone, Default)]
pub struct Authors {
    /// Who made each commit.
    made: BTreeMap<String, Caller>,
    /// What each rewritten commit replaced, the last one first.
    replaced: BTreeMap<String, String>,
    /// Who acknowledged a commit, by `(vault commit, commit)`.
    acknowledged: BTreeMap<(String, String), Caller>,
}

impl Authors {
    /// Reads the notes of the repository `checkout` belongs to; none when there are none. A line
    /// that was cut short says nothing.
    pub fn load(state_path: &Path, checkout: &Path) -> Authors {
        let mut found = Authors::default();
        let text = file_of(state_path, checkout).and_then(|file| fs::read_to_string(file).ok());
        for line in text.unwrap_or_default().lines() {
            match serde_json::from_str::<Note>(line) {
                Ok(Note::Made { commit, by, .. }) => {
                    found.made.insert(commit, by);
                }
                Ok(Note::Rewrote { from, commit }) => {
                    found.replaced.insert(commit, from);
                }
                Ok(Note::Acknowledged {
                    commit,
                    vault_commit,
                    by,
                }) => {
                    found.acknowledged.insert((vault_commit, commit), by);
                }
                Err(_) => {}
            }
        }
        found
    }

    /// Whether the hooks ever noted a commit here: without them nobody's commits are known.
    pub fn known(&self) -> bool {
        !self.made.is_empty()
    }

    /// Whether any commit is known to replace another.
    pub fn rewrites(&self) -> bool {
        !self.replaced.is_empty()
    }

    /// A commit and the ones it replaced, the newest first.
    fn versions<'a>(&'a self, commit: &'a str) -> impl Iterator<Item = &'a str> {
        let mut at = Some(commit);
        // A chain longer than the file holds would be a circle.
        (0..=self.replaced.len()).map_while(move |_| {
            let this = at?;
            at = self.replaced.get(this).map(String::as_str);
            Some(this)
        })
    }

    /// The session that made a commit: the one that made its oldest known version, so that
    /// amending or rebasing another session's commit does not take it over.
    fn maker(&self, commit: &str) -> Option<&Caller> {
        self.versions(commit)
            .filter_map(|version| self.made.get(version))
            .last()
    }

    /// The acknowledged commits that count for `caller`: those of a mark it made, and of a mark
    /// nobody is known to have made. What another session acknowledged answers for that session.
    fn counting(&self, marks: &[Mark], caller: &Caller) -> BTreeSet<String> {
        marks
            .iter()
            .filter(|mark| {
                let key = (mark.vault_commit.clone(), mark.commit.clone());
                let by = self.acknowledged.get(&key);
                by.and_then(|by| by.same(caller)) != Some(false)
            })
            .map(|mark| mark.commit.clone())
            .collect()
    }

    /// The rewritten commits among `commits` whose earlier version one of `acknowledged` covers:
    /// what was recorded stays recorded through an amend or a rebase.
    pub fn settled(
        &self,
        env: &GitEnv,
        checkout: &Path,
        commits: &[String],
        acknowledged: &BTreeSet<String>,
        deadline: Instant,
    ) -> Result<BTreeSet<String>, ProbeError> {
        let earlier: BTreeSet<&str> = commits
            .iter()
            .flat_map(|commit| self.versions(commit).skip(1))
            .collect();
        if earlier.is_empty() || acknowledged.is_empty() {
            return Ok(BTreeSet::new());
        }
        // Those the acknowledged commits do not reach are listed; the others are covered.
        let tips: Vec<String> = earlier.iter().map(|c| (*c).to_owned()).collect();
        let open = reachable(env, checkout, &tips, acknowledged, deadline)?;
        let open: BTreeSet<&str> = open.iter().map(|line| line.commit.as_str()).collect();
        Ok(commits
            .iter()
            .filter(|commit| self.versions(commit).skip(1).any(|v| !open.contains(v)))
            .cloned()
            .collect())
    }

    /// The commits `caller` made, in any work tree of the repository, that a branch or a work tree
    /// still holds and that no record and no reason of its own acknowledges, the newest first.
    pub fn owed(
        &self,
        env: &GitEnv,
        checkout: &Path,
        marks: &[Mark],
        caller: &Caller,
        deadline: Instant,
    ) -> Result<Vec<CommitLine>, ProbeError> {
        let own = |commit: &str| {
            self.maker(commit)
                .is_some_and(|by| by.same(caller) == Some(true))
        };
        if !self.made.values().any(|by| by.same(caller) == Some(true)) {
            return Ok(Vec::new());
        }
        let counting = self.counting(marks, caller);
        let mut listed = reachable(env, checkout, &[], &counting, deadline)?;
        listed.retain(|line| own(&line.commit));
        listed.truncate(MAX_OWN);
        let ids: Vec<String> = listed.iter().map(|line| line.commit.clone()).collect();
        let settled = self.settled(env, checkout, &ids, &counting, deadline)?;
        listed.retain(|line| !settled.contains(&line.commit));
        Ok(listed)
    }

    /// The newest commits of `commits` that no other of them builds on: acknowledging these
    /// acknowledges all.
    pub fn tips(
        env: &GitEnv,
        checkout: &Path,
        commits: &[CommitLine],
        deadline: Instant,
    ) -> Result<Vec<String>, ProbeError> {
        let ids: Vec<&str> = commits.iter().map(|line| line.commit.as_str()).collect();
        if ids.len() < 2 {
            return Ok(ids.into_iter().map(str::to_owned).collect());
        }
        let mut args = vec!["merge-base", "--independent"];
        args.extend(&ids);
        let out = probe::git(env, checkout, &args, None, deadline)?;
        Ok(String::from_utf8_lossy(&out)
            .split_whitespace()
            .filter(|id| is_commit_id(id))
            .take(NAMED)
            .map(str::to_owned)
            .collect())
    }
}

/// The newest [`WALKED`] commits reachable from `tips` (every ref and the `HEAD` of every work tree
/// when empty) and from none of `except`. Not bounded by date: a commit carries any date its maker
/// gives it.
fn reachable(
    env: &GitEnv,
    checkout: &Path,
    tips: &[String],
    except: &BTreeSet<String>,
    deadline: Instant,
) -> Result<Vec<CommitLine>, ProbeError> {
    let mut input = String::new();
    for tip in tips {
        input.push_str(&format!("{tip}\n"));
    }
    for commit in except {
        input.push_str(&format!("^{commit}\n"));
    }
    let limit = WALKED.to_string();
    let mut args = vec![
        "log",
        "--ignore-missing",
        "-z",
        "--format=%H %s",
        "-n",
        &limit,
    ];
    if tips.is_empty() {
        args.push("--all");
    }
    args.push("--stdin");
    let out = probe::git(env, checkout, &args, Some(input.as_bytes()), deadline)?;
    Ok(super::standing::commit_lines(&out))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `/proc` of `(pid, parent, name)` processes.
    fn proc(processes: &[(i64, i64, &str)]) -> (tempfile::TempDir, ProcSource) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("sys/kernel/random")).unwrap();
        fs::write(dir.path().join("sys/kernel/random/boot_id"), "boot-1\n").unwrap();
        for (pid, parent, name) in processes {
            let at = dir.path().join(pid.to_string());
            fs::create_dir_all(&at).unwrap();
            let zeros = "0 ".repeat(17);
            fs::write(
                at.join("stat"),
                format!("{pid} ({name}) S {parent} {zeros}{}\n", pid * 10),
            )
            .unwrap();
        }
        let source = ProcSource {
            root: dir.path().to_owned(),
        };
        (dir, source)
    }

    fn caller(source: &ProcSource, pid: i64, env: &[(&str, &str)]) -> Caller {
        let read = |name: &str| {
            env.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        };
        Caller::resolve(&read, source, pid)
    }

    /// A shell, a hook and a server of one client are one session, and a client started from
    /// another one's shell is a session of its own although it inherits the other's variables.
    #[test]
    fn the_innermost_client_names_the_session() {
        let (_dir, source) = proc(&[
            (10, 1, "t3code"),
            (20, 10, "claude"),
            (21, 20, "zsh"),
            (30, 21, "codex"),
            (31, 30, "sh"),
            (40, 21, "devin"),
            (41, 40, "devin"),
            (42, 41, "bash"),
            (50, 1, "gnome-terminal"),
            (51, 50, "bash"),
        ]);
        let claude = [
            ("CLAUDE_CODE_SESSION_ID", "c-1"),
            ("T3CODE_THREAD_ID", "t-1"),
        ];
        let codex = [
            ("CLAUDE_CODE_SESSION_ID", "c-1"),
            ("T3CODE_THREAD_ID", "t-1"),
            ("CODEX_THREAD_ID", "x-1"),
        ];
        let shell = caller(&source, 21, &claude);
        let hook = caller(&source, 20, &[("T3CODE_THREAD_ID", "t-1")]).named("c-1");
        let server = caller(&source, 20, &claude);
        assert_eq!(shell.same(&hook), Some(true));
        assert_eq!(shell.same(&server), Some(true));
        let child = caller(&source, 31, &codex);
        assert_eq!(child.same(&hook), Some(false));
        assert_eq!(
            child.same(&caller(&source, 30, &codex).named("x-1")),
            Some(true)
        );
        // Devin gives its shell no id: its outermost process stands for the session.
        let devin = caller(&source, 42, &claude);
        assert!(devin.client.is_none() && devin.process.is_some());
        assert_eq!(devin.same(&hook), Some(false));
        let its_hook = caller(&source, 40, &claude).named("d-1");
        assert_eq!(devin.same(&its_hook), Some(true));
        // A person's own shell belongs to no session.
        let person = caller(&source, 51, &[]);
        assert_eq!(person, Caller::default());
        assert_eq!(person.same(&hook), None);
    }

    /// Without process facts one client's variable still names the session; two do not say which
    /// client is the inner one.
    #[test]
    fn without_processes_only_an_unambiguous_variable_counts() {
        let (_dir, source) = proc(&[]);
        let one = caller(&source, 5, &[("CODEX_THREAD_ID", "x-1")]);
        assert_eq!(one.same(&Caller::default().named("x-1")), Some(true));
        let two = [
            ("CODEX_THREAD_ID", "x-1"),
            ("CLAUDE_CODE_SESSION_ID", "c-1"),
        ];
        assert_eq!(caller(&source, 5, &two), Caller::default());
        // Two threads of T3 Code differ whatever else is unknown; one thread is one session.
        let thread = |id: &str| caller(&source, 5, &[("T3CODE_THREAD_ID", id)]);
        assert_eq!(thread("a").same(&thread("b")), Some(false));
        assert_eq!(thread("a").same(&thread("a")), Some(true));
    }

    #[test]
    fn a_commit_keeps_its_maker_through_rewrites() {
        let by = |id: &str| Caller::default().named(id);
        let mut authors = Authors::default();
        assert!(!authors.known());
        authors.made.insert("a1".into(), by("one"));
        authors.made.insert("a2".into(), by("two"));
        authors.replaced.insert("a2".into(), "a1".into());
        authors.replaced.insert("a3".into(), "a2".into());
        assert_eq!(authors.maker("a3"), Some(&by("one")));
        assert_eq!(
            authors.versions("a3").collect::<Vec<_>>(),
            ["a3", "a2", "a1"]
        );
        assert!(authors.maker("b1").is_none());
        // A circle ends.
        authors.replaced.insert("a1".into(), "a3".into());
        assert!(authors.versions("a3").count() <= 4);
    }

    #[test]
    fn another_sessions_acknowledgement_does_not_count() {
        let by = |id: &str| Caller::default().named(id);
        let mark = |vault: &str, commit: &str| Mark {
            repository: "/srv/app".into(),
            commit: commit.into(),
            digest: super::super::trailer::Digest::Clean,
            vault_commit: vault.into(),
            kind: super::super::marks::Kind::Record,
            subject: "Record".into(),
            at: 0,
        };
        let mut authors = Authors::default();
        for (vault, commit, id) in [("w1", "c1", "one"), ("w2", "c2", "two")] {
            let key = (vault.to_owned(), commit.to_owned());
            authors.acknowledged.insert(key, by(id));
        }
        let marks = [mark("w0", "c0"), mark("w1", "c1"), mark("w2", "c2")];
        let counting = authors.counting(&marks, &by("one"));
        assert_eq!(counting.into_iter().collect::<Vec<_>>(), ["c0", "c1"]);
    }
}
