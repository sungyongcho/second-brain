//! `second-brain doctor [--t3]` and `second-brain check-config`.
//!
//! Both only inspect: they open databases read-only, take the writer lock without waiting and
//! release it at once, and probe atomic exchange with a temporary file they remove. Client
//! configuration files are parsed but never printed: a finding names the client, a path with the
//! home directory shown as `~`, and a status, never a command line, an environment value or a
//! token.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use sb_core::config::Config;
use sb_core::documents::fold_name;
use sb_core::fs_exchange::{Support, probe};
use sb_core::git::{MIN_GIT_VERSION, Repo, git_version};
use sb_core::lock::WriterLock;
use sb_core::sqlite::{MIN_SQLITE_VERSION, check_sqlite_floor, sqlite_version};
use sb_core::storage::{self, Db};
use sb_core::vault::Vault;
use serde::Serialize;
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};

use crate::tools::Failure;

/// The outcome of one check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Ok,
    Info,
    Warn,
    Fail,
}

/// One check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    pub name: String,
    pub level: Level,
    pub detail: String,
}

fn check(name: &str, level: Level, detail: impl Into<String>) -> Check {
    Check {
        name: name.to_owned(),
        level,
        detail: detail.into(),
    }
}

/// The report with every path under the home directory written as `~`, in every string it holds.
/// This is the one place `doctor` and `check-config` redact, so no check detail, error text or
/// path can carry the home directory out, whether it names it as `HOME` says or resolved.
fn redacted(mut report: Json, home: Option<&Path>) -> Json {
    let mut forms: Vec<String> = home
        .into_iter()
        .flat_map(|h| [Some(h.to_owned()), std::fs::canonicalize(h).ok()])
        .flatten()
        .map(|h| h.to_string_lossy().trim_end_matches('/').to_owned())
        .filter(|h| !h.is_empty())
        .collect();
    forms.sort_by_key(|h| std::cmp::Reverse(h.len()));
    forms.dedup();
    fn walk(value: &mut Json, forms: &[String]) {
        match value {
            Json::String(text) => {
                for form in forms {
                    *text = redact_text(text, form);
                }
            }
            Json::Array(items) => items.iter_mut().for_each(|v| walk(v, forms)),
            Json::Object(map) => map.values_mut().for_each(|v| walk(v, forms)),
            _ => {}
        }
    }
    walk(&mut report, &forms);
    report
}

/// Replaces `home` with `~` wherever it ends on a path boundary in `text`.
fn redact_text(text: &str, home: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(home) {
        let after = &rest[pos + home.len()..];
        let boundary = after.chars().next().is_none_or(|c| {
            c == '/' || c.is_whitespace() || matches!(c, ':' | ',' | '"' | '\'' | ')' | ']')
        });
        if boundary {
            out.push_str(&rest[..pos]);
            out.push('~');
        } else {
            out.push_str(&rest[..pos + home.len()]);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// How many names Git holds that the work tree lists only under another spelling. Where the
/// file system ignores case `git status` does not show such a rename, while Core, which
/// compares names exactly, takes it for a removed document and a new one.
fn respelled(repo: &Repo, vault: &Path) -> usize {
    let (Ok(head), Ok(walked)) = (repo.head(), Vault::open(vault).and_then(|v| v.walk())) else {
        return 0;
    };
    let Ok(tree) = repo.tree(&head) else {
        return 0;
    };
    let listed: std::collections::BTreeSet<String> =
        walked.files.keys().map(|name| fold_name(name)).collect();
    tree.keys()
        .filter(|name| !walked.files.contains_key(*name) && listed.contains(&fold_name(name)))
        .count()
}

/// The work tree check: what `git status` shows, and what it cannot show.
fn worktree_check(dirty: usize, respelled: usize) -> Check {
    if dirty == 0 && respelled == 0 {
        return check("vault_worktree", Level::Ok, "the work tree is clean");
    }
    let mut found = Vec::new();
    if dirty > 0 {
        found.push(format!(
            "{dirty} {} from HEAD",
            if dirty == 1 {
                "path differs"
            } else {
                "paths differ"
            }
        ));
    }
    if respelled > 0 {
        found.push(format!(
            "{respelled} {} on disk under another spelling, which `git status` does not show \
             where the file system ignores case or Unicode form",
            if respelled == 1 {
                "name Git holds is"
            } else {
                "names Git holds are"
            }
        ));
    }
    check(
        "vault_worktree",
        Level::Warn,
        format!(
            "{}; writes naming them refuse manual_edit until they are committed or restored",
            found.join("; ")
        ),
    )
}

/// The checks of a configuration that loaded: Vault, Git, lock, exchange, ids.
pub fn vault_checks(config: &Config) -> Vec<Check> {
    let mut out = Vec::new();
    let vault = &config.vault_path;
    let shown = vault.display();
    let repo = match Repo::open(vault, &[]) {
        Ok(repo) => {
            out.push(check(
                "vault_git",
                Level::Ok,
                format!(
                    "{shown} is a Git work tree on branch {} ({})",
                    repo.branch(),
                    repo.object_format()
                ),
            ));
            Some(repo)
        }
        Err(e) => {
            out.push(check("vault_git", Level::Fail, format!("{shown}: {e}")));
            None
        }
    };
    if let Some(repo) = &repo {
        match repo.run(&["status", "--porcelain", "--untracked-files=all"]) {
            Ok(text) => {
                let dirty = text
                    .split(|b| *b == b'\n')
                    .filter(|l| !l.is_empty())
                    .count();
                out.push(worktree_check(dirty, respelled(repo, vault)));
            }
            Err(e) => out.push(check("vault_worktree", Level::Fail, e.to_string())),
        }
        match WriterLock::try_acquire(repo.common_dir()) {
            Ok(Some(lock)) => {
                drop(lock);
                out.push(check(
                    "writer_lock",
                    Level::Ok,
                    "the Git directory accepts the writer lock",
                ));
            }
            Ok(None) => out.push(check(
                "writer_lock",
                Level::Warn,
                "another writer holds the lock right now",
            )),
            Err(e) => out.push(check("writer_lock", Level::Fail, e.to_string())),
        }
    }
    match probe(vault) {
        Ok(Support::Exchange) => out.push(check(
            "atomic_exchange",
            Level::Ok,
            "the Vault filesystem supports atomic exchange",
        )),
        Ok(other) => out.push(check(
            "atomic_exchange",
            if config.allow_non_exchange_rename {
                Level::Warn
            } else {
                Level::Fail
            },
            format!(
                "the Vault filesystem lacks atomic exchange ({other:?}); a concurrent editor \
                 save can be lost"
            ),
        )),
        Err(e) => out.push(check("atomic_exchange", Level::Fail, e.to_string())),
    }
    let id = repo
        .as_ref()
        .and_then(|r| sb_core::view::stored_vault_id(r.common_dir()));
    match &id {
        Some(id) => out.push(check(
            "vault_id",
            Level::Ok,
            format!("the Vault id is {id}"),
        )),
        None => out.push(check(
            "vault_id",
            Level::Info,
            "the Vault has no id yet; `second-brain index` creates it",
        )),
    }
    out.extend(state_checks(config, id.as_deref()));
    if let (Some(repo), Some(id)) = (&repo, id.as_deref()) {
        out.extend(ledger_check(repo, &config.state_path, id));
    }
    out
}

/// Every request ledger row names a commit a ref reaches, the history a backup bundles: a row a
/// deleted branch left behind fails `backup --verify-restore` until `second-brain recover`
/// reconciles it.
fn ledger_check(repo: &Repo, state: &Path, id: &str) -> Option<Check> {
    if !state.join(Db::State.file_name()).is_file() {
        return None;
    }
    // A database that does not open is the `db_state` check's finding.
    let conn = storage::open_read_only(state, Db::State, id).ok()?;
    let outside = repo
        .ref_commits()
        .map_err(|e| e.to_string())
        .and_then(|history| {
            sb_core::turn::recover::ledger_outside(&conn, &history).map_err(|e| e.to_string())
        });
    Some(match outside {
        Ok(ids) if ids.is_empty() => check(
            "request_ledger",
            Level::Ok,
            "every request ledger row names a commit of the Vault's history",
        ),
        Ok(ids) => {
            let mut named = ids.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
            if ids.len() > 5 {
                named.push_str(", ...");
            }
            check(
                "request_ledger",
                Level::Fail,
                format!(
                    "{} request ledger {} commits outside the Vault's history ({named}); \
                     `backup --verify-restore` fails until `second-brain recover` reconciles \
                     them",
                    ids.len(),
                    if ids.len() == 1 {
                        "row names"
                    } else {
                        "rows name"
                    }
                ),
            )
        }
        Err(e) => check("request_ledger", Level::Fail, e),
    })
}

fn state_checks(config: &Config, id: Option<&str>) -> Vec<Check> {
    use std::os::unix::fs::PermissionsExt;
    let mut out = Vec::new();
    let state = &config.state_path;
    let shown = state.display();
    match std::fs::metadata(state) {
        Ok(meta) if meta.is_dir() => {
            let mode = meta.permissions().mode() & 0o777;
            out.push(if mode & 0o077 == 0 {
                check("state_dir", Level::Ok, format!("{shown} (mode {mode:o})"))
            } else {
                check(
                    "state_dir",
                    Level::Warn,
                    format!("{shown} is readable by others (mode {mode:o}); use 0700"),
                )
            });
        }
        Ok(_) => out.push(check(
            "state_dir",
            Level::Fail,
            format!("{shown} is not a directory"),
        )),
        Err(_) => out.push(check(
            "state_dir",
            Level::Info,
            format!("{shown} does not exist yet; `second-brain index` creates it"),
        )),
    }
    for db in Db::ALL {
        let file = state.join(db.file_name());
        if !file.is_file() {
            continue;
        }
        let name = format!("db_{}", db.file_name().trim_end_matches(".sqlite"));
        let Some(id) = id else {
            out.push(check(
                &name,
                Level::Fail,
                format!("{} exists but the Vault has no id", db.file_name()),
            ));
            continue;
        };
        out.push(match storage::open_read_only(state, db, id) {
            Ok(_) => check(
                &name,
                Level::Ok,
                if db.holds_vault_id() {
                    format!("{} is bound to this Vault", db.file_name())
                } else {
                    format!("{} opens with the expected schema", db.file_name())
                },
            ),
            Err(e) => check(&name, Level::Fail, format!("{}: {e}", db.file_name())),
        });
    }
    out
}

/// The runtime checks: Git and SQLite versions.
pub fn runtime_checks() -> Vec<Check> {
    let mut out = Vec::new();
    let (major, minor, patch) = MIN_GIT_VERSION;
    out.push(match git_version() {
        Ok(v) if v >= MIN_GIT_VERSION => check(
            "git_version",
            Level::Ok,
            format!(
                "git {}.{}.{} (needs {major}.{minor}.{patch})",
                v.0, v.1, v.2
            ),
        ),
        Ok(v) => check(
            "git_version",
            Level::Fail,
            format!(
                "git {}.{}.{} is older than {major}.{minor}.{patch}",
                v.0, v.1, v.2
            ),
        ),
        Err(e) => check("git_version", Level::Fail, e.to_string()),
    });
    let (_, text) = sqlite_version();
    out.push(match check_sqlite_floor() {
        Ok(()) => check(
            "sqlite_version",
            Level::Ok,
            format!("sqlite {text} (needs {MIN_SQLITE_VERSION})"),
        ),
        Err(e) => check("sqlite_version", Level::Fail, e.to_string()),
    });
    out
}

/// How a client configuration file stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientState {
    /// A `second-brain` MCP server entry is present and enabled.
    Configured,
    /// The entry is present but disabled.
    Disabled,
    /// An entry is named for Second Brain but its `command` and `args` do not run
    /// `second-brain mcp`.
    Misconfigured,
    /// The file parses but has no `second-brain` entry.
    NotConfigured,
    /// The file is missing.
    Missing,
    /// The file does not parse.
    Malformed,
}

/// Options of the binary that take a value, so the subcommand is the first other argument.
const VALUE_OPTIONS: [&str; 5] = ["--config", "--vault", "--state", "--session", "--client"];

/// The argument words of a command line: a `command` string (split on whitespace, as clients
/// that accept a whole command line do) followed by `args`. `None` when `args` is present but
/// is not an array of strings.
fn command_words(command: &str, args: Option<&Json>) -> Option<Vec<String>> {
    let mut words: Vec<String> = command.split_whitespace().map(str::to_owned).collect();
    match args {
        None | Some(Json::Null) => {}
        Some(Json::Array(list)) => {
            for a in list {
                words.push(a.as_str()?.to_owned());
            }
        }
        Some(_) => return None,
    }
    Some(words)
}

/// Whether `words` run this binary with the subcommand path `sub` (e.g. `["mcp"]` or
/// `["hook", "session-start"]`), skipping the global options before it.
fn invokes(words: &[String], sub: &[&str]) -> bool {
    let Some((program, rest)) = words.split_first() else {
        return false;
    };
    let base = Path::new(program)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if base != "second-brain" {
        return false;
    }
    let mut positional = Vec::new();
    let mut i = 0;
    while i < rest.len() && positional.len() < sub.len() {
        let w = rest[i].as_str();
        if VALUE_OPTIONS.contains(&w) {
            i += 2;
            continue;
        }
        if !w.starts_with('-') {
            positional.push(w);
        }
        i += 1;
    }
    positional == sub
}

/// Whether an MCP server entry (a JSON or TOML table) runs `second-brain mcp`.
fn runs_second_brain(entry: &Json) -> bool {
    let command = entry["command"].as_str().unwrap_or_default();
    command_words(command, entry.get("args")).is_some_and(|w| invokes(&w, &["mcp"]))
}

/// Whether an entry is meant to be Second Brain: by its name or its program.
fn names_second_brain(name: &str, entry: &Json) -> bool {
    let program = entry["command"]
        .as_str()
        .and_then(|c| c.split_whitespace().next())
        .map(|c| {
            Path::new(c)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        })
        .unwrap_or_default();
    name.contains("second-brain") || name.contains("second_brain") || program == "second-brain"
}

fn disabled(entry: &Json) -> bool {
    entry["disabled"].as_bool() == Some(true) || entry["enabled"].as_bool() == Some(false)
}

/// The state of the `second-brain` entry among MCP server tables.
fn servers_state(servers: Option<&Json>) -> ClientState {
    let Some(Json::Object(map)) = servers else {
        return ClientState::NotConfigured;
    };
    let mut found = ClientState::NotConfigured;
    for (name, entry) in map {
        let state = if runs_second_brain(entry) {
            if disabled(entry) {
                ClientState::Disabled
            } else {
                ClientState::Configured
            }
        } else if names_second_brain(name, entry) {
            ClientState::Misconfigured
        } else {
            continue;
        };
        found = merge(found, state);
    }
    found
}

/// Whether a Claude Code style hook configuration runs `second-brain hook session-start` as a
/// `SessionStart` command hook: `hooks.SessionStart[].hooks[]` with `type: "command"`.
fn hook_present(value: &Json) -> bool {
    let Some(groups) = value["hooks"]["SessionStart"].as_array() else {
        return false;
    };
    groups.iter().any(|group| {
        group["hooks"].as_array().is_some_and(|hooks| {
            hooks.iter().any(|h| {
                h["type"] == "command"
                    && h["command"].as_str().is_some_and(|c| {
                        command_words(c, None)
                            .is_some_and(|w| invokes(&w, &["hook", "session-start"]))
                    })
            })
        })
    })
}

/// Whether a Claude Code style hook configuration runs `second-brain hook stop` as a `Stop`
/// command hook: `hooks.Stop[].hooks[]` with `type: "command"`.
fn stop_hook_present(value: &Json) -> bool {
    let Some(groups) = value["hooks"]["Stop"].as_array() else {
        return false;
    };
    groups.iter().any(|group| {
        group["hooks"].as_array().is_some_and(|hooks| {
            hooks.iter().any(|h| {
                h["type"] == "command"
                    && h["command"].as_str().is_some_and(|c| {
                        command_words(c, None).is_some_and(|w| invokes(&w, &["hook", "stop"]))
                    })
            })
        })
    })
}

/// Whether the settings file at `path` configures the stop gate.
fn stop_hook_in(path: &Path) -> bool {
    matches!(parse_file(path), Ok(Some(value)) if stop_hook_present(&value))
}

/// How the `pre-push` hook of a checkout stands: `installed` (it runs the push gate),
/// `not_executable`, `other_hook`, `missing`, or `unknown` when Git does not name the hooks
/// directory in time.
fn pre_push_state(checkout: &Path) -> (&'static str, Option<PathBuf>) {
    use std::os::unix::fs::PermissionsExt;
    let deadline = std::time::Instant::now() + sb_core::record::GATE_BUDGET;
    let Ok(hooks) = crate::gate::hooks_dir(checkout, deadline) else {
        return ("unknown", None);
    };
    let file = hooks.join("pre-push");
    let state = match std::fs::read_to_string(&file) {
        Err(_) => "missing",
        Ok(text) if !crate::gate::runs_pre_push(&text) => "other_hook",
        Ok(_) => match std::fs::metadata(&file) {
            Ok(meta) if meta.permissions().mode() & 0o111 != 0 => "installed",
            _ => "not_executable",
        },
    };
    (state, Some(file))
}

/// The paragraphs of the Vault's rule documents, by hash: where each stands.
fn rule_paragraphs(
    search: &rusqlite::Connection,
) -> rusqlite::Result<std::collections::BTreeMap<String, Vec<(String, i64)>>> {
    let mut stmt = search.prepare(
        "SELECT p.para_hash, n.path, p.start_line FROM note_paragraphs p \
         JOIN notes n ON n.id = p.note_id WHERE n.role = 'rules' ORDER BY n.path, p.ord",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    let mut found: std::collections::BTreeMap<String, Vec<(String, i64)>> = Default::default();
    for row in rows {
        let (hash, path, line) = row?;
        found.entry(hash).or_default().push((path, line));
    }
    Ok(found)
}

/// The record check as `doctor` sees it: the gates' settings, each registered repository
/// with its pre-push hook and the Claude Code stop hook, and every paragraph of an agent
/// instruction file that stands verbatim in a rule document of the Vault. The instruction
/// files are those the configuration names plus `AGENTS.md` and `CLAUDE.md` of each
/// registered repository; the paragraph test is the judge's own
/// ([`sb_core::documents::paragraphs`]). Places are reported, never text. The stop hook is
/// read for the clients `stop_hook_read_for` names; the section says nothing of the others.
pub fn record_check(config: &Config, home: Option<&Path>) -> (Vec<Check>, Json) {
    use sb_core::record::registry;
    let gates = json!({
        "stop": config.record.stop,
        "pre_push": config.record.pre_push,
    });
    let search = match crate::record::open_search(config) {
        Ok(search) => search,
        Err(failure) => {
            return (
                Vec::new(),
                json!({"available": false, "detail": failure.detail, "gates": gates}),
            );
        }
    };
    let claims = registry::claims_of_index(&search).unwrap_or_default();
    let registered = registry::registered(&claims, &config.vault_path);
    let user_stop = home.is_some_and(|h| stop_hook_in(&h.join(".claude/settings.json")));
    let mut repositories = Vec::new();
    let mut files: Vec<PathBuf> = config.record.instruction_files.clone();
    let mut hooked = 0;
    for claim in &claims {
        let root = PathBuf::from(&claim.repository);
        if !registered.contains(claim) {
            repositories.push(json!({
                "owner": claim.owner,
                "repository": claim.repository,
                "registered": false,
            }));
            continue;
        }
        let (state, hook) = pre_push_state(&root);
        hooked += usize::from(state == "installed");
        let stop = if user_stop {
            "configured"
        } else if [".claude/settings.json", ".claude/settings.local.json"]
            .iter()
            .any(|rel| stop_hook_in(&root.join(rel)))
        {
            "configured_in_repository"
        } else {
            "not_configured"
        };
        repositories.push(json!({
            "owner": claim.owner,
            "repository": claim.repository,
            "registered": true,
            "pre_push_hook": state,
            "hook": hook,
            "claude_code_stop_hook": stop,
        }));
        for name in ["AGENTS.md", "CLAUDE.md"] {
            let file = root.join(name);
            if file.is_file() && !files.contains(&file) {
                files.push(file);
            }
        }
    }
    let rules = rule_paragraphs(&search).unwrap_or_default();
    let mut read = Vec::new();
    let mut copies = Vec::new();
    for file in &files {
        let Ok(text) = std::fs::read_to_string(file) else {
            read.push(json!({"file": file, "status": "unreadable"}));
            continue;
        };
        let hashes = sb_core::documents::paragraphs::text_hashes(&text);
        read.push(json!({"file": file, "status": "read", "paragraphs": hashes.len()}));
        for h in hashes {
            for (rule, line) in rules.get(&h.hash).into_iter().flatten() {
                copies.push(json!({
                    "file": file,
                    "line": h.start_line,
                    "rule": rule,
                    "rule_line": line,
                }));
            }
        }
    }
    let checks = vec![
        check(
            "record_gates",
            Level::Info,
            format!(
                "stop {}, pre-push {}; {} registered {}, {hooked} with the pre-push hook; \
                 Claude Code stop hook {} in the user settings (no other client's stop hook \
                 is read)",
                config.record.stop.as_str(),
                config.record.pre_push.as_str(),
                registered.len(),
                if registered.len() == 1 {
                    "repository"
                } else {
                    "repositories"
                },
                if user_stop {
                    "configured"
                } else {
                    "not configured"
                },
            ),
        ),
        if copies.is_empty() {
            check(
                "instruction_copies",
                Level::Ok,
                format!(
                    "no paragraph of {} instruction {} stands in a rule document",
                    files.len(),
                    if files.len() == 1 { "file" } else { "files" }
                ),
            )
        } else {
            check(
                "instruction_copies",
                Level::Warn,
                format!(
                    "{} {} of the instruction files in a rule document of the Vault as well; \
                     keep each rule in one place and link to it",
                    copies.len(),
                    if copies.len() == 1 {
                        "paragraph stands"
                    } else {
                        "paragraphs stand"
                    }
                ),
            )
        },
    ];
    (
        checks,
        json!({
            "available": true,
            "gates": gates,
            "stop_hook_read_for": ["claude-code"],
            "repositories": repositories,
            "instruction_files": read,
            "copies": copies,
        }),
    )
}

/// Reads a client configuration file: JSON, or TOML for `.toml` files.
fn parse_file(path: &Path) -> Result<Option<Json>, ()> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return if path.exists() { Err(()) } else { Ok(None) };
    };
    if path.extension().is_some_and(|e| e == "toml") {
        let value: toml::Value = toml::from_str(&text).map_err(|_| ())?;
        serde_json::to_value(value).map(Some).map_err(|_| ())
    } else {
        serde_json::from_str(&text).map(Some).map_err(|_| ())
    }
}

/// The MCP server table key of a configuration file.
fn servers_of(value: &Json) -> Option<&Json> {
    value
        .get("mcpServers")
        .or_else(|| value.get("mcp_servers"))
        .or_else(|| value.get("servers"))
}

/// The state of one client configuration file.
pub fn file_state(path: &Path) -> (ClientState, bool) {
    match parse_file(path) {
        Err(()) => (ClientState::Malformed, false),
        Ok(None) => (ClientState::Missing, false),
        Ok(Some(value)) => (servers_state(servers_of(&value)), hook_present(&value)),
    }
}

/// One client configuration file doctor looks at.
pub struct ClientFile {
    pub client: &'static str,
    pub path: PathBuf,
    /// Whether the file carries hooks (and not MCP servers).
    pub hooks: bool,
}

/// The well-known configuration files of the supported clients under a home directory: for each
/// client the file its own `mcp add` command writes. A client that moved its file between
/// releases lists both places, newest first, and the first one that exists is the one checked.
pub fn client_files(home: &Path) -> Vec<ClientFile> {
    let f = |client, candidates: &[&str], hooks| ClientFile {
        client,
        path: candidates
            .iter()
            .map(|rel| home.join(rel))
            .find(|path| path.exists())
            .unwrap_or_else(|| home.join(candidates[0])),
        hooks,
    };
    vec![
        f("claude-code", &[".claude.json"], false),
        f("claude-code", &[".claude/settings.json"], true),
        f("codex", &[".codex/config.toml"], false),
        f(
            "antigravity",
            &[
                ".gemini/config/mcp_config.json",
                ".gemini/antigravity/mcp_config.json",
            ],
            false,
        ),
        f("devin", &[".config/devin/mcp_config.json"], false),
        f("cursor", &[".cursor/mcp.json"], false),
    ]
}

/// The client configuration checks.
pub fn client_checks(home: Option<&Path>) -> Vec<Json> {
    let Some(home) = home else {
        return Vec::new();
    };
    client_files(home)
        .into_iter()
        .map(|cf| {
            let (state, hook) = file_state(&cf.path);
            let mut entry = json!({
                "client": cf.client,
                "file": cf.path,
            });
            if cf.hooks {
                let hook_state = |configured: bool| match state {
                    ClientState::Missing => "missing",
                    ClientState::Malformed => "malformed",
                    _ if configured => "configured",
                    _ => "not_configured",
                };
                entry["session_start_hook"] = json!(hook_state(hook));
                entry["stop_hook"] = json!(hook_state(stop_hook_in(&cf.path)));
            } else {
                entry["mcp"] = json!(state);
            }
            entry
        })
        .collect()
}

/// A short, stable, non-reversible label for a profile directory name.
fn profile_label(name: &str) -> String {
    Sha256::digest(name.as_bytes())
        .iter()
        .take(4)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// MCP configuration files inside a T3 Code provider profile, bounded in depth and count.
fn profile_configs(dir: &Path) -> Vec<PathBuf> {
    const NAMES: [&str; 5] = [
        "config.toml",
        "mcp.json",
        "mcp_config.json",
        "settings.json",
        ".claude.json",
    ];
    fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        if depth > 3 || out.len() >= 32 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            if kind.is_dir() && !matches!(name.as_str(), "logs" | "cache" | "sessions" | "tmp") {
                walk(&entry.path(), depth + 1, out);
            } else if kind.is_file() && NAMES.contains(&name.as_str()) {
                out.push(entry.path());
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, 0, &mut out);
    out
}

/// `doctor --t3`: every provider profile under `<root>/userdata/providers/<provider>/<profile>/`.
pub fn t3_checks(root: &Path) -> Json {
    let providers = root.join("userdata").join("providers");
    let Ok(entries) = std::fs::read_dir(&providers) else {
        return json!({
            "root_found": root.is_dir(),
            "profiles": [],
            "detail": "no T3 Code provider profiles were found",
        });
    };
    let mut profiles = Vec::new();
    let mut providers_seen: Vec<_> = entries.flatten().collect();
    providers_seen.sort_by_key(|e| e.file_name());
    for provider in providers_seen {
        if !provider.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let provider_name = provider.file_name().to_string_lossy().into_owned();
        let Ok(inner) = std::fs::read_dir(provider.path()) else {
            continue;
        };
        let mut inner: Vec<_> = inner.flatten().collect();
        inner.sort_by_key(|e| e.file_name());
        for profile in inner {
            if !profile.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let files = profile_configs(&profile.path());
            let mut state = ClientState::Missing;
            let mut checked = Vec::new();
            for file in &files {
                let (s, _) = file_state(file);
                let rel = file
                    .strip_prefix(profile.path())
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                checked.push(json!({"file": rel, "mcp": s}));
                state = merge(state, s);
            }
            profiles.push(json!({
                "provider": provider_name,
                "profile": profile_label(&profile.file_name().to_string_lossy()),
                "mcp": state,
                "files": checked,
            }));
        }
    }
    json!({ "root_found": true, "profiles": profiles })
}

/// The overall state of a profile from its files: configured beats disabled beats
/// misconfigured beats malformed beats not configured beats missing.
fn merge(a: ClientState, b: ClientState) -> ClientState {
    let rank = |s: ClientState| match s {
        ClientState::Configured => 5,
        ClientState::Disabled => 4,
        ClientState::Misconfigured => 3,
        ClientState::Malformed => 2,
        ClientState::NotConfigured => 1,
        ClientState::Missing => 0,
    };
    if rank(b) > rank(a) { b } else { a }
}

/// The whole `doctor` report.
pub fn report(
    config: Result<Config, Failure>,
    config_shown: Option<String>,
    home: Option<&Path>,
    t3_root: Option<&Path>,
) -> Json {
    let mut checks = runtime_checks();
    let mut record = None;
    match &config {
        Ok(config) => {
            checks.insert(
                0,
                check(
                    "config",
                    Level::Ok,
                    match &config_shown {
                        Some(p) => format!("{p} loads and validates"),
                        None => "the --vault and --state flags validate".to_owned(),
                    },
                ),
            );
            checks.extend(vault_checks(config));
            let (found, section) = record_check(config, home);
            checks.extend(found);
            record = Some(section);
        }
        Err(f) => checks.insert(
            0,
            check("config", Level::Fail, format!("{}: {}", f.code, f.detail)),
        ),
    }
    let worst = checks.iter().map(|c| c.level).max().unwrap_or(Level::Ok);
    let mut out = json!({
        "status": match worst {
            Level::Fail => "fail",
            Level::Warn => "warn",
            _ => "ok",
        },
        "checks": checks,
        "clients": client_checks(home),
    });
    if let Some(record) = record {
        out["record_check"] = record;
    }
    if let Some(root) = t3_root {
        out["t3"] = t3_checks(root);
    }
    redacted(out, home)
}

/// The human-readable `doctor` report.
pub fn render_text(report: &Json) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Second Brain doctor: {}",
        report["status"].as_str().unwrap_or("?")
    );
    for c in report["checks"].as_array().into_iter().flatten() {
        let mark = match c["level"].as_str() {
            Some("ok") => "ok  ",
            Some("info") => "info",
            Some("warn") => "WARN",
            _ => "FAIL",
        };
        let _ = writeln!(
            out,
            "  [{mark}] {:<16} {}",
            c["name"].as_str().unwrap_or(""),
            c["detail"].as_str().unwrap_or("")
        );
    }
    let _ = writeln!(out, "\nClients:");
    for c in report["clients"].as_array().into_iter().flatten() {
        let state = c["mcp"]
            .as_str()
            .map(|s| format!("mcp {s}"))
            .or_else(|| {
                c["session_start_hook"].as_str().map(|s| {
                    format!(
                        "session-start hook {s}, stop hook {}",
                        c["stop_hook"].as_str().unwrap_or("?")
                    )
                })
            })
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "  {:<12} {:<40} {state}",
            c["client"].as_str().unwrap_or(""),
            c["file"].as_str().unwrap_or("")
        );
    }
    if let Some(record) = report
        .get("record_check")
        .filter(|r| r["available"] == true)
    {
        let _ = writeln!(out, "\nRecord check:");
        for r in record["repositories"].as_array().into_iter().flatten() {
            let state = if r["registered"] == true {
                format!(
                    "pre-push hook {}, Claude Code stop hook {}",
                    r["pre_push_hook"].as_str().unwrap_or("?"),
                    r["claude_code_stop_hook"].as_str().unwrap_or("?")
                )
            } else {
                "no Git work tree here".to_owned()
            };
            let _ = writeln!(
                out,
                "  {:<24} {:<40} {state}",
                r["owner"].as_str().unwrap_or(""),
                r["repository"].as_str().unwrap_or("")
            );
        }
        for c in record["copies"].as_array().into_iter().flatten() {
            let _ = writeln!(
                out,
                "  copy: {}:{} stands in {}:{}",
                c["file"].as_str().unwrap_or(""),
                c["line"],
                c["rule"].as_str().unwrap_or(""),
                c["rule_line"]
            );
        }
    }
    if let Some(t3) = report.get("t3") {
        let _ = writeln!(out, "\nT3 Code provider profiles:");
        let profiles = t3["profiles"].as_array().cloned().unwrap_or_default();
        if profiles.is_empty() {
            let _ = writeln!(out, "  none found");
        }
        for p in profiles {
            let _ = writeln!(
                out,
                "  {:<12} profile {}  mcp {}",
                p["provider"].as_str().unwrap_or(""),
                p["profile"].as_str().unwrap_or(""),
                p["mcp"].as_str().unwrap_or("")
            );
        }
    }
    out
}

/// `check-config`: the configuration, the Vault repository and the paths, without mutating.
pub fn check_config(
    config: &Config,
    config_shown: Option<String>,
    home: Option<&Path>,
) -> (bool, Json) {
    let mut checks = vec![check(
        "config",
        Level::Ok,
        match config_shown {
            Some(p) => format!("{p} parses; every bound is in range"),
            None => "the --vault and --state flags validate".to_owned(),
        },
    )];
    checks.extend(runtime_checks());
    match Repo::open(&config.vault_path, &[]) {
        Ok(repo) => checks.push(check(
            "vault_git",
            Level::Ok,
            format!(
                "{} is the top-level work tree of a Git repository on {}",
                config.vault_path.display(),
                repo.branch()
            ),
        )),
        Err(e) => checks.push(check(
            "vault_git",
            Level::Fail,
            format!("{}: {e}", config.vault_path.display()),
        )),
    }
    checks.extend(state_checks(
        config,
        sb_core::view::fs_git_dirs(&config.vault_path)
            .and_then(|(_, common)| sb_core::view::stored_vault_id(&common))
            .as_deref(),
    ));
    let ok = checks.iter().all(|c| c.level != Level::Fail);
    (
        ok,
        redacted(
            json!({
                "status": if ok { "ok" } else { "invalid" },
                "vault_path": config.vault_path,
                "state_path": config.state_path,
                "soft_doc_chars": config.soft_doc_chars,
                "max_doc_chars": config.max_doc_chars,
                "verified_days": config.verified_days,
                "stale_slice_days": config.stale_slice_days,
                "followup_ttl_days": config.followup_ttl_days,
                "context_max_logs": config.context_max_logs,
                "context_max_bytes": config.context_max_bytes,
                "embed": config.embed,
                "checks": checks,
            }),
            home,
        ),
    )
}
