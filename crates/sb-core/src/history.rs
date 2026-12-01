//! `history`: a document's commits newest first, across Core moves and retirements, from one
//! batched `git log` (never one subprocess per commit).
//!
//! The log lists every commit of `HEAD` with its parents, author, date, message and changed
//! paths; a merge commit lists the paths its result changed against every parent (a conflict
//! resolution or an edit made in the merge), as `git log <path>` does. Walking it newest first,
//! a commit belongs to the history when it changes a followed name. A Core commit whose
//! `Moved: <old> -> <new>` or `Retired: <old> -> <successor>` trailer names a followed name as
//! the new one adds the old name to the followed set, so the document's earlier life under its
//! old name, or the retired document's, joins the history. A move creates its new name, so the
//! walk stops following that name below the move: an older file once stored there was another
//! document. A commit that moves a followed name away after the name was already seen ends that
//! name: what came before belongs to the document that left. A name absent at `HEAD` keeps its
//! departure (the move or retirement that ended it) as its newest commit. Trailer pairs are read
//! with [`parse_pair`], so names holding ` -> ` are followed too.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::config::Config;
use crate::documents::{FileKind, place};
use crate::git::{CORE_EMAIL, Repo, parse_pair, trailers};
use crate::turn::{Core, CoreOptions, TRAILER_KEYS};
use crate::view::QueryError;

/// The default number of commits.
pub const DEFAULT_LIMIT: usize = 20;
/// The most commits one answer lists.
pub const MAX_LIMIT: usize = 1_000;

const RECORD: char = '\x1e';
const FIELD: char = '\x1f';

/// One trailer of a Core commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Trailer {
    pub key: String,
    pub value: String,
}

/// One commit of a history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HistoryCommit {
    pub commit: String,
    pub time: String,
    /// `core` for a Core commit, `principal` for any other.
    pub author: String,
    /// What the commit did to the listed paths: `created`, `changed`, `deleted`, `moved`,
    /// `retired`.
    pub kinds: Vec<String>,
    pub paths: Vec<String>,
    pub subject: String,
    pub trailers: Vec<Trailer>,
}

/// The answer of `history`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HistoryReport {
    pub path: String,
    pub commits: Vec<HistoryCommit>,
    /// Whether older commits were left out by the limit.
    pub truncated: bool,
}

/// One commit of the batched log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRecord {
    pub commit: String,
    pub parents: Vec<String>,
    pub email: String,
    pub time: String,
    pub message: String,
    /// Each changed path with its status letter (`A`, `M`, `D`, `T`).
    pub changes: BTreeMap<String, char>,
}

/// Every commit of `start`'s history, newest first, from one `git log`.
pub fn batched_log(repo: &Repo, start: &str) -> Result<Vec<LogRecord>, QueryError> {
    let out = repo.run(&[
        "log",
        "--date-order",
        "--no-renames",
        "--diff-merges=combined",
        "--name-status",
        "-z",
        "--format=%x1e%H%x1f%P%x1f%ae%x1f%aI%x1f%B%x1f",
        "--end-of-options",
        start,
    ])?;
    Ok(parse_log(&String::from_utf8_lossy(&out)))
}

/// Parses the output of [`batched_log`]'s command.
pub fn parse_log(text: &str) -> Vec<LogRecord> {
    let mut records = Vec::new();
    for record in text.split(RECORD).filter(|r| !r.is_empty()) {
        let fields: Vec<&str> = record.splitn(6, FIELD).collect();
        let [commit, parents, email, time, message, rest] = fields[..] else {
            continue;
        };
        let tokens: Vec<&str> = rest
            .split('\0')
            .map(|t| t.trim_start_matches('\n'))
            .filter(|t| !t.is_empty())
            .collect();
        let mut changes = BTreeMap::new();
        for pair in tokens.chunks(2) {
            if let [status, path] = pair
                && let Some(letter) = status.chars().next()
            {
                changes.insert((*path).to_owned(), letter);
            }
        }
        records.push(LogRecord {
            commit: commit.trim().to_owned(),
            parents: parents.split_whitespace().map(str::to_owned).collect(),
            email: email.to_owned(),
            time: time.to_owned(),
            message: message.to_owned(),
            changes,
        });
    }
    records
}

/// `history` of a path of the Vault a configuration names.
pub fn history(config: &Config, path: &str, limit: usize) -> Result<HistoryReport, QueryError> {
    history_with(&CoreOptions::from_config(config)?, path, limit)
}

/// `history` of a path.
pub fn history_with(
    opts: &CoreOptions,
    path: &str,
    limit: usize,
) -> Result<HistoryReport, QueryError> {
    let pl = place(path).map_err(|e| QueryError::InvalidPath(e.to_string()))?;
    if pl.kind != FileKind::Document {
        return Err(QueryError::InvalidPath(format!(
            "{path} is not a Vault document ({})",
            pl.kind.as_str()
        )));
    }
    let core = Core::open(opts.clone())?;
    let records = batched_log(core.repo(), "HEAD")?;
    Ok(follow(path, &records, limit.clamp(1, MAX_LIMIT)))
}

/// Walks a batched log newest first, following a path across moves and retirements.
pub fn follow(path: &str, records: &[LogRecord], limit: usize) -> HistoryReport {
    // Each followed name, with whether a commit already touched it.
    let mut followed: BTreeMap<String, bool> = BTreeMap::from([(path.to_owned(), false)]);
    let mut commits = Vec::new();
    let mut truncated = false;
    for rec in records {
        if followed.is_empty() {
            break;
        }
        let core = rec.email == CORE_EMAIL;
        let found = if core {
            trailers(&rec.message)
        } else {
            Vec::new()
        };
        let moves: Vec<(&str, String, String)> = found
            .iter()
            .filter(|(k, _)| k == "Moved" || k == "Retired")
            .filter_map(|(k, v)| parse_pair(v).map(|(o, n)| (k.as_str(), o, n)))
            .collect();
        let mut listed = BTreeSet::new();
        let mut kinds = BTreeSet::new();
        let mut ended = Vec::new();
        for (name, touched) in followed.iter_mut() {
            let departs = moves.iter().any(|(_, old, _)| old == name);
            if departs && *touched {
                ended.push(name.clone());
                continue;
            }
            let status = rec.changes.get(name);
            if status.is_none() && !departs {
                continue;
            }
            listed.insert(name.clone());
            *touched = true;
            if !departs {
                kinds.insert(match status {
                    Some('A') => "created",
                    Some('D') => "deleted",
                    _ => "changed",
                });
            }
        }
        for name in ended {
            followed.remove(&name);
        }
        let mut earlier = Vec::new();
        let mut arrived = Vec::new();
        for (key, old, new) in &moves {
            if followed.contains_key(new) || listed.contains(old) {
                kinds.insert(if *key == "Moved" { "moved" } else { "retired" });
                listed.insert(old.clone());
                if followed.contains_key(new) {
                    listed.insert(new.clone());
                    earlier.push(old.clone());
                    if *key == "Moved" {
                        arrived.push(new.clone());
                    }
                }
            }
        }
        // The move created the new name; below it, the document lived under the old one.
        for new in arrived {
            followed.remove(&new);
        }
        for old in earlier {
            followed.entry(old).or_insert(true);
        }
        if listed.is_empty() {
            continue;
        }
        if commits.len() >= limit {
            truncated = true;
            break;
        }
        let shown: Vec<Trailer> = found
            .iter()
            .filter(|(k, _)| TRAILER_KEYS.contains(&k.as_str()))
            .map(|(k, v)| Trailer {
                key: k.clone(),
                value: v.clone(),
            })
            .collect();
        commits.push(HistoryCommit {
            commit: rec.commit.clone(),
            time: rec.time.clone(),
            author: if core { "core" } else { "principal" }.to_owned(),
            kinds: kinds.into_iter().map(str::to_owned).collect(),
            paths: listed.into_iter().collect(),
            subject: rec.message.lines().next().unwrap_or_default().to_owned(),
            trailers: shown,
        });
    }
    HistoryReport {
        path: path.to_owned(),
        commits,
        truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(commit: &str, core: bool, message: &str, changes: &[(&str, char)]) -> LogRecord {
        LogRecord {
            commit: commit.to_owned(),
            parents: Vec::new(),
            email: if core {
                CORE_EMAIL
            } else {
                "p@example.invalid"
            }
            .to_owned(),
            time: "2026-01-01T00:00:00+00:00".to_owned(),
            message: message.to_owned(),
            changes: changes.iter().map(|(p, s)| ((*p).to_owned(), *s)).collect(),
        }
    }

    #[test]
    fn parses_the_batched_format() {
        let text = "\x1eabc\x1fp1 p2\x1fcore@second-brain.invalid\x1f2026-01-01T00:00:00+00:00\
                    \x1fSubject\n\nMoved: a.md -> b.md\n\x1f\0\nD\0a.md\0A\0b.md\0\
                    \x1edef\x1f\x1fp@example.invalid\x1f2026-01-01T00:00:00+00:00\x1ffirst\n\x1f\0\nA\0a.md\0";
        let records = parse_log(text);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].commit, "abc");
        assert_eq!(records[0].parents, ["p1", "p2"]);
        assert_eq!(records[0].changes.get("a.md"), Some(&'D'));
        assert_eq!(records[0].changes.get("b.md"), Some(&'A'));
        assert!(records[1].parents.is_empty());
        assert_eq!(records[1].changes.get("a.md"), Some(&'A'));
    }

    #[test]
    fn follows_moves_and_retirements() {
        let log = vec![
            rec(
                "c5",
                true,
                "Edit\n\nRequest-Id: r5\n",
                &[("Notes/c.md", 'M')],
            ),
            rec(
                "c4",
                true,
                "Retire\n\nRequest-Id: r4\nRetired: Notes/old.md -> Notes/c.md\n",
                &[("Notes/old.md", 'D')],
            ),
            rec(
                "c3",
                true,
                "Move\n\nRequest-Id: r3\nMoved: Notes/b.md -> Notes/c.md\n",
                &[("Notes/b.md", 'D'), ("Notes/c.md", 'A')],
            ),
            rec(
                "c2",
                false,
                "Person edit",
                &[("Notes/b.md", 'M'), ("Notes/x.md", 'M')],
            ),
            rec("c1b", false, "Old note", &[("Notes/old.md", 'A')]),
            rec("c1", false, "Initial", &[("Notes/b.md", 'A')]),
        ];
        let h = follow("Notes/c.md", &log, 20);
        let ids: Vec<&str> = h.commits.iter().map(|c| c.commit.as_str()).collect();
        assert_eq!(ids, ["c5", "c4", "c3", "c2", "c1b", "c1"]);
        assert_eq!(h.commits[1].kinds, ["retired"]);
        assert_eq!(h.commits[1].paths, ["Notes/c.md", "Notes/old.md"]);
        assert_eq!(h.commits[2].kinds, ["created", "moved"]);
        assert_eq!(h.commits[2].paths, ["Notes/b.md", "Notes/c.md"]);
        assert_eq!(h.commits[3].paths, ["Notes/b.md"]);
        assert_eq!(h.commits[3].author, "principal");
        assert!(h.commits[3].trailers.is_empty());
        assert_eq!(h.commits[0].trailers[0].key, "Request-Id");
        assert!(!h.truncated);
        let short = follow("Notes/c.md", &log, 2);
        assert_eq!(short.commits.len(), 2);
        assert!(short.truncated);

        // An old name absent at HEAD keeps its departure, then its own earlier life.
        let h = follow("Notes/b.md", &log, 20);
        let ids: Vec<&str> = h.commits.iter().map(|c| c.commit.as_str()).collect();
        assert_eq!(ids, ["c3", "c2", "c1"]);
    }

    #[test]
    fn a_reused_name_stops_at_the_earlier_document() {
        let log = vec![
            rec("n2", false, "New a", &[("Notes/a.md", 'A')]),
            rec(
                "n1",
                true,
                "Move\n\nMoved: Notes/a.md -> Notes/z.md\n",
                &[("Notes/a.md", 'D'), ("Notes/z.md", 'A')],
            ),
            rec("n0", false, "Old a", &[("Notes/a.md", 'A')]),
        ];
        let h = follow("Notes/a.md", &log, 20);
        let ids: Vec<&str> = h.commits.iter().map(|c| c.commit.as_str()).collect();
        assert_eq!(ids, ["n2"]);
        let h = follow("Notes/z.md", &log, 20);
        let ids: Vec<&str> = h.commits.iter().map(|c| c.commit.as_str()).collect();
        assert_eq!(ids, ["n1", "n0"]);
    }
}
