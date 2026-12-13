//! A judged set of readings, and the judgement of a change set against it.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use unicode_normalization::UnicodeNormalization;

use super::links;
use super::lint::{self, PLAN_WORK};
use super::path::{Place, place};
use super::roles::JudgeRules;
use super::types::{
    ApprovalKind, Area, Code, Effect, FileKind, Problem, ProblemKey, Role, SliceState,
};
use super::{Document, Reading, Rejected, link_occurrences, reading};
use crate::evidence;
use crate::plan_gate::{Standing, order, plan_standing, states};
use crate::wording::{quoted, quoted_ascii};

/// Where a surveyed file's bytes come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Bytes(Vec<u8>),
    /// The file could not be opened; the detail says why (`<path> cannot be opened: ...`).
    Unreadable(String),
}

/// A judged set of readings.
#[derive(Debug, Clone)]
pub struct Corpus {
    pub readings: BTreeMap<String, Arc<Reading>>,
    /// Paths of files that are not documents.
    pub others: BTreeMap<String, Place>,
    /// Paths refused before any read: not canonical, or outside every area.
    pub outside: BTreeMap<String, Problem>,
    /// Each reading's problems, its own and the corpus's.
    pub problems: BTreeMap<String, Vec<Problem>>,
    /// Documents that could not be opened.
    pub unreadable: BTreeSet<String>,
    /// Directories that could not be listed.
    pub closed: BTreeSet<String>,
    /// Hidden entries a listing skipped; links to them do not resolve.
    pub hidden: BTreeSet<String>,
    /// Documents whose judgement reads an entry Core cannot open, with those entries; their
    /// corpus problems are not judged.
    pub unjudged: BTreeMap<String, Vec<String>>,
    pub rules: Arc<JudgeRules>,
    names: BTreeSet<String>,
    /// The names Git holds at `HEAD`. One the work tree does not list was removed by a person
    /// without committing, or renamed where Git cannot see a change of case.
    tracked: BTreeSet<String>,
    /// Each name or folder, listed or held by Git alone, that is one with another where a file
    /// system ignores case, with those other spellings.
    twins: BTreeMap<String, BTreeSet<String>>,
}

/// The key two names share when a file system that ignores case or Unicode form takes them for
/// one name: upper case, then lower case (so `SS` and the sharp s meet), in NFC.
pub fn fold_name(name: &str) -> String {
    if name.is_ascii() {
        return name.to_ascii_lowercase();
    }
    let upper = name.nfc().collect::<String>().to_uppercase();
    upper.to_lowercase().nfc().collect()
}

/// A path's folders and the path itself: `a`, `a/b`, `a/b/c.md`.
fn prefixes(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/')
        .map(move |(at, _)| &path[..at])
        .chain(std::iter::once(path))
}

/// The other spellings of every name and folder that has one.
fn twins_of<'a>(names: impl IntoIterator<Item = &'a String>) -> BTreeMap<String, BTreeSet<String>> {
    let spellings: BTreeSet<&str> = names.into_iter().flat_map(|n| prefixes(n)).collect();
    let mut folded: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for spelling in spellings {
        folded
            .entry(fold_name(spelling))
            .or_default()
            .push(spelling);
    }
    let mut found: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for group in folded.into_values().filter(|g| g.len() > 1) {
        for one in &group {
            found.insert(
                (*one).to_owned(),
                group
                    .iter()
                    .filter(|other| *other != one)
                    .map(|other| (*other).to_owned())
                    .collect(),
            );
        }
    }
    found
}

/// What two spellings of one name differ by: `case`, or `Unicode form` when they are the same
/// text composed and decomposed.
fn ignored(one: &str, other: &str) -> &'static str {
    if one.nfc().eq(other.nfc()) {
        "Unicode form"
    } else {
        "case"
    }
}

/// Two spellings as a finding shows them: quoted, and with every character outside ASCII as its
/// code point when the two differ only by Unicode form, where they would print alike.
fn shown(one: &str, other: &str) -> (String, String) {
    if ignored(one, other) == "Unicode form" {
        (quoted_ascii(one), quoted_ascii(other))
    } else {
        (quoted(one), quoted(other))
    }
}

/// How two spellings of one name stand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Twin {
    /// The work tree lists both: a file system that tells them apart holds two files.
    BothListed,
    /// The work tree lists the first and Git holds the second alone: the name was changed
    /// outside Core, and the change is not recorded in Git.
    NotRecorded,
    /// Git holds both and the work tree lists the first alone: the file system has one file
    /// for the two.
    BothInGit,
}

impl Twin {
    /// The end of a finding's detail for this standing.
    fn ending(self) -> &'static str {
        match self {
            Twin::BothListed => "a Vault holds only one of them",
            Twin::NotRecorded => "the work tree lists the first and Git holds the second",
            Twin::BothInGit => "Git holds both and the work tree has one file for the two",
        }
    }

    /// The standing a collision's detail names.
    pub fn of(detail: &str) -> Twin {
        [Twin::NotRecorded, Twin::BothInGit]
            .into_iter()
            .find(|twin| detail.ends_with(twin.ending()))
            .unwrap_or(Twin::BothListed)
    }
}

/// What a finding says about two spellings of one name.
pub fn collision_detail(one: &str, other: &str, twin: Twin) -> String {
    let (first, second) = shown(one, other);
    format!(
        "{first} and {second} are one name where a file system ignores {}; {}",
        ignored(one, other),
        twin.ending()
    )
}

/// Whether a set of names holds `name` as a file or as a folder.
fn holds(names: &BTreeSet<String>, name: &str) -> bool {
    names.contains(name)
        || names
            .range(format!("{name}/")..)
            .next()
            .is_some_and(|n| n.starts_with(name) && n[name.len()..].starts_with('/'))
}

fn within<'a>(path: &str, directories: &'a BTreeSet<String>) -> Option<&'a String> {
    directories.iter().find(|d| {
        path.strip_prefix(d.as_str())
            .is_some_and(|r| r.starts_with('/'))
    })
}

impl Corpus {
    pub fn reading(&self, path: &str) -> Option<&Reading> {
        self.readings.get(path).map(Arc::as_ref)
    }

    /// Standing belongs to a snapshot: a plan's last slice can finish without a plan edit.
    pub fn standing(&self, doc: &Document) -> Standing {
        match doc.role() {
            Role::Slice if doc.state().is_some_and(SliceState::is_finished) => Standing::Finished,
            Role::Plan => {
                let docs = states::inputs(&self.readings);
                let slices = states::slices_of(&docs, doc.path());
                let known: Option<Vec<_>> = slices.iter().map(|s| s.state()).collect();
                known.as_deref().map_or(Standing::Active, plan_standing)
            }
            _ => Standing::Active,
        }
    }

    /// Whether the path holds a document no problem rejects.
    pub fn admitted(&self, path: &str) -> bool {
        matches!(self.reading(path), Some(Reading::Document(_)))
            && self
                .problems
                .get(path)
                .is_none_or(|found| found.iter().all(|p| p.effect() != Effect::Reject))
    }

    /// The admitted documents.
    pub fn documents(&self) -> impl Iterator<Item = &Document> {
        self.readings
            .iter()
            .filter(|(p, _)| self.admitted(p))
            .filter_map(|(_, r)| r.document())
    }

    pub fn exists(&self, path: &str) -> bool {
        self.readings.contains_key(path)
            || self.others.contains_key(path)
            || self.outside.contains_key(path)
    }

    /// Every listed name a link resolves to.
    pub fn names(&self) -> &BTreeSet<String> {
        &self.names
    }

    /// The first folder of `path`, or the path itself, that is one with another name, listed or
    /// held by Git alone, where a file system ignores case, with the other spellings.
    pub fn twins(&self, path: &str) -> Option<(&str, &BTreeSet<String>)> {
        prefixes(path).find_map(|prefix| {
            self.twins
                .get_key_value(prefix)
                .map(|(mine, others)| (mine.as_str(), others))
        })
    }

    /// How `mine`, a name or a folder the work tree lists, stands with its other spelling.
    pub fn twin(&self, mine: &str, other: &str) -> Twin {
        if holds(&self.names, other) {
            Twin::BothListed
        } else if holds(&self.tracked, mine) {
            Twin::BothInGit
        } else {
            Twin::NotRecorded
        }
    }

    /// No path outside the layout and no rejected document.
    pub fn clean(&self) -> bool {
        self.outside.is_empty()
            && self
                .problems
                .values()
                .flatten()
                .all(|p| p.effect() != Effect::Reject)
    }

    /// The corpus with each written path at its new reading, and each path mapped to `None`
    /// removed.
    pub fn replace(&self, written: &BTreeMap<String, Option<Arc<Reading>>>) -> Corpus {
        self.replace_existing(written, |path| self.exists(path))
    }

    fn replace_existing(
        &self,
        written: &BTreeMap<String, Option<Arc<Reading>>>,
        existed_before: impl Fn(&str) -> bool,
    ) -> Corpus {
        let mut readings = self.readings.clone();
        let mut others = self.others.clone();
        for (path, item) in written {
            readings.remove(path);
            others.remove(path);
            if let Some(item) = item {
                readings.insert(path.clone(), item.clone());
            }
        }
        let unreadable = self
            .unreadable
            .iter()
            .filter(|p| !written.contains_key(*p))
            .cloned()
            .collect();
        judged(
            readings,
            others,
            self.outside.clone(),
            unreadable,
            Listing {
                closed: self.closed.clone(),
                hidden: self.hidden.clone(),
                tracked: self.tracked.clone(),
            },
            self.rules.clone(),
            existed_before,
        )
    }
}

fn unjudged_of(
    readings: &BTreeMap<String, Arc<Reading>>,
    unreadable: &BTreeSet<String>,
    closed: &BTreeSet<String>,
) -> BTreeMap<String, Vec<String>> {
    let placed: BTreeMap<String, Place> = readings
        .iter()
        .map(|(p, r)| (p.clone(), r.place().clone()))
        .collect();
    let mut found = BTreeMap::new();
    for (path, reading) in readings {
        let Some(doc) = reading.document() else {
            continue;
        };
        let mut entries: BTreeSet<String> = lint::judgement_inputs(&doc.place, Some(doc), &placed)
            .into_iter()
            .filter_map(|i| {
                if unreadable.contains(&i) {
                    Some(i)
                } else {
                    within(&i, closed).cloned()
                }
            })
            .collect();
        entries.extend(
            closed
                .iter()
                .filter(|d| lint::could_hold_input(d, &doc.place))
                .cloned(),
        );
        if !entries.is_empty() {
            found.insert(path.clone(), entries.into_iter().collect());
        }
    }
    found
}

/// What a listing knows beside the files it read: the directories it could not list, the hidden
/// entries it skipped, and the names Git holds at `HEAD`.
struct Listing {
    closed: BTreeSet<String>,
    hidden: BTreeSet<String>,
    tracked: BTreeSet<String>,
}

fn judged(
    readings: BTreeMap<String, Arc<Reading>>,
    others: BTreeMap<String, Place>,
    outside: BTreeMap<String, Problem>,
    unreadable: BTreeSet<String>,
    listing: Listing,
    rules: Arc<JudgeRules>,
    existed_before: impl Fn(&str) -> bool,
) -> Corpus {
    let Listing {
        closed,
        hidden,
        tracked,
    } = listing;
    let limits = rules.size_limits();
    let own: BTreeMap<String, Vec<Problem>> = readings
        .iter()
        .map(|(path, r)| {
            let max = if existed_before(path) {
                limits.existing_max
            } else {
                limits.max
            };
            (path.clone(), lint::reading_problems(r, max))
        })
        .collect();
    let names: BTreeSet<String> = readings
        .keys()
        .chain(others.keys())
        .chain(outside.keys())
        .chain(unreadable.iter())
        .filter(|p| !hidden.contains(*p) && within(p, &hidden).is_none())
        .cloned()
        .collect();
    let unjudged = if unreadable.is_empty() && closed.is_empty() {
        BTreeMap::new()
    } else {
        unjudged_of(&readings, &unreadable, &closed)
    };
    let twins = twins_of(names.iter().chain(&tracked));
    let mut corpus = Corpus {
        readings,
        others,
        outside,
        problems: own,
        unreadable,
        closed,
        hidden,
        unjudged,
        rules,
        names,
        tracked,
        twins,
    };
    let mut added: Vec<(String, Vec<Problem>)> = Vec::new();
    for (path, reading) in &corpus.readings {
        if let Some(doc) = reading.document()
            && !corpus.unjudged.contains_key(path)
        {
            added.push((path.clone(), lint::corpus_problems(&corpus, doc)));
        }
    }
    for problem in super::rule_parts::membership_problems(&corpus) {
        corpus
            .problems
            .entry(problem.path.clone())
            .or_default()
            .push(problem);
    }
    for (path, found) in added {
        corpus.problems.entry(path).or_default().extend(found);
    }
    corpus
}

/// Reads and judges every listed file.
pub fn survey(
    entries: impl IntoIterator<Item = (String, Source)>,
    rules: Arc<JudgeRules>,
) -> Corpus {
    survey_listing(
        entries,
        BTreeSet::new(),
        BTreeSet::new(),
        BTreeSet::new(),
        rules,
    )
}

/// [`survey`] of a walk that also found directories it could not list (`closed`) and hidden
/// entries it skipped (`hidden`), with the names Git holds at `HEAD` (`tracked`): a name the
/// walk does not list still counts when two spellings are compared.
pub fn survey_listing(
    entries: impl IntoIterator<Item = (String, Source)>,
    closed: BTreeSet<String>,
    hidden: BTreeSet<String>,
    tracked: BTreeSet<String>,
    rules: Arc<JudgeRules>,
) -> Corpus {
    let mut readings = BTreeMap::new();
    let mut others = BTreeMap::new();
    let mut outside = BTreeMap::new();
    let mut unreadable = BTreeSet::new();
    for (name, source) in entries {
        let placed = match place(&name) {
            Ok(placed) => placed,
            Err(e) => {
                outside.insert(
                    name.clone(),
                    Problem::new(Code::PathSyntax, &name, e.to_string()),
                );
                continue;
            }
        };
        match placed.kind {
            FileKind::OutsideLayout => {
                outside.insert(
                    name.clone(),
                    Problem::new(
                        Code::OutsideLayout,
                        &name,
                        if super::path::part_location(&name).is_some() {
                            "a rule parts folder holds only directly listed Markdown files"
                        } else {
                            "a Markdown file outside every area"
                        },
                    ),
                );
            }
            FileKind::NotDocument => {
                others.insert(placed.path.clone(), placed);
            }
            FileKind::Document => {
                let path = placed.path.clone();
                let read = match source {
                    Source::Bytes(data) => reading(placed, &data),
                    Source::Unreadable(detail) => {
                        unreadable.insert(path.clone());
                        Reading::Rejected(Rejected {
                            place: placed,
                            revision: None,
                            text: None,
                            body: None,
                            problems: vec![Problem::new(Code::Unreadable, &path, detail)],
                        })
                    }
                };
                readings.insert(path, Arc::new(read));
            }
        }
    }
    judged(
        readings,
        others,
        outside,
        unreadable,
        Listing {
            closed,
            hidden,
            tracked,
        },
        rules,
        |_| true,
    )
}

/// The judgement of a change set.
#[derive(Debug, Clone, Default)]
pub struct Verdict {
    /// Whether fewer documents are isolated or fewer anchor targets are broken.
    pub links_repaired: bool,
    /// The written documents that read.
    pub documents: BTreeMap<String, Document>,
    /// The refusing problems the change set adds anywhere in the corpus, and every rejecting
    /// problem of a written document; any one refuses the whole change set.
    pub problems: Vec<Problem>,
    /// The REPORT problems of the written documents.
    pub reported: Vec<Problem>,
    /// The refusing problems of the written documents the corpus already had; they refuse nothing.
    pub existing: Vec<Problem>,
    /// Each written document, and each removed one at its prior place, whose judgement reads an
    /// entry Core cannot open.
    pub unjudged: BTreeMap<String, Vec<String>>,
    /// Every kind of change of each path the role cards name.
    pub kinds: BTreeMap<String, BTreeSet<ApprovalKind>>,
    /// Soft-size advisories and information for the written documents.
    pub size: super::size::SizeReport,
    /// The paths each written document is deleted at.
    pub deleted: Vec<String>,
}

impl Verdict {
    /// Whether nothing refuses the change set.
    pub fn accepted(&self) -> bool {
        self.problems.is_empty() && self.unjudged.is_empty()
    }

    /// The changes that need the owner's approval, including loss of dated evidence.
    pub fn gated_approvals(&self) -> BTreeMap<String, BTreeSet<ApprovalKind>> {
        let mut found: BTreeMap<String, BTreeSet<ApprovalKind>> = BTreeMap::new();
        for (path, kinds) in &self.kinds {
            let gated: BTreeSet<ApprovalKind> =
                kinds.iter().copied().filter(|k| k.is_gated()).collect();
            if !gated.is_empty() {
                found.entry(path.clone()).or_default().extend(gated);
            }
        }
        for path in &self.deleted {
            found
                .entry(path.clone())
                .or_default()
                .insert(ApprovalKind::Deletion);
        }
        found
    }
}

/// The standing problems by identity, with the largest quantity each one has.
pub fn stood<'a>(
    problems: impl IntoIterator<Item = &'a Problem>,
) -> BTreeMap<ProblemKey, Option<usize>> {
    let mut stood: BTreeMap<ProblemKey, Option<usize>> = BTreeMap::new();
    for problem in problems {
        let key = problem.key();
        let quantity = problem.quantity;
        let value = match stood.get(&key) {
            // A missing quantity on either side takes the newer one.
            None | Some(None) => quantity,
            Some(Some(q)) => quantity.map(|n| n.max(*q)),
        };
        stood.insert(key, value);
    }
    stood
}

/// Whether a problem stood before at no smaller quantity.
pub fn existing(problem: &Problem, stood: &BTreeMap<ProblemKey, Option<usize>>) -> bool {
    match stood.get(&problem.key()) {
        None => false,
        Some(None) => true,
        Some(Some(q)) => problem.quantity.is_none_or(|n| n <= *q),
    }
}

fn dedup(problems: Vec<Problem>) -> Vec<Problem> {
    let mut seen = BTreeSet::new();
    problems
        .into_iter()
        .filter(|p| seen.insert(p.clone()))
        .collect()
}

/// Judges a change set against a corpus. `changes` maps each path to its new bytes, `None` to
/// delete it; `started` tells for each slice held before the change whether it has started;
/// `successors` names the document each retired one is succeeded by, `moves` where each moved
/// one goes.
pub fn check_candidate(
    changes: &[(String, Option<Vec<u8>>)],
    corpus: &Corpus,
    started: &dyn Fn(&str) -> bool,
    successors: &BTreeMap<String, String>,
    moves: &BTreeMap<String, String>,
) -> Verdict {
    check_candidate_with_blanks(
        changes,
        corpus,
        started,
        successors,
        moves,
        &BTreeSet::new(),
    )
    .0
}

/// Blanking keeps a file in the index, but is a deletion for the other document and governance checks.
/// Return the very corpus judged here so a timer need not parse or compose it a second time.
pub(crate) fn check_candidate_with_blanks(
    changes: &[(String, Option<Vec<u8>>)],
    corpus: &Corpus,
    started: &dyn Fn(&str) -> bool,
    successors: &BTreeMap<String, String>,
    moves: &BTreeMap<String, String>,
    blanked: &BTreeSet<String>,
) -> (Verdict, Corpus) {
    let mut problems: Vec<Problem> = Vec::new();
    let mut written: BTreeMap<String, Option<Arc<Reading>>> = BTreeMap::new();
    for (name, data) in changes {
        let placed = match place(name) {
            Ok(placed) => placed,
            Err(e) => {
                problems.push(Problem::new(Code::PathSyntax, name, e.to_string()));
                continue;
            }
        };
        if placed.kind != FileKind::Document {
            problems.push(Problem::new(
                Code::NotWritable,
                &placed.path,
                match placed.kind {
                    FileKind::OutsideLayout => {
                        "a path outside the document layout is never written"
                    }
                    _ => "a file that is not a document is never written",
                },
            ));
            continue;
        }
        if data.is_none() && corpus.reading(&placed.path).is_none() {
            problems.push(Problem::new(
                Code::NotWritable,
                &placed.path,
                "no document is at the path to delete",
            ));
            continue;
        }
        let path = placed.path.clone();
        written.insert(path, data.as_ref().map(|d| Arc::new(reading(placed, d))));
    }

    // A move carries the source document and its standing to the destination.
    let moved_to: BTreeSet<&str> = moves
        .iter()
        .filter(|(from, _)| corpus.exists(from) && matches!(written.get(*from), Some(None)))
        .map(|(_, to)| to.as_str())
        .collect();
    let existed_before = |path: &str| corpus.exists(path) || moved_to.contains(path);
    let mut after = corpus.replace_existing(&written, existed_before);
    let previously_isolated = super::isolation::in_corpus(corpus);
    let isolated = super::isolation::in_corpus(&after);
    let mut links_repaired = isolated.len() < previously_isolated.len();
    for path in isolated {
        let edited = written.contains_key(&path)
            && corpus.reading(&path).and_then(Reading::revision)
                != after.reading(&path).and_then(Reading::revision);
        if edited || !previously_isolated.contains(&path) {
            problems.push(Problem::new(
                Code::OrphanNote,
                path,
                format!(
                    "No body link leads to or from another document. {}",
                    super::isolation::REPAIR
                ),
            ));
        }
    }

    if !blanked.is_empty() {
        for path in blanked {
            // The blank bytes are still published. Check their size and, for a rule
            // part, its membership even if the request also edits the parent's list.
            let part = super::path::part_location(path).is_some();
            let prior = stood(corpus.problems.get(path).into_iter().flatten());
            problems.extend(
                after
                    .problems
                    .get(path)
                    .into_iter()
                    .flatten()
                    .filter(|p| {
                        if p.code == Code::SizeExceeded {
                            !existing(p, &prior)
                        } else {
                            part
                        }
                    })
                    .cloned(),
            );
            written.insert(path.clone(), None);
        }
        after = corpus.replace_existing(&written, existed_before);
    }
    problems.extend(removed_twins(corpus, &after, &written));
    for (path, successor) in successors {
        let previous = corpus.reading(path);
        if let Some(previous) = previous
            && let Some(role) = previous.place().role
            && PLAN_WORK.contains(&role)
        {
            problems.push(
                Problem::new(
                    Code::RetirementNotAllowed,
                    path,
                    format!("a {role} is cancelled, never retired"),
                )
                .constraint(successor.clone()),
            );
        } else if !matches!(after.reading(successor), Some(Reading::Document(_))) {
            problems.push(
                Problem::new(
                    Code::SuccessorMissing,
                    path,
                    format!("the successor {successor} is no document after the change"),
                )
                .constraint(successor.clone()),
            );
        }
    }
    let moved_copies: Vec<Problem> = moves
        .iter()
        .flat_map(|(old, new)| {
            corpus
                .problems
                .get(old)
                .into_iter()
                .flatten()
                .map(|p| Problem {
                    path: new.clone(),
                    ..p.clone()
                })
        })
        .collect();
    let had = stood(
        corpus
            .problems
            .values()
            .flatten()
            .chain(moved_copies.iter()),
    );
    let mut reported = Vec::new();
    let mut existing_found = Vec::new();
    // Broken anchors are judged here, against the corpus before the change, and not as corpus
    // problems: `health` reports the ones a person left in the Vault as advisories, from the
    // index, while a change set may neither add one nor break a link another document holds.
    let mut destinations = successors.clone();
    destinations.extend(moves.iter().map(|(k, v)| (k.clone(), v.clone())));
    let original_anchors = super::anchors::in_corpus(corpus);
    let had_anchors =
        stood(super::anchors::baseline(&original_anchors, moves, &destinations).iter());
    let broken_anchors = super::anchors::in_corpus(&after);
    links_repaired |= broken_anchors.len() < original_anchors.len();
    for broken in broken_anchors {
        let problem = broken.problem;
        if !existing(&problem, &had_anchors) {
            problems.push(problem);
        } else if written.contains_key(&problem.path) {
            existing_found.push(problem);
        }
    }
    for (path, found) in &after.problems {
        let is_written = written.contains_key(path);
        for problem in found {
            // A name that collides is a name this change set writes: its own problem says so
            // once, and is not repeated for every document already under the other spelling.
            if problem.code == Code::PathCaseCollision && !is_written {
                continue;
            }
            if problem.effect() == Effect::Report {
                if is_written {
                    reported.push(problem.clone());
                }
            } else if !existing(problem, &had) || (is_written && problem.effect() == Effect::Reject)
            {
                problems.push(problem.clone());
            } else if is_written {
                existing_found.push(problem.clone());
            }
        }
    }

    let before_docs = states::inputs(&corpus.readings);
    let after_docs = states::inputs(&after.readings);
    let began: BTreeMap<String, bool> = written
        .keys()
        .filter(|p| {
            before_docs.get(*p).is_some_and(|h| {
                h.role() == Some(Role::Slice) && h.state() == Some(SliceState::Held)
            })
        })
        .map(|p| (p.clone(), started(p)))
        .collect();
    let rewritten = rewritten(corpus, &written, successors, moves);
    let changed: BTreeSet<String> = written.keys().cloned().collect();
    let gate = order::judge(
        &before_docs,
        &before_docs,
        &BTreeSet::new(),
        &BTreeMap::new(),
    );
    let gate = stood(gate.iter());
    for finding in order::judge(&before_docs, &after_docs, &changed, &began) {
        if !existing(&finding, &gate) {
            problems.push(finding);
        } else if changed.contains(&finding.path) {
            existing_found.push(finding);
        }
    }
    problems.extend(states::judge(
        &before_docs,
        &after_docs,
        &changed,
        &began,
        &rewritten,
    ));

    let documents: BTreeMap<String, Document> = written
        .iter()
        .filter_map(|(p, r)| {
            r.as_ref()
                .and_then(|r| r.document())
                .map(|d| (p.clone(), d.clone()))
        })
        .collect();
    let mut unjudged: BTreeMap<String, Vec<String>> = documents
        .keys()
        .filter_map(|p| after.unjudged.get(p).map(|e| (p.clone(), e.clone())))
        .collect();
    for (path, r) in &written {
        if r.is_none()
            && let Some(entries) = corpus.unjudged.get(path)
        {
            unjudged.insert(path.clone(), entries.clone());
        }
    }
    let kinds = approvals(corpus, &after, &changed, &rewritten);
    let mut size = super::size::SizeReport::default();
    for doc in documents.values() {
        size.check(
            doc.role(),
            doc.path(),
            Some(&doc.header),
            doc.chars(),
            corpus.rules.size_limits(),
            existed_before(doc.path()),
        );
    }
    let deleted = written
        .iter()
        .filter(|(_, r)| r.is_none())
        .map(|(p, _)| p.clone())
        .collect();
    let verdict = Verdict {
        links_repaired,
        documents,
        problems: dedup(problems),
        reported: dedup(reported),
        existing: dedup(existing_found),
        unjudged,
        kinds,
        size,
        deleted,
    };
    (verdict, after)
}

/// A problem for each name a change set creates that is one, where a file system ignores case,
/// with a name the same change set removes. There the two are one directory entry, so publishing
/// the new name and removing the old one would remove the document: a rename that changes only
/// the case goes through another name, in two writes.
fn removed_twins(
    before: &Corpus,
    after: &Corpus,
    written: &BTreeMap<String, Option<Arc<Reading>>>,
) -> Vec<Problem> {
    let gone: BTreeSet<&str> = before
        .names
        .iter()
        .flat_map(|n| prefixes(n))
        .collect::<BTreeSet<&str>>()
        .difference(&after.names.iter().flat_map(|n| prefixes(n)).collect())
        .copied()
        .collect();
    if gone.is_empty() {
        return Vec::new();
    }
    let folded: BTreeMap<String, &str> = gone.iter().map(|g| (fold_name(g), *g)).collect();
    let mut found = Vec::new();
    for (path, reading) in written {
        if reading.is_none() || before.exists(path) {
            continue;
        }
        let twin = prefixes(path).find_map(|mine| {
            folded
                .get(&fold_name(mine))
                .filter(|old| **old != mine)
                .map(|old| (mine, *old))
        });
        if let Some((mine, old)) = twin {
            found.push(
                Problem::new(Code::PathCaseCollision, path, {
                    let (first, second) = shown(mine, old);
                    format!(
                        "{first} and {second} are one name where a file system ignores {}, \
                             and this change set removes the second; rename through another \
                             name, in two writes",
                        ignored(mine, old)
                    )
                })
                .constraint(old.to_owned()),
            );
        }
    }
    found
}

/// The written paths whose new text is exactly their text before the change with the links
/// rewritten to each document the same change set deletes and names a destination for.
fn rewritten(
    corpus: &Corpus,
    written: &BTreeMap<String, Option<Arc<Reading>>>,
    successors: &BTreeMap<String, String>,
    moves: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    let mut destinations = successors.clone();
    destinations.extend(moves.iter().map(|(k, v)| (k.clone(), v.clone())));
    let moved: BTreeMap<String, String> = destinations
        .into_iter()
        .filter(|(old, _)| {
            matches!(written.get(old), Some(None))
                && corpus
                    .reading(old)
                    .and_then(|r| r.place().role)
                    .is_none_or(|role| !PLAN_WORK.contains(&role))
        })
        .collect();
    if moved.is_empty() {
        return BTreeSet::new();
    }
    written
        .iter()
        .filter_map(|(path, r)| {
            let r = r.as_ref()?;
            let previous = corpus.reading(path)?;
            let text = previous.text()?;
            if previous.revision() == r.revision() {
                return None;
            }
            let (out, _) = links::rewrite(path, text, &moved, &link_occurrences(text));
            (Some(out.as_str()) == r.text()).then(|| path.clone())
        })
        .collect()
}

/// Preserve the record's search partition and source standing, not its path or line.
#[derive(Clone, PartialEq, Eq, Hash)]
struct ScopedRecord {
    system: bool,
    finished: bool,
    historical: bool,
    record: evidence::Record,
}

fn records(corpus: &Corpus, path: &str) -> impl Iterator<Item = ScopedRecord> {
    corpus
        .reading(path)
        .and_then(Reading::document)
        .filter(|doc| !doc.evidence.records.is_empty())
        .into_iter()
        .flat_map(|doc| {
            let system = doc.place.area() == Some(Area::System);
            let finished = corpus.standing(doc) == Standing::Finished;
            let historical = evidence::historical_source(doc.role().as_str(), finished);
            doc.evidence
                .records
                .iter()
                .map(move |(_, record)| ScopedRecord {
                    system,
                    finished,
                    historical,
                    record: record.clone(),
                })
        })
}

/// A sourced resolution also preserves the formerly open record. Adding an end date
/// alone to a standing claim needs review: it would silently remove it from the queue.
/// Use the whole request so splitting or moving a note does not look like erasure.
fn retained_records(after: &Corpus, changed: &BTreeSet<String>) -> HashSet<ScopedRecord> {
    let mut kept = HashSet::new();
    for mut item in changed.iter().flat_map(|p| records(after, p)) {
        if item.record.resolution.is_some() {
            kept.insert(item.clone());
            item.record.resolution = None;
            item.record.resolved_source = None;
            kept.insert(item.clone());
            item.record.valid_to = None;
        }
        kept.insert(item);
    }
    kept
}

/// The kinds of change of each changed path that need the principal's approval, as the role cards
/// name them. A path in `rewritten` changed only by the rewrite of its links is no change of a
/// written log.
pub fn approvals(
    before: &Corpus,
    after: &Corpus,
    changed: &BTreeSet<String>,
    rewritten: &BTreeSet<String>,
) -> BTreeMap<String, BTreeSet<ApprovalKind>> {
    let before_docs = states::inputs(&before.readings);
    let after_docs = states::inputs(&after.readings);
    let mut found: BTreeMap<String, BTreeSet<ApprovalKind>> = BTreeMap::new();
    let parents: BTreeMap<_, _> = changed
        .iter()
        .filter_map(|p| states::parent_plan(p).map(|plan| (p, plan)))
        .filter(|(_, plan)| !changed.contains(plan))
        .collect();
    let affected = changed.iter().chain(parents.values()).cloned().collect();
    let kept = std::cell::LazyCell::new(|| retained_records(after, &affected));
    let loses = |path: &String| records(before, path).any(|item| !kept.contains(&item));
    for path in changed {
        let held = before.reading(path);
        let now = after.reading(path);
        let Some(role) = now.or(held).and_then(|r| r.place().role) else {
            continue;
        };
        let kinds = found.entry(path.clone()).or_default();
        if loses(path) || parents.get(path).is_some_and(loses) {
            kinds.insert(ApprovalKind::EvidenceLoss);
        }
        if role == Role::Rules {
            kinds.insert(ApprovalKind::RuleChange);
        }
        if now.is_none() && matches!(role, Role::Plan | Role::Slice) {
            kinds.insert(ApprovalKind::Deletion);
        }
        if role == Role::Log
            && let Some(held) = held
            && !rewritten.contains(path)
            && now.is_none_or(|n| n.revision() != held.revision())
        {
            kinds.insert(ApprovalKind::LogChange);
        }
    }
    for (path, kinds) in states::approvals(&before_docs, &after_docs, changed)
        .into_iter()
        .chain(order::approvals(&before_docs, &after_docs, changed))
    {
        found.entry(path).or_default().extend(kinds);
    }
    found.retain(|_, k| !k.is_empty());
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_fold_across_case_and_unicode_form() {
        assert_eq!(fold_name("Notes/Topic.md"), fold_name("notes/TOPIC.MD"));
        assert_eq!(fold_name("stra\u{df}e"), fold_name("STRASSE"));
        assert_eq!(fold_name("cafe\u{301}.md"), fold_name("caf\u{e9}.md"));
        assert_eq!(fold_name("Caf\u{c9}"), fold_name("cafe\u{301}"));
        assert_ne!(fold_name("Notes/a.md"), fold_name("Notes/b.md"));
        assert_eq!(
            prefixes("a/b/c.md").collect::<Vec<_>>(),
            ["a", "a/b", "a/b/c.md"]
        );
    }

    #[test]
    fn a_collision_names_what_the_two_spellings_differ_by() {
        assert_eq!(
            collision_detail("Notes/Topic.md", "Notes/topic.md", Twin::BothListed),
            "\"Notes/Topic.md\" and \"Notes/topic.md\" are one name where a file system ignores \
             case; a Vault holds only one of them"
        );
        let renamed = collision_detail("Projects/Acme", "Projects/acme", Twin::NotRecorded);
        assert_eq!(
            renamed,
            "\"Projects/Acme\" and \"Projects/acme\" are one name where a file system ignores \
             case; the work tree lists the first and Git holds the second"
        );
        assert_eq!(Twin::of(&renamed), Twin::NotRecorded);
        let both = collision_detail("Notes/topic.md", "Notes/Topic.md", Twin::BothInGit);
        assert!(both.ends_with("Git holds both and the work tree has one file for the two"));
        assert_eq!(Twin::of(&both), Twin::BothInGit);
        assert_eq!(
            Twin::of(&collision_detail("a", "A", Twin::BothListed)),
            Twin::BothListed
        );
        // Two spellings that print alike are shown by their code points.
        assert_eq!(
            collision_detail(
                "Notes/caf\u{e9}.md",
                "Notes/cafe\u{301}.md",
                Twin::BothListed
            ),
            "\"Notes/caf\\u{e9}.md\" and \"Notes/cafe\\u{301}.md\" are one name where a file \
             system ignores Unicode form; a Vault holds only one of them"
        );
    }

    #[test]
    fn twins_list_each_spelling_with_the_others() {
        let names: BTreeSet<String> = ["Notes/a.md", "Notes/Topic/x.md", "Notes/topic/y.md"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let twins = twins_of(&names);
        assert_eq!(
            twins.keys().map(String::as_str).collect::<Vec<_>>(),
            ["Notes/Topic", "Notes/topic"]
        );
        assert_eq!(
            twins["Notes/Topic"],
            BTreeSet::from(["Notes/topic".to_owned()])
        );
    }
}
