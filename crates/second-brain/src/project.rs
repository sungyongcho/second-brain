//! `second-brain project {list, add, archive, delete}`: project owners under `Projects/`.
//!
//! Every change goes through a Core write turn (`add`, `archive`, `delete`) or a proposal
//! (`delete --purge`), so the document judge, the Plan Gate and local governance apply exactly as
//! they do to an agent's write.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use sb_core::context::{self, Context, OwnerSummary};
use sb_core::documents::FileKind;
use sb_core::proposals;
use sb_core::scaffold::OWNER_RULES_TEMPLATE;
use sb_core::session;
use sb_core::turn::{Change, Core, TurnContext, WriteRequest};
use sb_core::vault::{ReadError, UNCLEAN_HIDDEN_ENTRY, Vault, revision};
use serde_json::{Value as Json, json};

use crate::tools::{Ctx, Failure, Output};

/// The longest project slug.
pub const MAX_SLUG: usize = 64;

/// A hub `status` a new project may start with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum NewStatus {
    Active,
    Planned,
}

/// A hub `status` that ends a project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum EndStatus {
    Completed,
    Cancelled,
}

impl EndStatus {
    fn as_str(self) -> &'static str {
        match self {
            EndStatus::Completed => "completed",
            EndStatus::Cancelled => "cancelled",
        }
    }
}

fn refused(code: &str, detail: impl Into<String>, next_step: &str, extra: Json) -> Output {
    let mut out = json!({
        "status": "refused",
        "code": code,
        "detail": detail.into(),
        "next_step": next_step,
    });
    if let (Json::Object(map), Json::Object(more)) = (&mut out, extra) {
        map.extend(more);
    }
    Output::Refused(out)
}

/// A slug: lowercase ASCII letters, digits and inner hyphens, at most [`MAX_SLUG`] characters.
pub fn check_slug(slug: &str) -> Result<(), String> {
    let ok = !slug.is_empty()
        && slug.len() <= MAX_SLUG
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !slug.starts_with('-')
        && !slug.ends_with('-')
        && !slug.contains("--");
    if ok {
        Ok(())
    } else {
        Err(format!(
            "{slug:?} is no project slug: use 1 to {MAX_SLUG} lowercase letters, digits and \
             single inner hyphens"
        ))
    }
}

/// The default title of a slug: its words capitalized.
pub fn title_of(slug: &str) -> String {
    slug.split('-')
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_ascii_uppercase().to_string() + c.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn yaml_quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// The hub of a new project.
pub fn hub_text(slug: &str, title: &str, status: &str, repos: &[String]) -> String {
    let mut fm = format!("---\nstatus: {status}\n");
    if !repos.is_empty() {
        fm.push_str("repositories:\n");
        for repo in repos {
            let _ = writeln!(fm, "  - local: {}", yaml_quoted(repo));
        }
    }
    fm.push_str("---\n");
    format!(
        "{fm}# {title}\n\nHub of the {title} project.\n\n## Work\n\n\
         - [[Projects/{slug}/TODO|Open plans in order]]\n\
         - [[Projects/{slug}/RULES|Project rules]]\n"
    )
}

/// The `TODO.md` of a new project.
pub fn todo_text(title: &str) -> String {
    format!(
        "---\norder: []\n---\n# {title} TODO\n\nUnfinished {title} plans in dependency order.\n"
    )
}

fn request_id(action: &str, slug: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("project-{action}-{slug}-{nanos:x}")
}

fn owners(ctx: &Ctx) -> Result<Vec<OwnerSummary>, Failure> {
    let found = context::context_with(
        &ctx.options()?,
        &ctx.settings(),
        None,
        ctx.session.as_deref(),
        false,
        session::now(),
    )?;
    match found {
        Context::Overview(o) => Ok(o.owners),
        Context::Owner(_) => Ok(Vec::new()),
    }
}

fn write_outcome(core: &Core, request: &WriteRequest, ctx: TurnContext) -> Result<Output, Failure> {
    let outcome = core.write(request, &ctx)?;
    Ok(if outcome.committed().is_some() {
        Output::Done(outcome.to_json())
    } else {
        Output::Refused(outcome.to_json())
    })
}

/// `project list`: every project owner.
pub fn list(ctx: &Ctx) -> Result<Vec<Json>, Failure> {
    Ok(owners(ctx)?
        .into_iter()
        .filter_map(|o| {
            let slug = o.owner.strip_prefix("Projects/")?.to_owned();
            Some(json!({
                "slug": slug,
                "owner": o.owner,
                "hub": o.hub,
                "status": o.status,
                "repositories": o.repositories,
                "running_slices": o.running_slices,
                "notes": o.notes,
            }))
        })
        .collect())
}

/// The table `project list` prints.
pub fn list_text(rows: &[Json]) -> String {
    if rows.is_empty() {
        return "No project yet; add one with `second-brain project add <slug>`.\n".to_owned();
    }
    let cell = |v: &Json| match v {
        Json::String(s) => s.clone(),
        Json::Null => "-".to_owned(),
        Json::Array(a) if a.is_empty() => "-".to_owned(),
        Json::Array(a) => a
            .iter()
            .filter_map(|x| x.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        other => other.to_string(),
    };
    let header = ["SLUG", "STATUS", "RUNNING", "NOTES", "REPOSITORIES"];
    let table: Vec<[String; 5]> = rows
        .iter()
        .map(|r| {
            [
                cell(&r["slug"]),
                cell(&r["status"]),
                cell(&r["running_slices"]),
                cell(&r["notes"]),
                cell(&r["repositories"]),
            ]
        })
        .collect();
    let width = |i: usize| {
        table
            .iter()
            .map(|r| r[i].chars().count())
            .chain([header[i].len()])
            .max()
            .unwrap_or(0)
    };
    let widths: Vec<usize> = (0..4).map(width).collect();
    let mut out = String::new();
    let line = |out: &mut String, cells: [&str; 5]| {
        let _ = writeln!(
            out,
            "{:<w0$}  {:<w1$}  {:>w2$}  {:>w3$}  {}",
            cells[0],
            cells[1],
            cells[2],
            cells[3],
            cells[4],
            w0 = widths[0],
            w1 = widths[1],
            w2 = widths[2],
            w3 = widths[3],
        );
    };
    line(&mut out, header);
    for r in &table {
        line(&mut out, [&r[0], &r[1], &r[2], &r[3], &r[4]]);
    }
    out
}

/// The canonical absolute Git root a `--repo` names.
fn repository(path: &Path) -> Result<String, String> {
    if !path.is_absolute() {
        return Err(format!("{} is not an absolute path", path.display()));
    }
    let canonical = fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if fs::symlink_metadata(canonical.join(".git")).is_err() {
        return Err(format!(
            "{} is not the root of a Git work tree (it has no .git)",
            canonical.display()
        ));
    }
    let text = canonical.to_string_lossy().into_owned();
    if text.contains(['\n', '\r', '\0']) {
        return Err(format!(
            "{} contains a control character",
            canonical.display()
        ));
    }
    Ok(text)
}

/// `project add <slug> [--title ...] [--status active|planned] [--repo <abs-path> ...]`.
pub fn add(
    ctx: &Ctx,
    slug: &str,
    title: Option<&str>,
    status: NewStatus,
    repos: &[std::path::PathBuf],
) -> Result<Output, Failure> {
    if let Err(detail) = check_slug(slug) {
        return Err(Failure::new("invalid_request", detail));
    }
    let title = title
        .map(str::trim)
        .map(str::to_owned)
        .unwrap_or_else(|| title_of(slug));
    if title.is_empty() || title.chars().any(char::is_control) || title.chars().count() > 120 {
        return Err(Failure::new(
            "invalid_request",
            "--title must be one line of 1 to 120 characters",
        ));
    }
    let mut roots = Vec::new();
    for repo in repos {
        let root = repository(repo).map_err(|d| Failure::new("invalid_request", d))?;
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    let owner = format!("Projects/{slug}");
    let known = owners(ctx)?;
    if known.iter().any(|o| o.owner == owner) {
        return Ok(refused(
            "project_exists",
            format!("{owner} already has a hub"),
            "Choose another slug, or edit the existing hub with write.",
            json!({}),
        ));
    }
    let held: Vec<Json> = roots
        .iter()
        .filter_map(|root| {
            known
                .iter()
                .find(|o| {
                    o.repositories
                        .iter()
                        .any(|r| r.trim_end_matches('/') == root)
                })
                .map(|o| json!({"repository": root, "owner": o.owner}))
        })
        .collect();
    if !held.is_empty() {
        return Ok(refused(
            "repository_held",
            "a repository is already listed by another hub; each Git root has one owner",
            "Drop the --repo the other owner lists, or remove it from that hub first.",
            json!({"held": held}),
        ));
    }
    let core = Core::open(ctx.options()?)?;
    let status = match status {
        NewStatus::Active => "active",
        NewStatus::Planned => "planned",
    };
    let rules = format!("{owner}/RULES.md");
    let request = WriteRequest {
        request_id: request_id("add", slug),
        reason: format!("Add the project {slug}"),
        observed: None,
        sources: Vec::new(),
        changes: vec![
            Change::Put {
                path: format!("{owner}/{slug}.md"),
                revision: None,
                text: hub_text(slug, &title, status, &roots),
            },
            Change::Put {
                path: rules.clone(),
                revision: None,
                text: OWNER_RULES_TEMPLATE.to_owned(),
            },
            Change::Put {
                path: format!("{owner}/TODO.md"),
                revision: None,
                text: todo_text(&title),
            },
        ],
    };
    let mut turn = ctx.turn_context();
    turn.scaffold = BTreeSet::from([rules]);
    // A registration names the repositories it lists: it acknowledges each as it stands.
    turn.named = roots.iter().map(std::path::PathBuf::from).collect();
    write_outcome(&core, &request, turn)
}

/// The hub text with `status` set, keeping every other byte. The frontmatter is found and parsed
/// the way Core reads it (a `---` fence with trailing blanks, LF or CRLF lines, any YAML layout of
/// the value); a hub without one gets a new block in its own line ending. `None` when the result
/// would not read back as the same frontmatter with only `status` changed.
pub fn with_status(text: &str, status: &str) -> Option<String> {
    use sb_core::documents::text::{Split, split};
    use sb_core::documents::yaml::{self, NodeKind};
    let eol = match text.find('\n') {
        Some(at) if text[..at].ends_with('\r') => "\r\n",
        _ => "\n",
    };
    let (ys, ye) = match split(text) {
        Split::NoFrontmatter => {
            return Some(format!("---{eol}status: {status}{eol}---{eol}{text}"));
        }
        Split::Unclosed { .. } => return None,
        Split::Closed { yaml, .. } => yaml,
    };
    let front = &text[ys..ye];
    let byte = |chars: usize| {
        front
            .char_indices()
            .nth(chars)
            .map_or(front.len(), |(b, _)| b)
    };
    let edited = match yaml::compose(front, 2).ok()? {
        None => format!("status: {status}{eol}{front}"),
        Some(root) => {
            let NodeKind::Map(entries) = &root.kind else {
                return None;
            };
            match entries.iter().find(
                |(k, _)| matches!(&k.kind, NodeKind::Scalar { value, .. } if value == "status"),
            ) {
                // From the colon after the key to the end of the value, whatever its layout.
                Some((key, value)) => {
                    let colon = byte(key.end) + front[byte(key.end)..].find(':')?;
                    let end = match &value.kind {
                        // The parser's span of a quoted scalar can run to the end of its line;
                        // the closing quote ends it.
                        NodeKind::Scalar { style, .. } => {
                            quoted_end(front, byte(value.start), *style).unwrap_or(byte(value.end))
                        }
                        _ => byte(value.end),
                    };
                    // A block scalar's span takes the line breaks after it; they stay.
                    let end = end.max(colon + 1);
                    let end = colon + 1 + front[colon + 1..end].trim_end().len();
                    format!("{}: {status}{}", &front[..colon], &front[end..])
                }
                None => format!("status: {status}{eol}{front}"),
            }
        }
    };
    // Only `status` may differ when both read back.
    let read = |y: &str| -> Option<Vec<(String, yaml::Value)>> {
        match yaml::load(y, 2).ok()?.1 {
            yaml::Value::Map(entries) => Some(entries),
            yaml::Value::Null => Some(Vec::new()),
            _ => None,
        }
    };
    let without = |mut entries: Vec<(String, yaml::Value)>| {
        entries.retain(|(k, _)| k != "status");
        entries
    };
    // The whole edited document must still open and close its frontmatter as before.
    let result = format!("{}{edited}{}", &text[..ys], &text[ye..]);
    let Split::Closed { yaml: (rs, re), .. } = split(&result) else {
        return None;
    };
    if result[re..] != text[ye..] {
        return None;
    }
    let after = read(&result[rs..re])?;
    let set = after
        .iter()
        .find(|(k, _)| k == "status")
        .and_then(|(_, v)| v.as_str());
    if set != Some(status) || without(after) != without(read(front)?) {
        return None;
    }
    Some(result)
}

/// The byte after the closing quote of a quoted scalar that opens at `start`.
fn quoted_end(text: &str, start: usize, style: sb_core::documents::yaml::Style) -> Option<usize> {
    use sb_core::documents::yaml::Style;
    let quote = match style {
        Style::SingleQuoted => b'\'',
        Style::DoubleQuoted => b'"',
        _ => return None,
    };
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&quote) {
        return None;
    }
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if quote == b'"' => i += 2,
            b'\'' if quote == b'\'' && bytes.get(i + 1) == Some(&b'\'') => i += 2,
            b if b == quote => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

struct Hub {
    path: String,
    text: String,
    revision: String,
}

fn read_hub(ctx: &Ctx, slug: &str) -> Result<Result<Hub, Output>, Failure> {
    check_slug(slug).map_err(|d| Failure::new("invalid_request", d))?;
    let path = format!("Projects/{slug}/{slug}.md");
    // The Vault reader refuses symlinks, mount crossings, hard links, oversized files and other
    // spellings of the path, as the purge walk does.
    let vault =
        Vault::open(&ctx.config.vault_path).map_err(|e| Failure::new("io", e.to_string()))?;
    let bytes = match vault.read(&path) {
        Ok(b) => b.data,
        Err(ReadError::Absent) => {
            return Ok(Err(refused(
                "unknown_owner",
                format!("Projects/{slug} has no hub"),
                "Run `second-brain project list` for the project slugs.",
                json!({}),
            )));
        }
        Err(ReadError::Unreadable(detail)) => {
            return Ok(Err(refused(
                "unreadable",
                detail,
                "Replace the hub with a regular Markdown file, then run the command again.",
                json!({"paths": [path]}),
            )));
        }
        Err(ReadError::Changed(detail)) => {
            return Ok(Err(refused(
                "stale",
                detail,
                "Run the command again.",
                json!({"paths": [path]}),
            )));
        }
    };
    let text = String::from_utf8(bytes.clone())
        .map_err(|_| Failure::new("unreadable", format!("{path} is not UTF-8")))?;
    Ok(Ok(Hub {
        path,
        revision: revision(&bytes),
        text,
    }))
}

fn set_status(
    ctx: &Ctx,
    core: &Core,
    hub: &Hub,
    status: &str,
    action: &str,
    slug: &str,
) -> Result<Output, Failure> {
    let Some(text) = with_status(&hub.text, status) else {
        return Ok(refused(
            "unrewritable",
            format!(
                "{} has no frontmatter block this command can edit",
                hub.path
            ),
            "Set `status` in the hub's frontmatter with write.",
            json!({}),
        ));
    };
    let request = WriteRequest {
        request_id: request_id(action, slug),
        reason: format!("Set the status of the project {slug} to {status}"),
        observed: None,
        sources: Vec::new(),
        changes: vec![Change::Put {
            path: hub.path.clone(),
            revision: Some(hub.revision.clone()),
            text,
        }],
    };
    write_outcome(core, &request, ctx.turn_context())
}

/// `project archive <slug> [--status completed|cancelled]`.
pub fn archive(ctx: &Ctx, slug: &str, status: EndStatus) -> Result<Output, Failure> {
    let hub = match read_hub(ctx, slug)? {
        Ok(h) => h,
        Err(out) => return Ok(out),
    };
    let core = Core::open(ctx.options()?)?;
    set_status(ctx, &core, &hub, status.as_str(), "archive", slug)
}

/// Links from documents outside the project to documents inside it, from the index.
fn inbound_links(ctx: &Ctx, owner: &str) -> Result<Vec<Json>, Failure> {
    let view = sb_core::view::open_live(&ctx.options()?)?;
    let search = view.search()?;
    let mut stmt = search
        .prepare(
            // Vault paths are case-exact: never `LIKE`, which folds ASCII case.
            "SELECT source, line, target_path FROM edges \
             WHERE target_path = ?1 OR substr(target_path, 1, length(?2)) = ?2 \
             ORDER BY source, line",
        )
        .map_err(|e| Failure::new("storage", e))?;
    let prefix = format!("{owner}/");
    let rows = stmt
        .query_map([owner, prefix.as_str()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(|e| Failure::new("storage", e))?;
    let mut out = Vec::new();
    for row in rows {
        let (source, line, target) = row.map_err(|e| Failure::new("storage", e))?;
        if sb_core::view::within(&source, owner) {
            continue;
        }
        out.push(json!({"source": source, "line": line, "target": target}));
    }
    Ok(out)
}

enum ProjectWalk {
    Files(Vec<(String, String)>),
    Refused(Output),
}

/// Every Vault-admissible file under the project folder, as `(Vault path, revision)`, sorted.
/// Uses `Vault::walk` and `Vault::read` so administrative dotfiles (`.DS_Store`, `.gitignore`,
/// `.gitkeep`) are ignored while symlinks, unreadable entries and unexpected hidden files produce
/// direct refusals instead of a misleading `stale`.
fn project_files(ctx: &Ctx, owner: &str) -> Result<ProjectWalk, Failure> {
    let vault =
        Vault::open(&ctx.config.vault_path).map_err(|e| Failure::new("io", e.to_string()))?;
    let survey = vault
        .walk()
        .map_err(|e| Failure::new("io", e.to_string()))?;
    let prefix = format!("{owner}/");
    let under = |p: &str| p == owner || p.starts_with(&prefix);

    let skipped: Vec<(String, sb_core::vault::Skipped)> = survey
        .skipped
        .into_iter()
        .filter(|(p, _)| under(p))
        .collect();
    if !skipped.is_empty() {
        let details: Vec<String> = skipped.iter().map(|(p, why)| why.detail(p)).collect();
        let paths: Vec<String> = skipped.into_iter().map(|(p, _)| p).collect();
        return Ok(ProjectWalk::Refused(refused(
            "unreadable",
            details.join("; "),
            "Remove or replace the listed non-regular or unreadable entries, then run the purge again.",
            json!({"paths": paths}),
        )));
    }

    let hidden: Vec<String> = survey
        .hidden
        .into_iter()
        .filter(|p| under(p) && !survey.temps.contains(p))
        .collect();
    if !hidden.is_empty() {
        return Ok(ProjectWalk::Refused(refused(
            UNCLEAN_HIDDEN_ENTRY,
            format!(
                "{owner} holds unexpected hidden entries that Core never deletes: {}",
                hidden.join(", ")
            ),
            "Remove the listed hidden entries manually, then run the purge again.",
            json!({"paths": hidden}),
        )));
    }

    let mut out = Vec::new();
    for path in survey.files.keys().filter(|p| p.starts_with(&prefix)) {
        match vault.read(path) {
            Ok(bytes) => out.push((path.clone(), revision(&bytes.data))),
            Err(ReadError::Unreadable(detail)) => {
                return Ok(ProjectWalk::Refused(refused(
                    "unreadable",
                    detail,
                    "Fix or remove the unreadable file, then run the purge again.",
                    json!({"paths": [path]}),
                )));
            }
            Err(ReadError::Absent | ReadError::Changed(_)) => {
                return Ok(ProjectWalk::Refused(refused(
                    "stale",
                    format!("{path} changed while the purge was composed"),
                    "Run the purge again.",
                    json!({"paths": [path]}),
                )));
            }
        }
    }
    out.sort();
    Ok(ProjectWalk::Files(out))
}

/// `project delete <slug> [--purge]`.
pub fn delete(ctx: &Ctx, slug: &str, purge: bool) -> Result<Output, Failure> {
    let hub = match read_hub(ctx, slug)? {
        Ok(h) => h,
        Err(out) => return Ok(out),
    };
    let owner = format!("Projects/{slug}");
    let core = Core::open(ctx.options()?)?;
    if !purge {
        let out = set_status(ctx, &core, &hub, "cancelled", "cancel", slug)?;
        let Output::Done(mut receipt) = out else {
            return Ok(out);
        };
        let inbound = inbound_links(ctx, &owner)?;
        receipt["project_status"] = json!("cancelled");
        receipt["inbound_links"] = json!(inbound);
        receipt["next_step"] = json!(format!(
            "The project is cancelled and kept. To remove its files, retarget the inbound links \
             listed here and run `second-brain project delete {slug} --purge`."
        ));
        return Ok(Output::Done(receipt));
    }
    let finished: Vec<String> = {
        let view = sb_core::view::open_live(&ctx.options()?)?;
        let search = view.search()?;
        let mut stmt = search
            .prepare(
                "SELECT path, frontmatter_json FROM notes WHERE role = 'slice' AND scope = ?1 \
                 ORDER BY path",
            )
            .map_err(|e| Failure::new("storage", e))?;
        let rows = stmt
            .query_map([&owner], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| Failure::new("storage", e))?;
        rows.flatten()
            .filter(|(_, fm)| {
                let fm: Json = serde_json::from_str(fm).unwrap_or_default();
                matches!(fm["state"].as_str(), Some("completed" | "cancelled"))
            })
            .map(|(p, _)| p)
            .collect()
    };
    if !finished.is_empty() {
        return Ok(refused(
            "finished_slices",
            format!(
                "{owner} has finished slices, which are immutable history and cannot be deleted"
            ),
            "Keep the project cancelled with `project delete <slug>` (without --purge).",
            json!({"paths": finished}),
        ));
    }
    let inbound = inbound_links(ctx, &owner)?;
    if !inbound.is_empty() {
        return Ok(refused(
            "inbound_links",
            format!("documents outside {owner} still link into it"),
            "Retarget or remove the listed links with write, then purge again.",
            json!({"inbound_links": inbound}),
        ));
    }
    let files = match project_files(ctx, &owner)? {
        ProjectWalk::Files(files) => files,
        ProjectWalk::Refused(out) => return Ok(out),
    };
    // Core writes and deletes Markdown documents only; an attachment is the person's to remove.
    let attachments: Vec<&str> = files
        .iter()
        .map(|(p, _)| p.as_str())
        .filter(|p| !sb_core::documents::place(p).is_ok_and(|pl| pl.kind == FileKind::Document))
        .collect();
    if !attachments.is_empty() {
        return Ok(refused(
            "non_document_files",
            format!(
                "{owner} holds files that are not Markdown documents, which Core never deletes"
            ),
            "Remove or move the listed files with Git (`git rm`) and commit, then run the purge \
             again.",
            json!({"paths": attachments}),
        ));
    }
    if files.len() > sb_core::turn::request::MAX_CHANGES {
        return Ok(refused(
            "too_many_changes",
            format!(
                "{owner} holds {} files, more than one proposal carries ({})",
                files.len(),
                sb_core::turn::request::MAX_CHANGES
            ),
            "Delete part of the project's notes through proposals first.",
            json!({}),
        ));
    }
    let request = WriteRequest {
        request_id: request_id("purge", slug),
        reason: format!("Delete the project {slug} and every file under {owner}"),
        observed: None,
        sources: Vec::new(),
        changes: files
            .into_iter()
            .map(|(path, revision)| Change::Delete {
                path,
                revision,
                successor: None,
            })
            .collect(),
    };
    let who = session::current(ctx.session.as_deref());
    let outcome = proposals::propose_purge(&core, &request, &who, &owner)?;
    Ok(crate::tools::proposal_output(&ctx.config, outcome))
}

#[cfg(test)]
mod tests {
    use super::with_status;

    #[test]
    fn status_is_set_in_every_admitted_hub_layout() {
        let cases = [
            (
                "---\nstatus: active\nrepositories: []\n---\n# Hub\n",
                "---\nstatus: completed\nrepositories: []\n---\n# Hub\n",
            ),
            (
                "---\r\nstatus: active\r\n---\r\n# Hub\r\n",
                "---\r\nstatus: completed\r\n---\r\n# Hub\r\n",
            ),
            (
                "# Hub\n\nBody.\n",
                "---\nstatus: completed\n---\n# Hub\n\nBody.\n",
            ),
            ("# Hub\r\n", "---\r\nstatus: completed\r\n---\r\n# Hub\r\n"),
            (
                "--- \nstatus: active\n---\t\n# Hub\n",
                "--- \nstatus: completed\n---\t\n# Hub\n",
            ),
            (
                "---\nstatus:\n  active\nname: x\n---\n# Hub\n",
                "---\nstatus: completed\nname: x\n---\n# Hub\n",
            ),
            (
                "---\nstatus: 'active' # set by hand\n---\n# Hub\n",
                "---\nstatus: completed # set by hand\n---\n# Hub\n",
            ),
            (
                "---\nname: x\n---\n# Hub\n",
                "---\nstatus: completed\nname: x\n---\n# Hub\n",
            ),
            ("---\n---\n# Hub\n", "---\nstatus: completed\n---\n# Hub\n"),
            (
                "---\nstatus: >-\n  active\n---\n# Hub\n",
                "---\nstatus: completed\n---\n# Hub\n",
            ),
            (
                "---\nstatus: |\n  active\n\nname: x\n---\n# Hub\n",
                "---\nstatus: completed\n\nname: x\n---\n# Hub\n",
            ),
            (
                "---\r\nstatus: |+\r\n  active\r\n---\r\n# Hub\r\n",
                "---\r\nstatus: completed\r\n---\r\n# Hub\r\n",
            ),
        ];
        for (before, after) in cases {
            assert_eq!(
                with_status(before, "completed").as_deref(),
                Some(after),
                "{before:?}"
            );
        }
        // A null status reads back as the new status with every other key kept.
        let null = with_status("---\nstatus:\nname: x\n---\n# Hub\n", "completed").unwrap();
        assert!(null.contains("status: completed"), "{null:?}");
        assert!(null.contains("name: x"), "{null:?}");
        // An unclosed block or a flow mapping is left to write.
        assert_eq!(
            with_status("---\nstatus: active\n# Hub\n", "completed"),
            None
        );
    }
}
