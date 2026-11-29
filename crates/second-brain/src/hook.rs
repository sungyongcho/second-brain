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
//! A linked work tree of a listed repository is that repository: it is matched by the Git
//! common directory its `.git` file names. The context ends with one sentence of the record
//! check when the commit `HEAD` names, read from the checkout's ref files, is not a commit the
//! cached acknowledgements hold. Without Git the hook cannot list the commits; it says where
//! to look.

use std::fmt::Write as _;
use std::path::Path;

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

/// How the context is printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum HookFormat {
    /// A Claude Code / Codex `SessionStart` hook response:
    /// `{"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": ...}}`.
    Json,
    /// Plain text for hooks that inject standard output verbatim.
    Text,
    /// Markdown wrapped in a `<second-brain-context>` element, for Antigravity rules and other
    /// clients that splice a context block into the prompt. `&`, `<` and `>` in the body are
    /// written as `&amp;`, `&lt;` and `&gt;`, so Vault text can neither close the element nor
    /// open another.
    Antigravity,
}

/// The commit `HEAD` names in the work tree at `root`, from files alone.
fn head_of(root: &Path) -> Option<String> {
    let (git_dir, common) = fs_git_dirs(root)?;
    fs_head(&git_dir, &common).filter(|oid| is_commit_id(oid))
}

/// The record check's sentence for a checkout, from the cache and the ref files alone: `None`
/// when `HEAD` is an acknowledged commit, and whenever the cache is not known to be complete
/// (it lags the Vault, or an earlier build wrote the state).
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
    let look = "`second-brain record status` lists what is unrecorded; record it with `write`, \
                or state a reason with `second-brain record skip --reason`.";
    match known.last() {
        None => Some(format!(
            "Record check: no record and no reason acknowledges this repository yet. {look}"
        )),
        Some(_) if known.iter().any(|m| m.commit == head) => None,
        Some(newest) => Some(format!(
            "Record check: HEAD ({}) is not a commit that a record or a reason acknowledges \
             (the newest acknowledgement, of {}, names {}). {look}",
            &head[..12],
            &sb_core::record::utc(newest.at)[..10],
            &newest.commit[..12.min(newest.commit.len())]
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

/// The context of one owner as compact text.
pub fn render(ctx: &OwnerContext) -> String {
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
    let _ = writeln!(
        out,
        "\nUse the second-brain MCP tools: `context` with owner {} for the full working set, \
         `search_vault` then `pull_note` to read, `rules` before any `write`.",
        ctx.owner
    );
    out
}

/// The printed hook output for `text` in a format, at most [`MAX_CHARS`] characters.
pub fn emit(text: &str, format: HookFormat) -> String {
    let wrap = |body: &str| match format {
        HookFormat::Text => body.to_owned(),
        HookFormat::Antigravity => {
            let body = escape_markup(body);
            format!("<second-brain-context>\n{body}</second-brain-context>\n")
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

/// The hook's output for a configuration and a working directory; empty when no owner matches
/// or anything fails.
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
        return String::new();
    };
    let Ok(search) = view.search() else {
        return String::new();
    };
    // A linked work tree of a listed repository is that repository.
    let located = registry::claims_of_index(search)
        .ok()
        .and_then(|claims| registry::locate(&claims, cwd, &config.vault_path));
    let Some(owner) = owner_of(search, cwd, root.as_deref())
        .or_else(|| located.as_ref().map(|l| l.claim.owner.clone()))
    else {
        return String::new();
    };
    let settings = Settings::from_config(config);
    match context::answer(&view, &settings, Some(&owner), session, session::now()) {
        Ok(Context::Owner(ctx)) => {
            let mut text = render(&ctx);
            if let Some(note) = located
                .as_ref()
                .and_then(|l| unrecorded_note(config, &view, l))
            {
                text.push('\n');
                text.push_str(&note);
                text.push('\n');
            }
            emit(&text, format)
        }
        _ => String::new(),
    }
}
