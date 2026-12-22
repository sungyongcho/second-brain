//! `second-brain`: one local-first binary for Vault writes, search, MCP and CLI.
//!
//! Every command prints one JSON document, except the human-facing `status`, `doctor`, `list`,
//! `project list`, `proposals list`, `proposals show`, `organize` and `approve --all`, which print text
//! unless `--json` is given, and `version`, `agent-instructions` and `mcp-docs` without
//! `--output`, which always print text. Success goes to stdout with exit code 0; a structured
//! refusal goes to stdout with exit code 1 (except `hook stop --format text`, which exits 2 on
//! refusal, `hook stop --format json` and `--format antigravity`, which exit 0, and `doctor`,
//! which exits 0 on `warn`);
//! an error goes to stderr as `{"status": "error", "code": ..., "detail": ...}` with exit code 1.
//!
//! An active coding-agent marker blocks `approve`, `reject` and `ui`. Each requires a terminal
//! on stdin and stdout, except that `[ui] without_terminal` allows the viewer to send its
//! one-time link directly to the opener when either stream lacks a terminal.
//!
//! `init-vault` runs before any configuration is loaded, and `hook session-start` prints
//! nothing (`{}` with `--format antigravity`) and exits 0 whenever it has no context to give.
//! The two gates, `hook stop` and `hook pre-push`, never fail: whatever goes wrong, a wrong
//! argument and a panic included, they print a warning and let the turn end or the push pass.

mod audit;
mod backup;
mod bulk;
mod doctor;
mod gate;
mod hook;
mod project;
mod record;
mod starter;

use std::io::{BufRead, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use clap::{Parser, Subcommand};
use sb_core::config::{Config, Environment};
use sb_core::history;
use sb_core::metrics::{CallOutcome, Client, Metrics, Transport};
use sb_core::proposals;
use sb_core::record::Caller;
use sb_core::session;
use sb_core::turn::{ApprovedVia, Core, CoreOptions, Faults, Outcome, Refusal, RefusalCode};
use sb_search::{Filters, PullRequest, SearchRequest, evidence};
use second_brain::{mcp, tools};
use serde_json::{Value as Json, json};

use crate::tools::{Ctx, Failure, Output, to_json, with_status};

#[derive(Parser)]
#[command(
    name = "second-brain",
    version = concat!("release ", env!("CARGO_PKG_VERSION_MAJOR")),
    about
)]
struct Cli {
    /// The configuration file (default: $SECOND_BRAIN_CONFIG, else
    /// $XDG_CONFIG_HOME/second-brain/config.toml).
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,
    /// The Vault directory (with no configuration file, every other setting is its default).
    #[arg(long, global = true, value_name = "DIR")]
    vault: Option<PathBuf>,
    /// The state directory holding the SQLite databases.
    #[arg(long, global = true, value_name = "DIR")]
    state: Option<PathBuf>,
    /// Print compact single-line JSON.
    #[arg(long, global = true)]
    json: bool,
    /// The session id (default: $SECOND_BRAIN_SESSION, $CLAUDE_CODE_SESSION_ID, or the calling
    /// process).
    #[arg(long, global = true, value_name = "ID")]
    session: Option<String>,
    /// The calling client, counted in metrics.sqlite under a bounded label (claude-code, codex,
    /// antigravity, devin, cursor, grok, opencode, cli, ui; anything else is unknown).
    #[arg(long, global = true, value_name = "NAME")]
    client: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum ProposalsAction {
    /// The pending proposals.
    List {
        /// Every proposal, decided ones included.
        #[arg(long)]
        all: bool,
    },
    /// One proposal's full unified diff (explicit changes and inbound link rewrites).
    Show {
        /// The proposal id or a unique prefix of it.
        id: String,
        /// Never color the diff.
        #[arg(long)]
        no_color: bool,
    },
}

#[derive(Subcommand)]
enum ProjectAction {
    /// Every project owner: slug, status, repositories, running slices and notes.
    List,
    /// Scaffold `Projects/<slug>/{<slug>.md, RULES.md, TODO.md}` in one Core write.
    Add {
        slug: String,
        /// The hub title (default: the slug's words capitalized).
        #[arg(long)]
        title: Option<String>,
        #[arg(long, value_enum, default_value_t = project::NewStatus::Active)]
        status: project::NewStatus,
        /// An absolute Git root whose sessions this project owns (repeatable).
        #[arg(long = "repo", value_name = "ABS-PATH")]
        repos: Vec<PathBuf>,
    },
    /// End a project by setting its hub status.
    Archive {
        slug: String,
        #[arg(long, value_enum, default_value_t = project::EndStatus::Completed)]
        status: project::EndStatus,
    },
    /// Cancel a project and list inbound links; with --purge, propose deleting its files.
    Delete {
        slug: String,
        /// Submit a deletion proposal for every file under `Projects/<slug>/`.
        #[arg(long)]
        purge: bool,
    },
}

#[derive(Subcommand)]
enum RecordAction {
    /// Where a registered repository stands: its mark, HEAD, the unrecorded commits, whether
    /// tracked files are edited and the latest reasons.
    Status {
        /// A directory inside the repository (default: the working directory).
        #[arg(long, value_name = "PATH", conflicts_with = "all")]
        repo: Option<PathBuf>,
        /// Every repository an active or planned hub lists.
        #[arg(long)]
        all: bool,
    },
    /// Acknowledge the repository's state without a record, with one line of reason.
    Skip {
        /// Why the work needs no record: one line of 10 to 200 characters.
        #[arg(long)]
        reason: String,
        /// A directory inside the repository (default: the working directory).
        #[arg(long, value_name = "PATH")]
        repo: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum HookAction {
    /// Index-only context for an agent session starting in a project repository.
    SessionStart {
        #[arg(long, value_enum, default_value_t = hook::HookFormat::Json)]
        format: hook::HookFormat,
    },
    /// The end of an agent's turn: asks the session once for each commit it made in a registered
    /// repository that no record and no reason acknowledges. Reads a `Stop` hook's JSON input.
    Stop {
        #[arg(long, value_enum, default_value_t = gate::StopFormat::Json)]
        format: gate::StopFormat,
    },
    /// Git's pre-push hook: refuses a push of commits no record and no reason acknowledges.
    PrePush {
        /// The remote's name and URL, as Git passes them.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Git's post-commit hook: notes which session made the commit. Says nothing, never fails.
    PostCommit {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, hide = true)]
        args: Vec<String>,
    },
    /// Git's post-merge hook: notes which session made the merge. Says nothing, never fails.
    PostMerge {
        /// `1` for a squash merge, as Git passes it.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Git's post-rewrite hook: notes which commits an amend or a rebase replaced.
    PostRewrite {
        /// The command that rewrote them, as Git passes it.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Install the check's Git hooks (pre-push, post-commit, post-merge, post-rewrite) into a
    /// registered repository, never over an existing hook.
    Install {
        /// A directory inside the repository (default: the working directory).
        #[arg(long, value_name = "PATH")]
        repo: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum Command {
    /// Print build and runtime versions (bundled SQLite, optional features).
    Version,
    /// Create a Vault from the embedded English starter Vault (needs no configuration).
    InitVault {
        dest: PathBuf,
        /// Also write a ready-to-use config.toml here (never overwrites a different file).
        #[arg(long, value_name = "PATH")]
        write_config: Option<PathBuf>,
    },
    /// Manage project owners.
    Project {
        #[command(subcommand)]
        action: ProjectAction,
    },
    /// The record check: which work of a project's repositories is acknowledged.
    Record {
        #[command(subcommand)]
        action: RecordAction,
    },
    /// Client hooks.
    Hook {
        #[command(subcommand)]
        action: HookAction,
    },
    /// Diagnose the runtime, the Vault, the state databases and the client configurations.
    Doctor {
        /// Also audit T3 Code provider profiles.
        #[arg(long)]
        t3: bool,
        /// The T3 Code data directory (default: $HOME/.t3). Implies --t3.
        #[arg(long, value_name = "DIR")]
        t3_root: Option<PathBuf>,
    },
    /// Validate the configuration, the Vault repository and the paths without changing them.
    CheckConfig,
    /// Snapshot state.sqlite and the Vault history; optionally prove the snapshot restores.
    Backup {
        /// The destination directory (default: <state_path>/backups).
        #[arg(long, value_name = "DIR")]
        dest: Option<PathBuf>,
        /// Restore into a temporary directory and verify every artifact.
        #[arg(long)]
        verify_restore: bool,
        /// Keep only the newest N managed snapshots.
        #[arg(long, value_name = "N")]
        retain: Option<usize>,
    },
    /// Bring search.sqlite up to the Vault, or rebuild it in place.
    Index {
        #[arg(long)]
        rebuild: bool,
    },
    /// Run or configure semantic drift audits. With no subcommand, `run` is the default.
    #[command(args_conflicts_with_subcommands = true)]
    Audit {
        #[command(subcommand)]
        action: Option<audit::AuditAction>,
        #[command(flatten)]
        run: audit::RunArgs,
    },
    /// Commit a change set: a JSON request, or `-` to read it from stdin.
    Write { request: String },
    /// Submit a gated change set for the owner's review: a JSON request, or `-` for stdin.
    Propose {
        request: String,
        /// Route even ungated changes through human review.
        #[arg(long)]
        manual_review: bool,
    },
    /// Withdraw this session’s pending proposal or open followups for a refused write.
    Withdraw { id: String, reason: String },
    /// List pending proposals or show one proposal's diff.
    Proposals {
        #[command(subcommand)]
        action: Option<ProposalsAction>,
    },
    /// Approve one proposal or all waiting proposals in an interactive terminal.
    Approve {
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        id: Option<String>,
        /// Confirm the count and approve all currently pending proposals.
        #[arg(long)]
        all: bool,
    },
    /// Reject a pending proposal (interactive terminal only).
    Reject {
        id: String,
        #[arg(long)]
        reason: String,
    },
    /// Serve the native-only loopback viewer on a per-launch
    /// 127.x.y.z address on Linux, on 127.0.0.1 elsewhere. Absent from builds without the
    /// `ui` feature (the container image).
    #[cfg(feature = "ui")]
    Ui {
        /// The port (0 picks a free one).
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// A loopback address in 127.0.0.0/8 to bind instead of the per-launch one.
        #[arg(long, value_name = "ADDR")]
        bind: Option<String>,
        /// Open the one-time link in the browser.
        #[arg(long)]
        open: bool,
        /// Stop after the approval queue has been empty for five seconds.
        #[arg(long)]
        until_empty: bool,
    },
    /// Vault, index, governance, usage and health at a glance.
    Status,
    /// Print the shared memory instructions for coding agents.
    AgentInstructions,
    /// Write the MCP tool reference generated from the live registry.
    McpDocs {
        /// The file to write (default: print to stdout).
        #[arg(long, value_name = "PATH")]
        output: Option<PathBuf>,
    },
    /// The owners of the Vault, or one owner's working set.
    Context {
        owner: Option<String>,
        /// Read the index only: no Git call, no stat walk, no writer lock.
        #[arg(long)]
        index_only: bool,
    },
    /// Errors, advisories and informational document sizes for the Vault or one owner.
    Health { owner: Option<String> },
    /// Dated, sourced claims and questions. Omit the key to list all eligible records.
    Evidence {
        /// Exact property key, e.g. contract.price.
        key: Option<String>,
        /// Effective day, not the date the file was edited (default: today in UTC).
        #[arg(long, value_name = "YYYY-MM-DD")]
        as_of: Option<String>,
        /// Include all periods (timeline) or only unresolved items (queue).
        #[arg(long, default_value = "current", value_parser = evidence::VIEWS)]
        view: String,
        /// A path or whole-segment prefix. System is opt-in, as for search.
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        area: Option<String>,
        #[arg(long)]
        include_finished: bool,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = evidence::DEFAULT_LIMIT)]
        limit: usize,
    },
    /// Graph- and causality-aware split and grouping suggestions for the Vault or one owner.
    Organize {
        owner: Option<String>,
        /// Also include editable documents at 80% or more of soft_doc_chars with separable topic clusters.
        #[arg(long)]
        near_limit: bool,
        /// Minimum flat editable notes in one folder before suggesting subfolder clusters (default: 6, minimum: 3).
        #[arg(long, value_name = "N")]
        min_folder_notes: Option<usize>,
    },
    /// A document's commits, newest first, across moves and retirements.
    History {
        path: String,
        #[arg(long, default_value_t = history::DEFAULT_LIMIT)]
        limit: usize,
    },
    /// Finish an interrupted write turn.
    Recover,
    /// The applicable rules and role card for each Vault path.
    Rules {
        #[arg(required = true, num_args = 1..)]
        paths: Vec<String>,
        /// Omit the body of this already-read revision (repeatable).
        #[arg(long, value_name = "REVISION")]
        known: Vec<String>,
    },
    /// Stage-1 hybrid search: compact previews with bounded excerpts on the top five hits.
    Search {
        /// The query (several words are joined with spaces).
        #[arg(required = true, num_args = 1..)]
        query: Vec<String>,
        /// Day for dated evidence, not a filter on file edits (default: today in UTC).
        #[arg(long, value_name = "YYYY-MM-DD")]
        as_of: Option<String>,
        /// A path prefix, matched on whole segments.
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        area: Option<String>,
        #[arg(long)]
        role: Option<String>,
        #[arg(long)]
        tag: Option<String>,
        #[arg(long, default_value_t = sb_search::search::DEFAULT_LIMIT)]
        limit: usize,
        /// Include finished slices and plans.
        #[arg(long)]
        include_finished: bool,
    },
    /// List the documents under a Vault area or folder in path order.
    List {
        prefix: String,
        #[arg(long)]
        role: Option<String>,
    },
    /// Stage-2 reader: whole documents, navigation maps, one section, or a line span.
    #[command(alias = "read")]
    Pull {
        /// One path for a single pull; several paths for a batch.
        #[arg(required = true, num_args = 1..)]
        paths: Vec<String>,
        /// Refuse as stale when the disk holds another revision (single-path pulls only).
        #[arg(long)]
        revision: Option<String>,
        /// A heading breadcrumb such as "Server > Setup" (single-path pulls only).
        #[arg(long, conflicts_with = "lines")]
        section: Option<String>,
        /// Only the navigation map, optionally for a span of lines.
        #[arg(long, conflicts_with = "section")]
        map: bool,
        /// Day for evidence in a whole-note map (default: today in UTC).
        #[arg(
            long,
            requires = "map",
            conflicts_with = "lines",
            value_name = "YYYY-MM-DD"
        )]
        as_of: Option<String>,
        /// A 1-based inclusive line span, `A:B` (single-path pulls only).
        #[arg(long, value_name = "A:B", value_parser = parse_lines)]
        lines: Option<(usize, usize)>,
        /// Include the applicable Vault rules in the same response.
        #[arg(long)]
        include_rules: bool,
        /// A rule revision already read in this task (repeatable; needs --include-rules).
        #[arg(long, value_name = "REV")]
        known_rule: Vec<String>,
    },
    /// Serve the tools over stdio (MCP, JSON-RPC 2.0).
    Mcp {
        #[arg(long, value_enum, default_value_t = mcp::Profile::Full)]
        profile: mcp::Profile,
        /// Attribute proposals of an audit-profile server to this audit run.
        #[arg(long, value_name = "ID", value_parser = parse_audit_run_id)]
        audit_run_id: Option<String>,
    },
    /// Encode indexed chunks that have no vector yet (`embed` builds only).
    EmbedPending {
        #[arg(long, default_value_t = 32)]
        batch_size: usize,
        /// Cap the encoder's threads.
        #[arg(long)]
        max_threads: Option<usize>,
        /// Never download the model; fail when it is not cached.
        #[arg(long)]
        offline: bool,
    },
}

fn parse_audit_run_id(text: &str) -> Result<String, String> {
    if tools::valid_run_id(text) {
        Ok(text.to_owned())
    } else {
        Err("must match ^[A-Za-z0-9._-]{1,80}$".to_owned())
    }
}

fn parse_lines(text: &str) -> Result<(usize, usize), String> {
    let (a, b) = text.split_once(':').unwrap_or((text, text));
    let a: usize = a
        .trim()
        .parse()
        .map_err(|_| format!("{text:?} is not A:B"))?;
    let b: usize = b
        .trim()
        .parse()
        .map_err(|_| format!("{text:?} is not A:B"))?;
    Ok((a, b))
}

/// An absolute path without `.` or `..` segments, as the filesystem resolves it
/// ([`sb_core::config::resolved`]): symlinked ancestors followed even where the path does not
/// exist yet.
fn absolute(path: &Path) -> Result<PathBuf, Failure> {
    let joined = if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir()
            .map_err(|e| Failure::new("config", e))?
            .join(path)
    };
    Ok(sb_core::config::resolved(&joined))
}

fn default_config_path() -> Option<PathBuf> {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if let Some(path) = var("SECOND_BRAIN_CONFIG") {
        return Some(path);
    }
    if let Some(xdg) = var("XDG_CONFIG_HOME").filter(|p| p.is_absolute()) {
        return Some(xdg.join("second-brain/config.toml"));
    }
    var("HOME")
        .filter(|p| p.is_absolute())
        .map(|h| h.join(".config/second-brain/config.toml"))
}

/// Whether this invocation is part of an audit provider subprocess. In that context the exact
/// exported Vault and state paths win over ambient configuration unless the corresponding CLI
/// flag was explicitly passed.
fn audit_context(cli: &Cli) -> bool {
    tools::audit_mode_env()
        || matches!(&cli.command, Command::Mcp { profile, .. } if *profile == mcp::Profile::Audit)
}

fn audit_env_path(name: &str) -> Result<Option<PathBuf>, Failure> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .map(|p| absolute(&p))
        .transpose()
}

/// The default configuration file and what it says, when it configures `vault`. A command that
/// names a configured Vault by its path keeps its owner's settings: `--vault` chooses a Vault,
/// and never switches `[governance]`, a limit or the state directory back to a default. A file
/// that does not load may be the one that configures this Vault, so it is an error.
fn configured_vault(vault: &Path, env: &Environment) -> Result<Option<(PathBuf, Config)>, Failure> {
    let Some(path) = default_config_path().filter(|path| path.is_file()) else {
        return Ok(None);
    };
    let config = Config::load(&path, env).map_err(|e| {
        Failure::new(
            "config",
            format!(
                "{e}; {} may configure this Vault: repair it, or name another file with --config",
                path.display()
            ),
        )
    })?;
    let same = sb_core::config::resolved(&config.vault_path) == sb_core::config::resolved(vault);
    Ok(same.then_some((path, config)))
}

fn load_config(cli: &Cli) -> Result<Config, Failure> {
    let env = Environment::from_process();
    let audit = audit_context(cli);
    let mut vault = cli.vault.as_deref().map(absolute).transpose()?;
    let mut state = cli.state.as_deref().map(absolute).transpose()?;
    if audit {
        if vault.is_none() {
            vault = audit_env_path("SECOND_BRAIN_VAULT")?;
        }
        if state.is_none() {
            state = audit_env_path("SECOND_BRAIN_STATE")?;
        }
    }
    if let Some(path) = &cli.config {
        return Ok(Config::load(path, &env)?.with_paths(vault.as_deref(), state.as_deref())?);
    }
    // The audit parent exports both exact paths and its config. A bare child CLI must
    // not lose that config's governance rules or notification hook to the path defaults.
    if audit && let Some(path) = audit_env_path("SECOND_BRAIN_CONFIG")? {
        return Ok(Config::load(&path, &env)?.with_paths(vault.as_deref(), state.as_deref())?);
    }
    if let Some(vault) = &vault {
        return Ok(match configured_vault(vault, &env)? {
            Some((_, config)) => config.with_paths(Some(vault), state.as_deref())?,
            None => Config::from_paths(vault, state.as_deref(), &env)?,
        });
    }
    let path = default_config_path().ok_or_else(|| {
        Failure::new(
            "config",
            "no configuration: pass --config <path> or --vault <dir>",
        )
    })?;
    if !path.is_file() {
        return Err(Failure::new(
            "config",
            format!(
                "no configuration at {}: pass --config <path> or --vault <dir>",
                path.display()
            ),
        ));
    }
    Ok(Config::load(&path, &env)?.with_paths(vault.as_deref(), state.as_deref())?)
}

fn read_request(arg: &str) -> Result<String, Failure> {
    if arg != "-" {
        return Ok(arg.to_owned());
    }
    let mut text = String::new();
    std::io::stdin()
        .read_to_string(&mut text)
        .map_err(|e| Failure::new("invalid_request", format!("cannot read stdin: {e}")))?;
    Ok(text)
}

/// Text a command prints as is (`status`, `proposals list`, `proposals show`).
enum Printed {
    Output(Output),
    Text(String),
    RefusedText(String),
}

impl From<Output> for Printed {
    fn from(o: Output) -> Printed {
        Printed::Output(o)
    }
}

fn client_label(cli: &Cli, default: Client) -> Client {
    cli.client
        .as_deref()
        .map(Client::normalize)
        .unwrap_or(default)
}

fn ctx_of(cli: &Cli, config: &Config) -> Ctx {
    let mut ctx = Ctx::new(config.clone(), cli.session.clone());
    ctx.client = client_label(cli, Client::Cli);
    ctx
}

fn real_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// The human-presence guard over the real terminal and environment.
fn presence() -> Result<(), Box<Refusal>> {
    proposals::check_human_presence(
        &real_env,
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
    )
}

fn color_wanted(no_color: bool) -> bool {
    !no_color && std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

fn age(now: f64, at: f64) -> String {
    let secs = (now - at).max(0.0) as u64;
    match secs {
        0..60 => format!("{secs}s"),
        60..3_600 => format!("{}m", secs / 60),
        3_600..86_400 => format!("{}h", secs / 3_600),
        _ => format!("{}d", secs / 86_400),
    }
}

fn list_text(list: &[proposals::Proposal]) -> String {
    if list.is_empty() {
        return "No proposal matches.\n".to_owned();
    }
    let now = session::now();
    let mut out = String::new();
    for p in list {
        let kinds: std::collections::BTreeSet<&String> = p.approvals.values().flatten().collect();
        out.push_str(&format!(
            "{}  {:<9}  {:>4}  {}  [{}]\n    {}\n    {}\n",
            p.request_id,
            p.state,
            age(now, p.created_at),
            proposals::escape_controls(&p.session),
            kinds.into_iter().cloned().collect::<Vec<_>>().join(", "),
            proposals::escape_controls(&p.request_reason),
            proposals::escape_controls(&p.paths.join(", ")),
        ));
        if let Some(outdated) = &p.outdated {
            out.push_str(&format!("    {}\n", outdated.notice()));
        }
    }
    out
}

fn show_text(p: &proposals::Proposal, color: bool) -> String {
    let mut out = format!(
        "Proposal {}  ({})\nSession  {}\nReason   {}\n",
        p.request_id,
        p.state,
        proposals::escape_controls(&p.session),
        proposals::escape_controls(&p.request_reason)
    );
    if let Some(m) = &p.manifest {
        // The commit records both, so the review shows both.
        if let Some(observed) = &m.observed {
            out.push_str(&format!(
                "Observed {}\n",
                proposals::escape_controls(observed)
            ));
        }
        for source in &m.sources {
            out.push_str(&format!(
                "Source   {}\n",
                proposals::escape_controls(source)
            ));
        }
        // What changes and why it waits for review, then the exact diff.
        out.push_str(&m.summary().text());
        out.push('\n');
        out.push_str(&m.render(color));
    } else {
        for (path, kinds) in &p.approvals {
            out.push_str(&format!(
                "Approval {}: {}\n",
                proposals::escape_controls(path),
                kinds.join(", ")
            ));
        }
        out.push('\n');
    }
    if let Some(outdated) = &p.outdated {
        out.push_str(&format!("{}\n", outdated.notice()));
    }
    if p.state == "pending" {
        out.push_str(&format!(
            "Approve with `second-brain approve {}` in an interactive terminal, or reject with \
             `second-brain reject {} --reason \"...\"`.\n",
            p.request_id, p.request_id
        ));
    }
    out
}

fn organize_text(report: &sb_core::organize::OrganizeReport) -> String {
    use sb_core::organize::{GroupKind, SplitStrategy};
    use sb_core::proposals::escape_controls;

    if report.split_plans.is_empty() && report.group_suggestions.is_empty() {
        return "No split or grouping candidates found.\n".to_owned();
    }
    let mut out = String::new();
    if let Some(owner) = &report.owner {
        out.push_str(&format!("Owner: {}\n\n", escape_controls(owner)));
    }
    if !report.split_plans.is_empty() {
        out.push_str("Split candidates:\n");
        for plan in &report.split_plans {
            let strategy = match plan.strategy {
                SplitStrategy::ExtractTopics => "extract_topics",
                SplitStrategy::RuleParts => "rule_parts",
                SplitStrategy::DelegateDetail => "delegate_detail",
                SplitStrategy::ReviewWhole => "review_whole",
            };
            out.push_str(&format!(
                "- {} ({} chars, strategy: {})\n",
                escape_controls(&plan.path),
                plan.chars,
                strategy
            ));
            if plan.proposed_groups.is_empty() {
                out.push_str("  Proposed groups: none; review the document as a whole\n");
            }
            for group in &plan.proposed_groups {
                out.push_str(&format!(
                    "  - {} -> {} ({} chars; headings: {})\n",
                    escape_controls(&group.label),
                    escape_controls(&group.suggested_path),
                    group.chars,
                    escape_controls(&group.headings.join(", "))
                ));
                if group.inbound_anchor_callers.is_empty() {
                    out.push_str("    inbound anchor callers: none\n");
                } else {
                    out.push_str("    inbound anchor callers:\n");
                    for caller in &group.inbound_anchor_callers {
                        out.push_str(&format!(
                            "    - {}:{} occurrence {} #{}",
                            escape_controls(&caller.source),
                            caller.line,
                            caller.ordinal,
                            escape_controls(&caller.anchor)
                        ));
                        if let Some(place) = &caller.place {
                            out.push_str(&format!(" ({})", escape_controls(place)));
                        }
                        out.push('\n');
                    }
                }
            }
            out.push_str(&format!(
                "  summary: {}\n",
                escape_controls(&plan.summary_hint)
            ));
        }
        out.push('\n');
    }
    if !report.group_suggestions.is_empty() {
        out.push_str("Grouping candidates:\n");
        for group in &report.group_suggestions {
            let kind = match group.kind {
                GroupKind::ConsolidateFragments => "consolidate_fragments",
                GroupKind::SubfolderCluster => "subfolder_cluster",
            };
            out.push_str(&format!(
                "- {} in {} ({} total chars)\n",
                kind,
                escape_controls(&group.folder),
                group.total_chars
            ));
            if let Some(folder) = &group.suggested_folder {
                out.push_str(&format!(
                    "  suggested folder: {}\n",
                    escape_controls(folder)
                ));
            }
            if let Some(successor) = &group.successor {
                out.push_str(&format!("  successor: {}\n", escape_controls(successor)));
            }
            out.push_str(&format!(
                "  members: {}\n  rationale: {}\n",
                escape_controls(&group.members.join(", ")),
                escape_controls(&group.rationale)
            ));
            if !group.connecting_edges.is_empty() {
                out.push_str("  connecting edges:\n");
                for edge in &group.connecting_edges {
                    out.push_str(&format!(
                        "  - {} <-> {} ({} half-points; {})\n",
                        escape_controls(&edge.source),
                        escape_controls(&edge.target),
                        edge.weight_half_points,
                        escape_controls(&edge.reasons.join(", "))
                    ));
                }
            }
        }
    }
    out
}

fn approve(config: &Config, id: Option<&str>, json: bool) -> Result<Printed, Failure> {
    if let Err(refusal) = presence() {
        return Ok(Output::Refused(refusal.to_json()).into());
    }
    let core = Core::open(CoreOptions::from_config(config)?)?;
    let Some(id) = id else {
        return bulk::approve_all(&core, json);
    };
    approve_one(&core, id).map(Printed::from)
}

/// One proposal, marked when it can no longer be applied.
fn shown_proposal(core: &Core, id: &str) -> Result<Result<proposals::Proposal, Refusal>, Failure> {
    let mut found = proposals::get_proposal(core, id)?;
    if let Ok(p) = &mut found {
        proposals::mark_outdated(core, std::slice::from_mut(p))?;
    }
    Ok(found)
}

fn approve_one(core: &Core, id: &str) -> Result<Output, Failure> {
    let proposal = match shown_proposal(core, id)? {
        Ok(p) => p,
        Err(refusal) => return Ok(Output::Refused(refusal.to_json())),
    };
    let mut stderr = std::io::stderr();
    let _ = write!(
        stderr,
        "{}\nType the proposal id (or its first {} characters, {}) to approve it: ",
        show_text(&proposal, color_wanted(false)),
        proposals::SHORT_ID_CHARS,
        proposal.short_id,
    );
    let _ = stderr.flush();
    let mut typed = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut typed)
        .map_err(|e| Failure::new("io", e))?;
    if !proposals::confirmation_matches(&typed, &proposal.request_id) {
        let refusal = Refusal::new(
            RefusalCode::HumanPresenceRequired,
            "the typed confirmation does not match the proposal id; nothing was approved",
        );
        return Ok(Output::Refused(refusal.to_json()));
    }
    Ok(
        match proposals::approve_proposal(core, &proposal.request_id, ApprovedVia::Tty)? {
            outcome @ Outcome::Committed(_) => Output::Done(outcome.to_json()),
            outcome @ Outcome::Refused(_) => Output::Refused(outcome.to_json()),
        },
    )
}

fn reject(config: &Config, id: &str, reason: &str) -> Result<Output, Failure> {
    if let Err(refusal) = presence() {
        return Ok(Output::Refused(refusal.to_json()));
    }
    let core = Core::open(CoreOptions::from_config(config)?)?;
    Ok(match proposals::reject_proposal(&core, id, reason)? {
        Ok(p) => Output::Done(proposals::decision_json(&p)),
        Err(refusal) => Output::Refused(refusal.to_json()),
    })
}

fn run(cli: &Cli) -> Result<Printed, Failure> {
    let config = load_config(cli)?;
    let opts = || CoreOptions::from_config(&config).map_err(Failure::from);
    match &cli.command {
        Command::Hook {
            action: HookAction::Install { repo },
        } => {
            let dir = record::target(repo.as_deref())?;
            Ok(gate::install(&config, &dir, &invocation(cli)?)?.into())
        }
        Command::Version
        | Command::Mcp { .. }
        | Command::AgentInstructions
        | Command::McpDocs { .. }
        | Command::InitVault { .. }
        | Command::Hook { .. }
        | Command::Doctor { .. } => {
            unreachable!("handled separately")
        }
        #[cfg(feature = "ui")]
        Command::Ui { .. } => unreachable!("handled separately"),
        Command::Project { action } => {
            let ctx = ctx_of(cli, &config);
            match action {
                ProjectAction::List => {
                    let rows = project::list(&ctx)?;
                    if cli.json {
                        Ok(Output::Done(json!({"status": "ok", "projects": rows})).into())
                    } else {
                        Ok(Printed::Text(project::list_text(&rows)))
                    }
                }
                ProjectAction::Add {
                    slug,
                    title,
                    status,
                    repos,
                } => Ok(project::add(&ctx, slug, title.as_deref(), *status, repos)?.into()),
                ProjectAction::Archive { slug, status } => {
                    Ok(project::archive(&ctx, slug, *status)?.into())
                }
                ProjectAction::Delete { slug, purge } => {
                    Ok(project::delete(&ctx, slug, *purge)?.into())
                }
            }
        }
        Command::Record { action } => match action {
            RecordAction::Status { repo, all } => {
                let caller = Caller::current(cli.session.as_deref());
                Ok(record::status(&config, repo.as_deref(), *all, &caller)?.into())
            }
            RecordAction::Skip { reason, repo } => {
                let ctx = ctx_of(cli, &config);
                if ctx.audit_mode {
                    return Ok(Output::Refused(
                        Refusal::new(
                            RefusalCode::ApprovalRequired,
                            "record skip is disabled during an audit",
                        )
                        .to_json(),
                    )
                    .into());
                }
                Ok(record::skip(&ctx, reason, repo.as_deref())?.into())
            }
        },
        Command::CheckConfig => {
            let home = home_dir();
            let (ok, report) = doctor::check_config(&config, config_shown(cli), home.as_deref());
            Ok(if ok {
                Output::Done(report)
            } else {
                Output::Refused(report)
            }
            .into())
        }
        Command::Backup {
            dest,
            verify_restore,
            retain,
        } => {
            let dest = dest.as_deref().map(absolute).transpose()?;
            Ok(backup::backup(
                &config,
                dest.as_deref(),
                *verify_restore,
                *retain,
                session::now(),
            )?
            .into())
        }
        Command::Organize {
            owner,
            near_limit,
            min_folder_notes,
        } => {
            if min_folder_notes.is_some_and(|n| n < 3) {
                return Err(Failure::new(
                    "invalid_request",
                    "--min-folder-notes must be at least 3",
                ));
            }
            let report = sb_core::organize::organize(
                &config,
                owner.as_deref(),
                *near_limit,
                *min_folder_notes,
            )?;
            if cli.json {
                Ok(Output::Done(with_status("ok", to_json(report))).into())
            } else {
                Ok(Printed::Text(organize_text(&report)))
            }
        }
        Command::Audit { action, run: args } => audit::execute(&config, cli, action.as_ref(), args),
        Command::Propose {
            request,
            manual_review,
        } => {
            let request = tools::parse_request(
                serde_json::from_str(&read_request(request)?)
                    .map_err(|e| Failure::new("invalid_request", e))?,
            )?;
            Ok(tools::propose_with(&ctx_of(cli, &config), &request, *manual_review)?.into())
        }
        Command::Withdraw { id, reason } => {
            Ok(tools::withdraw(&ctx_of(cli, &config), id, reason)?.into())
        }
        Command::Proposals { action } => {
            let core = Core::open(opts()?)?;
            match action {
                None | Some(ProposalsAction::List { .. }) => {
                    let all = matches!(action, Some(ProposalsAction::List { all: true }));
                    let mut list = proposals::list_proposals(&core, !all)?;
                    proposals::mark_outdated(&core, &mut list)?;
                    if cli.json {
                        Ok(Output::Done(json!({"status": "ok", "proposals": list})).into())
                    } else {
                        Ok(Printed::Text(list_text(&list)))
                    }
                }
                Some(ProposalsAction::Show { id, no_color }) => match shown_proposal(&core, id)? {
                    Err(refusal) => Ok(Output::Refused(refusal.to_json()).into()),
                    Ok(p) if cli.json => Ok(Output::Done(with_status("ok", to_json(&p))).into()),
                    Ok(p) => Ok(Printed::Text(show_text(&p, color_wanted(*no_color)))),
                },
            }
        }
        Command::Approve { id, .. } => approve(&config, id.as_deref(), cli.json),
        Command::Reject { id, reason } => Ok(reject(&config, id, reason)?.into()),
        Command::Status => {
            let report = sb_ui::status::collect(&config, &opts()?, session::now())?;
            if cli.json {
                Ok(Output::Done(to_json(&report)).into())
            } else {
                Ok(Printed::Text(sb_ui::status::render_text(&report)))
            }
        }
        Command::Index { rebuild } => {
            let opts = opts()?;
            let core = Core::open(opts.clone())?;
            let printed: Result<Printed, Failure> = match core.index(*rebuild)? {
                Err(refusal) => Ok(Output::Refused(refusal.to_json()).into()),
                Ok(None) => {
                    let view = sb_core::view::open_index_only(
                        &opts.vault_path,
                        &opts.state_path,
                        opts.proc.clone(),
                    )?;
                    Ok(Printed::Output(Output::Done(json!({
                        "status": "current",
                        "rebuilt": false,
                        "index_generation": view.index.index_generation,
                        "indexed_commit": view.index.indexed_commit,
                        "upserted": [],
                        "removed": [],
                    }))))
                }
                Ok(Some(report)) => Ok(Printed::Output(Output::Done(json!({
                    "status": "indexed",
                    "rebuilt": report.rebuilt,
                    "index_generation": report.generation,
                    "indexed_commit": report.indexed_commit,
                    "upserted": report.upserted,
                    "removed": report.removed,
                })))),
            };
            printed.map(|p| with_clean(p, &opts))
        }
        Command::Write { request } => {
            let request = tools::parse_request(
                serde_json::from_str(&read_request(request)?)
                    .map_err(|e| Failure::new("invalid_request", e))?,
            )?;
            Ok(tools::write(&ctx_of(cli, &config), &request)?.into())
        }
        Command::Recover => {
            let core = Core::open(opts()?)?;
            match core.recover(&Faults::default())? {
                Err(refusal) => Ok(Output::Refused(refusal.to_json()).into()),
                // Work left in `unfinished` keeps every write refusing `busy`: not a success.
                Ok(report) if !report.unfinished.is_empty() => {
                    let mut value = with_status("incomplete", to_json(report));
                    value["next_step"] = json!(
                        "Recovery could not finish, and writes refuse `busy` until it does; fix \
                         what `unfinished` names, then run `second-brain recover` again."
                    );
                    Ok(Output::Refused(value).into())
                }
                Ok(report) => Ok(Output::Done(with_status("recovered", to_json(report))).into()),
            }
        }
        Command::EmbedPending {
            batch_size,
            max_threads,
            offline,
        } => Ok(embed_pending(&config, *batch_size, *max_threads, *offline)?.into()),
        command => Ok(read_tool(&ctx_of(cli, &config), command)?.into()),
    }
}

/// The read tools the CLI and the MCP server share.
fn read_tool(ctx: &Ctx, command: &Command) -> Result<Output, Failure> {
    match command {
        Command::Context { owner, index_only } => {
            tools::context(ctx, owner.as_deref(), *index_only)
        }
        Command::Health { owner } => tools::health(ctx, owner.as_deref()),
        Command::Evidence {
            key,
            as_of,
            view,
            scope,
            area,
            include_finished,
            offset,
            limit,
        } => tools::evidence(
            ctx,
            &evidence::Request {
                key: key.clone(),
                as_of: tools::as_of(as_of.as_deref())?,
                view: view.clone(),
                filters: Filters {
                    scope: scope.clone(),
                    area: area.clone(),
                    include_finished: *include_finished,
                    ..Filters::default()
                },
                offset: *offset,
                limit: *limit,
            },
        ),
        Command::History { path, limit } => tools::history(ctx, path, *limit),
        Command::Rules { paths, known } => tools::rules(ctx, paths, known),
        Command::List { prefix, role } => tools::list(ctx, prefix, role.as_deref(), 0, None),
        Command::Search {
            query,
            as_of,
            scope,
            area,
            role,
            tag,
            limit,
            include_finished,
        } => tools::search(
            ctx,
            &SearchRequest {
                query: query.join(" "),
                as_of: tools::as_of(as_of.as_deref())?,
                filters: Filters {
                    scope: scope.clone(),
                    area: area.clone(),
                    role: role.clone(),
                    tag: tag.clone(),
                    include_finished: *include_finished,
                },
                limit: *limit,
            },
        ),
        Command::Pull {
            paths,
            revision,
            section,
            map,
            as_of,
            lines,
            include_rules,
            known_rule,
        } => {
            let as_of = tools::as_of(as_of.as_deref())?;
            if let Some((first, last)) = lines {
                if *first == 0 {
                    return Err(Failure::new(
                        "invalid_request",
                        "start_line must be at least 1",
                    ));
                }
                if last < first {
                    return Err(Failure::new(
                        "invalid_request",
                        "end_line must be at least start_line",
                    ));
                }
            }
            if !include_rules && !known_rule.is_empty() {
                return Err(Failure::new(
                    "invalid_request",
                    "--known-rule requires --include-rules",
                ));
            }
            if paths.len() == 1 {
                let req = PullRequest {
                    path: paths[0].clone(),
                    revision: revision.clone(),
                    section: section.clone(),
                    lines: *lines,
                    map: *map,
                    as_of,
                };
                return if *include_rules {
                    tools::pull_with_rules(ctx, &req, true, known_rule)
                } else {
                    tools::pull(ctx, &req)
                };
            }
            if revision.is_some() || section.is_some() || lines.is_some() {
                return Err(Failure::new(
                    "invalid_request",
                    "--section, --lines and --revision apply to one path only; use the MCP pulls array or pull paths individually",
                ));
            }
            let reqs: Vec<PullRequest> = paths
                .iter()
                .map(|path| PullRequest {
                    path: path.clone(),
                    map: *map,
                    as_of,
                    ..PullRequest::default()
                })
                .collect();
            tools::pull_batch(ctx, &reqs, *include_rules, known_rule)
        }
        _ => unreachable!("not a read tool"),
    }
}

#[cfg(feature = "embed")]
fn embed_pending(
    config: &Config,
    batch_size: usize,
    max_threads: Option<usize>,
    offline: bool,
) -> Result<Output, Failure> {
    use sb_search::vectors::{self, FastEmbedder};
    let vector_failure = |e: vectors::VectorError| Failure::new(e.code(), e);
    let (_, common) = sb_core::view::fs_git_dirs(&config.vault_path)
        .ok_or_else(|| Failure::new("index_not_ready", "the Vault has no Git directory"))?;
    let vault_id = sb_core::view::stored_vault_id(&common).ok_or_else(|| {
        Failure::new(
            "index_not_ready",
            "the index of this Vault has not been built; run `second-brain index`",
        )
    })?;
    let storage = sb_core::storage::Storage {
        state_path: config.state_path.clone(),
        vault_id,
    };
    let embedder = FastEmbedder::load(
        &vectors::model_dir(&config.state_path),
        offline,
        max_threads,
    )
    .map_err(vector_failure)?;
    let report = vectors::embed_pending(&storage, &embedder, batch_size).map_err(vector_failure)?;
    Ok(Output::Done(with_status("ok", to_json(report))))
}

#[cfg(not(feature = "embed"))]
fn embed_pending(
    _config: &Config,
    _batch_size: usize,
    _max_threads: Option<usize>,
    _offline: bool,
) -> Result<Output, Failure> {
    Err(Failure::new(
        "feature_disabled",
        "this build has no vector lane; rebuild second-brain with `--features embed`",
    ))
}

/// JSON text with DEL, the C1 controls and the bidirectional overrides written as `\uXXXX`
/// escapes (serde_json escapes only C0), so no untrusted string can drive the terminal.
fn terminal_safe_json(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{7f}' | '\u{80}'..='\u{9f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {
                format!("\\u{:04x}", c as u32)
            }
            c => c.to_string(),
        })
        .collect()
}

fn print(value: &Json, compact: bool, to_stderr: bool) {
    let text = terminal_safe_json(&if compact {
        value.to_string()
    } else {
        serde_json::to_string_pretty(value).expect("JSON prints")
    });
    if to_stderr {
        eprintln!("{text}");
    } else {
        println!("{text}");
    }
}

fn version() -> ExitCode {
    if let Err(err) = sb_core::sqlite::check_sqlite_floor() {
        eprintln!("error: {err}");
        return ExitCode::FAILURE;
    }
    let (number, text) = sb_core::sqlite::sqlite_version();
    println!("second-brain release {}", env!("CARGO_PKG_VERSION_MAJOR"));
    println!("sqlite {text} ({number})");
    println!(
        "vectors {}",
        if sb_search::vectors_enabled() {
            "enabled"
        } else {
            "disabled"
        }
    );
    println!(
        "ui bind {}",
        if !cfg!(feature = "ui") {
            "none (built without the viewer)"
        } else if cfg!(target_os = "linux") {
            "127.0.0.0/8 (a per-launch address)"
        } else {
            "127.0.0.1"
        }
    );
    ExitCode::SUCCESS
}

/// Whether an audit command is strictly a dry run and therefore must not write metrics.
fn audit_dry_run(command: &Command) -> bool {
    match command {
        Command::Audit { action, run } => match action {
            Some(audit::AuditAction::Run { args }) => args.dry_run,
            None => run.dry_run,
            _ => false,
        },
        _ => false,
    }
}

/// The telemetry name of a command; `None` for commands that are not counted here (before
/// configuration, or counted by their own server).
fn tool_name(command: &Command) -> Option<&'static str> {
    Some(match command {
        Command::Version
        | Command::Mcp { .. }
        | Command::AgentInstructions
        | Command::McpDocs { .. }
        | Command::InitVault { .. }
        | Command::Hook { .. }
        | Command::Doctor { .. }
        | Command::CheckConfig => {
            return None;
        }
        #[cfg(feature = "ui")]
        Command::Ui { .. } => return None,
        Command::Project { .. } => "project",
        Command::Record { .. } => "record",
        Command::Backup { .. } => "backup",
        Command::Audit { .. } => "audit",
        // The index-only path stays free of any write.
        Command::Context {
            index_only: true, ..
        } => return None,
        Command::Index { .. } => "index",
        Command::Write { .. } => "write",
        Command::Propose { .. } => "propose",
        Command::Withdraw { .. } => "withdraw",
        Command::Proposals { .. } => "proposals",
        Command::Approve { .. } => "approve",
        Command::Reject { .. } => "reject",
        Command::Status => "status",
        Command::Context { .. } => "context",
        Command::Health { .. } => "health",
        Command::Evidence { .. } => "evidence",
        Command::Organize { .. } => "organize",
        Command::History { .. } => "history",
        Command::Recover => "recover",
        Command::Rules { .. } => "rules",
        Command::List { .. } => "list",
        Command::Search { .. } => "search",
        Command::Pull { .. } => "pull",
        Command::EmbedPending { .. } => "embed-pending",
    })
}

fn mcp_docs(output: Option<&Path>) -> ExitCode {
    let text = mcp::docs();
    match output {
        None => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Some(path) => match std::fs::write(path, text) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                print(
                    &Failure::new("io", format!("{}: {e}", path.display())).to_json(),
                    true,
                    true,
                );
                ExitCode::FAILURE
            }
        },
    }
}

#[cfg(feature = "ui")]
fn ui(cli: &Cli, bind: Option<&str>, port: u16, open: bool, until_empty: bool) -> ExitCode {
    if let Err(refusal) = proposals::check_agent_marker(&real_env) {
        print(&refusal.to_json(), cli.json, false);
        return ExitCode::FAILURE;
    }
    let config = match load_config(cli) {
        Ok(c) => c,
        Err(failure) => {
            print(&failure.to_json(), cli.json, true);
            return ExitCode::FAILURE;
        }
    };
    let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if !config.ui.without_terminal
        && let Err(refusal) = proposals::require_terminal(terminal)
    {
        print(&refusal.to_json(), cli.json, false);
        return ExitCode::FAILURE;
    }
    let config_path = match audit::config_file(cli) {
        Ok(path) => path,
        Err(failure) => {
            print(&failure.to_json(), cli.json, true);
            return ExitCode::FAILURE;
        }
    };
    match sb_ui::run(
        config,
        config_path,
        sb_ui::RunOptions {
            bind_host: bind,
            port,
            open,
            terminal,
            until_empty,
        },
        &mut std::io::stdout(),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            print(&Failure::new("ui", e).to_json(), cli.json, true);
            ExitCode::FAILURE
        }
    }
}

/// `$HOME`, when it is an absolute path.
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// The configuration file a command reads, or `None` for a `--vault` no file configures; the
/// doctor report redacts the home directory.
fn config_shown(cli: &Cli) -> Option<String> {
    let path = match (&cli.config, &cli.vault) {
        (Some(path), _) => Some(path.clone()),
        (None, Some(vault)) => absolute(vault)
            .and_then(|vault| configured_vault(&vault, &Environment::from_process()))
            .ok()
            .flatten()
            .map(|(path, _)| path),
        (None, None) => default_config_path(),
    }?;
    Some(path.display().to_string())
}

/// Adds `clean` to an `index` answer: no path or document is rejected and no persisted finding blocks.
fn with_clean(printed: Printed, opts: &CoreOptions) -> Printed {
    let Printed::Output(Output::Done(mut value)) = printed else {
        return printed;
    };
    let clean =
        sb_core::view::open_index_only(&opts.vault_path, &opts.state_path, opts.proc.clone())
            .ok()
            .and_then(|view| {
                let survey = view.survey().ok()?;
                let rejected = ["rejected", "outside"]
                    .iter()
                    .any(|key| !sb_core::index::survey_keys(&survey[key]).is_empty());
                let blocking: i64 = view
                    .search()
                    .ok()?
                    .query_row(
                        "SELECT count(*) FROM note_findings WHERE severity IN ('reject', 'block')",
                        [],
                        |r| r.get(0),
                    )
                    .ok()?;
                Some(!rejected && blocking == 0)
            })
            .unwrap_or(false);
    value["clean"] = json!(clean);
    Printed::Output(Output::Done(value))
}

fn init_vault(cli: &Cli, dest: &Path, write_config: Option<&Path>) -> ExitCode {
    let result = (|| {
        let dest = absolute(dest)?;
        let config = write_config.map(absolute).transpose()?;
        let state = cli.state.as_deref().map(absolute).transpose()?;
        starter::init_vault(&dest, config.as_deref(), state.as_deref())
    })();
    finish(cli, result.map(Printed::Output))
}

fn hook_session_start(cli: &Cli, format: hook::HookFormat) -> ExitCode {
    let input = hook::SessionInput::parse(
        &read_stdin(hook::INPUT_WAIT, Until::JsonValue).unwrap_or_default(),
    );
    // The workspace the client names comes first: a global hook may run in the client's own
    // configuration folder.
    let cwd = input.cwd.or_else(|| std::env::current_dir().ok());
    let session = cli.session.as_deref().or(input.session_id.as_deref());
    let out = match (load_config(cli), cwd) {
        (Ok(config), Some(cwd)) => hook::session_start(&config, &cwd, session, format),
        _ => hook::nothing(format).to_owned(),
    };
    if !out.is_empty() {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
    }
    ExitCode::SUCCESS
}

/// How an installed hook calls this binary: its own path and the options that named the
/// configuration of the installing command.
fn invocation(cli: &Cli) -> Result<gate::Invocation, Failure> {
    let program = std::env::current_exe().map_err(|e| Failure::new("io", e))?;
    let mut options = Vec::new();
    let mut option = |name: &str, path: &Option<PathBuf>| -> Result<(), Failure> {
        if let Some(path) = path {
            options.push(name.to_owned());
            options.push(absolute(path)?.display().to_string());
        }
        Ok(())
    };
    option("--config", &cli.config)?;
    option("--vault", &cli.vault)?;
    option("--state", &cli.state)?;
    Ok(gate::Invocation { program, options })
}

/// How long a gate waits for its standard input.
const INPUT_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// How much of standard input a hook waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Until {
    /// The end of the input.
    End,
    /// The end of the input, or as soon as what was read is one whole JSON value: a client
    /// that writes its JSON and keeps the pipe open is not waited for.
    JsonValue,
}

/// What a hook was given on standard input, read within `wait` and at most 1 MiB: a client
/// that keeps the pipe open never keeps the hook. `None` when the input did not end in time;
/// a terminal gives none.
fn read_stdin(wait: std::time::Duration, until: Until) -> Option<String> {
    if std::io::stdin().is_terminal() {
        return Some(String::new());
    }
    const LIMIT: usize = 1 << 20;
    let deadline = std::time::Instant::now() + wait;
    let mut text = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return None;
        }
        let timeout_ms = i32::try_from(left.as_millis().max(1)).unwrap_or(i32::MAX);
        let mut pfd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd for standard input.
        let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if ready == 0 {
            return None;
        }
        if pfd.revents & libc::POLLNVAL != 0 {
            break;
        }
        let cap = chunk.len().min(LIMIT.saturating_sub(text.len()));
        if cap == 0 {
            break;
        }
        // SAFETY: `chunk[..cap]` is writable and within bounds.
        let n = unsafe { libc::read(libc::STDIN_FILENO, chunk.as_mut_ptr().cast(), cap) };
        if n < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if n == 0 {
            break;
        }
        text.extend_from_slice(&chunk[..n as usize]);
        if text.len() >= LIMIT {
            break;
        }
        // A JSON object or array ends in `}` or `]`: only then is it parsed.
        if until == Until::JsonValue
            && text
                .iter()
                .rev()
                .find(|b| !b.is_ascii_whitespace())
                .is_some_and(|b| matches!(b, b'}' | b']'))
            && serde_json::from_slice::<serde_json::Value>(&text).is_ok()
        {
            break;
        }
    }
    Some(String::from_utf8_lossy(&text).into_owned())
}

/// What a gate was given on standard input, read until it ends within [`INPUT_WAIT`].
fn hook_input() -> Option<String> {
    read_stdin(INPUT_WAIT, Until::End)
}

/// Runs a gate so that nothing it does can keep its owner out: a panic is a warning.
fn guarded(what: &str, gate: impl FnOnce() -> gate::Verdict) -> gate::Verdict {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(gate)).unwrap_or_else(|_| {
        gate::Verdict::Warn(format!("second-brain: the record check failed, so {what}"))
    })
}

fn hook_stop(cli: &Cli, format: gate::StopFormat) -> ExitCode {
    let verdict = guarded("the turn ends", || {
        let input =
            gate::StopInput::parse(&read_stdin(INPUT_WAIT, Until::JsonValue).unwrap_or_default());
        let cwd = std::env::current_dir().unwrap_or_default();
        // The session a client names in its environment, when neither the command line nor
        // the hook's input names one.
        let named = ["SECOND_BRAIN_SESSION", "CLAUDE_CODE_SESSION_ID"]
            .iter()
            .find_map(|key| std::env::var(key).ok().filter(|id| !id.is_empty()));
        gate::stop(
            load_config(cli),
            &input,
            &cwd,
            cli.session.as_deref(),
            named.as_deref(),
            Caller::current(cli.session.as_deref()),
        )
    });
    let (out, err, code) = gate::print_stop(&verdict, format);
    if let Some(text) = out {
        println!("{text}");
    }
    if let Some(text) = err {
        eprint!("{}", terminal_safe(&text));
    }
    ExitCode::from(code)
}

/// `post-commit`, `post-merge` and `post-rewrite`: silent, and always a success.
fn hook_note<'a>(cli: &Cli, told: impl FnOnce() -> gate::Told<'a>) -> ExitCode {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let told = told();
        let cwd = std::env::current_dir().unwrap_or_default();
        let caller = Caller::current(cli.session.as_deref());
        gate::note(load_config(cli), &cwd, &caller, told);
    }));
    ExitCode::SUCCESS
}

fn hook_pre_push(cli: &Cli, remote: Option<&str>) -> ExitCode {
    let verdict = guarded("the push passes", || {
        let lines = hook_input();
        let cwd = std::env::current_dir().unwrap_or_default();
        gate::pre_push(load_config(cli), &cwd, remote, lines.as_deref())
    });
    match verdict {
        gate::Verdict::Pass => ExitCode::SUCCESS,
        gate::Verdict::Warn(text) => {
            eprint!("{}", terminal_safe(&text));
            ExitCode::SUCCESS
        }
        gate::Verdict::Refuse(text) => {
            eprint!("{}", terminal_safe(&text));
            ExitCode::from(gate::REFUSED)
        }
    }
}

/// A gate's message for a terminal: one that ends with a line break and holds no control
/// character but line breaks.
fn terminal_safe(text: &str) -> String {
    let mut out: String = text
        .chars()
        .map(|c| match c {
            '\n' => c,
            c if c.is_control() => '\u{fffd}',
            c => c,
        })
        .collect();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Whether the command line asks for a gate or a hook that notes a commit: its command is
/// `hook`, and the first hook name after that is one of theirs, whatever else stands on the line. The
/// command is the first argument that names one and is not the value of a global option.
fn gate_asked(args: &[String]) -> bool {
    let cli = <Cli as clap::CommandFactory>::command();
    let takes_value = |arg: &str| {
        cli.get_arguments().any(|option| {
            option.get_action().takes_values()
                && option
                    .get_long()
                    .is_some_and(|long| arg.strip_prefix("--") == Some(long))
        })
    };
    let mut rest = args.iter().skip(1);
    let command = loop {
        match rest.next() {
            None => return false,
            Some(arg) if takes_value(arg) => {
                rest.next();
            }
            Some(arg) if cli.get_subcommands().any(|c| c.get_name() == arg) => break arg,
            Some(_) => {}
        }
    };
    command == "hook"
        && rest
            .find(|arg| {
                matches!(
                    arg.as_str(),
                    "session-start"
                        | "stop"
                        | "pre-push"
                        | "post-commit"
                        | "post-merge"
                        | "post-rewrite"
                        | "install"
                )
            })
            .is_some_and(|name| {
                matches!(
                    name.as_str(),
                    "stop" | "pre-push" | "post-commit" | "post-merge" | "post-rewrite"
                )
            })
}

fn doctor_command(cli: &Cli, t3: bool, t3_root: Option<&Path>) -> ExitCode {
    let home = home_dir();
    // Naming a T3 Code directory asks for its audit: `--t3-root` alone is never ignored.
    let root = (t3 || t3_root.is_some()).then(|| {
        t3_root
            .map(Path::to_owned)
            .or_else(|| home.as_ref().map(|h| h.join(".t3")))
            .unwrap_or_else(|| PathBuf::from(".t3"))
    });
    let report = doctor::report(
        load_config(cli),
        config_shown(cli),
        home.as_deref(),
        root.as_deref(),
    );
    let failed = report["status"] == "fail";
    let printed = if cli.json {
        print(&report, true, false);
        None
    } else {
        Some(doctor::render_text(&report))
    };
    if let Some(text) = printed {
        print!("{text}");
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// Prints a command's result and picks its exit code.
fn finish(cli: &Cli, result: Result<Printed, Failure>) -> ExitCode {
    match result {
        Ok(Printed::RefusedText(text)) => {
            print!("{text}");
            ExitCode::FAILURE
        }
        Ok(Printed::Text(text)) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Ok(Printed::Output(Output::Done(value))) => {
            if matches!(cli.command, Command::List { .. }) && !cli.json {
                for doc in value["documents"]
                    .as_array()
                    .expect("list returns documents")
                {
                    // A title comes from a document: its controls never reach the terminal.
                    println!(
                        "{}\t{}\t{}",
                        proposals::escape_controls(doc["path"].as_str().unwrap()),
                        doc["role"].as_str().unwrap(),
                        proposals::escape_controls(doc["title"].as_str().unwrap())
                    );
                }
                println!("Total: {}", value["total"]);
            } else {
                print(&value, cli.json, false);
            }
            ExitCode::SUCCESS
        }
        Ok(Printed::Output(Output::Refused(value))) => {
            print(&value, cli.json, false);
            ExitCode::FAILURE
        }
        Err(failure) => {
            print(&failure.to_json(), cli.json, true);
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            // A gate that cannot read its own command line still lets its owner through.
            let args: Vec<String> = std::env::args().collect();
            if error.use_stderr() && gate_asked(&args) {
                eprintln!(
                    "second-brain: the record check did not run (the hook's command line does \
                     not parse): {}",
                    error.kind()
                );
                return ExitCode::SUCCESS;
            }
            error.exit()
        }
    };
    match &cli.command {
        Command::Version => return version(),
        Command::InitVault { dest, write_config } => {
            return init_vault(&cli, dest, write_config.as_deref());
        }
        Command::Hook {
            action: HookAction::SessionStart { format },
        } => return hook_session_start(&cli, *format),
        Command::Hook {
            action: HookAction::Stop { format },
        } => return hook_stop(&cli, *format),
        Command::Hook {
            action: HookAction::PrePush { args },
        } => return hook_pre_push(&cli, args.first().map(String::as_str)),
        Command::Hook {
            action: HookAction::PostCommit { .. },
        } => return hook_note(&cli, || gate::Told::Commit),
        Command::Hook {
            action: HookAction::PostMerge { args },
        } => {
            let squash = args.first().is_some_and(|arg| arg == "1");
            return hook_note(&cli, || gate::Told::Merge { squash });
        }
        Command::Hook {
            action: HookAction::PostRewrite { .. },
        } => {
            let pairs = std::cell::OnceCell::new();
            let read = || hook_input().unwrap_or_default();
            return hook_note(&cli, || gate::Told::Rewrites(pairs.get_or_init(read)));
        }
        Command::Doctor { t3, t3_root } => return doctor_command(&cli, *t3, t3_root.as_deref()),
        Command::AgentInstructions => {
            print!("{}", include_str!("agent-instructions.md"));
            return ExitCode::SUCCESS;
        }
        Command::McpDocs { output } => return mcp_docs(output.as_deref()),
        #[cfg(feature = "ui")]
        Command::Ui {
            port,
            bind,
            open,
            until_empty,
        } => return ui(&cli, bind.as_deref(), *port, *open, *until_empty),
        Command::Mcp {
            profile,
            audit_run_id,
        } => {
            return match load_config(&cli) {
                Ok(config) => {
                    let mut ctx = Ctx::new(config, cli.session.clone());
                    if *profile == mcp::Profile::Audit {
                        ctx.audit_mode = true;
                        ctx.audit_run_id = audit_run_id.clone().or(ctx.audit_run_id);
                    }
                    ctx.transport = Transport::McpStdio;
                    ctx.client = client_label(&cli, Client::Unknown);
                    mcp::run(ctx, *profile, cli.client.is_some());
                    ExitCode::SUCCESS
                }
                Err(failure) => {
                    print(&failure.to_json(), true, true);
                    ExitCode::FAILURE
                }
            };
        }
        _ => {}
    }
    let began = Instant::now();
    let result = run(&cli);
    let outcome = match &result {
        Ok(Printed::Text(_)) => CallOutcome::Ok,
        Ok(Printed::RefusedText(_)) => CallOutcome::Refused(String::new()),
        Ok(Printed::Output(output)) => output.outcome(),
        Err(failure) => failure.outcome(),
    };
    if !audit_dry_run(&cli.command)
        && let Some(tool) = tool_name(&cli.command)
        && let Ok(config) = load_config(&cli)
        && let Some(metrics) = Metrics::for_vault(&config.state_path, &config.vault_path)
    {
        metrics.record_call(
            Transport::Cli,
            if tools::audit_mode_env() {
                Client::Audit
            } else {
                client_label(&cli, Client::Cli)
            },
            tool,
            &outcome,
            began.elapsed(),
        );
    }
    finish(&cli, result)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command line that does not parse is forgiven only for the two gates.
    #[test]
    fn a_gate_is_recognized_on_a_command_line_that_does_not_parse() {
        let asked = |line: &str| {
            let args: Vec<String> = line.split(' ').map(str::to_owned).collect();
            gate_asked(&args)
        };
        for line in [
            "second-brain hook stop",
            "second-brain --config /c.toml hook stop --format nope",
            "second-brain hook --nope stop",
            "second-brain hook --format text stop",
            "second-brain --nope hook pre-push origin /srv/remote.git",
            "second-brain hook pre-push --nope",
            // The value of a global option is no command, whatever it spells.
            "second-brain --session status hook stop --format nope",
            "second-brain --config search --nope hook pre-push",
            "second-brain --nope value hook stop",
        ] {
            assert!(asked(line), "{line}");
        }
        for line in [
            "second-brain hook session-start --format stop",
            "second-brain hook install --repo stop",
            "second-brain hook",
            "second-brain hook --nope",
            "second-brain record skip --reason stop",
            "second-brain search hook stop",
            "second-brain --nope search hook pre-push",
            "second-brain --session hook status --nope stop",
            "second-brain",
        ] {
            assert!(!asked(line), "{line}");
        }
    }

    #[test]
    fn json_output_escapes_terminal_controls() {
        let value = serde_json::json!({"reason": "a\u{1b}[2J\u{7}\u{7f}\u{9b}\u{202e}z"});
        let text = terminal_safe_json(&value.to_string());
        assert!(!text.chars().any(|c| c.is_control()), "{text}");
        assert!(!text.contains('\u{202e}'));
        let back: Json = serde_json::from_str(&text).unwrap();
        assert_eq!(
            back, value,
            "the escapes are valid JSON for the same string"
        );
    }
}
