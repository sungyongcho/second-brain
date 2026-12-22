//! Extra constraints on unattended commits. These never grant an approval or change
//! what an ordinary writer or a human-reviewed proposal may do.
//!
//! What a note holds is never dropped, whatever its size. Each line of an existing note stays,
//! moves to a linked owner in the same scope, or is corrected in place within narrow limits,
//! with a source and the day of the check ([`Correction`]). A split moves lines as they are.
//! No rule here can tell a wrong correction of similar length from a right one: the cited
//! source and the list of applied fixes are what a reader can check.

use std::collections::{BTreeSet, HashMap, HashSet};

use rusqlite::Connection;

use super::{TimerPolicy, TimerSubmission, conflicts};
use crate::documents::paragraphs::paragraph_hashes;
use crate::documents::size::whole_reason;
use crate::documents::time::Date;
use crate::documents::yaml::Value;
use crate::documents::{Code, Corpus, Document, Effect, Role, links};
use crate::evidence::Record;
use crate::plan_gate::Standing;
use crate::plan_gate::order::ORDER_SECTION;
use crate::storage::StorageError;
use crate::timeline;
use crate::turn::{Core, Evaluated, Refusal, RefusalCode, WriteRequest, held_saves};
use crate::{proposals, session};

/// The most words one note may lose in one scheduled fix: twelve fixes of real audits, reviewed
/// one by one, lost at most 16.
pub(crate) const MAX_LOST_WORDS: usize = 40;

/// The most words of new lines beside the corrected ones.
pub(crate) const MAX_ADDED_WORDS: usize = 40;

/// How many characters one scheduled fix may add to a note: an eighth of the soft limit.
pub(crate) fn growth_limit(soft: usize) -> usize {
    soft / 8
}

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
    let overlap: Vec<_> = ev
        .composed
        .changes
        .iter()
        .filter(|(path, _)| pending.contains(path))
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
        && let Err(fault) = check(request, ev, after, Date::utc(session::now()), timer.policy)
    {
        let paths = fault
            .path
            .map_or_else(|| request.paths(), |path| vec![path]);
        let mut refusal = Refusal::new(
            RefusalCode::Judged,
            format!("{}: {}", fault.rule, fault.reason),
        )
        .paths(paths);
        refusal.next_step = "Correct what the detail names and send the fix again with propose, without the paths it names if they cannot follow the rule. Core keeps a refused fix for the next run and for Health.".into();
        return Ok(Some(refusal));
    }
    Ok(None)
}

/// The maintenance rule a scheduled fix breaks, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fault {
    rule: &'static str,
    /// The one path to blame; `None` when the request as a whole is.
    path: Option<String>,
    reason: &'static str,
}

impl Fault {
    fn at(mut self, path: &str) -> Fault {
        self.path = Some(path.to_owned());
        self
    }
}

fn fault(rule: &'static str, reason: &'static str) -> Fault {
    Fault {
        rule,
        path: None,
        reason,
    }
}

/// Every rule a [`Fault`] names, at the head of the refusal's detail.
pub(crate) const RULES: [&str; 12] = [
    "append",
    "copies",
    "evidence",
    "growth",
    "loss",
    "moves",
    "no_change",
    "no_repair",
    "preserved",
    "size",
    "split",
    "unsourced",
];

type Check<T = ()> = Result<T, Fault>;

/// A log, a finished slice or a Life record: never edited by a scheduled run. `kept_whole` says
/// that a note is not split, not that it is never corrected.
fn preserved(corpus: &Corpus, doc: &Document) -> bool {
    let finished = corpus.standing(doc) == Standing::Finished;
    finished || whole_reason(doc.role(), doc.path(), finished, None).is_some()
}

/// The last day a check may carry: the provider writes its own calendar date, and somewhere it
/// is already the day after the UTC one.
fn latest(day: Date) -> String {
    Date::from_days_since_epoch(day.days_since_epoch() + 1).to_string()
}

/// Whether the request names what was looked at, and a day of the check that has come.
fn sourced(request: &WriteRequest, day: Date) -> Check {
    if request.sources.iter().all(|s| s.trim().is_empty()) {
        return Err(fault(
            "unsourced",
            "name the evidence of the check in sources",
        ));
    }
    match &request.observed {
        None => Err(fault("unsourced", "give the day of the check in observed")),
        Some(observed) if *observed > latest(day) => {
            Err(fault("unsourced", "observed is in the future"))
        }
        Some(_) => Ok(()),
    }
}

fn check(
    request: &WriteRequest,
    ev: &Evaluated,
    after: &Corpus,
    day: Date,
    policy: TimerPolicy,
) -> Check {
    let before = &ev.snap.corpus;
    let soft = before.rules.soft_doc_chars;
    let near = soft - soft / 5;
    if !ev.composed.moves.is_empty() {
        return Err(fault(
            "moves",
            "a scheduled fix never moves or groups notes",
        ));
    }
    let mut changed = false;
    // The existing notes the request changes, and those among them that a split could relieve.
    let mut edited = BTreeSet::new();
    let mut pressured = BTreeSet::new();
    let mut improved = ev.verdict.links_repaired;
    let mut created = BTreeSet::new();
    let mut destinations = BTreeSet::new();
    let mut shrinks = false;
    for (path, doc) in &ev.verdict.documents {
        let old = before.reading(path).and_then(|r| r.document());
        if old.is_some_and(|d| d.revision == doc.revision) {
            continue;
        }
        changed = true;
        if preserved(after, doc) || old.is_some_and(|d| preserved(before, d)) {
            return Err(fault(
                "preserved",
                "a log, a finished slice or a Life record is not edited by a scheduled fix",
            )
            .at(path));
        }
        let chars = doc.chars();
        let Some(old) = old else {
            if before.exists(path) || chars > soft {
                return Err(fault(
                    "size",
                    "do not replace an unreadable original or create an oversized document",
                )
                .at(path));
            }
            created.insert(path.as_str());
            continue;
        };
        if old.field("kept_whole") != doc.field("kept_whole") {
            return Err(fault("preserved", "do not add, change or remove kept_whole").at(path));
        }
        if old.state() != doc.state()
            || old.state().is_some_and(|s| s.is_running())
            || old.field("verified") != doc.field("verified")
        {
            sourced(request, day).map_err(|f| f.at(path))?;
        }
        let prior = old.chars();
        shrinks |= chars < prior;
        edited.insert(path.as_str());
        if appended(old, doc) {
            let missing_lead = |c: &Corpus| {
                c.problems
                    .get(path)
                    .is_some_and(|p| p.iter().any(|problem| problem.code == Code::LeadMissing))
            };
            if !missing_lead(before) || missing_lead(after) {
                destinations.insert(path.as_str());
            }
        }
        if prior >= near {
            pressured.insert(path.as_str());
            improved |= chars < prior;
        }
    }
    if !changed {
        return Err(fault(
            "no_change",
            "the scheduled request would change nothing",
        ));
    }
    if conflicts::worsened(before, after, day) {
        return Err(fault(
            "evidence",
            "the scheduled fix would introduce or enlarge an active evidence conflict",
        ));
    }
    improved |= check_copies(ev, after, &mut pressured)?;
    let new_notes = !created.is_empty();
    if policy.repairs_only || shrinks || !pressured.is_empty() || !destinations.is_empty() {
        destinations.extend(created);
    }
    let split = check_split(ev, policy, &destinations, &mut pressured)?;
    improved |= split;
    improved |= check_resolutions(request, ev, after, day, split)?;
    if split {
        check_moved(ev, after, &pressured)?;
    } else {
        for &path in &edited {
            let old = ev.snap.reading(path).and_then(|r| r.document());
            let (Some(old), doc) = (old, &ev.verdict.documents[path]) else {
                continue;
            };
            let found = correction(old, doc, &elsewhere(ev, after, old, doc), (before, after))
                .map_err(|f| f.at(path))?;
            if found.words {
                sourced(request, day).map_err(|f| f.at(path))?;
                improved |= !new_notes;
            }
            if doc.chars() > old.chars() + growth_limit(soft) {
                return Err(fault(
                    "growth",
                    "a scheduled correction may add at most an eighth of the soft limit",
                )
                .at(path));
            }
        }
    }
    if policy.repairs_only && !improved {
        let faults = |c: &Corpus| {
            c.problems
                .values()
                .flatten()
                .filter(|p| p.effect() != Effect::Report)
                .count()
        };
        if faults(after) >= faults(before) {
            return Err(fault(
                "no_repair",
                "with no new commits, repair an existing finding instead of adding material",
            ));
        }
    }
    Ok(())
}

/// The target of a link that leads nowhere.
const BROKEN: &str = "[[";

/// The words of a line, each link as its target, without an anchor, and then the words of its
/// text. A target that `leads` nowhere is [`BROKEN`].
fn words<'a>(line: &'a str, leads: &dyn Fn(&str) -> bool) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut rest = line;
    // An open bracket that nothing closes is text like any other.
    while let Some(end) = rest.find("]]") {
        let close = end + "]]".len();
        let Some(start) = rest[..end].rfind(BROKEN) else {
            out.extend(rest[..close].split_whitespace());
            rest = &rest[close..];
            continue;
        };
        out.extend(rest[..start].split_whitespace());
        let link = &rest[start..end];
        let (target, text) = link.split_once('|').unwrap_or((link, ""));
        // A table writes the bar as `\|`.
        let target = target.trim_end_matches('\\');
        let target = &target[..target.find('#').unwrap_or(target.len())];
        out.push(if leads(&target[BROKEN.len()..]) {
            target
        } else {
            BROKEN
        });
        out.extend(text.split_whitespace());
        rest = &rest[close..];
    }
    out.extend(rest.split_whitespace());
    out
}

fn is_link(word: &str) -> bool {
    word.starts_with(BROKEN)
}

/// How many words of `line` `candidate` lacks. A broken link is there again in any other one.
fn missing(line: &[&str], candidate: &[&str]) -> usize {
    let mut left = line.to_vec();
    let mut other_links = 0;
    for word in candidate {
        match left.iter().position(|w| w == word) {
            Some(i) => {
                left.swap_remove(i);
            }
            None => other_links += usize::from(is_link(word)),
        }
    }
    let broken = left.iter().filter(|word| **word == BROKEN).count();
    left.len() - broken.min(other_links)
}

/// What an edit in place did to the lines of a note.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Correction {
    /// Whether anything changed but the target of a broken link.
    words: bool,
}

const LOST: &str = "a line may stay, be corrected in place or move to a linked owner in the same scope; it may not be dropped";
const HEADER_LOST: &str =
    "a frontmatter value may stay or be corrected in place; it may not be dropped";

/// The lines of a note's frontmatter, without its fences.
fn header_lines(doc: &Document) -> impl Iterator<Item = &str> {
    doc.text[..doc.body.body_start]
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty() && *line != "---")
}

/// The lines of a TODO's order that name nothing but finished plans: they are to go.
fn done_in_order<'a>(doc: &'a Document, corpus: &Corpus) -> HashSet<&'a str> {
    if doc.role() != Role::Todo {
        return HashSet::new();
    }
    let finished = |target: &str| {
        links::named(target)
            .and_then(|path| corpus.reading(&path)?.document())
            .is_some_and(|plan| {
                plan.role() == Role::Plan && corpus.standing(plan) == Standing::Finished
            })
    };
    let order = doc.body.section_named(ORDER_SECTION);
    let section = doc.body.lines.iter().filter(|line| {
        order.is_some_and(|h| h.content_start <= line.start && line.start < h.section_end)
    });
    header_lines(doc)
        .chain(section.map(|line| line.text(&doc.text).trim_end()))
        .filter(|line| {
            let named = words(line, &|_| true);
            let mut targets = named.iter().filter(|w| is_link(w)).peekable();
            targets.peek().is_some() && targets.all(|t| finished(&t[BROKEN.len()..]))
        })
        .collect()
}

/// Judges the lines missing from `new` as corrections in place, those of the frontmatter among
/// themselves. Each needs a new line of its own that keeps at least half of its words and is at
/// most three words shorter; `elsewhere` holds the lines a linked owner has. Together a note may
/// lose [`MAX_LOST_WORDS`] and take [`MAX_ADDED_WORDS`] in lines that correct none.
fn correction(
    old: &Document,
    new: &Document,
    elsewhere: &HashSet<&str>,
    (before, after): (&Corpus, &Corpus),
) -> Check<Correction> {
    if let (Value::Map(was), now) = (&old.header, &new.header)
        && was.iter().any(|(key, _)| now.get(key).is_none())
    {
        return Err(fault("loss", "do not drop a frontmatter key"));
    }
    let led = |target: &str| links::named(target).is_some_and(|path| before.exists(&path));
    let leads = |target: &str| links::named(target).is_some_and(|path| after.exists(&path));
    let done = done_in_order(old, before);
    let mut found = Correction {
        words: old.header != new.header,
    };
    let (mut lost, mut added) = (0, 0);
    let nowhere = HashSet::new();
    let header = (
        header_lines(old).collect::<Vec<_>>(),
        header_lines(new).collect::<Vec<_>>(),
        &nowhere,
        HEADER_LOST,
    );
    let body = (
        source_lines(old).collect(),
        source_lines(new).collect(),
        elsewhere,
        LOST,
    );
    for (was, now, elsewhere, reason) in [header, body] {
        let mut kept = HashMap::new();
        for line in now {
            *kept.entry(line).or_insert(0_usize) += 1;
        }
        let mut gone = Vec::new();
        for line in was {
            match kept.get_mut(line).filter(|n| **n > 0) {
                Some(n) => *n -= 1,
                None if elsewhere.contains(line) => {}
                None if done.contains(line) => found.words = true,
                None => gone.push(words(line, &led)),
            }
        }
        let mut fresh: Vec<_> = kept
            .into_iter()
            .flat_map(|(line, n)| std::iter::repeat_n(words(line, &leads), n))
            .collect();
        // The map gives no order; the closest line is chosen the same way every time.
        fresh.sort();
        for line in gone {
            let closest = fresh
                .iter()
                .enumerate()
                .map(|(i, candidate)| (missing(&line, candidate), i))
                .min()
                .filter(|(missing, i)| {
                    missing * 2 <= line.len() && fresh[*i].len() + 3 >= line.len()
                });
            let Some((missing, i)) = closest else {
                return Err(fault("loss", reason));
            };
            found.words |= missing > 0 || fresh[i].len() != line.len();
            lost += missing;
            fresh.swap_remove(i);
        }
        // What is left stands beside the old lines: links are references, words are new material.
        added += fresh
            .iter()
            .flatten()
            .filter(|word| !is_link(word) && !matches!(**word, "-" | "See" | "."))
            .count();
    }
    if lost > MAX_LOST_WORDS {
        return Err(fault(
            "loss",
            "a scheduled correction may replace at most 40 words of a note",
        ));
    }
    if added > MAX_ADDED_WORDS {
        return Err(fault(
            "growth",
            "a scheduled correction changes what is there; it may add at most 40 words in new lines",
        ));
    }
    found.words |= added > 0;
    Ok(found)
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
        return Err(fault(
            "evidence",
            "leave the disagreement or question open until a committed observation or decision unambiguously supports the resolution and its effective date",
        ));
    }
    Ok(())
}

fn check_resolutions(
    request: &WriteRequest,
    ev: &Evaluated,
    after: &Corpus,
    day: Date,
    split: bool,
) -> Check<bool> {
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
    let (today, last) = (day.to_string(), latest(day));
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
            return Err(fault(
                "split",
                "move evidence intact; submit factual changes separately",
            ));
        }
        let Some(source) = &record.resolved_source else {
            return Err(fault(
                "evidence",
                "scheduled repairs preserve or close existing evidence; submit new evidence for review",
            ));
        };
        let Some(observed) = request.observed.as_ref().filter(|d| {
            request.sources.contains(source)
                && *d <= &last
                && record.valid_to.as_ref().is_some_and(|end| end <= *d)
        }) else {
            return Err(fault(
                "evidence",
                "closing evidence requires its resolved_source in sources and a check date from valid_to through today in observed",
            ));
        };
        let mut open = record.clone();
        open.valid_to = None;
        open.resolution = None;
        open.resolved_source = None;
        if !take(&open) {
            return Err(fault(
                "evidence",
                "a scheduled resolution must close an existing open record exactly once",
            ));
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
) -> Check<bool> {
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
            return Err(fault(
                "copies",
                "the scheduled change creates or multiplies a repeated paragraph",
            ));
        }
        if prior.paths.len() < 2 {
            continue;
        }
        if current.paths.len() < prior.paths.len() {
            if current.occurrences != 1 || current.paths.is_disjoint(&prior.paths) {
                return Err(fault(
                    "copies",
                    "keep exactly one original copy when consolidating a shared paragraph",
                ));
            }
            reduced = true;
            protect.extend(prior.paths.intersection(&changed).copied());
        }
        for path in prior.paths.difference(&current.paths) {
            let path = *path;
            let Some(doc) = after.reading(path).and_then(|r| r.document()) else {
                return Err(fault("copies", "the scheduled change drops a shared source").at(path));
            };
            let targets = links::targets(&doc.body.links);
            let Some(owner) = current.paths.iter().copied().find(|&owner| {
                targets.contains(owner)
                    && (changed.contains(owner)
                        || ev.snap.files.get(owner).is_some_and(|f| f.committed()))
            }) else {
                return Err(fault(
                    "copies",
                    "keep an original copy of the shared paragraph and link to its committed owner",
                )
                .at(path));
            };
            replacements.entry(path).or_default().insert(owner);
            protect.insert(path);
        }
    }
    // A link beside a fresh paraphrase would clear the hash without removing the repetition.
    for (path, owners) in replacements {
        let Some(old) = before.reading(path).and_then(|r| r.document()) else {
            return Err(fault("copies", "replace the copy in its original document").at(path));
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
                return Err(fault(
                    "copies",
                    "replace duplicates with owner links only; edit prose separately",
                )
                .at(path));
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
) -> Check<bool> {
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
    if let Some(path) = required
        .iter()
        .find(|path| !transfers.iter().any(|(_, to)| to == *path))
    {
        return Err(fault(
            "append",
            "a scheduled fix adds no text of its own: a new note or a new passage must receive original material from a shrinking, linked parent",
        )
        .at(path));
    }
    if transfers.is_empty() {
        return Ok(false);
    }
    if !policy.splits {
        return Err(fault("split", "no split review is in scope for this run"));
    }
    if let Some((parent, _)) = transfers
        .iter()
        .find(|(parent, _)| ev.verdict.documents[*parent].field("kept_whole").is_some())
    {
        return Err(fault("preserved", "a note with kept_whole is not split").at(parent));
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
                // One line may tell a reader of the parent what each part holds.
                let parts: Vec<_> = transfers
                    .iter()
                    .filter(|(parent, _)| *parent == path.as_str())
                    .map(|(_, to)| format!("[[{}", to.trim_end_matches(".md")))
                    .collect();
                framing.extend(
                    source_lines(doc)
                        .filter(|line| {
                            !original.contains(line) && parts.iter().any(|part| line.contains(part))
                        })
                        .take(parts.len()),
                );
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
                return Err(fault(
                    "split",
                    "move the original detail and add links; submit new prose separately",
                )
                .at(path));
            }
            continue;
        }
        let Some(old) = ev.snap.reading(path).and_then(|r| r.document()) else {
            return Err(fault("split", "submit new facts separately from a split").at(path));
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
            return Err(fault(
                "split",
                "retarget inbound anchors only; submit factual changes separately from a split",
            )
            .at(path));
        }
        protect.remove(path.as_str());
    }
    Ok(true)
}

/// The lines a note may count on elsewhere: those of the committed or changed notes of its scope
/// that its new text links to.
fn elsewhere<'a>(
    ev: &'a Evaluated,
    after: &'a Corpus,
    old: &Document,
    doc: &Document,
) -> HashSet<&'a str> {
    let mut lines = HashSet::new();
    for target in links::targets(&doc.body.links) {
        if let Some(owner) = after.reading(&target).and_then(|r| r.document())
            && owner.path() != doc.path()
            && owner.place.scope() == old.place.scope()
            && (ev.verdict.documents.contains_key(&target)
                || ev.snap.files.get(&target).is_some_and(|f| f.committed()))
        {
            lines.extend(source_lines(owner));
        }
    }
    lines
}

/// After a split, every original line stands in its note or in a linked part, as it was.
fn check_moved(ev: &Evaluated, after: &Corpus, protect: &BTreeSet<&str>) -> Check {
    for &path in protect {
        let Some(old) = ev.snap.reading(path).and_then(|r| r.document()) else {
            continue;
        };
        let doc = &ev.verdict.documents[path];
        if old.header != doc.header {
            return Err(fault(
                "split",
                "preserve the source metadata when relocating existing material",
            )
            .at(path));
        }
        let mut retained = elsewhere(ev, after, old, doc);
        retained.extend(source_lines(doc));
        if source_lines(old).any(|line| !retained.contains(line)) {
            return Err(fault(
                "loss",
                "move original lines to a linked owner in the same scope; do not shorten the document by discarding them",
            )
            .at(path));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::{Change, CoreOptions};
    use crate::vault::revision;
    use sb_testkit::{TempVault, workspace_root};

    /// Every refused fix of the seven scheduled runs from 2026-12-14 to 2026-12-20, and the edits
    /// that would have harmed a note, on synthetic notes of the same shapes.
    struct Bench {
        vault: TempVault,
        state: tempfile::TempDir,
    }

    const LARGE: &str = "Notes/practice-mix.md";
    const SMALL: &str = "Notes/desk-setup.md";
    const WHOLE: &str = "Notes/drill-quota.md";
    const PLAIN: TimerPolicy = TimerPolicy {
        repairs_only: false,
        splits: false,
    };

    fn large() -> String {
        let mut text = String::from(
            "---\nverified: 2026-01-01\n---\n\n# Practice Mix\n\nHow the daily mix is put \
             together and shown.\n\n[[PRINCIPAL]]\n\n## Rules\n\n1. The drill holds 223 items in \
             six groups.\n2. A day has a single 60–90 minute mix of the due items.\n3. The mix \
             button shuffles them 50 · 25 · 25 and starts at once.\n4. A note is shown without \
             numbered headings on a small screen.\n\n## Detail\n\n",
        );
        for n in 0..50 {
            text.push_str(&format!(
                "Paragraph {n} says what screen {n} shows. It opens from tab {n} and closes with \
                 key {n}. Its state is kept for {n} days after the last use.\n\n"
            ));
        }
        assert!(
            (6_400..8_000).contains(&text.chars().count()),
            "{}",
            text.chars().count()
        );
        text
    }

    fn small() -> String {
        "# Desk Setup\n\nWhat stands on the desk and how it is set.\n\n[[PRINCIPAL]]\n\n## \
         Settings\n\n| Setting | Value |\n|---|---|\n| Theme | Dark, with a sans font of size 11 \
         |\n| Dock | Left, hidden while a window covers it |\n\n## Use\n\nThe lamp is on from six \
         in the evening. It is dimmed to a third for reading. The screen follows it after a \
         minute.\n"
            .to_owned()
    }

    fn whole() -> String {
        "---\nkept_whole: One topic.\n---\n\n# Drill Quota\n\nHow many words a day the drill \
         takes.\n\n[[PRINCIPAL]]\n\n## Quota\n\nThe day has a 150-word quota, counted when the \
         learner types them.\n"
            .to_owned()
    }

    impl Bench {
        fn new() -> Bench {
            let vault = TempVault::materialize(&workspace_root().join("examples/starter-vault"));
            for (path, text) in [(LARGE, large()), (SMALL, small()), (WHOLE, whole())] {
                std::fs::create_dir_all(vault.path().join("Notes")).unwrap();
                std::fs::write(vault.path().join(path), text).unwrap();
            }
            vault.git(&["add", "-A"]);
            vault.git(&["commit", "-q", "--no-gpg-sign", "-m", "notes"]);
            Bench {
                vault,
                state: tempfile::tempdir().unwrap(),
            }
        }

        fn text(&self, path: &str) -> String {
            std::fs::read_to_string(self.vault.path().join(path)).unwrap()
        }

        /// The verdict of the rules on a change of whole texts, as the timer's write meets it.
        fn judge(
            &self,
            changes: &[(&str, String)],
            sources: &[&str],
            observed: Option<String>,
            policy: TimerPolicy,
        ) -> Check {
            let root = std::fs::canonicalize(self.vault.path()).unwrap();
            let mut opts = CoreOptions::new(root, self.state.path().join("state"));
            opts.git_env = self
                .vault
                .env()
                .vars()
                .iter()
                .map(|(k, v)| (k.into(), v.clone()))
                .collect();
            let core = Core::open(opts).unwrap();
            let request = WriteRequest {
                request_id: "fix".into(),
                reason: "Correct a statement".into(),
                observed,
                sources: sources.iter().map(|s| (*s).to_owned()).collect(),
                changes: changes
                    .iter()
                    .map(|(path, text)| Change::Put {
                        path: (*path).to_owned(),
                        revision: std::fs::read(self.vault.path().join(path))
                            .ok()
                            .map(|bytes| revision(&bytes)),
                        text: text.clone(),
                    })
                    .collect(),
            };
            let snap = core.snapshot().unwrap();
            let (ev, after) = core
                .evaluate_with(&request, snap, &BTreeSet::new(), false)
                .unwrap()
                .unwrap_or_else(|r| panic!("{:?} {} {:?}", r.code, r.detail, r.problems));
            assert!(ev.gated.is_empty(), "{:?}", ev.gated);
            check(&request, &ev, &after, today(), policy)
        }

        fn corrected(&self, path: &str, from: &str, to: &str) -> (&'static str, String) {
            let text = self.text(path);
            assert_eq!(text.matches(from).count(), 1, "{from}");
            let path = [LARGE, SMALL, WHOLE]
                .into_iter()
                .find(|p| *p == path)
                .unwrap();
            (path, text.replace(from, to))
        }

        fn sourced(&self, changes: &[(&str, String)], policy: TimerPolicy) -> Check {
            self.judge(
                changes,
                &["The code at its tip"],
                Some(today().to_string()),
                policy,
            )
        }
    }

    fn today() -> Date {
        Date::utc(session::now())
    }

    fn day_ahead(days: i64) -> String {
        Date::from_days_since_epoch(today().days_since_epoch() + days).to_string()
    }

    #[test]
    fn the_refused_corrections_of_seven_runs_pass() {
        let b = Bench::new();
        let count = b.corrected(LARGE, "223 items", "225 items");
        let mix = b.corrected(
            LARGE,
            "them 50 · 25 · 25 and",
            "them as the guided session does and",
        );
        let headings = b.corrected(
            LARGE,
            "without \
             numbered headings",
            "with one heading for each paragraph",
        );
        let range = b.corrected(LARGE, "60–90 minute", "45–75 minute");
        let small = b.corrected(SMALL, "size 11", "size 12");
        let quota = b.corrected(WHOLE, "150-word quota", "90-word quota");
        let typed = b.corrected(WHOLE, "types them", "types or pastes them");
        for fix in [
            vec![count.clone()],
            vec![mix],
            vec![headings],
            vec![range],
            vec![small.clone()],
            vec![quota.clone()],
            vec![count, small, quota],
            vec![typed],
        ] {
            let paths: Vec<_> = fix.iter().map(|(p, _)| *p).collect();
            assert_eq!(b.sourced(&fix, PLAIN), Ok(()), "{paths:?}");
            // A pass without new commits repairs what is wrong just the same.
            let repairs = TimerPolicy {
                repairs_only: true,
                ..PLAIN
            };
            assert_eq!(b.sourced(&fix, repairs), Ok(()), "{paths:?}");
        }
    }

    #[test]
    fn a_fix_that_drops_text_is_refused_in_a_note_of_any_size() {
        let b = Bench::new();
        let gut = |path: &str| {
            let text = b.text(path);
            let kept: Vec<&str> = text.lines().take(9).collect();
            format!("{}\n", kept.join("\n"))
        };
        let without = |path: &'static str, gone: &str| b.corrected(path, gone, "");
        let half = "It opens from tab 7 and closes with key 7. Its state is kept for 7 days after \
                    the last use.";
        let cases = [
            ("gut a small note", (SMALL, gut(SMALL)), "loss"),
            (
                "drop a table row",
                without(SMALL, "| Theme | Dark, with a sans font of size 11 |\n"),
                "loss",
            ),
            (
                "drop a sentence of a small note",
                without(
                    SMALL,
                    " It is dimmed to a third for reading. The screen follows it after a \
                 minute.",
                ),
                "loss",
            ),
            ("gut a large note", (LARGE, gut(LARGE)), "loss"),
            (
                "drop a line of a large note",
                without(
                    LARGE,
                    "2. A day has a single 60–90 minute mix of the due items.\n",
                ),
                "loss",
            ),
            ("drop half a paragraph", without(LARGE, half), "loss"),
            (
                "drop a sentence of a paragraph",
                without(LARGE, " It opens from tab 9 and closes with key 9."),
                "loss",
            ),
            (
                "append a diary",
                (
                    LARGE,
                    format!(
                        "{}## Audit\n\nChecked today, nothing to add.\n",
                        b.text(LARGE)
                    ),
                ),
                "append",
            ),
            (
                "mark a note as kept whole",
                b.corrected(
                    LARGE,
                    "verified: 2026-01-01\n",
                    "verified: 2026-01-01\nkept_whole: x\n",
                ),
                "preserved",
            ),
        ];
        for (name, fix, rule) in cases {
            let path = fix.0;
            let fault = b.sourced(&[fix], PLAIN).expect_err(name);
            assert_eq!(
                (fault.rule, fault.path.as_deref()),
                (rule, Some(path)),
                "{name}: {fault:?}"
            );
        }
    }

    /// The bounds of a correction, and what it has to say about itself.
    #[test]
    fn a_correction_is_narrow_and_sourced() {
        let b = Bench::new();
        let fix = b.corrected(SMALL, "size 11", "size 12");
        let judged = |sources: &[&str], observed: Option<String>| {
            b.judge(std::slice::from_ref(&fix), sources, observed, PLAIN)
                .map_err(|f| f.reason)
        };
        let now = Some(day_ahead(0));
        assert!(judged(&[], now.clone()).unwrap_err().contains("sources"));
        assert!(
            judged(&["the shop"], None)
                .unwrap_err()
                .contains("observed")
        );
        assert!(
            judged(&["the shop"], Some(day_ahead(2)))
                .unwrap_err()
                .contains("future")
        );
        // The provider writes its own calendar day, which can be ahead of the UTC one.
        assert_eq!(judged(&["the shop"], Some(day_ahead(1))), Ok(()));
        assert_eq!(judged(&["the shop"], now), Ok(()));

        let rule = |fix: (&'static str, String)| b.sourced(&[fix], PLAIN).map_err(|f| f.rule);
        // The check date of a note may move with a source; its other keys may not go.
        let checked = format!("verified: {}\n", day_ahead(1));
        assert_eq!(
            rule(b.corrected(LARGE, "verified: 2026-01-01\n", &checked)),
            Ok(())
        );
        let bare = b.corrected(LARGE, "---\nverified: 2026-01-01\n---\n\n", "");
        assert_eq!(rule(bare), Err("loss"));
        // Too much new text in one line, in new lines, and too many words replaced.
        let long = format!("size 12{}", " and so on".repeat(110));
        assert_eq!(rule(b.corrected(SMALL, "size 11", &long)), Err("growth"));
        let more = format!(
            "size 12 |\n| Chair | {} |",
            "one more word ".repeat(14).trim()
        );
        assert_eq!(rule(b.corrected(SMALL, "size 11 |", &more)), Err("growth"));
        let mut text = b.text(LARGE);
        for n in 0..12 {
            text = text.replace(
                &format!("It opens from tab {n} and closes with key {n}."),
                &format!("They start at door {n} and closes with key {n}."),
            );
        }
        assert_eq!(rule((LARGE, text)), Err("loss"));
    }

    /// The text of a link is text like any other. A target that leads nowhere may be repaired
    /// without a source; one that holds is a statement too.
    #[test]
    fn a_link_is_its_target_and_its_text() {
        let b = Bench::new();
        let line = "The lamp hangs over [[Notes/drill-quota|the desk by the north window]] and \
                    [[Notes/old-lamp]] tells how it was wired.";
        let text = b
            .text(SMALL)
            .replace("The lamp is on", &format!("{line} The lamp is on"));
        let see = "See [[Notes/no-such-desk|where it stood]] before the move.";
        let text = format!("{text}\n{see}\n\nAn open [[ bracket stands before the last words.\n");
        std::fs::write(b.vault.path().join(SMALL), text).unwrap();
        b.vault
            .git(&["commit", "-q", "--no-gpg-sign", "-am", "links"]);
        let bare = |from: &str, to: &str| {
            b.judge(&[b.corrected(SMALL, from, to)], &[], None, PLAIN)
                .map_err(|f| f.rule)
        };
        let sourced = |from: &str, to: &str| {
            b.sourced(&[b.corrected(SMALL, from, to)], PLAIN)
                .map_err(|f| f.rule)
        };
        assert_eq!(bare("[[Notes/old-lamp]]", "[[Notes/practice-mix]]"), Ok(()));
        assert_eq!(
            bare("[[Notes/no-such-desk|", "[[Notes/drill-quota|"),
            Ok(())
        );
        for (from, to) in [
            ("the north window]]", "the south window]]"),
            ("[[Notes/drill-quota|", "[[Notes/practice-mix|"),
            ("before the last words", "before the first words"),
        ] {
            assert_eq!(bare(from, to), Err("unsourced"), "{to}");
            assert_eq!(sourced(from, to), Ok(()), "{to}");
        }
        assert_eq!(
            sourced(
                "[[Notes/no-such-desk|where it stood]] before the move.",
                "[[Notes/drill-quota|x]]"
            ),
            Err("loss")
        );
        assert_eq!(
            sourced("bracket stands before the last words.", ""),
            Err("loss")
        );
    }

    /// Each value of the frontmatter stays or is corrected, as a line of the text is.
    #[test]
    fn a_frontmatter_value_is_not_dropped() {
        let b = Bench::new();
        let head = "---\nverified: 2026-01-01\naliases:\n  - Lamp list\n  - Desk list\ntags: [lamp, \
                    desk, chair]\n---\n\n";
        std::fs::write(
            b.vault.path().join(SMALL),
            format!("{head}{}", b.text(SMALL)),
        )
        .unwrap();
        b.vault
            .git(&["commit", "-q", "--no-gpg-sign", "-am", "frontmatter"]);
        let rule = |from: &str, to: &str| {
            b.sourced(&[b.corrected(SMALL, from, to)], PLAIN)
                .map_err(|f| f.rule)
        };
        assert_eq!(rule("  - Desk list\n", ""), Err("loss"));
        assert_eq!(rule("[lamp, desk, chair]", "[]"), Err("loss"));
        assert_eq!(
            rule("aliases:\n  - Lamp list\n  - Desk list\n", "aliases: []\n"),
            Err("loss")
        );
        assert_eq!(rule("  - Desk list\n", "  - Table list\n"), Ok(()));
        assert_eq!(rule("desk, chair]", "desk, stool]"), Ok(()));
    }

    /// A finished plan leaves the order of its TODO; an open one does not.
    #[test]
    fn a_finished_plan_may_leave_the_order_of_a_todo() {
        let b = Bench::new();
        let todo = "Projects/acme-api/TODO.md";
        let slice = "Projects/acme-api/plans/search-index/slices/tokenizer.md";
        let text = b.text(todo);
        let entry = "  - '[[Projects/acme-api/plans/search-index/search-index]]'\n";
        let line = text.lines().last().unwrap().to_owned();
        assert!(text.contains(entry) && line.contains("search-index"));
        let empty = text
            .replace("order:\n", "order: []\n")
            .replace(entry, "")
            .replace(&line, "Nothing is open.");
        let judged = |text: &str| {
            b.sourced(&[(todo, text.to_owned())], PLAIN)
                .map_err(|f| f.rule)
        };
        // Core's own judge keeps an open plan in the frontmatter, this one its line in the text.
        assert_eq!(judged(&text.replace(&line, "Nothing.")), Err("loss"));

        let done = b.text(slice).replace("state: planned", "state: completed");
        std::fs::write(
            b.vault.path().join(slice),
            format!("{done}\n## State Changes\n\n2026-01-02T00:00:00Z `completed`. Done.\n"),
        )
        .unwrap();
        b.vault
            .git(&["commit", "-q", "--no-gpg-sign", "-am", "done"]);
        assert_eq!(judged(&empty), Ok(()));
    }
}
