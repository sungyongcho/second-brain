//! Structural organization candidates from one read snapshot of the lexical index.

mod groups;
mod split;

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, Params, Row};
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

use crate::config::Config;
use crate::documents::{Role, fold_name, place, size::whole_reason};
use crate::turn::CoreOptions;
use crate::view::{self, QueryError, Settings};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrganizeOptions {
    /// Editable documents over this size receive a split review.
    pub soft_doc_chars: usize,
    /// Include documents at 80% of the limit with at least two separable topics.
    pub include_near_limit: bool,
    /// Minimum sibling count for a subfolder suggestion, clamped to at least three.
    pub min_folder_notes: usize,
    /// Largest note eligible for consolidation.
    pub fragment_max_chars: usize,
}

impl OrganizeOptions {
    pub fn from_settings(settings: &Settings) -> Self {
        Self::from_soft_limit(settings.soft_doc_chars)
    }

    pub fn from_soft_limit(soft_doc_chars: usize) -> Self {
        Self {
            soft_doc_chars,
            include_near_limit: false,
            min_folder_notes: 6,
            fragment_max_chars: 600,
        }
    }

    fn eligible_size(self, chars: usize) -> bool {
        chars > self.soft_doc_chars
            || (self.include_near_limit && chars >= self.soft_doc_chars - self.soft_doc_chars / 5)
    }
}

/// One occurrence, including repeated links on the same line.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AnchorCaller {
    pub source: String,
    pub line: usize,
    pub ordinal: usize,
    pub anchor: String,
    pub place: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionProfile {
    pub heading: String,
    pub anchor: String,
    pub start_line: usize,
    pub end_line: usize,
    pub chars: usize,
    pub outbound_links: Vec<String>,
    pub internal_targets: Vec<String>,
    pub inbound_anchors: Vec<AnchorCaller>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitStrategy {
    ExtractTopics,
    RuleParts,
    DelegateDetail,
    ReviewWhole,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitGroup {
    pub label: String,
    pub suggested_path: String,
    pub headings: Vec<String>,
    pub chars: usize,
    pub outbound_links: Vec<String>,
    pub inbound_anchor_callers: Vec<AnchorCaller>,
    pub binding_reasons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitPlan {
    pub path: String,
    pub chars: usize,
    pub strategy: SplitStrategy,
    pub preamble_chars: usize,
    pub sections: Vec<SectionProfile>,
    pub keep_in_parent: Vec<String>,
    pub proposed_groups: Vec<SplitGroup>,
    pub remaining_parent_chars: usize,
    pub summary_hint: String,
}

impl SplitPlan {
    /// Advisory text for a plan that can extract content.
    pub fn extraction_hint(&self) -> Option<&str> {
        (self.strategy != SplitStrategy::ReviewWhole).then_some(&self.summary_hint)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupKind {
    ConsolidateFragments,
    SubfolderCluster,
}

/// Evidence for a pair, in half-point increments (six half-points for a direct link).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectingEdge {
    pub source: String,
    pub target: String,
    pub weight_half_points: usize,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupSuggestion {
    pub kind: GroupKind,
    pub folder: String,
    pub suggested_label: String,
    pub suggested_folder: Option<String>,
    pub successor: Option<String>,
    pub members: Vec<String>,
    pub connecting_edges: Vec<ConnectingEdge>,
    pub total_chars: usize,
    pub rationale: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrganizeReport {
    pub owner: Option<String>,
    pub split_plans: Vec<SplitPlan>,
    pub group_suggestions: Vec<GroupSuggestion>,
}

struct Note {
    id: i64,
    path: String,
    folder: String,
    scope: String,
    stem: String,
    role: Role,
    chars: usize,
    finished: bool,
    kept_whole: Option<String>,
}

const NOTE_COLUMNS: &str = "id, path, folder, scope, stem, role, char_count, standing = 'finished',
    CASE WHEN json_type(frontmatter_json, '$.kept_whole') = 'text'
         THEN (SELECT text FROM chunks WHERE note_id = notes.id AND ord = 0) END";

impl Note {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        let role: String = row.get(5)?;
        let role = Role::ALL
            .into_iter()
            .find(|r| r.as_str() == role)
            .ok_or_else(|| {
                rusqlite::Error::FromSqlConversionFailure(
                    5,
                    rusqlite::types::Type::Text,
                    "unknown indexed document role".into(),
                )
            })?;
        Ok(Self {
            id: row.get(0)?,
            path: row.get(1)?,
            folder: row.get(2)?,
            scope: row.get(3)?,
            stem: row.get(4)?,
            role,
            chars: row.get::<_, i64>(6)? as usize,
            finished: row.get(7)?,
            kept_whole: crate::index::read_header(row, 8)?
                .and_then(|h| h.get("kept_whole")?.as_str().map(str::to_owned)),
        })
    }

    fn editable(&self) -> bool {
        whole_reason(
            self.role,
            &self.path,
            self.finished,
            self.kept_whole.as_deref(),
        )
        .is_none()
    }

    fn groupable(&self) -> bool {
        self.role == Role::Note
            && !self.finished
            && self.editable()
            && !self.path.starts_with("Accounts/")
            && !self
                .folder
                .split('/')
                .any(|p| matches!(p, "rules" | "plans" | "logs"))
    }
}

fn rows<T>(
    db: &Connection,
    sql: &str,
    params: impl Params,
    read: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<Vec<T>> {
    db.prepare(sql)?.query_map(params, read)?.collect()
}

fn snapshot(db: &Connection) -> rusqlite::Result<Option<rusqlite::Transaction<'_>>> {
    db.is_autocommit()
        .then(|| db.unchecked_transaction())
        .transpose()
}

fn slug(label: &str) -> String {
    let mut result = String::new();
    let mut separator = false;
    for c in label.nfc().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() {
            if separator && !result.is_empty() {
                result.push('-');
            }
            result.push(c);
            separator = false;
        } else {
            separator = true;
        }
    }
    if result.is_empty() {
        "topic".into()
    } else {
        result.nfc().collect()
    }
}

enum DirSpelling {
    Unique(String),
    Conflicting,
}

#[derive(Default)]
struct Names {
    files: BTreeSet<String>,
    dirs: BTreeMap<String, DirSpelling>,
    missing_directory_inventory: bool,
}

impl Names {
    fn load(db: &Connection) -> rusqlite::Result<Self> {
        let mut names = Self::default();
        for path in rows(db, "SELECT path FROM notes ORDER BY path", [], |r| {
            r.get::<_, String>(0)
        })? {
            names.record_file(&path);
        }
        let survey: serde_json::Value = crate::index::meta(db, "survey_json")?
            .map(|raw| serde_json::from_str(&raw))
            .transpose()
            .map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, e.into())
            })?
            .unwrap_or_default();
        names.missing_directory_inventory =
            !survey["directories"].is_array() || !crate::index::projection_current(db)?;
        for key in [
            "rejected",
            "unindexed",
            "skipped",
            "others",
            "outside",
            "hidden",
        ] {
            for path in crate::index::survey_keys(&survey[key]) {
                names.record_file(&path);
            }
        }
        for dir in crate::index::survey_keys(&survey["directories"]) {
            names.record_dir(&dir);
        }
        Ok(names)
    }

    fn record_file(&mut self, path: &str) {
        self.record_dirs(path);
        self.files.insert(fold_name(path));
    }

    fn record_dir(&mut self, dir: &str) {
        self.dirs
            .entry(fold_name(dir))
            .and_modify(|spelling| {
                if matches!(spelling, DirSpelling::Unique(existing) if existing != dir) {
                    *spelling = DirSpelling::Conflicting;
                }
            })
            .or_insert_with(|| DirSpelling::Unique(dir.to_owned()));
    }

    fn record_dirs(&mut self, path: &str) {
        for (i, _) in path.match_indices('/') {
            self.record_dir(&path[..i]);
        }
    }

    fn available(&self, path: &str) -> bool {
        let key = fold_name(path);
        !self.files.contains(&key) && !self.dirs.contains_key(&key)
    }

    fn usable_parents(&self, path: &str) -> bool {
        !self.missing_directory_inventory
            && path.match_indices('/').all(|(i, _)| {
                let dir = &path[..i];
                let key = fold_name(dir);
                !self.files.contains(&key)
                    && self.dirs.get(&key).is_none_or(
                        |s| matches!(s, DirSpelling::Unique(spelling) if spelling == dir),
                    )
            })
    }

    fn file(
        &self,
        dir: &str,
        label: &str,
        role: Role,
        scope: Option<&str>,
        reserved: &mut BTreeSet<String>,
    ) -> Option<String> {
        let slug = slug(label);
        for n in 1.. {
            let path = format!("{dir}/{}", numbered(&slug, n, ".md"));
            if !self.usable_parents(&path) {
                return None;
            }
            let placed = place(&path).ok()?;
            let folded = fold_name(&path);
            if !self.available(&path) || reserved.contains(&folded) {
                continue;
            }
            if placed.role != Some(role) {
                // A reserved basename may become an ordinary note with a suffix. A
                // reserved directory has the same role for every possible basename.
                if n == 1 {
                    continue;
                }
                return None;
            }
            if scope.is_some_and(|s| placed.scope() != s) {
                return None;
            }
            reserved.insert(folded);
            return Some(path);
        }
        unreachable!()
    }
}

fn numbered(base: &str, n: usize, extension: &str) -> String {
    const MAX_COMPONENT_BYTES: usize = 180;
    let suffix = if n == 1 {
        String::new()
    } else {
        format!("-{n}")
    };
    let mut end = base
        .len()
        .min(MAX_COMPONENT_BYTES - suffix.len() - extension.len());
    while !base.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}{extension}", &base[..end])
}

fn sorted<T: Ord>(mut items: Vec<T>) -> Vec<T> {
    items.sort();
    items.dedup();
    items
}

struct Components {
    parent: Vec<usize>,
    size: Vec<usize>,
}

impl Components {
    fn new(n: usize) -> Self {
        Self {
            parent: (0..n).collect(),
            size: vec![1; n],
        }
    }

    fn root(&mut self, mut i: usize) -> usize {
        while self.parent[i] != i {
            self.parent[i] = self.parent[self.parent[i]];
            i = self.parent[i];
        }
        i
    }

    /// Join by size and return the surviving and absorbed roots.
    fn bind(&mut self, a: usize, b: usize) -> Option<(usize, usize)> {
        let (mut a, mut b) = (self.root(a), self.root(b));
        if a == b {
            return None;
        }
        if self.size[a] < self.size[b] {
            std::mem::swap(&mut a, &mut b);
        }
        self.parent[b] = a;
        self.size[a] += self.size[b];
        Some((a, b))
    }

    fn groups(&mut self, members: impl Iterator<Item = usize>) -> Vec<Vec<usize>> {
        let mut groups = BTreeMap::<_, Vec<_>>::new();
        for i in members {
            groups.entry(self.root(i)).or_default().push(i);
        }
        let mut groups: Vec<_> = groups.into_values().collect();
        groups.sort_by_key(|ids| ids[0]);
        groups
    }
}

/// Destination reservations shared by size advisories in the same report.
#[derive(Default)]
pub(crate) struct ReservedSplitPaths(Option<Names>);

impl ReservedSplitPaths {
    pub(crate) fn analyze_split(
        &mut self,
        search: &Connection,
        path: &str,
        opts: OrganizeOptions,
        expected_revision: Option<&str>,
    ) -> Result<Option<SplitPlan>, QueryError> {
        let _snapshot = snapshot(search)?;
        let note = search
            .query_row(
                &format!("SELECT {NOTE_COLUMNS} FROM notes WHERE path = ?1 AND (?2 IS NULL OR revision = ?2)"),
                rusqlite::params![path, expected_revision],
                Note::read,
            )
            .optional()?;
        match note {
            Some(note) => split::plan(search, &note, opts, &mut self.0),
            None => Ok(None),
        }
    }
}

/// Analyze one indexed document. Missing, preserved, or below-threshold paths yield no plan.
pub fn analyze_split(
    search: &Connection,
    path: &str,
    opts: OrganizeOptions,
) -> Result<Option<SplitPlan>, QueryError> {
    ReservedSplitPaths::default().analyze_split(search, path, opts, None)
}

/// Analyze editable siblings in one exact folder.
pub fn analyze_folder_groups(
    search: &Connection,
    folder: &str,
    opts: OrganizeOptions,
) -> Result<Vec<GroupSuggestion>, QueryError> {
    let _snapshot = snapshot(search)?;
    let notes = rows(
        search,
        &format!(
            "SELECT {NOTE_COLUMNS} FROM notes WHERE folder = ?1 AND role = 'note' ORDER BY path"
        ),
        [folder],
        Note::read,
    )?;
    folder_suggestions(search, &notes, opts, &mut None)
}

fn folder_suggestions(
    search: &Connection,
    notes: &[Note],
    opts: OrganizeOptions,
    names: &mut Option<Names>,
) -> Result<Vec<GroupSuggestion>, QueryError> {
    let mut folders = BTreeMap::<_, Vec<_>>::new();
    for note in notes.iter().filter(|n| n.groupable()) {
        folders
            .entry((&note.folder, &note.scope))
            .or_default()
            .push(note);
    }
    let mut suggestions = Vec::new();
    for siblings in folders.into_values().filter(|s| s.len() > 1) {
        suggestions.extend(groups::suggest(search, &siblings, opts, names)?);
    }
    suggestions.sort_by(|a, b| {
        (&a.folder, a.kind, &a.suggested_label, &a.members).cmp(&(
            &b.folder,
            b.kind,
            &b.suggested_label,
            &b.members,
        ))
    });
    Ok(suggestions)
}

fn names<'a>(cache: &'a mut Option<Names>, db: &Connection) -> rusqlite::Result<&'a mut Names> {
    if cache.is_none() {
        *cache = Some(Names::load(db)?);
    }
    Ok(cache.as_mut().expect("loaded names"))
}

/// Analyze a snapshot of the Vault or the descendants of a resolved owner.
pub fn analyze_vault(
    search: &Connection,
    opts: OrganizeOptions,
    owner: Option<&str>,
) -> Result<OrganizeReport, QueryError> {
    let _snapshot = snapshot(search)?;
    let owner = owner.map(|o| view::resolve_owner(search, o)).transpose()?;
    let (lo, hi) = view::path_bounds(owner.as_deref());
    let notes = rows(
        search,
        &format!("SELECT {NOTE_COLUMNS} FROM notes WHERE path >= ?1 AND path < ?2 ORDER BY path"),
        [&lo, &hi],
        Note::read,
    )?;
    let mut names = None;
    let mut split_plans = Vec::new();
    for note in &notes {
        if let Some(plan) = split::plan(search, note, opts, &mut names)? {
            split_plans.push(plan);
        }
    }
    let group_suggestions = folder_suggestions(search, &notes, opts, &mut names)?;
    Ok(OrganizeReport {
        owner,
        split_plans,
        group_suggestions,
    })
}

/// Open a live view, refreshing a stale index when the writer lock is available.
pub fn organize(
    config: &Config,
    owner: Option<&str>,
    include_near_limit: bool,
    min_folder_notes: Option<usize>,
) -> Result<OrganizeReport, QueryError> {
    let view = view::open_live(&CoreOptions::from_config(config)?)?;
    let mut opts = OrganizeOptions::from_settings(&Settings::from_config(config));
    opts.include_near_limit = include_near_limit;
    if let Some(n) = min_folder_notes {
        opts.min_folder_notes = n.max(3);
    }
    analyze_vault(view.search()?, opts, owner)
}

/// Read the existing index with the caller's explicit organization thresholds.
pub fn organize_read_only(
    opts: &CoreOptions,
    _settings: &Settings,
    owner: Option<&str>,
    organize_opts: OrganizeOptions,
) -> Result<OrganizeReport, QueryError> {
    let view = view::open_index_only(&opts.vault_path, &opts.state_path, opts.proc.clone())?;
    analyze_vault(view.search()?, organize_opts, owner)
}

pub fn report_digest(report: &OrganizeReport) -> String {
    crate::vault::revision(
        &serde_json::to_vec(&(&report.split_plans, &report.group_suggestions))
            .expect("organization candidates serialize"),
    )
}

fn brief(s: &str, limit: usize) -> String {
    let mut chars = s.chars().map(|c| if c.is_control() { ' ' } else { c });
    let mut text: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        text.push_str("...");
    }
    text
}

#[derive(Debug, PartialEq, Eq)]
pub struct PromptSection {
    pub text: String,
    pub complete: bool,
}

fn excerpt_id(value: &str, limit: usize) -> (String, bool) {
    if value.chars().nth(limit).is_none() {
        return (brief(value, limit), true);
    }
    let tail = value.char_indices().rev().nth(limit / 2 - 1).unwrap().0;
    (
        format!(
            "{}{}",
            brief(value, limit / 2),
            brief(&value[tail..], limit / 2)
        ),
        false,
    )
}

impl PromptSection {
    fn candidate(&mut self, path: &str, description: &str) {
        let (id, full) = excerpt_id(path, 160);
        self.complete &= full;
        self.text
            .push_str(&format!("- {id}: {}\n", brief(description, 250)));
    }

    fn evidence(&mut self, label: &str, total: usize, items: impl Iterator<Item = (String, bool)>) {
        const LIMIT: usize = 6;
        if total == 0 {
            return;
        }
        let sample = items
            .take(LIMIT)
            .map(|(id, full)| {
                self.complete &= full;
                id
            })
            .collect::<Vec<_>>()
            .join(", ");
        self.text
            .push_str(&format!("  {label} ({total}): {sample}"));
        if total > LIMIT {
            self.complete = false;
            self.text
                .push_str(&format!(" (+{} omitted)", total - LIMIT));
        }
        self.text.push('\n');
    }
}

/// A bounded excerpt for an audit prompt. Counts and omissions cover the full report.
pub fn render_prompt_section(report: &OrganizeReport) -> PromptSection {
    const LIMIT: usize = 6;
    let mut section = PromptSection {
        text: format!(
            "## Structural organization candidates\n\n{} split reviews, {} grouping suggestions.\n",
            report.split_plans.len(),
            report.group_suggestions.len()
        ),
        complete: true,
    };
    for plan in report.split_plans.iter().take(LIMIT) {
        section.candidate(&plan.path, &plan.summary_hint);
        let groups = &plan.proposed_groups;
        section.evidence(
            "Headings",
            groups.iter().map(|g| g.headings.len()).sum(),
            groups
                .iter()
                .flat_map(|g| g.headings.iter())
                .map(|h| excerpt_id(h, 100)),
        );
        section.evidence(
            "Anchor callers",
            groups.iter().map(|g| g.inbound_anchor_callers.len()).sum(),
            groups
                .iter()
                .flat_map(|g| &g.inbound_anchor_callers)
                .map(|c| {
                    let (source, full_source) = excerpt_id(&c.source, 160);
                    let (anchor, full_anchor) = excerpt_id(&c.anchor, 80);
                    (
                        format!("{source}:{} occurrence {} #{anchor}", c.line, c.ordinal + 1),
                        full_source && full_anchor,
                    )
                }),
        );
    }
    for g in report.group_suggestions.iter().take(LIMIT) {
        section.candidate(&g.folder, &g.rationale);
        section.evidence(
            "Members",
            g.members.len(),
            g.members.iter().map(|p| excerpt_id(p, 160)),
        );
    }
    let splits = report.split_plans.len().saturating_sub(LIMIT);
    let groups = report.group_suggestions.len().saturating_sub(LIMIT);
    if splits + groups > 0 {
        section.complete = false;
        section.text.push_str(&format!(
            "- {splits} further split reviews and {groups} further grouping suggestions omitted.\n"
        ));
    }
    if !section.complete {
        section
            .text
            .push_str("Read the full evidence with second-brain --json organize.\n");
    }
    section
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threshold_is_exact_even_at_integer_limits() {
        let mut opts = OrganizeOptions::from_soft_limit(101);
        assert!(!opts.eligible_size(101));
        assert!(opts.eligible_size(102));
        opts.include_near_limit = true;
        assert!(!opts.eligible_size(80));
        assert!(opts.eligible_size(81));
        opts.soft_doc_chars = usize::MAX;
        assert!(opts.eligible_size(usize::MAX));
        assert!(!opts.eligible_size(usize::MAX / 2));
    }

    #[test]
    fn names_normalize_and_respect_directory_file_and_case_collisions() {
        let mut names = Names::default();
        let mut reserved = BTreeSet::new();
        names.files.insert(fold_name("Notes/Caf\u{e9}.md"));
        names.record_dirs("Notes/Manual/Archive.md/entry.md");
        assert_eq!(
            names
                .file(
                    "Notes",
                    ".Cafe\u{301} [#^|]",
                    Role::Note,
                    None,
                    &mut reserved
                )
                .as_deref(),
            Some("Notes/caf\u{e9}-2.md")
        );
        assert_eq!(
            names
                .file("Notes", ".Cafe\u{301}", Role::Note, None, &mut reserved)
                .as_deref(),
            Some("Notes/caf\u{e9}-3.md")
        );
        assert_eq!(
            names
                .file("Notes/Manual", "Archive", Role::Note, None, &mut reserved)
                .as_deref(),
            Some("Notes/Manual/archive-2.md")
        );
        assert_eq!(
            names.file("Notes/manual", "other", Role::Note, None, &mut reserved),
            None
        );
        assert_eq!(
            names.file(
                "Notes/CAF\u{c9}.md",
                "other",
                Role::Note,
                None,
                &mut reserved
            ),
            None
        );
    }

    #[test]
    fn prompt_is_bounded_and_digest_covers_evidence_after_the_excerpt() {
        let mut report = OrganizeReport::default();
        for n in 0..30 {
            report.group_suggestions.push(GroupSuggestion {
                kind: GroupKind::SubfolderCluster,
                folder: "x".repeat(200),
                suggested_label: n.to_string(),
                suggested_folder: Some(n.to_string()),
                successor: None,
                members: vec![],
                connecting_edges: vec![],
                total_chars: n,
                rationale: "abc\n".repeat(150),
            });
        }
        let prompt = render_prompt_section(&report);
        assert!(!prompt.complete);
        assert!(
            prompt
                .text
                .contains("24 further grouping suggestions omitted")
        );
        assert!(prompt.text.len() < 2800);
        let digest = report_digest(&report);
        assert_eq!(digest.len(), 64);
        report
            .group_suggestions
            .last_mut()
            .unwrap()
            .members
            .push("Notes/new.md".into());
        assert_ne!(digest, report_digest(&report));
        assert_eq!(prompt, render_prompt_section(&report));
    }
}
