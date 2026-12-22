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
use sb_core::turn::{HELD_DIR, held_saves};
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

/// The work tree check: what `git status` shows, and what it cannot show. `waiting` counts the
/// writes Core could not put in place: their files differ from `HEAD` and are nobody's edits.
fn worktree_check(dirty: usize, respelled: usize, waiting: usize) -> Check {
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
    let mut detail = format!(
        "{}; writes naming them refuse manual_edit until they are committed or restored",
        found.join("; ")
    );
    if waiting > 0 {
        detail.push_str(&format!(
            "; {waiting} of Core's own {} not in place yet: do not commit its file, which would \
             undo it, but do what `second-brain health` says of it",
            if waiting == 1 {
                "writes is"
            } else {
                "writes are"
            }
        ));
    }
    check("vault_worktree", Level::Warn, detail)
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
                let waiting = held_saves(&repo.common_dir().join(HELD_DIR))
                    .iter()
                    .filter(|save| save.unpublished)
                    .count();
                out.push(worktree_check(dirty, respelled(repo, vault), waiting));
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
            Err(e) if db == Db::Search && e.is_damaged() => check(
                &name,
                Level::Fail,
                format!(
                    "{}: {e}; it is a cache: `second-brain index --rebuild` sets the file aside \
                     and builds a new one",
                    db.file_name()
                ),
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

/// The argument words of an entry's `command` and `args`: `command` is a whole command line,
/// or a list of words as OpenCode writes it. `None` when either is of another type.
fn entry_words(entry: &Json) -> Option<Vec<String>> {
    match &entry["command"] {
        Json::Null => command_words("", entry.get("args")),
        Json::String(command) => command_words(command, entry.get("args")),
        Json::Array(list) => {
            let mut words: Vec<String> = list
                .iter()
                .map(|w| w.as_str().map(str::to_owned))
                .collect::<Option<_>>()?;
            words.extend(command_words("", entry.get("args"))?);
            Some(words)
        }
        _ => None,
    }
}

/// Whether an MCP server entry (a JSON or TOML table) runs `second-brain mcp`.
fn runs_second_brain(entry: &Json) -> bool {
    entry_words(entry).is_some_and(|w| invokes(&w, &["mcp"]))
}

/// The MCP profile an entry that runs `second-brain mcp` serves: `read-only` when it passes
/// `--profile read-only` (or `--profile=read-only`), else `full`.
fn mcp_profile(entry: &Json) -> &'static str {
    let words = entry_words(entry).unwrap_or_default();
    let read_only = words.iter().any(|w| w == "--profile=read-only")
        || words
            .windows(2)
            .any(|pair| pair[0] == "--profile" && pair[1] == "read-only");
    if read_only { "read-only" } else { "full" }
}

/// Whether an entry is meant to be Second Brain: by its name or its program.
fn names_second_brain(name: &str, entry: &Json) -> bool {
    let program = entry_words(entry)
        .and_then(|w| w.into_iter().next())
        .map(|c| {
            Path::new(&c)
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

/// The state of the `second-brain` entry among MCP server tables, with the profile it serves
/// when it is configured: `full` when any enabled entry serves every tool.
fn servers_state(servers: Option<&Json>) -> (ClientState, Option<&'static str>) {
    let Some(Json::Object(map)) = servers else {
        return (ClientState::NotConfigured, None);
    };
    let mut found = ClientState::NotConfigured;
    let mut profile = None;
    for (name, entry) in map {
        let state = if runs_second_brain(entry) {
            if disabled(entry) {
                ClientState::Disabled
            } else {
                profile = merge_profile(profile, Some(mcp_profile(entry)));
                ClientState::Configured
            }
        } else if names_second_brain(name, entry) {
            ClientState::Misconfigured
        } else {
            continue;
        };
        found = merge(found, state);
    }
    (found, profile.filter(|_| found == ClientState::Configured))
}

/// Two MCP profiles together: `full` beats `read-only`.
fn merge_profile(a: Option<&'static str>, b: Option<&'static str>) -> Option<&'static str> {
    match (a, b) {
        (Some("full"), _) | (_, Some("full")) => Some("full"),
        (a, b) => a.or(b),
    }
}

/// Where a client's hook configuration keeps its hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookShape {
    /// Claude Code and Codex: `hooks.<Event>[]`, groups whose `hooks[]` hold handlers with
    /// `type: "command"`.
    Grouped,
    /// Devin's `config.json`: `hooks.<Event>[]`, groups or handlers.
    UnderHooks,
    /// Devin's `hooks.v1.json`: `<Event>[]` at the top, groups or handlers.
    TopLevel,
    /// Antigravity's `hooks.json`: named hooks, `{"<name>": {"enabled"?: bool, "<Event>":
    /// [...]}}`; a name with `"enabled": false` runs nothing.
    Named,
    /// A file whose client is not known (a T3 Code provider profile): any of the above.
    Any,
}

/// The `SessionStart` event and the subcommand its hook runs.
const SESSION_START: (&str, &[&str]) = ("SessionStart", &["hook", "session-start"]);
/// The `Stop` event and the subcommand its hook runs.
const STOP: (&str, &[&str]) = ("Stop", &["hook", "stop"]);

/// Whether a hook handler runs this binary with the subcommand path `sub`. A strict handler
/// says `type: "command"`; another may leave the type out.
fn handler_runs(handler: &Json, sub: &[&str], strict: bool) -> bool {
    let command = match handler.get("type") {
        None => !strict,
        Some(kind) => kind == "command",
    };
    command && entry_words(handler).is_some_and(|w| invokes(&w, sub))
}

/// Whether a list of hook groups (`{"hooks": [handler...]}`), or with `strict` unset of
/// handlers, runs this binary with `sub`.
fn list_runs(list: &Json, sub: &[&str], strict: bool) -> bool {
    list.as_array().into_iter().flatten().any(|item| {
        match item.get("hooks").and_then(Json::as_array) {
            Some(handlers) => handlers.iter().any(|h| handler_runs(h, sub, strict)),
            None => !strict && handler_runs(item, sub, strict),
        }
    })
}

/// Whether a hook configuration of a shape runs this binary for an event.
fn hook_runs(value: &Json, shape: HookShape, (event, sub): (&str, &[&str])) -> bool {
    let under = |strict| list_runs(&value["hooks"][event], sub, strict);
    let top = || list_runs(&value[event], sub, false);
    let named = || {
        value.as_object().into_iter().flatten().any(|(_, hook)| {
            hook.is_object()
                && hook["enabled"].as_bool() != Some(false)
                && list_runs(&hook[event], sub, false)
        })
    };
    match shape {
        HookShape::Grouped => under(true),
        HookShape::UnderHooks => under(false),
        HookShape::TopLevel => top(),
        HookShape::Named => named(),
        HookShape::Any => under(false) || top() || named(),
    }
}

/// Whether the hook file at `path` configures the stop gate.
fn stop_hook_in(path: &Path, shape: HookShape) -> bool {
    matches!(parse_file(path), Ok(Some(value)) if hook_runs(&value, shape, STOP))
}

/// How a hook of a parsed hook file stands: `configured`, `not_configured`, `missing` or
/// `malformed`.
fn hook_state(
    parsed: &Result<Option<Json>, ()>,
    shape: HookShape,
    event: (&str, &[&str]),
) -> &'static str {
    match parsed {
        Err(()) => "malformed",
        Ok(None) => "missing",
        Ok(Some(value)) if hook_runs(value, shape, event) => "configured",
        Ok(Some(_)) => "not_configured",
    }
}

/// How a Git hook of the record check stands in a checkout: `installed` (it runs the check),
/// `not_executable`, `other_hook`, `missing`, or `unknown` when Git does not name the hooks
/// directory in time.
fn git_hook_state(checkout: &Path, hook: crate::gate::GitHook) -> (&'static str, Option<PathBuf>) {
    use std::os::unix::fs::PermissionsExt;
    let deadline = std::time::Instant::now() + sb_core::record::GATE_BUDGET;
    let Ok(hooks) = crate::gate::hooks_dir(checkout, deadline) else {
        return ("unknown", None);
    };
    let file = hooks.join(hook.name());
    let state = match std::fs::read_to_string(&file) {
        Err(_) => "missing",
        Ok(text) if !hook.runs(&text) => "other_hook",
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
/// with its pre-push hook and the stop hook of each client, and every paragraph of an agent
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
    let vault_common = registry::common_dir(&config.vault_path);
    let user_stops = home.map(user_stop_hooks).unwrap_or_default();
    let user_stop = |client: &str| user_stops.get(client).copied().unwrap_or(false);
    let mut repositories = Vec::new();
    let mut files: Vec<PathBuf> = config.record.instruction_files.clone();
    let mut hooked = 0;
    for claim in &claims {
        let root = PathBuf::from(&claim.repository);
        if !registered.contains(claim) {
            let is_vault = registry::common_dir(&root)
                .is_some_and(|common| Some(&common) == vault_common.as_ref());
            repositories.push(json!({
                "owner": claim.owner,
                "repository": claim.repository,
                "registered": false,
                "reason": if is_vault { "vault" } else { "no_work_tree" },
            }));
            continue;
        }
        use crate::gate::GitHook;
        let (state, hook) = git_hook_state(&root, GitHook::PrePush);
        let [commit, merge, rewrite] = [
            GitHook::PostCommit,
            GitHook::PostMerge,
            GitHook::PostRewrite,
        ]
        .map(|hook| git_hook_state(&root, hook).0);
        hooked += usize::from([state, commit, merge, rewrite] == ["installed"; 4]);
        let stop = if user_stop("claude-code") {
            "configured"
        } else if [".claude/settings.json", ".claude/settings.local.json"]
            .iter()
            .any(|rel| stop_hook_in(&root.join(rel), HookShape::Grouped))
        {
            "configured_in_repository"
        } else {
            "not_configured"
        };
        let mut stops = serde_json::Map::new();
        for client in STOP_HOOK_CLIENTS {
            let state = match client {
                "claude-code" => stop,
                _ if user_stop(client) => "configured",
                _ => "not_configured",
            };
            stops.insert(client.to_owned(), json!(state));
        }
        repositories.push(json!({
            "owner": claim.owner,
            "repository": claim.repository,
            "registered": true,
            "pre_push_hook": state,
            "post_commit_hook": commit,
            "post_merge_hook": merge,
            "post_rewrite_hook": rewrite,
            "hook": hook,
            "claude_code_stop_hook": stop,
            "stop_hooks": stops,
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
    let configured: Vec<&str> = STOP_HOOK_CLIENTS
        .iter()
        .copied()
        .filter(|c| user_stop(c))
        .collect();
    let checks = vec![
        check(
            "record_gates",
            Level::Info,
            format!(
                "stop {}, pre-push {}; {} registered {}, {hooked} with all its Git hooks; \
                 stop hook configured in the user settings of {} (read for {})",
                config.record.stop.as_str(),
                config.record.pre_push.as_str(),
                registered.len(),
                if registered.len() == 1 {
                    "repository"
                } else {
                    "repositories"
                },
                if configured.is_empty() {
                    "no client".to_owned()
                } else {
                    configured.join(", ")
                },
                STOP_HOOK_CLIENTS.join(", "),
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
            "stop_hook_read_for": STOP_HOOK_CLIENTS,
            "stop_hooks": STOP_HOOK_CLIENTS
                .iter()
                .map(|c| (
                    (*c).to_owned(),
                    json!(if user_stop(c) { "configured" } else { "not_configured" })
                ))
                .collect::<serde_json::Map<_, _>>(),
            "repositories": repositories,
            "instruction_files": read,
            "copies": copies,
        }),
    )
}

/// JSON with comments (`//` and `/* */`) and trailing commas, as JSONC allows, made plain
/// JSON. Text inside strings is kept as it is.
fn jsonc_to_json(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut stripped = String::with_capacity(text.len());
    let mut i = 0;
    let mut in_string = false;
    while i < chars.len() {
        let c = chars[i];
        if in_string {
            stripped.push(c);
            if c == '\\' && i + 1 < chars.len() {
                stripped.push(chars[i + 1]);
                i += 1;
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            in_string = true;
            stripped.push(c);
        } else if c == '/' && chars.get(i + 1) == Some(&'/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
            stripped.push(' ');
            continue;
        } else {
            stripped.push(c);
        }
        i += 1;
    }
    // A comma before a closing bracket, outside strings.
    let chars: Vec<char> = stripped.chars().collect();
    let mut out = String::with_capacity(stripped.len());
    let mut in_string = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if in_string {
            out.push(c);
            if c == '\\' && i + 1 < chars.len() {
                out.push(chars[i + 1]);
                i += 1;
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            in_string = true;
            out.push(c);
        } else if c == ',' {
            let next = chars[i + 1..].iter().find(|c| !c.is_whitespace());
            if !matches!(next, Some('}' | ']')) {
                out.push(c);
            }
        } else {
            out.push(c);
        }
        i += 1;
    }
    out
}

/// Reads a client configuration file: JSON, TOML for `.toml` files, and JSONC for `.jsonc`
/// files and OpenCode's `opencode.json`, which takes comments too.
fn parse_file(path: &Path) -> Result<Option<Json>, ()> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return if path.exists() { Err(()) } else { Ok(None) };
    };
    let jsonc = path.extension().is_some_and(|e| e == "jsonc")
        || path.file_name().is_some_and(|n| n == "opencode.json");
    if path.extension().is_some_and(|e| e == "toml") {
        let value: toml::Value = toml::from_str(&text).map_err(|_| ())?;
        serde_json::to_value(value).map(Some).map_err(|_| ())
    } else if jsonc {
        serde_json::from_str(&jsonc_to_json(&text))
            .map(Some)
            .map_err(|_| ())
    } else {
        serde_json::from_str(&text).map(Some).map_err(|_| ())
    }
}

/// The MCP server table of a configuration file. OpenCode's is `mcp`, or `mcp.servers`.
fn servers_of(value: &Json) -> Option<&Json> {
    value
        .get("mcpServers")
        .or_else(|| value.get("mcp_servers"))
        .or_else(|| value.get("servers"))
        .or_else(|| {
            let mcp = value.get("mcp").filter(|v| v.is_object())?;
            Some(mcp.get("servers").filter(|v| v.is_object()).unwrap_or(mcp))
        })
}

/// How the `second-brain` MCP entry of a parsed configuration file stands, with the profile
/// it serves when it is configured.
fn mcp_state(parsed: &Result<Option<Json>, ()>) -> (ClientState, Option<&'static str>) {
    match parsed {
        Err(()) => (ClientState::Malformed, None),
        Ok(None) => (ClientState::Missing, None),
        Ok(Some(value)) => servers_state(servers_of(value)),
    }
}

/// What a client configuration file holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Holds {
    /// MCP server entries.
    Mcp,
    /// Hooks, kept in this shape.
    Hooks(HookShape),
}

/// One client configuration file doctor looks at.
pub struct ClientFile {
    pub client: &'static str,
    pub path: PathBuf,
    pub holds: Holds,
}

/// The clients whose stop hook `doctor` reads.
pub const STOP_HOOK_CLIENTS: [&str; 4] = ["claude-code", "codex", "antigravity", "devin"];

/// For each client of [`STOP_HOOK_CLIENTS`], whether a hook file of it under `home` runs the
/// stop gate.
fn user_stop_hooks(home: &Path) -> std::collections::BTreeMap<&'static str, bool> {
    let mut found: std::collections::BTreeMap<&'static str, bool> =
        STOP_HOOK_CLIENTS.iter().map(|c| (*c, false)).collect();
    for file in client_files(home) {
        if let Holds::Hooks(shape) = file.holds
            && stop_hook_in(&file.path, shape)
        {
            found.insert(file.client, true);
        }
    }
    found
}

/// The well-known configuration files of the supported clients under a home directory: for each
/// client the file its own `mcp add` command writes. A client that moved its file between
/// releases lists both places, newest first, and the first one that exists is the one checked.
pub fn client_files(home: &Path) -> Vec<ClientFile> {
    let f = |client, candidates: &[&str], holds| ClientFile {
        client,
        path: candidates
            .iter()
            .map(|rel| home.join(rel))
            .find(|path| path.exists())
            .unwrap_or_else(|| home.join(candidates[0])),
        holds,
    };
    vec![
        f("claude-code", &[".claude.json"], Holds::Mcp),
        f(
            "claude-code",
            &[".claude/settings.json"],
            Holds::Hooks(HookShape::Grouped),
        ),
        f("codex", &[".codex/config.toml"], Holds::Mcp),
        f(
            "codex",
            &[".codex/hooks.json"],
            Holds::Hooks(HookShape::Grouped),
        ),
        f(
            "antigravity",
            &[
                ".gemini/config/mcp_config.json",
                ".gemini/antigravity/mcp_config.json",
            ],
            Holds::Mcp,
        ),
        f(
            "antigravity",
            &[".gemini/config/hooks.json"],
            Holds::Hooks(HookShape::Named),
        ),
        f("devin", &[".config/devin/mcp_config.json"], Holds::Mcp),
        f(
            "devin",
            &[".config/devin/config.json"],
            Holds::Hooks(HookShape::UnderHooks),
        ),
        f(
            "devin",
            &[".config/devin/hooks.v1.json"],
            Holds::Hooks(HookShape::TopLevel),
        ),
        f(
            "opencode",
            &[
                ".config/opencode/opencode.jsonc",
                ".config/opencode/opencode.json",
            ],
            Holds::Mcp,
        ),
        f("cursor", &[".cursor/mcp.json"], Holds::Mcp),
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
            let parsed = parse_file(&cf.path);
            let mut entry = json!({
                "client": cf.client,
                "file": cf.path,
            });
            match cf.holds {
                Holds::Hooks(shape) => {
                    entry["session_start_hook"] = json!(hook_state(&parsed, shape, SESSION_START));
                    entry["stop_hook"] = json!(hook_state(&parsed, shape, STOP));
                }
                Holds::Mcp => {
                    let (state, profile) = mcp_state(&parsed);
                    entry["mcp"] = json!(state);
                    if let Some(profile) = profile {
                        entry["profile"] = json!(profile);
                    }
                }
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
    const NAMES: [&str; 6] = [
        "config.toml",
        "hooks.json",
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
            } else if NAMES.contains(&name.as_str())
                && (kind.is_file() || (kind.is_symlink() && entry.path().is_file()))
            {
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
            let mut mcp_profile = None;
            let mut hooks: Option<(bool, bool)> = None;
            let mut checked = Vec::new();
            for file in &files {
                let rel = file
                    .strip_prefix(profile.path())
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                let parsed = parse_file(file);
                if file.file_name().is_some_and(|n| n == "hooks.json") {
                    let start = hook_state(&parsed, HookShape::Any, SESSION_START);
                    let stop = hook_state(&parsed, HookShape::Any, STOP);
                    checked.push(json!({
                        "file": rel,
                        "session_start_hook": start,
                        "stop_hook": stop,
                    }));
                    let (a, b) = hooks.unwrap_or_default();
                    hooks = Some((a || start == "configured", b || stop == "configured"));
                    continue;
                }
                let (s, p) = mcp_state(&parsed);
                let mut entry = json!({"file": rel, "mcp": s});
                if let Some(p) = p {
                    entry["profile"] = json!(p);
                }
                checked.push(entry);
                state = merge(state, s);
                mcp_profile = merge_profile(mcp_profile, p);
            }
            let mut entry = json!({
                "provider": provider_name,
                "profile": profile_label(&profile.file_name().to_string_lossy()),
                "mcp": state,
                "files": checked,
            });
            if state == ClientState::Configured
                && let Some(p) = mcp_profile
            {
                entry["mcp_profile"] = json!(p);
            }
            if let Some((start, stop)) = hooks {
                let shown = |on: bool| if on { "configured" } else { "not_configured" };
                entry["session_start_hook"] = json!(shown(start));
                entry["stop_hook"] = json!(shown(stop));
            }
            profiles.push(entry);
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
            .map(|s| match c["profile"].as_str() {
                Some(profile) => format!("mcp {s} ({profile})"),
                None => format!("mcp {s}"),
            })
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
                let stops = STOP_HOOK_CLIENTS
                    .iter()
                    .map(|c| format!("{c} {}", r["stop_hooks"][c].as_str().unwrap_or("?")))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "pre-push hook {}, commit hooks {}/{}/{}; stop hook: {stops}",
                    r["pre_push_hook"].as_str().unwrap_or("?"),
                    r["post_commit_hook"].as_str().unwrap_or("?"),
                    r["post_merge_hook"].as_str().unwrap_or("?"),
                    r["post_rewrite_hook"].as_str().unwrap_or("?"),
                )
            } else if r["reason"] == "vault" {
                "Vault itself (not registered)".to_owned()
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
            let mut line = format!(
                "  {:<12} profile {}  mcp {}",
                p["provider"].as_str().unwrap_or(""),
                p["profile"].as_str().unwrap_or(""),
                p["mcp"].as_str().unwrap_or("")
            );
            if let Some(profile) = p["mcp_profile"].as_str() {
                let _ = write!(line, " ({profile})");
            }
            if let Some(start) = p["session_start_hook"].as_str() {
                let _ = write!(
                    line,
                    ", session-start hook {start}, stop hook {}",
                    p["stop_hook"].as_str().unwrap_or("?")
                );
            }
            let _ = writeln!(out, "{line}");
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
                "grace_doc_chars": config.grace_doc_chars,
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
