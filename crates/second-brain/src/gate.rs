//! The two gates of the record check and the installer of the second.
//!
//! - `second-brain hook stop`: the end of an agent's turn, for a client whose stop hook can
//!   send the agent back to work. In a registered repository it asks the session for the commits
//!   it made that nothing of its own acknowledges, in every work tree, once for each commit.
//! - `second-brain hook pre-push`: Git's pre-push hook. It refuses a push that would add a
//!   commit no record and no reason acknowledges and the remote does not hold.
//! - `second-brain hook post-commit`, `post-merge` and `post-rewrite`: Git's hooks that note which
//!   session made a commit or a merge and which commit an amended or rebased one replaces
//!   ([`sb_core::record::author`]). They say nothing and fail no commit.
//! - `second-brain hook install`: writes these four hooks into a registered repository.
//!
//! A gate reads as `record status` reads: no lock, read-only databases, bounded Git calls. It
//! never locks its owner out: outside a registered repository it is silent, and whatever goes
//! wrong (no configuration, no index, a busy database, Git failing or late) ends as a warning
//! while the turn ends and the push passes. The only thing a gate writes is the stop hook's
//! memory of the commits it asked for, one small file per session under
//! `<state_path>/stop-hook/`.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use sb_core::config::{Config, GateMode};
use sb_core::record::marks::Reader;
use sb_core::record::registry::{Located, git_root};
use sb_core::record::standing;
use sb_core::record::trailer::is_commit_id;
use sb_core::record::{Authors, Caller, GATE_BUDGET, author, probe};
use serde_json::{Value as Json, json};
use sha2::{Digest as _, Sha256};

use crate::record::{self, Unacknowledged};
use crate::tools::{Failure, Output};

/// The directory of the stop hook's memory, under the state directory.
pub const MEMORY_DIR: &str = "stop-hook";

/// How long a session's memory outlives its last refusal.
const MEMORY_TTL: Duration = Duration::from_secs(30 * 86_400);

/// How many memory files one run looks at when it removes old ones.
const SWEEP_LIMIT: usize = 512;

/// The session key of a hook call that names no session.
const SHARED_SESSION: &str = "shared";

/// How a stop hook's answer is printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum StopFormat {
    /// Claude Code's `Stop` hook: `{"decision": "block", "reason": ...}` on standard output
    /// to send the agent back to work, `{"systemMessage": ...}` for a warning; always exit 0.
    Json,
    /// For clients that take an exit status: the message on standard error and exit 2 to
    /// send the agent back to work; a warning on standard error and exit 0.
    Text,
    /// Antigravity's `Stop` hook: `{"decision": "continue", "reason": ...}` on standard output
    /// to send the agent back to work, `{}` otherwise, a warning on standard error; always
    /// exit 0.
    Antigravity,
}

/// What a gate decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Nothing to say: the turn ends, the push passes.
    Pass,
    /// Something to say, and the turn ends or the push passes all the same.
    Warn(String),
    /// Unrecorded work: back to work, or no push.
    Refuse(String),
}

/// What a stop hook was given on standard input; every field is optional.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StopInput {
    pub session_id: Option<String>,
    /// The conversation a subagent works for (Antigravity's `rootConversationId`): its commits
    /// are the conversation's.
    pub root_id: Option<String>,
    pub cwd: Option<PathBuf>,
    /// The client is already continuing because a stop hook sent it back.
    pub stop_hook_active: bool,
    /// Why the turn ends, when the client says (Antigravity's `terminationReason`).
    pub termination_reason: Option<String>,
}

/// The one termination reason after which a stop hook may send the agent back to work:
/// the agent ended its turn on its own, with no tool call left to make.
pub const NO_TOOL_CALL: &str = "NO_TOOL_CALL";

/// A short text a hook's input names: not empty, at most 256 bytes, no control character.
fn input_text(value: &Json) -> Option<&str> {
    value
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control))
}

/// The session a hook's input names: Claude Code's and Codex's `session_id`, else
/// Antigravity's `conversationId`.
pub fn input_session(value: &Json) -> Option<String> {
    input_text(&value["session_id"])
        .or_else(|| input_text(&value["conversationId"]))
        .map(str::to_owned)
}

/// The working directory a hook's input names: `cwd`, else the first of Antigravity's
/// `workspacePaths` that is an existing absolute directory.
pub fn input_dir(value: &Json) -> Option<PathBuf> {
    let dir = |v: &Json| {
        v.as_str()
            .map(PathBuf::from)
            .filter(|p| p.is_absolute() && p.is_dir())
    };
    dir(&value["cwd"]).or_else(|| {
        value["workspacePaths"]
            .as_array()
            .into_iter()
            .flatten()
            .find_map(dir)
    })
}

impl StopInput {
    /// Reads the input: a JSON object, or anything else, which says nothing. Claude Code's
    /// and Codex's snake_case keys come first, Antigravity's camelCase ones second.
    pub fn parse(text: &str) -> StopInput {
        let value: Json = serde_json::from_str(text).unwrap_or(Json::Null);
        StopInput {
            session_id: input_session(&value),
            root_id: input_text(&value["rootConversationId"]).map(str::to_owned),
            cwd: input_dir(&value),
            stop_hook_active: value["stop_hook_active"].as_bool() == Some(true)
                || value["continuationActive"].as_bool() == Some(true),
            termination_reason: input_text(&value["terminationReason"]).map(str::to_owned),
        }
    }
}

fn did_not_run(what: &str, detail: impl std::fmt::Display) -> Verdict {
    Verdict::Warn(format!(
        "second-brain: the record check did not run, so {what}: {detail}"
    ))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The memory file of a session.
fn memory_file(state_path: &Path, session: &str) -> PathBuf {
    let name = hex(&Sha256::digest(session.as_bytes())[..16]);
    state_path.join(MEMORY_DIR).join(name)
}

/// The key under which a session remembers that it was asked for a commit of a repository.
fn commit_key(located: &Located, commit: &str) -> String {
    let mut hasher = Sha256::new();
    for part in [located.claim.repository.as_str(), commit] {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    hex(&hasher.finalize())
}

fn refused_before(file: &Path, key: &str) -> bool {
    fs::read_to_string(file).is_ok_and(|text| text.lines().any(|line| line == key))
}

/// Remembers that the session was asked for `keys`, and removes the memory of sessions that ended
/// long ago.
fn remember(file: &Path, keys: &[String]) -> std::io::Result<()> {
    let dir = file.parent().expect("a memory file has a directory");
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    let now = SystemTime::now();
    for entry in fs::read_dir(dir)?.flatten().take(SWEEP_LIMIT) {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|at| now.duration_since(at).ok())
            .is_some_and(|age| age > MEMORY_TTL);
        if old && entry.path() != file {
            let _ = fs::remove_file(entry.path());
        }
    }
    let mut out = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(file)?;
    out.write_all((keys.join("\n") + "\n").as_bytes())
}

/// The stop gate. The session whose memory it keeps is `session` (the `--session` option), else
/// the one the client's input names, else `fallback` (what the environment names), else one that
/// every such call shares. `caller` is the session as the process above the hook tells it; the
/// id of the option or the input names it more exactly.
pub fn stop(
    config: Result<Config, Failure>,
    input: &StopInput,
    cwd: &Path,
    session: Option<&str>,
    fallback: Option<&str>,
    caller: Caller,
) -> Verdict {
    let what = "the turn ends";
    // A turn the user cancelled, an error ended or a budget cut short is never continued.
    if input
        .termination_reason
        .as_deref()
        .is_some_and(|reason| reason != NO_TOOL_CALL)
    {
        return Verdict::Pass;
    }
    let config = match config {
        Ok(config) => config,
        Err(failure) => return did_not_run(what, failure.detail),
    };
    let mode = config.record.stop;
    if mode == GateMode::Off || (mode == GateMode::Refuse && input.stop_hook_active) {
        return Verdict::Pass;
    }
    let dir = input.cwd.as_deref().unwrap_or(cwd);
    let claims = match record::claims(&config) {
        Ok(claims) => claims,
        Err(failure) => return did_not_run(what, failure.detail),
    };
    let Some(located) = record::locate(&config, &claims, dir) else {
        return Verdict::Pass;
    };
    // A session named by the option or by the environment is the one its commits were noted under.
    let set = std::env::var_os("SECOND_BRAIN_SESSION").is_some_and(|id| !id.is_empty());
    let named = input.root_id.as_deref().or(input.session_id.as_deref());
    let caller = match named.filter(|_| session.is_none() && !set) {
        Some(id) => caller.named(id),
        None => caller,
    };
    let asked = match record::asked(&config, &located, &caller, Instant::now() + GATE_BUDGET) {
        Ok(asked) => asked,
        Err(failure) => return did_not_run(what, failure.detail),
    };
    if asked.count == 0 {
        return Verdict::Pass;
    }
    if mode == GateMode::Warn {
        return Verdict::Warn(record::message(&located, &asked));
    }
    // Once for each commit in a session: one the session was asked for ends the turn.
    let session = session
        .or(input.session_id.as_deref())
        .or(fallback)
        .unwrap_or(SHARED_SESSION);
    let file = memory_file(&config.state_path, session);
    let new: Vec<String> = asked
        .commits
        .iter()
        .filter(|commit| !refused_before(&file, &commit_key(&located, commit)))
        .cloned()
        .collect();
    if new.is_empty() {
        return Verdict::Pass;
    }
    let keys: Vec<String> = new.iter().map(|c| commit_key(&located, c)).collect();
    let message = record::message(&located, &asked.only(&new));
    match remember(&file, &keys) {
        Ok(()) => Verdict::Refuse(message),
        // Without the memory the same commit could be asked for again: let the turn end.
        Err(e) => did_not_run(
            what,
            format!("{} cannot be written ({e})\n\n{message}", file.display()),
        ),
    }
}

/// The printed answer of a stop verdict and the exit status.
pub fn print_stop(verdict: &Verdict, format: StopFormat) -> (Option<String>, Option<String>, u8) {
    match (verdict, format) {
        (Verdict::Pass, StopFormat::Antigravity) => (Some("{}".to_owned()), None, 0),
        (Verdict::Warn(text), StopFormat::Antigravity) => {
            (Some("{}".to_owned()), Some(text.clone()), 0)
        }
        (Verdict::Refuse(text), StopFormat::Antigravity) => (
            Some(json!({"decision": "continue", "reason": text}).to_string()),
            None,
            0,
        ),
        (Verdict::Pass, _) => (None, None, 0),
        (Verdict::Warn(text), StopFormat::Json) => {
            (Some(json!({"systemMessage": text}).to_string()), None, 0)
        }
        (Verdict::Refuse(text), StopFormat::Json) => (
            Some(json!({"decision": "block", "reason": text}).to_string()),
            None,
            0,
        ),
        (Verdict::Warn(text), StopFormat::Text) => (None, Some(text.clone()), 0),
        (Verdict::Refuse(text), StopFormat::Text) => (None, Some(text.clone()), 2),
    }
}

/// One line of Git's pre-push protocol: `<local ref> <local oid> <remote ref> <remote oid>`.
fn pushed(line: &str) -> Option<(&str, &str, &str)> {
    let mut parts = line.split_whitespace();
    let (name, local, _remote_ref, remote) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    Some((name, local, remote))
}

fn zero(oid: &str) -> bool {
    !oid.is_empty() && oid.bytes().all(|b| b == b'0')
}

/// The commits a remote is known to hold: what its remote-tracking refs name. None when Git was
/// given an address instead of a configured remote.
fn held_by(
    checkout: &Path,
    remote: Option<&str>,
    deadline: Instant,
) -> Result<Vec<String>, probe::ProbeError> {
    let plain = |name: &&str| {
        !name.is_empty()
            && !name.starts_with(['-', '/', '.'])
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'))
    };
    let Some(name) = remote.filter(plain) else {
        return Ok(Vec::new());
    };
    let refs = format!("refs/remotes/{name}/");
    let args = ["for-each-ref", "--format=%(objectname)", &refs];
    let out = probe::git(&[], checkout, &args, None, deadline)?;
    Ok(String::from_utf8_lossy(&out)
        .lines()
        .filter(|id| is_commit_id(id))
        .map(str::to_owned)
        .collect())
}

/// The push gate: `lines` is what Git wrote to the hook's standard input, `None` when it could
/// not be read in time, and `remote` the name it was given for the remote.
pub fn pre_push(
    config: Result<Config, Failure>,
    cwd: &Path,
    remote: Option<&str>,
    lines: Option<&str>,
) -> Verdict {
    let what = "the push passes";
    let config = match config {
        Ok(config) => config,
        Err(failure) => return did_not_run(what, failure.detail),
    };
    let mode = config.record.pre_push;
    if mode == GateMode::Off {
        return Verdict::Pass;
    }
    let claims = match record::claims(&config) {
        Ok(claims) => claims,
        Err(failure) => return did_not_run(what, failure.detail),
    };
    let Some(located) = record::locate(&config, &claims, cwd) else {
        return Verdict::Pass;
    };
    let Some(lines) = lines else {
        return did_not_run(
            what,
            "the pushed refs were not read from standard input in time",
        );
    };
    let deadline = Instant::now() + GATE_BUDGET;
    let known = match Reader::open(&[], &config.vault_path, &config.state_path, deadline)
        .and_then(|reader| reader.of(&located.claim.repository))
    {
        Ok(known) => known,
        Err(e) => return did_not_run(what, e),
    };
    let acknowledged: BTreeSet<String> = known.iter().map(|m| m.commit.clone()).collect();
    let held = match held_by(&located.checkout, remote, deadline) {
        Ok(held) => held,
        Err(e) => return did_not_run(what, e),
    };
    let authors = Authors::load(&config.state_path, &located.checkout);
    let mut found = Vec::new();
    for (name, local, remote) in lines.lines().filter_map(pushed) {
        // Both ids go to `git rev-list --stdin`, where a word starting with `-` is an option:
        // only full hexadecimal object ids are passed on.
        if !is_commit_id(local) || !is_commit_id(remote) {
            return did_not_run(
                what,
                format!(
                    "Git named {} for {} instead of an object id",
                    sb_core::proposals::escape_controls(if is_commit_id(local) {
                        remote
                    } else {
                        local
                    }),
                    sb_core::proposals::escape_controls(name)
                ),
            );
        }
        // A deletion pushes no commit.
        if zero(local) {
            continue;
        }
        // The commits this push adds: those the remote does not have yet, on this branch or any
        // other of its branches.
        let mut also = held.clone();
        if !zero(remote) {
            also.push(remote.to_owned());
        }
        match standing::unrecorded(
            &[],
            &located.checkout,
            local,
            &acknowledged,
            &also,
            &authors,
            deadline,
        ) {
            Ok((0, _)) => {}
            Ok((count, first)) => found.push(Unacknowledged {
                name: name.to_owned(),
                count,
                first,
            }),
            Err(e) => return did_not_run(what, e),
        }
    }
    if found.is_empty() {
        return Verdict::Pass;
    }
    let message = record::push_message(&located, &found);
    match mode {
        GateMode::Refuse => Verdict::Refuse(message),
        _ => Verdict::Warn(message),
    }
}

fn shell_quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// How the installed hook calls the binary: its absolute path and the options that name the
/// configuration the installing command used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub program: PathBuf,
    /// `--config <path>`, or `--vault <dir>` and `--state <dir>`, as given to the command.
    pub options: Vec<String>,
}

impl Invocation {
    fn options(&self) -> String {
        self.options
            .iter()
            .map(|o| format!("{} ", shell_quoted(o)))
            .collect()
    }

    /// The command that runs a hook with this binary and these options.
    fn command(&self, hook: GitHook) -> String {
        format!(
            "{} {}hook {}",
            shell_quoted(&self.program.display().to_string()),
            self.options(),
            hook.name()
        )
    }

    /// Whether a hook file runs `hook` with this binary and these options: by the line
    /// [`Invocation::line`] gives, or as [`Invocation::script`] does.
    fn named_in(&self, hook: GitHook, text: &str) -> bool {
        let program = format!("sb={}", shell_quoted(&self.program.display().to_string()));
        text.contains(&self.command(hook))
            || (text.lines().any(|line| line == program)
                && text.contains(&format!("\"$sb\" {}hook {}", self.options(), hook.name())))
    }

    /// The script of a hook. It runs the installing binary by its absolute path and nothing else:
    /// it never looks a program up by name, since another `second-brain` on `PATH` may be another
    /// program. Only the push check's own refusal, exit status 1, stops anything: a binary that is
    /// gone and a check that ends any other way (killed, crashed) print a warning and let the push
    /// pass. The hooks that note a commit never stop or delay anything and say nothing.
    pub fn script(&self, hook: GitHook) -> String {
        let program = shell_quoted(&self.program.display().to_string());
        let options = self.options();
        match hook {
            GitHook::PrePush => format!(
                "#!/bin/sh\n\
                 {OWN_HOOK}\n\
                 # Refuses a push of commits that no record and no reason acknowledges. Written by\n\
                 # `second-brain hook install`, which also rewrites it; remove this file to\n\
                 # uninstall. Only the check's own refusal (status 1) stops a push: a missing\n\
                 # binary or a crash never does.\n\
                 sb={program}\n\
                 if [ ! -x \"$sb\" ]; then\n\
                 \x20   echo \"second-brain: $sb is gone, so the record check did not run; run its hook install again\" >&2\n\
                 \x20   exit 0\n\
                 fi\n\
                 \"$sb\" {options}hook pre-push \"$@\"\n\
                 status=$?\n\
                 [ \"$status\" -eq {REFUSED} ] && exit {REFUSED}\n\
                 [ \"$status\" -eq 0 ] || echo \"second-brain: the record check ended with status $status, so the push passes\" >&2\n\
                 exit 0\n"
            ),
            _ => format!(
                "#!/bin/sh\n\
                 {OWN_HOOK}\n\
                 # Notes {}, so that the record check asks\n\
                 # only the session that made a commit. Written by `second-brain hook install`,\n\
                 # which also rewrites it; remove this file to uninstall. It never fails.\n\
                 sb={program}\n\
                 [ -x \"$sb\" ] && \"$sb\" {options}hook {} \"$@\" >/dev/null 2>&1\n\
                 exit 0\n",
                hook.notes(),
                hook.name()
            ),
        }
    }

    /// The line to add to a hook that already exists: the push check stops that hook only on its
    /// own refusal, the others never.
    pub fn line(&self, hook: GitHook) -> String {
        match hook {
            GitHook::PrePush => format!(
                "{} \"$@\" || [ $? -ne {REFUSED} ] || exit {REFUSED}",
                self.command(hook)
            ),
            _ => format!("{} \"$@\" >/dev/null 2>&1 || true", self.command(hook)),
        }
    }
}

/// A Git hook `hook install` writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitHook {
    PrePush,
    PostCommit,
    PostMerge,
    PostRewrite,
}

impl GitHook {
    pub const ALL: [GitHook; 4] = [
        GitHook::PrePush,
        GitHook::PostCommit,
        GitHook::PostMerge,
        GitHook::PostRewrite,
    ];

    /// The name of the hook, for Git and for `second-brain hook`.
    pub fn name(self) -> &'static str {
        match self {
            GitHook::PrePush => "pre-push",
            GitHook::PostCommit => "post-commit",
            GitHook::PostMerge => "post-merge",
            GitHook::PostRewrite => "post-rewrite",
        }
    }

    fn notes(self) -> &'static str {
        match self {
            GitHook::PostRewrite => "which commit an amend or a rebase replaced",
            GitHook::PostMerge => "which session made this merge",
            _ => "which session made this commit",
        }
    }

    /// Whether `text` is a script [`Invocation::script`] wrote for this hook, for whatever binary
    /// and options: every line is the template's but the two that name them.
    pub fn own_script(self, text: &str) -> bool {
        let template = Invocation {
            program: PathBuf::from("/"),
            options: Vec::new(),
        }
        .script(self);
        let runs = |line: &str| line.contains("\"$sb\" ") && !line.starts_with("if ");
        let tail = |line: &str| {
            let at = line.find(&format!("hook {} ", self.name()));
            at.map(|at| line[at..].to_owned())
        };
        let ours: Vec<&str> = template.lines().collect();
        let theirs: Vec<&str> = text.lines().collect();
        ours.len() == theirs.len()
            && ours.iter().zip(&theirs).all(|(ours, theirs)| {
                if ours.starts_with("sb=") {
                    theirs.starts_with("sb=")
                } else if runs(ours) && tail(ours).is_some() {
                    let head = ours.split("\"$sb\" ").next().unwrap_or_default();
                    theirs.starts_with(&format!("{head}\"$sb\" ")) && tail(ours) == tail(theirs)
                } else {
                    ours == theirs
                }
            })
    }

    /// Whether a hook file runs this hook of the binary.
    pub fn runs(self, text: &str) -> bool {
        let call = format!("hook {}", self.name());
        text.lines()
            .map(str::trim)
            .filter(|line| !line.starts_with('#'))
            .any(|line| line.contains(&call))
    }
}

/// The second line of a hook file `hook install` wrote itself.
pub const OWN_HOOK: &str = "# second-brain record check";

/// The exit status of `hook pre-push` when it refuses a push: the only status for which the
/// installed hook, and the line added to another hook, stop the push.
pub const REFUSED: u8 = 1;

/// What Git told one of the hooks that note a commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Told<'a> {
    /// `post-commit`: nothing but that `HEAD` moved.
    Commit,
    /// `post-merge`: whether the merge was a squash.
    Merge { squash: bool },
    /// `post-rewrite`: the pairs on its standard input.
    Rewrites(&'a str),
}

/// `hook post-commit`, `hook post-merge` and `hook post-rewrite`. A repository is noted whether or
/// not a hub lists it now; what fails is left to the check, which then asks by checkout or at the
/// push.
pub fn note(config: Result<Config, Failure>, cwd: &Path, caller: &Caller, told: Told<'_>) {
    let (Ok(config), Some(checkout)) = (config, git_root(cwd)) else {
        return;
    };
    let (state, until) = (&config.state_path, Instant::now() + GATE_BUDGET);
    let _ = match told {
        Told::Commit => author::note_commit(&[], state, &checkout, caller, until).is_ok(),
        Told::Merge { squash } => {
            author::note_merge(&[], state, &checkout, caller, squash, until).is_ok()
        }
        Told::Rewrites(pairs) => author::note_rewrites(&[], state, &checkout, pairs, until).is_ok(),
    };
}

/// The directory Git runs hooks from in `checkout`: `core.hooksPath` when it is set, else the
/// `hooks` directory all work trees of the repository share.
pub fn hooks_dir(checkout: &Path, deadline: Instant) -> Result<PathBuf, probe::ProbeError> {
    let out = probe::git(
        &[],
        checkout,
        &["rev-parse", "--git-path", "hooks"],
        None,
        deadline,
    )?;
    let text = String::from_utf8_lossy(&out);
    let path = PathBuf::from(text.trim_end_matches(['\n', '\r']));
    Ok(if path.is_absolute() {
        path
    } else {
        checkout.join(path)
    })
}

/// Writes one hook file into `hooks`, never over a hook somebody else wrote or changed. A script
/// it wrote itself, unchanged since, is rewritten for this binary and these options.
fn install_one(hooks: &Path, hook: GitHook, invocation: &Invocation) -> Result<Json, Failure> {
    let file = hooks.join(hook.name());
    let mut answer = json!({"name": hook.name(), "hook": file});
    let write = |create_new: bool| -> Result<(), Failure> {
        fs::create_dir_all(hooks).map_err(|e| Failure::new("io", e))?;
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .create_new(create_new)
            .truncate(true)
            .mode(0o755)
            .open(&file)
            .and_then(|mut out| out.write_all(invocation.script(hook).as_bytes()))
            .map_err(|e| Failure::new("io", format!("{}: {e}", file.display())))?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755))
            .map_err(|e| Failure::new("io", e))
    };
    match fs::read_to_string(&file) {
        Ok(text) if text == invocation.script(hook) => {
            answer["status"] = json!("already_installed");
        }
        // Its own script, written for another binary or other options: it is rewritten.
        Ok(text) if hook.own_script(&text) => {
            write(false)?;
            answer["status"] = json!("updated");
        }
        // A hook somebody wrote or changed that runs the check: it is left as it is.
        Ok(text) if hook.runs(&text) => {
            answer["status"] = json!("already_installed");
            if !invocation.named_in(hook, &text) {
                answer["detail"] = json!(
                    "the hook runs the record check with another binary or other options than \
                     this command's; it was left as it is"
                );
                answer["line"] = json!(invocation.line(hook));
            }
        }
        Ok(_) => {
            answer["status"] = json!("refused");
            answer["code"] = json!("hook_exists");
            answer["detail"] = json!(format!("{} exists and was left as it is", file.display()));
            answer["line"] = json!(invocation.line(hook));
            answer["next_step"] = json!(match hook {
                GitHook::PrePush =>
                    "Add the line to that hook before anything else reads standard input: the check \
                     reads the pushed refs from it. A hook that reads them too hands them on, for \
                     example `refs=$(cat)` and `printf '%s\\n' \"$refs\" | <line>`.",
                GitHook::PostRewrite =>
                    "Add the line to that hook before anything else reads standard input: it reads \
                     the rewritten commits from it.",
                GitHook::PostCommit | GitHook::PostMerge => "Add the line to that hook.",
            });
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            write(true)?;
            answer["status"] = json!("installed");
        }
        Err(e) => return Err(Failure::new("io", format!("{}: {e}", file.display()))),
    }
    Ok(answer)
}

/// `hook install [--repo <path>]`: writes the hooks of the record check into a registered
/// repository. The answer is that of the first hook that needs a person's hand, else of the
/// first that changed, else of the push hook, with every hook under `hooks`.
pub fn install(config: &Config, dir: &Path, invocation: &Invocation) -> Result<Output, Failure> {
    let claims = record::claims(config)?;
    let Some(located) = record::locate(config, &claims, dir) else {
        return Ok(record::not_registered(dir));
    };
    let hooks = hooks_dir(&located.checkout, Instant::now() + GATE_BUDGET)
        .map_err(|e| Failure::new("repository_unread", e))?;
    let mut done = Vec::new();
    for hook in GitHook::ALL {
        done.push(install_one(&hooks, hook, invocation)?);
    }
    let first = |status: &str| done.iter().find(|h| h["status"] == status);
    let shown = first("refused")
        .or(first("installed"))
        .or(first("updated"))
        .unwrap_or(&done[0]);
    let mut answer = shown.clone();
    if let Some(answer) = answer.as_object_mut() {
        answer.remove("name");
    }
    answer["owner"] = json!(located.claim.owner);
    answer["repository"] = json!(located.claim.repository);
    let refused = answer["status"] == "refused";
    // The hooks directory may lie in the work tree (`core.hooksPath = .githooks`): the files are
    // then ones the repository may come to track.
    if hooks.starts_with(&located.checkout) && !hooks.starts_with(located.checkout.join(".git")) {
        answer["note"] = json!(
            "the hooks directory lies in the work tree: commit the hooks or ignore them as you \
             see fit"
        );
    }
    answer["hooks"] = json!(done);
    Ok(if refused {
        Output::Refused(answer)
    } else {
        Output::Done(answer)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_input_reads_what_it_is_given() {
        let dir = tempfile::tempdir().unwrap();
        let text = json!({
            "session_id": "abc-123",
            "transcript_path": "/tmp/t.jsonl",
            "cwd": dir.path(),
            "hook_event_name": "Stop",
            "stop_hook_active": true,
        })
        .to_string();
        let input = StopInput::parse(&text);
        assert_eq!(input.session_id.as_deref(), Some("abc-123"));
        assert_eq!(input.cwd.as_deref(), Some(dir.path()));
        assert!(input.stop_hook_active);
        // Nothing, or anything that is no JSON object, says nothing.
        for text in ["", "not json", "[1, 2]", "{}", "{\"cwd\": \"relative\"}"] {
            assert_eq!(StopInput::parse(text), StopInput::default(), "{text:?}");
        }
        let odd = StopInput::parse("{\"session_id\": \"a\\nb\", \"cwd\": \"/no/such/place\"}");
        assert_eq!(odd, StopInput::default());
    }

    #[test]
    fn stop_input_reads_antigravity_keys() {
        let dir = tempfile::tempdir().unwrap();
        let text = json!({
            "conversationId": "conv-9",
            "workspacePaths": ["relative/path", "/no/such/place", dir.path()],
            "continuationActive": true,
            "terminationReason": "USER_CANCELED",
        })
        .to_string();
        let input = StopInput::parse(&text);
        assert_eq!(input.session_id.as_deref(), Some("conv-9"));
        assert_eq!(input.cwd.as_deref(), Some(dir.path()));
        assert!(input.stop_hook_active);
        assert_eq!(input.termination_reason.as_deref(), Some("USER_CANCELED"));
        // The snake_case keys win when both are there.
        let other = tempfile::tempdir().unwrap();
        let both = json!({
            "session_id": "s-1",
            "conversationId": "conv-9",
            "cwd": other.path(),
            "workspacePaths": [dir.path()],
            "stop_hook_active": false,
            "continuationActive": false,
        })
        .to_string();
        let input = StopInput::parse(&both);
        assert_eq!(input.session_id.as_deref(), Some("s-1"));
        assert_eq!(input.cwd.as_deref(), Some(other.path()));
        assert!(!input.stop_hook_active);
        assert_eq!(input.termination_reason, None);
        // An invalid session id or cwd falls back to the camelCase one.
        let fallback = json!({
            "session_id": "a\nb",
            "conversationId": "conv-2",
            "cwd": "relative",
            "workspacePaths": [dir.path()],
            "terminationReason": "",
        })
        .to_string();
        let input = StopInput::parse(&fallback);
        assert_eq!(input.session_id.as_deref(), Some("conv-2"));
        assert_eq!(input.cwd.as_deref(), Some(dir.path()));
        assert_eq!(input.termination_reason, None);
        let none = StopInput::parse("{\"workspacePaths\": \"/\", \"conversationId\": 3}");
        assert_eq!(none, StopInput::default());
    }

    #[test]
    fn a_turn_that_did_not_end_on_its_own_is_never_continued() {
        let config = || Err(Failure::new("config", "no configuration"));
        let dir = tempfile::tempdir().unwrap();
        for reason in [
            "USER_CANCELED",
            "ERROR",
            "MAX_INVOCATIONS",
            "MAX_TOKEN_BUDGET_EXCEEDED",
        ] {
            let input = StopInput {
                termination_reason: Some(reason.to_owned()),
                ..StopInput::default()
            };
            assert_eq!(
                stop(config(), &input, dir.path(), None, None, Caller::default()),
                Verdict::Pass,
                "{reason}"
            );
        }
        // An agent that ended its turn on its own is checked: here the check cannot run.
        for reason in [Some(NO_TOOL_CALL.to_owned()), None] {
            let input = StopInput {
                termination_reason: reason,
                ..StopInput::default()
            };
            assert!(matches!(
                stop(config(), &input, dir.path(), None, None, Caller::default()),
                Verdict::Warn(_)
            ));
        }
    }

    #[test]
    fn answers_print_in_both_formats() {
        let pass = print_stop(&Verdict::Pass, StopFormat::Json);
        assert_eq!(pass, (None, None, 0));
        assert_eq!(
            print_stop(&Verdict::Pass, StopFormat::Text),
            (None, None, 0)
        );
        let (out, err, code) = print_stop(&Verdict::Refuse("work".into()), StopFormat::Json);
        let value: Json = serde_json::from_str(&out.unwrap()).unwrap();
        assert_eq!(value, json!({"decision": "block", "reason": "work"}));
        assert_eq!((err, code), (None, 0));
        let (out, _, code) = print_stop(&Verdict::Warn("careful".into()), StopFormat::Json);
        let value: Json = serde_json::from_str(&out.unwrap()).unwrap();
        assert_eq!(value, json!({"systemMessage": "careful"}));
        assert_eq!(code, 0);
        assert_eq!(
            print_stop(&Verdict::Refuse("work".into()), StopFormat::Text),
            (None, Some("work".into()), 2)
        );
        assert_eq!(
            print_stop(&Verdict::Warn("careful".into()), StopFormat::Text),
            (None, Some("careful".into()), 0)
        );
        assert_eq!(
            print_stop(&Verdict::Pass, StopFormat::Antigravity),
            (Some("{}".into()), None, 0)
        );
        assert_eq!(
            print_stop(&Verdict::Warn("careful".into()), StopFormat::Antigravity),
            (Some("{}".into()), Some("careful".into()), 0)
        );
        let (out, err, code) = print_stop(&Verdict::Refuse("work".into()), StopFormat::Antigravity);
        let value: Json = serde_json::from_str(&out.unwrap()).unwrap();
        assert_eq!(value, json!({"decision": "continue", "reason": "work"}));
        assert_eq!((err, code), (None, 0));
    }

    #[test]
    fn a_session_remembers_the_states_it_refused() {
        let dir = tempfile::tempdir().unwrap();
        let file = memory_file(dir.path(), "session-one");
        assert_eq!(file.parent().unwrap(), dir.path().join(MEMORY_DIR));
        assert!(!refused_before(&file, "state-a"));
        remember(&file, &["state-a".to_owned()]).unwrap();
        assert!(refused_before(&file, "state-a"));
        assert!(!refused_before(&file, "state-b"));
        remember(&file, &["state-b".to_owned()]).unwrap();
        assert!(refused_before(&file, "state-a") && refused_before(&file, "state-b"));
        // Another session has its own memory.
        let other = memory_file(dir.path(), "session-two");
        assert_ne!(other, file);
        assert!(!refused_before(&other, "state-a"));
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(file.parent().unwrap()), 0o700);
    }

    #[test]
    fn protocol_lines_and_hook_files() {
        let zeros = "0".repeat(40);
        let line = format!("refs/heads/main abc refs/heads/main {zeros}");
        assert_eq!(
            pushed(&line),
            Some(("refs/heads/main", "abc", zeros.as_str()))
        );
        assert_eq!(pushed("too few fields"), None);
        assert!(zero(&zeros) && zero(&"0".repeat(64)) && !zero("abc") && !zero(""));

        let invocation = Invocation {
            program: PathBuf::from("/opt/my tools/second-brain"),
            options: vec!["--config".into(), "/etc/it's/config.toml".into()],
        };
        let script = invocation.script(GitHook::PrePush);
        assert!(script.starts_with("#!/bin/sh\n"));
        assert!(script.contains("sb='/opt/my tools/second-brain'\n"));
        assert!(script.contains(
            "\n\"$sb\" '--config' '/etc/it'\\''s/config.toml' hook pre-push \"$@\"\nstatus=$?\n"
        ));
        // Only the check's own refusal stops a push; every other way out is `exit 0`.
        assert!(script.contains("\n[ \"$status\" -eq 1 ] && exit 1\n"));
        assert_eq!(script.matches("exit 1").count(), 1);
        assert!(script.ends_with("\nexit 0\n"));
        assert!(
            !script.contains("command -v") && !script.contains("exec "),
            "the hook never looks a program up by name, and stays to read the status"
        );
        assert_eq!(script.lines().nth(1), Some(OWN_HOOK));
        assert!(GitHook::PrePush.runs(&script));
        assert_eq!(
            invocation.line(GitHook::PrePush),
            "'/opt/my tools/second-brain' '--config' '/etc/it'\\''s/config.toml' hook pre-push \
             \"$@\" || [ $? -ne 1 ] || exit 1"
        );
        assert!(GitHook::PrePush.runs(&format!(
            "#!/bin/sh\n{}\n",
            invocation.line(GitHook::PrePush)
        )));
        assert!(!GitHook::PrePush.runs("#!/bin/sh\nmake test\n"));
        assert!(!GitHook::PrePush.runs("#!/bin/sh\n# second-brain hook pre-push \"$@\"\n"));
        let plain = Invocation {
            program: PathBuf::from("/usr/bin/second-brain"),
            options: Vec::new(),
        };
        assert!(
            plain
                .script(GitHook::PrePush)
                .contains("\n\"$sb\" hook pre-push \"$@\"\n")
        );

        // A script it wrote is its own whatever binary and options it names; a changed one, one of
        // another hook, and a hook that only runs the check, are not.
        for hook in GitHook::ALL {
            let script = invocation.script(hook);
            assert!(hook.own_script(&script) && hook.own_script(&plain.script(hook)));
            assert!(hook.runs(&script), "{script}");
            assert!(!hook.own_script(&script.replace("exit 0\n", "exit 0\necho done\n")));
            assert!(!hook.own_script(&format!("#!/bin/sh\n{}\n", invocation.line(hook))));
            assert!(!hook.own_script(""));
            assert!(invocation.named_in(hook, &script) && !plain.named_in(hook, &script));
            for other in GitHook::ALL.into_iter().filter(|other| *other != hook) {
                assert!(!other.own_script(&script) && !other.runs(&script));
            }
        }
        assert!(!GitHook::PrePush.own_script(&script.replacen("status=$?", "status=0", 1)));
        // The hooks that note a commit have no other way out than success.
        for hook in [GitHook::PostCommit, GitHook::PostRewrite] {
            let script = invocation.script(hook);
            assert!(!script.contains("exit 1") && script.ends_with("\nexit 0\n"));
            assert!(invocation.line(hook).ends_with("|| true"));
        }
    }
}
