//! Extra constraints on unattended commits. These never grant an approval or change
//! what an ordinary writer or a human-reviewed proposal may do.

use std::collections::{BTreeSet, HashMap, HashSet};

use rusqlite::Connection;

use super::{TimerPolicy, TimerSubmission, conflicts};
use crate::documents::paragraphs::paragraph_hashes;
use crate::documents::size::whole_reason;
use crate::documents::time::Date;
use crate::documents::{Code, Corpus, Document, Effect, Role, links};
use crate::evidence::Record;
use crate::organize::{OrganizeOptions, analyze_folder_groups};
use crate::plan_gate::Standing;
use crate::storage::StorageError;
use crate::timeline;
use crate::turn::{Change, Core, Evaluated, Refusal, RefusalCode, WriteRequest, held_saves};
use crate::{proposals, session, view};

/// Called under the writer lock at submission and again after verifying the terminal report.
pub(crate) fn timer_refusal(
    core: &Core,
    state: &Connection,
    request: &WriteRequest,
    ev: &Evaluated,
    after: &Corpus,
    timer: TimerSubmission<'_>,
) -> Result<Option<Refusal>, StorageError> {
    let mut pending = proposals::pending_paths(state)?;
    pending.extend(held_saves(&core.held_dir()).into_iter().map(|s| s.path));
    pending.extend(timer.staged.iter().flat_map(WriteRequest::paths));
    // A staged move also owns every caller Core will rewrite, not just its two endpoints.
    let moves: BTreeSet<_> = timer
        .staged
        .iter()
        .flat_map(|r| &r.changes)
        .filter_map(|change| {
            if let Change::Move { path, .. } = change {
                Some(path.clone())
            } else {
                None
            }
        })
        .collect();
    let overlap: Vec<_> = ev
        .composed
        .changes
        .iter()
        .filter(|(path, _)| {
            pending.contains(path)
                || (!moves.is_empty()
                    && ev
                        .snap
                        .reading(path)
                        .and_then(|r| r.document())
                        .is_some_and(|d| !moves.is_disjoint(&links::targets(&d.occurrences))))
        })
        .map(|(path, _)| path.clone())
        .collect();
    if !overlap.is_empty() {
        let mut refusal = Refusal::new(
            RefusalCode::RequestConflict,
            "a path in this change set is already staged, has a held save or awaits review",
        )
        .paths(overlap);
        refusal.next_step = "Do not resubmit this change or overlap an earlier request.".into();
        return Ok(Some(refusal));
    }
    if ev.gated.is_empty()
        && let Err(reason) = check(
            core,
            request,
            ev,
            after,
            Date::utc(session::now()),
            timer.policy,
        )
    {
        let mut refusal = Refusal::new(RefusalCode::Judged, reason).paths(request.paths());
        refusal.next_step = "Correct the scheduled fix in place with propose, or leave the finding open and explain why in the run summary.".into();
        return Ok(Some(refusal));
    }
    Ok(None)
}

type Check = Result<(), &'static str>;

fn preserved(corpus: &Corpus, doc: &Document) -> bool {
    let finished = corpus.standing(doc) == Standing::Finished;
    finished
        || whole_reason(
            doc.role(),
            doc.path(),
            finished,
            doc.field("kept_whole").and_then(|v| v.as_str()),
        )
        .is_some()
}

fn check(
    core: &Core,
    request: &WriteRequest,
    ev: &Evaluated,
    after: &Corpus,
    day: Date,
    policy: TimerPolicy,
) -> Check {
    let before = &ev.snap.corpus;
    let soft = before.rules.soft_doc_chars;
    let near = soft - soft / 5;
    let moves = &ev.composed.moves;
    if !moves.is_empty() {
        if !policy.groups {
            return Err("no grouping review is in scope for this run");
        }
        if request
            .changes
            .iter()
            .any(|c| !matches!(c, Change::Move { .. }))
        {
            return Err("submit grouping moves separately from factual changes");
        }
        check_group(core, ev)?;
    }
    let mut changed = false;
    let mut pressured = BTreeSet::new();
    let mut improved = ev.verdict.links_repaired || !moves.is_empty();
    let mut created = BTreeSet::new();
    let mut destinations = BTreeSet::new();
    let mut shrinks = false;
    for (path, doc) in &ev.verdict.documents {
        let source = moves
            .iter()
            .find(|(_, to)| *to == path)
            .map_or(path, |(from, _)| from);
        let old = before.reading(source).and_then(|r| r.document());
        if old.is_some_and(|d| d.revision == doc.revision) && source == path {
            continue;
        }
        changed = true;
        if preserved(after, doc) || old.is_some_and(|d| preserved(before, d)) {
            return Err("do not edit or mark a preserved original during scheduled maintenance");
        }
        let chars = doc.chars();
        let Some(old) = old else {
            if before.exists(source) || chars > soft {
                return Err(
                    "do not replace an unreadable original or create an oversized document",
                );
            }
            created.insert(path.as_str());
            continue;
        };
        if source != path
            && (old.place.scope() != doc.place.scope()
                || old.role() != Role::Note
                || doc.role() != Role::Note)
        {
            return Err("a grouping move must preserve the source's scope and role");
        }
        if (old.state() != doc.state()
            || old.state().is_some_and(|s| s.is_running())
            || old.field("verified") != doc.field("verified"))
            && (request.sources.iter().all(|s| s.trim().is_empty())
                || request
                    .observed
                    .as_ref()
                    .is_none_or(|d| d > &day.to_string()))
        {
            return Err(
                "do not refresh verification or change a slice's state without a dated source",
            );
        }
        let prior = old.chars();
        shrinks |= chars < prior;
        if chars > prior && (prior >= near || chars > soft) {
            return Err(
                "a scheduled fix cannot grow a near-limit document or cross the soft limit",
            );
        }
        if source == path && appended(old, doc) {
            let missing_lead = |c: &Corpus| {
                c.problems
                    .get(path)
                    .is_some_and(|p| p.iter().any(|problem| problem.code == Code::LeadMissing))
            };
            if !missing_lead(before) || missing_lead(after) {
                destinations.insert(path.as_str());
            }
        }
        if source == path && moves.is_empty() && prior >= near {
            pressured.insert(path.as_str());
            improved |= chars < prior;
        }
    }
    if !changed {
        return Err("the scheduled request would change nothing");
    }
    if conflicts::worsened(before, after, day) {
        return Err("the scheduled fix would introduce or enlarge an active evidence conflict");
    }
    improved |= check_copies(ev, after, &mut pressured)?;
    if policy.repairs_only || shrinks || !pressured.is_empty() || !destinations.is_empty() {
        destinations.extend(created);
    }
    let split = check_split(ev, policy, &destinations, &mut pressured)?;
    improved |= split;
    improved |= check_resolutions(request, ev, after, day, split)?;
    if policy.repairs_only && !improved {
        let faults = |c: &Corpus| {
            c.problems
                .values()
                .flatten()
                .filter(|p| p.effect() != Effect::Report)
                .count()
        };
        if faults(after) >= faults(before) {
            return Err(
                "with no new commits, repair an existing finding instead of adding material",
            );
        }
    }
    check_sources(ev, after, &pressured)
}

/// A suggestion about one folder is not permission to reorganize other notes.
fn check_group(core: &Core, ev: &Evaluated) -> Check {
    let moves = &ev.composed.moves;
    let folder = moves
        .keys()
        .next()
        .and_then(|p| p.rsplit_once('/'))
        .map(|(folder, _)| folder)
        .ok_or("group notes from one folder")?;
    let opts = core.options();
    let view = view::open_index_only(&opts.vault_path, &opts.state_path, opts.proc.clone())
        .map_err(|_| "cannot check the grouping against the index")?;
    let options = OrganizeOptions::from_soft_limit(ev.snap.corpus.rules.soft_doc_chars);
    let groups = view
        .search()
        .and_then(|db| analyze_folder_groups(db, folder, options))
        .map_err(|_| "cannot check the grouping against the index")?;
    if !groups.iter().any(|group| {
        group.suggested_folder.as_deref().is_some_and(|dir| {
            moves.len() == group.members.len()
                && group.members.iter().all(|path| {
                    moves
                        .get(path)
                        .and_then(|to| to.rsplit_once('/'))
                        .is_some_and(|(dest, name)| {
                            dest == dir && path.rsplit('/').next() == Some(name)
                        })
                })
        })
    }) {
        return Err(
            "move the suggested siblings together into their suggested folder, without renaming them",
        );
    }
    Ok(())
}

fn body_links(doc: &Document) -> impl Iterator<Item = &str> {
    doc.body.links.iter().filter_map(|link| {
        let (a, b) = link.start.zip(link.end)?;
        Some(&doc.text[a..b])
    })
}

/// Compare the body, not volatile frontmatter. A new link by itself can repair an
/// isolated note, but inserting a paragraph above or between old lines is still growth.
fn appended(old: &Document, new: &Document) -> bool {
    let before = old.text[old.body.body_start..].trim();
    let after = new.text[new.body.body_start..].trim();
    if before.is_empty() || after.chars().count() <= before.chars().count() {
        return false;
    }
    let mut lines = before
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .peekable();
    let mut links_only = old.body.links.is_empty() && new.body.links.len() == 1;
    for line in after.lines().map(str::trim).filter(|s| !s.is_empty()) {
        if lines.next_if_eq(&line).is_none() {
            links_only &= body_links(new).any(|link| link == line);
        }
    }
    !links_only && (lines.peek().is_none() || after.contains(before))
}

/// A replacement must stand independently before and after the edit, even if the
/// provider would otherwise be the first to report a disagreement.
fn check_settling_source(
    ev: &Evaluated,
    after: &Corpus,
    record: &Record,
    day: &str,
    observed: &str,
) -> Check {
    let before = &ev.snap.corpus;
    let gap = record.is_question() || record.kind.as_deref() == Some("absence");
    let mut replacement = None;
    for doc in before
        .documents()
        .filter(|d| !d.evidence.records.is_empty())
    {
        if doc.role() == Role::Log || before.standing(doc) == Standing::Finished {
            continue;
        }
        for (_, other) in &doc.evidence.records {
            if other.key != record.key
                || (!gap && other.value == record.value)
                || !timeline::state(other, day).asserts_value()
            {
                continue;
            }
            if record.resolved_source.as_ref() == Some(&other.source)
                && other.source != record.source
                && other.kind.as_deref() != Some("inference")
                && other.observed_at.as_deref().is_none_or(|at| at <= observed)
                && record.valid_to.as_ref().is_some_and(|end| {
                    // An older claim does not establish when a competing one ceased to apply.
                    &other.valid_from == end || (gap && &other.valid_from < end)
                })
                && ev.snap.files.get(doc.path()).is_some_and(|f| f.committed())
                && after
                    .reading(doc.path())
                    .and_then(|r| r.document())
                    .is_some_and(|d| {
                        after.standing(d) != Standing::Finished
                            && d.evidence.records.iter().any(|(_, kept)| kept == other)
                    })
            {
                replacement = other.value.as_deref();
            }
        }
    }
    if replacement.is_none()
        || after.documents().any(|doc| {
            !doc.evidence.records.is_empty()
                && doc.role() != Role::Log
                && after.standing(doc) != Standing::Finished
                && doc.evidence.records.iter().any(|(_, other)| {
                    other.key == record.key
                        && timeline::state(other, day).asserts_value()
                        && other.value.as_deref() != replacement
                })
        })
    {
        return Err(
            "leave the disagreement or question open until a committed observation or decision unambiguously supports the resolution and its effective date",
        );
    }
    Ok(())
}

fn check_resolutions(
    request: &WriteRequest,
    ev: &Evaluated,
    after: &Corpus,
    day: Date,
    split: bool,
) -> Result<bool, &'static str> {
    let mut old = HashMap::new();
    for record in ev
        .composed
        .changes
        .iter()
        .filter_map(|(p, _)| ev.snap.corpus.reading(p)?.document())
        .flat_map(|d| d.evidence.records.iter().map(|(_, record)| record))
    {
        *old.entry(record).or_insert(0_usize) += 1;
    }
    // Each occurrence can be kept or closed once. A new claim in this request is
    // neither a source nor an extra copy that can be used for another resolution.
    let mut take = |record: &Record| {
        let Some(count) = old.get_mut(record).filter(|n| **n > 0) else {
            return false;
        };
        *count -= 1;
        true
    };
    let today = day.to_string();
    let mut closed = false;
    for (_, record) in ev
        .verdict
        .documents
        .values()
        .flat_map(|d| &d.evidence.records)
    {
        if take(record) {
            continue;
        }
        if split {
            return Err("move evidence intact; submit factual changes separately");
        }
        let Some(source) = &record.resolved_source else {
            return Err(
                "scheduled repairs preserve or close existing evidence; submit new evidence for review",
            );
        };
        let Some(observed) = request.observed.as_ref().filter(|d| {
            request.sources.contains(source)
                && *d <= &today
                && record.valid_to.as_ref().is_some_and(|end| end <= *d)
        }) else {
            return Err(
                "closing evidence requires its resolved_source in sources and a check date from valid_to through today in observed",
            );
        };
        let mut open = record.clone();
        open.valid_to = None;
        open.resolution = None;
        open.resolved_source = None;
        if !take(&open) {
            return Err("a scheduled resolution must close an existing open record exactly once");
        }
        check_settling_source(ev, after, record, &today, observed)?;
        closed = true;
    }
    Ok(closed)
}

#[derive(Default)]
struct Copies<'a> {
    occurrences: usize,
    paths: BTreeSet<&'a str>,
}

impl<'a> Copies<'a> {
    fn add(&mut self, path: &'a str) {
        self.occurrences += 1;
        self.paths.insert(path);
    }
}

fn hashes(doc: &Document) -> impl Iterator<Item = String> {
    let finished = doc.role() == Role::Slice && doc.state().is_some_and(|s| s.is_finished());
    (!finished)
        .then(|| paragraph_hashes(doc))
        .into_iter()
        .flatten()
        .map(|p| p.hash)
}

/// Use Health's paragraph identities. Count occurrences too: duplicating the paragraph
/// in a single file must not be a way to hide a cross-file copy.
fn check_copies<'a>(
    ev: &'a Evaluated,
    after: &'a Corpus,
    protect: &mut BTreeSet<&'a str>,
) -> Result<bool, &'static str> {
    let before = &ev.snap.corpus;
    let mut groups = HashMap::<String, (Copies, Copies)>::new();
    let changed: BTreeSet<_> = ev
        .composed
        .changes
        .iter()
        .map(|(p, _)| p.as_str())
        .collect();
    for &path in &changed {
        if let Some(doc) = before.reading(path).and_then(|r| r.document()) {
            for hash in hashes(doc) {
                groups.entry(hash).or_default().0.add(path);
            }
        }
        if let Some(doc) = ev.verdict.documents.get(path) {
            for hash in hashes(doc) {
                groups.entry(hash).or_default().1.add(path);
            }
        }
    }
    if groups.is_empty() {
        return Ok(false);
    }
    for doc in before.documents().filter(|d| !changed.contains(d.path())) {
        for hash in hashes(doc) {
            if let Some((prior, current)) = groups.get_mut(&hash) {
                prior.add(doc.path());
                current.add(doc.path());
            }
        }
    }
    let mut reduced = false;
    let mut replacements = HashMap::<&str, BTreeSet<&str>>::new();
    for (prior, current) in groups.into_values() {
        if current.occurrences > prior.occurrences.max(1)
            || current.paths.len() > prior.paths.len().max(1)
        {
            return Err("the scheduled change creates or multiplies a repeated paragraph");
        }
        if prior.paths.len() < 2 {
            continue;
        }
        if current.paths.len() < prior.paths.len() {
            if current.occurrences != 1 || current.paths.is_disjoint(&prior.paths) {
                return Err("keep exactly one original copy when consolidating a shared paragraph");
            }
            reduced = true;
            protect.extend(prior.paths.intersection(&changed).copied());
        }
        for path in prior.paths.difference(&current.paths) {
            let path = ev.composed.moves.get(*path).map_or(*path, String::as_str);
            if current.paths.contains(path) {
                continue;
            }
            let Some(doc) = after.reading(path).and_then(|r| r.document()) else {
                return Err("the scheduled change drops a shared source");
            };
            let targets = links::targets(&doc.body.links);
            let Some(owner) = current.paths.iter().copied().find(|&owner| {
                targets.contains(owner)
                    && (changed.contains(owner)
                        || ev.snap.files.get(owner).is_some_and(|f| f.committed()))
            }) else {
                return Err(
                    "keep an original copy of the shared paragraph and link to its committed owner",
                );
            };
            replacements.entry(path).or_default().insert(owner);
            protect.insert(path);
        }
    }
    // A link beside a fresh paraphrase would clear the hash without removing the repetition.
    for (path, owners) in replacements {
        let Some(old) = before.reading(path).and_then(|r| r.document()) else {
            return Err("replace the copy in its original document");
        };
        let doc = &ev.verdict.documents[path];
        let prior: HashSet<_> = old.text.lines().map(str::trim).collect();
        let references: HashSet<_> = doc
            .body
            .links
            .iter()
            .filter_map(|link| {
                let target = links::named(link.target.as_deref()?)?;
                let (a, b) = link.start.zip(link.end)?;
                (!link.embed && owners.contains(target.as_str())).then_some(&doc.text[a..b])
            })
            .collect();
        for line in doc.text.lines().map(str::trim) {
            if !line.is_empty()
                && !prior.contains(line)
                && !references.contains(line)
                && !line
                    .strip_prefix("See ")
                    .and_then(|s| s.strip_suffix('.'))
                    .is_some_and(|link| references.contains(link))
            {
                return Err("replace duplicates with owner links only; edit prose separately");
            }
        }
    }
    Ok(reduced)
}

/// A split may relocate a line, not discard it. The evidence gate checks records
/// independently, so it can recognize a sourced closure even when its JSON changes.
fn source_lines(doc: &Document) -> impl Iterator<Item = &str> {
    doc.body
        .lines
        .iter()
        .filter(|l| {
            doc.evidence
                .records
                .binary_search_by_key(&l.number, |(n, _)| *n)
                .is_err()
        })
        .map(|l| l.text(&doc.text).trim_end())
        .filter(|s| !s.is_empty())
}

/// Identify transfers by the lines that actually moved, even when the provider also
/// rewrote the destination. A pure append is not the only way to split into an existing note.
fn check_split<'a>(
    ev: &'a Evaluated,
    policy: TimerPolicy,
    required: &BTreeSet<&str>,
    protect: &mut BTreeSet<&'a str>,
) -> Result<bool, &'static str> {
    let mut transfers = BTreeSet::new();
    for &src in protect.iter() {
        let Some(old) = ev.snap.reading(src).and_then(|r| r.document()) else {
            continue;
        };
        let parent = &ev.verdict.documents[src];
        if parent.chars() >= old.chars() {
            continue;
        }
        let kept: HashSet<_> = source_lines(parent).collect();
        let removed: HashSet<_> = source_lines(old)
            .filter(|line| !kept.contains(line))
            .collect();
        for path in links::targets(&parent.body.links) {
            let Some(owner) = ev.verdict.documents.get(&path) else {
                continue;
            };
            if old.place.scope() != owner.place.scope() {
                continue;
            }
            let mut received: HashSet<_> = source_lines(owner)
                .filter(|line| removed.contains(line))
                .collect();
            if let Some(prior) = ev.snap.reading(&path).and_then(|r| r.document()) {
                for line in source_lines(prior) {
                    received.remove(line);
                }
            }
            if !received.is_empty() {
                transfers.insert((src, owner.path()));
            }
        }
    }
    if required
        .iter()
        .any(|path| !transfers.iter().any(|(_, to)| to == path))
    {
        return Err(
            "a split destination must receive original material from a shrinking, linked parent",
        );
    }
    if transfers.is_empty() {
        return Ok(false);
    }
    if !policy.splits {
        return Err("no split review is in scope for this run");
    }
    let participants: BTreeSet<_> = transfers.iter().flat_map(|&(a, b)| [a, b]).collect();
    let original: HashSet<_> = participants
        .iter()
        .filter_map(|p| ev.snap.reading(p)?.document())
        .flat_map(source_lines)
        .collect();
    for (path, doc) in &ev.verdict.documents {
        if participants.contains(path.as_str()) {
            // A new part needs its own title, lead and headings. The actual detail
            // comes from the originals, not from a second factual edit in the split.
            let mut framing: HashSet<_> = body_links(doc).collect();
            if ev.snap.reading(path).is_some() {
                protect.insert(path);
            } else {
                for heading in &doc.body.headings {
                    framing.insert(doc.body.lines[heading.index].text(&doc.text).trim_end());
                }
                if let Some(lead) = doc.body.paragraphs.first() {
                    framing.extend(doc.text[lead.start..lead.end].lines().map(str::trim_end));
                }
            }
            if source_lines(doc).any(|line| !original.contains(line) && !framing.contains(line)) {
                return Err("move the original detail and add links; submit new prose separately");
            }
            continue;
        }
        let Some(old) = ev.snap.reading(path).and_then(|r| r.document()) else {
            return Err("submit new facts separately from a split");
        };
        let mut rewritten = old.text.clone();
        for (prior, current) in old.occurrences.iter().zip(&doc.occurrences).rev() {
            if prior.anchor.is_none() || prior.target == current.target {
                continue;
            }
            if let (Some(from), Some(to), Some((a, b)), Some((x, y))) = (
                prior.target.as_deref().and_then(links::path_of),
                current.target.as_deref().and_then(links::path_of),
                prior.span,
                current.span,
            ) && transfers.contains(&(from.as_str(), to.as_str()))
            {
                rewritten.replace_range(a..b, &doc.text[x..y]);
            }
        }
        if rewritten != doc.text {
            return Err(
                "retarget inbound anchors only; submit factual changes separately from a split",
            );
        }
        protect.remove(path.as_str());
    }
    Ok(true)
}

fn check_sources(ev: &Evaluated, after: &Corpus, protect: &BTreeSet<&str>) -> Check {
    for &path in protect {
        let Some(old) = ev.snap.reading(path).and_then(|r| r.document()) else {
            continue;
        };
        let doc = &ev.verdict.documents[path];
        if old.header != doc.header {
            return Err("preserve the source metadata when relocating existing material");
        }
        let mut retained: HashSet<_> = source_lines(doc).collect();
        for target in links::targets(&doc.body.links) {
            if let Some(owner) = after.reading(&target).and_then(|r| r.document())
                && owner.place.scope() == old.place.scope()
                && (ev.verdict.documents.contains_key(&target)
                    || ev.snap.files.get(&target).is_some_and(|f| f.committed()))
            {
                retained.extend(source_lines(owner));
            }
        }
        if source_lines(old).any(|line| !retained.contains(line)) {
            return Err(
                "move original lines to a linked owner in the same scope; do not shorten the document by discarding them",
            );
        }
    }
    Ok(())
}
