//! `second-brain hook session-start`: the index-only session context a coding agent receives
//! when it starts in a repository a project hub owns.
//!
//! The path is strictly read-only and fast: it reads `search.sqlite` and `state.sqlite` through
//! [`sb_core::view::open_index_only`] (read-only connections), finds the Git root of the working
//! directory by looking for `.git` in its ancestors (no `git` subprocess), and runs zero Git
//! commands, zero Vault stat walks, takes no writer lock and records no telemetry. A directory no
//! `active` or `planned` hub lists under `repositories` gets empty output. The command always
//! exits 0: a missing configuration, a Vault without an index or any error also prints nothing,
//! so a hook can never block an agent session.
//!
//! The directory is the one the hook's JSON input on standard input names (`cwd`, or the first
//! existing directory of Antigravity's `workspacePaths`), else the process's working directory:
//! a client that runs a global hook from its own configuration folder names the workspace only
//! there. The input is read for at most [`INPUT_WAIT`], so a pipe that never closes never keeps
//! the session waiting. With `--format antigravity` every answer is one JSON object, `{}` when
//! there is no context to give.
//!
//! A linked work tree of a listed repository is that repository: it is matched by the Git
//! common directory its `.git` file names. The context ends with one sentence of the record
//! check when the commit `HEAD` names, read from the checkout's ref files, is not a commit the
//! cached acknowledgements hold. Without Git the hook cannot list the commits; it says where
//! to look.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use sb_core::config::Config;
use sb_core::context::{self, Context, OwnerContext};
use sb_core::record::marks;
use sb_core::record::registry::{self, Located, git_root};
use sb_core::record::trailer::is_commit_id;
use sb_core::session::{self, ProcSource};
use sb_core::view::{self, Settings, View, fs_git_dirs, fs_head};
use serde_json::json;

/// The longest output, in Unicode scalar values.
pub const MAX_CHARS: usize = 4_000;

/// How long `hook session-start` waits for its JSON input on standard input.
pub const INPUT_WAIT: Duration = Duration::from_millis(100);

/// What a `SessionStart` hook was given on standard input; every field is optional.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionInput {
    /// `cwd`, or the first existing absolute directory of `workspacePaths`.
    pub cwd: Option<PathBuf>,
    /// `session_id`, or `conversationId`.
    pub session_id: Option<String>,
}

impl SessionInput {
    /// Reads the input: a JSON object, or anything else, which says nothing.
    pub fn parse(text: &str) -> SessionInput {
        let value: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
        SessionInput {
            cwd: crate::gate::input_dir(&value),
            session_id: crate::gate::input_session(&value),
        }
    }
}

/// How the context is printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum HookFormat {
    /// A Claude Code / Codex `SessionStart` hook response:
    /// `{"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": ...}}`.
    Json,
    /// Plain text for hooks that inject standard output verbatim.
    Text,
    /// An Antigravity `SessionStart` hook response: the context wrapped in a
    /// `<second-brain-context>` element and injected as a system message,
    /// `{"injectSteps": [{"systemMessage": {"systemMessage": ...}}]}`, or `{}` when there is
    /// no context to give. `&`, `<` and `>` in the body are written as `&amp;`, `&lt;` and
    /// `&gt;`, so Vault text can neither close the element nor open another.
    Antigravity,
}

/// The commit `HEAD` names in the work tree at `root`, from files alone.
fn head_of(root: &Path) -> Option<String> {
    let (git_dir, common) = fs_git_dirs(root)?;
    fs_head(&git_dir, &common).filter(|oid| is_commit_id(oid))
}

/// The record check's sentence for a checkout, from the cache and the ref files alone: `None`
/// when `HEAD` is an acknowledged commit, and whenever the cache is not known to be complete
/// (it lags the Vault, or an earlier build wrote the state). Without Git the hook cannot tell
/// whether `HEAD` is an ancestor of an acknowledged commit, which is recorded too, so the
/// sentence says what it knows and where the answer is.
fn unrecorded_note(config: &Config, view: &View, located: &Located) -> Option<String> {
    let state = view.state.as_ref()?;
    if !marks::has_table(state).ok()? {
        return None;
    }
    let through = marks::checkpoint(state).ok()??;
    if head_of(&config.vault_path)? != through {
        return None;
    }
    let head = head_of(&located.checkout)?;
    let known = marks::cached_for(state, &located.claim.repository).ok()?;
    let look = "`second-brain record status` tells what, if anything, is unrecorded; record it \
                with `write`, or state a reason with `second-brain record skip --reason`.";
    match known.last() {
        None => Some(format!(
            "Record check: no record and no reason acknowledges this repository yet. {look}"
        )),
        Some(_) if known.iter().any(|m| m.commit == head) => None,
        Some(newest) => Some(format!(
            "Record check: no record and no reason acknowledges HEAD ({}) itself; the newest \
             acknowledgement, of {}, names {}. {look}",
            head.chars().take(12).collect::<String>(),
            sb_core::record::utc(newest.at)
                .chars()
                .take(10)
                .collect::<String>(),
            newest.commit.chars().take(12).collect::<String>()
        )),
    }
}

/// The owner whose `active` or `planned` hub lists a repository containing `cwd` (the most
/// specific repository wins).
fn owner_of(search: &rusqlite::Connection, cwd: &Path, root: Option<&Path>) -> Option<String> {
    let mut stmt = search
        .prepare("SELECT scope, frontmatter_json FROM notes WHERE role = 'hub'")
        .ok()?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .ok()?;
    let mut best: Option<(usize, String)> = None;
    for (owner, fm) in rows.flatten() {
        let fm: serde_json::Value = serde_json::from_str(&fm).unwrap_or_default();
        if !matches!(fm["status"].as_str(), Some("active" | "planned")) {
            continue;
        }
        for repo in fm["repositories"].as_array().into_iter().flatten() {
            let Some(local) = repo["local"].as_str() else {
                continue;
            };
            let local = Path::new(local.trim_end_matches('/'));
            if local.as_os_str().is_empty() || !local.is_absolute() {
                continue;
            }
            // The working directory is physical (getcwd resolves symlinks); a registered path
            // may run through one, so it matches as written or resolved.
            let real = std::fs::canonicalize(local).ok();
            let forms = std::iter::once(local).chain(real.as_deref().filter(|r| *r != local));
            for form in forms {
                let hit = cwd.starts_with(form) || root.is_some_and(|r| r == form);
                let depth = form.components().count();
                if hit && best.as_ref().is_none_or(|(d, _)| depth > *d) {
                    best = Some((depth, owner.clone()));
                }
            }
        }
    }
    best.map(|(_, owner)| owner)
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('\u{2026}');
    out
}

/// The context of one owner as compact text. `record_note` is the record check's sentence;
/// it stands in the head of the text, which is never clipped away.
pub fn render(ctx: &OwnerContext, record_note: Option<&str>) -> String {
    let mut out = String::new();
    let status = ctx.hub.status.as_deref().unwrap_or("unset");
    let _ = writeln!(
        out,
        "Second Brain: this repository belongs to the owner {} (status: {status}).",
        ctx.owner
    );
    let _ = writeln!(out, "Hub {}: {}", ctx.hub.path, clip(&ctx.hub.summary, 300));
    if ctx.index.index_stale {
        let _ = writeln!(
            out,
            "The index lags the Vault; run `second-brain index` for current results."
        );
    }
    if let Some(note) = record_note {
        let _ = writeln!(out, "{note}");
    }
    let _ = writeln!(
        out,
        "\nUse the second-brain MCP tools: `context` with owner {} for the full working set, \
         `search_vault` then `pull_note` to read, `rules` before any `write`. \
         When this task ends with something the project must remember, record it once with \
         `write` under this owner.",
        ctx.owner
    );
    if !ctx.running_slices.is_empty() {
        let _ = writeln!(out, "\nRunning slices:");
        for s in ctx.running_slices.iter().take(8) {
            let _ = writeln!(out, "- {} ({}): {}", s.path, s.state, clip(&s.title, 120));
        }
    }
    if !ctx.plans.is_empty() {
        let _ = writeln!(out, "\nOpen plans, in order:");
        for p in ctx.plans.iter().take(8) {
            let _ = writeln!(
                out,
                "- {} ({} slices): {}",
                p.path,
                p.slices.len(),
                clip(&p.summary, 160)
            );
        }
    }
    if !ctx.logs.is_empty() {
        let _ = writeln!(out, "\nRecent logs:");
        for l in ctx.logs.iter().take(5) {
            let _ = writeln!(out, "- {}: {}", l.path, clip(&l.summary, 160));
        }
    }
    let h = &ctx.health;
    let _ = writeln!(
        out,
        "\nHealth: {} errors, {} advisories.",
        h.error_count, h.advisory_count
    );
    for f in h.top.iter().take(3) {
        let _ = writeln!(
            out,
            "- {} {}: {}",
            f.kind,
            f.paths.join(", "),
            clip(&f.detail, 160)
        );
    }
    if ctx.open_followups.total > 0 {
        let _ = writeln!(
            out,
            "Open followups: {} (finish or withdraw them).",
            ctx.open_followups.total
        );
    }
    out
}

/// The printed hook output for `text` in a format, at most [`MAX_CHARS`] characters.
pub fn emit(text: &str, format: HookFormat) -> String {
    let wrap = |body: &str| match format {
        HookFormat::Text => body.to_owned(),
        HookFormat::Antigravity => {
            let body = escape_markup(body);
            let message = format!("<second-brain-context>\n{body}</second-brain-context>");
            format!(
                "{}\n",
                json!({"injectSteps": [{"systemMessage": {"systemMessage": message}}]})
            )
        }
        HookFormat::Json => format!(
            "{}\n",
            json!({
                "hookSpecificOutput": {
                    "hookEventName": "SessionStart",
                    "additionalContext": body,
                }
            })
        ),
    };
    let mut budget = MAX_CHARS;
    loop {
        let out = wrap(&clip(text, budget));
        let over = out.chars().count().saturating_sub(MAX_CHARS);
        if over == 0 || budget == 0 {
            return out;
        }
        budget = budget.saturating_sub(over.max(16));
    }
}

/// What the hook prints when it has no context to give: nothing, except for Antigravity, whose
/// hook runner reads every answer as a JSON object.
pub fn nothing(format: HookFormat) -> &'static str {
    match format {
        HookFormat::Antigravity => "{}\n",
        HookFormat::Json | HookFormat::Text => "",
    }
}

/// `body` with the markup characters `&`, `<` and `>` written as entities.
fn escape_markup(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    for c in body.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    out
}

/// The hook's output for a configuration and a working directory; [`nothing`] when no owner
/// matches or anything fails.
pub fn session_start(
    config: &Config,
    cwd: &Path,
    session: Option<&str>,
    format: HookFormat,
) -> String {
    let root = git_root(cwd);
    let Ok(view) = view::open_index_only(
        &config.vault_path,
        &config.state_path,
        ProcSource::default(),
    ) else {
        return nothing(format).to_owned();
    };
    let Ok(search) = view.search() else {
        return nothing(format).to_owned();
    };
    // A linked work tree of a listed repository is that repository.
    let located = registry::claims_of_index(search)
        .ok()
        .and_then(|claims| registry::locate(&claims, cwd, &config.vault_path));
    let Some(owner) = owner_of(search, cwd, root.as_deref())
        .or_else(|| located.as_ref().map(|l| l.claim.owner.clone()))
    else {
        return nothing(format).to_owned();
    };
    let settings = Settings::from_config(config);
    match context::answer(&view, &settings, Some(&owner), session, session::now()) {
        Ok(Context::Owner(ctx)) => {
            let note = located
                .as_ref()
                .and_then(|l| unrecorded_note(config, &view, l));
            emit(&render(&ctx, note.as_deref()), format)
        }
        _ => nothing(format).to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use sb_core::context::{FollowupCounts, Hub, OpenPlan, RecentLog, RunningSlice};
    use sb_core::health::HealthSummary;
    use sb_core::view::IndexStatus;

    use super::*;

    /// A context whose text is longer than the hook may print.
    fn long_context() -> OwnerContext {
        let long = |what: &str| format!("{what} {}", "of a long description ".repeat(12));
        OwnerContext {
            owner: "Projects/billing".into(),
            hub: Hub {
                path: "Projects/billing/billing.md".into(),
                title: "Billing".into(),
                summary: long("The hub"),
                status: Some("active".into()),
                repositories: vec!["/srv/src/billing".into()],
                revision: "0".repeat(64),
            },
            running_slices: (0..8)
                .map(|i| RunningSlice {
                    path: format!("Projects/billing/plans/invoices/slices/slice-number-{i}.md"),
                    title: long("A slice"),
                    state: "running".into(),
                    plan: "Projects/billing/plans/invoices/invoices.md".into(),
                    committed_at: None,
                })
                .collect(),
            plans: (0..8)
                .map(|i| OpenPlan {
                    path: format!("Projects/billing/plans/plan-number-{i}/plan-number-{i}.md"),
                    title: format!("Plan {i}"),
                    summary: long("A plan"),
                    ordered: true,
                    slices: Vec::new(),
                })
                .collect(),
            notes: Vec::new(),
            logs: (0..5)
                .map(|i| RecentLog {
                    path: format!("Projects/billing/logs/2026-01-0{}.md", i + 1),
                    title: format!("Log {i}"),
                    summary: long("A log"),
                    text: String::new(),
                })
                .collect(),
            logs_total: 5,
            logs_truncated: false,
            deployments: Vec::new(),
            health: HealthSummary {
                error_count: 0,
                advisory_count: 0,
                top: Vec::new(),
            },
            open_followups: FollowupCounts {
                session: None,
                for_session: 0,
                total: 0,
            },
            index: IndexStatus::default(),
        }
    }

    /// The record check's sentence stands in the head of the context, so the bound on the
    /// hook's output, which clips the tail, never clips it away.
    #[test]
    fn the_record_note_survives_the_clipping_of_a_long_context() {
        let ctx = long_context();
        let note = "Record check: no record and no reason acknowledges HEAD (0123456789ab) itself.";
        let plain = render(&ctx, None);
        assert!(
            plain.chars().count() > MAX_CHARS,
            "{}",
            plain.chars().count()
        );
        assert!(!plain.contains("Record check"));
        let text = render(&ctx, Some(note));
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].starts_with("Second Brain: this repository belongs to the owner"));
        assert!(lines[1].starts_with("Hub Projects/billing/billing.md: "));
        assert_eq!(lines[2], note);
        for format in [HookFormat::Json, HookFormat::Text, HookFormat::Antigravity] {
            let printed = emit(&text, format);
            assert!(printed.chars().count() <= MAX_CHARS, "{format:?}");
            assert!(printed.contains(note), "{format:?}: {printed}");
            assert!(printed.contains("record it once with `write` under this owner."));
            // The tail did go.
            assert!(!printed.contains("Health:"), "{format:?}");
        }
    }

    /// Antigravity reads one JSON object: the context as an injected system message, escaped
    /// inside its element, and bounded with the wrapper counted.
    #[test]
    fn antigravity_prints_one_bounded_json_object() {
        let printed = emit("Hub <b>bold</b> & more\n", HookFormat::Antigravity);
        assert!(printed.ends_with("}\n"), "{printed}");
        let value: serde_json::Value = serde_json::from_str(&printed).unwrap();
        assert_eq!(
            value["injectSteps"][0]["systemMessage"]["systemMessage"],
            "<second-brain-context>\nHub &lt;b&gt;bold&lt;/b&gt; &amp; more\n</second-brain-context>"
        );
        assert_eq!(value["injectSteps"].as_array().unwrap().len(), 1);
        let long = render(&long_context(), None).replace('-', "<&>");
        let printed = emit(&long, HookFormat::Antigravity);
        assert!(printed.chars().count() <= MAX_CHARS);
        let value: serde_json::Value = serde_json::from_str(&printed).unwrap();
        let message = value["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(message.starts_with("<second-brain-context>\nSecond Brain: "));
        assert!(
            message.ends_with("\u{2026}</second-brain-context>"),
            "{message}"
        );
        assert_eq!(nothing(HookFormat::Antigravity), "{}\n");
        assert_eq!(nothing(HookFormat::Json), "");
        assert_eq!(nothing(HookFormat::Text), "");
    }

    #[test]
    fn session_input_reads_claude_and_antigravity_keys() {
        let dir = tempfile::tempdir().unwrap();
        let claude = serde_json::json!({"cwd": dir.path(), "session_id": "s-1"}).to_string();
        assert_eq!(
            SessionInput::parse(&claude),
            SessionInput {
                cwd: Some(dir.path().to_owned()),
                session_id: Some("s-1".into()),
            }
        );
        let antigravity = serde_json::json!({
            "workspacePaths": ["/no/such/place", dir.path()],
            "conversationId": "conv-1",
        })
        .to_string();
        assert_eq!(
            SessionInput::parse(&antigravity),
            SessionInput {
                cwd: Some(dir.path().to_owned()),
                session_id: Some("conv-1".into()),
            }
        );
        for text in ["", "not json", "{}", "{\"cwd\": \"relative\"}"] {
            assert_eq!(
                SessionInput::parse(text),
                SessionInput::default(),
                "{text:?}"
            );
        }
    }
}
