//! Heading and block anchors of resolved links.
//!
//! The index ([`crate::index::sync`]) and the judge of a change set
//! ([`super::corpus::check_candidate`]) call the same [`anchor_valid`], so a link `write` and
//! `propose` let through never reads as a broken anchor in `health` for the same bytes.

use std::collections::BTreeMap;

use super::links::{self, Edge};
use super::types::{Code, Problem};
use super::{Corpus, Document};

/// Whether `anchor` names a heading or a block of the resolved target of a link in `source`:
/// `#Heading`, a nested `#A#B`, the title, or `^block-id` at the end of a line. A link that
/// does not resolve, or whose target is no parsed document (a `.base` file, a rejected or
/// unreadable one), has no anchor to break and counts as valid.
pub fn anchor_valid(
    corpus: &Corpus,
    source: &Document,
    resolved: Option<&str>,
    anchor: &str,
) -> bool {
    let target = match resolved {
        None => return true,
        Some(path) if path == source.path() => Some(source),
        Some(path) => corpus.reading(path).and_then(|r| r.document()),
    };
    let Some(target) = target else {
        return true;
    };
    if let Some(block) = anchor.strip_prefix('^') {
        return target
            .text
            .lines()
            .any(|l| l.trim_end().ends_with(&format!("^{block}")));
    }
    !target.body.anchored(anchor).is_empty()
        || target.body.title().is_some_and(|t| t.text == anchor)
}

/// The repair a `broken_anchor` problem names.
pub(super) const REPAIR: &str = "point the anchor at a heading or ^block-id the target has, \
    add that heading or block to the target in the same change set, or drop the anchor";

/// One broken anchor of a document, grouped by place, target and anchor.
#[derive(Debug, Clone)]
pub(super) struct Broken {
    pub problem: Problem,
    /// The path the link resolves to.
    pub resolved: String,
    /// The target as written, empty for a self-anchor.
    pub target: String,
    pub anchor: String,
}

/// The constraint of a `broken_anchor` problem: the link's target and anchor as written.
pub(super) fn constraint(target: &str, anchor: &str) -> String {
    format!("{target}#{anchor}")
}

/// The occurrences of one broken anchor in a document: where the link stands, its target as
/// written and its anchor, with the first occurrence and how many there are.
struct Group {
    place: Option<String>,
    target: String,
    anchor: String,
    first: Edge,
    resolved: String,
    count: usize,
}

fn of_document(corpus: &Corpus, doc: &Document) -> Vec<Broken> {
    let mut groups: Vec<Group> = Vec::new();
    for edge in links::edges(doc.path(), &doc.occurrences, corpus.names()) {
        let (Some(anchor), Some(resolved)) = (edge.anchor.as_deref(), edge.resolved()) else {
            continue;
        };
        if anchor_valid(corpus, doc, Some(resolved), anchor) {
            continue;
        }
        let target = edge.target.clone().unwrap_or_default();
        match groups
            .iter_mut()
            .find(|g| g.place == edge.place && g.target == target && g.anchor == anchor)
        {
            Some(group) => group.count += 1,
            None => groups.push(Group {
                place: edge.place.clone(),
                target,
                anchor: anchor.to_owned(),
                resolved: resolved.to_owned(),
                first: edge,
                count: 1,
            }),
        }
    }
    groups
        .into_iter()
        .map(|g| {
            let place_text = match &g.place {
                None => "the body".to_owned(),
                Some(key) => format!("the property {key}"),
            };
            let written = if g.target.is_empty() {
                format!("[[#{}]]", g.anchor)
            } else {
                format!("[[{}#{}]]", g.target, g.anchor)
            };
            let problem = Problem::new(
                Code::BrokenAnchor,
                doc.path(),
                format!(
                    "a link in {place_text} to {written} resolves to {}, which has no heading or \
                     block {:?}; {REPAIR}",
                    g.resolved, g.anchor
                ),
            )
            .at(Some(g.first.line.max(1)))
            .field_opt(g.place)
            .constraint(constraint(&g.target, &g.anchor))
            .quantity(g.count);
            Broken {
                problem,
                resolved: g.resolved,
                target: g.target,
                anchor: g.anchor,
            }
        })
        .collect()
}

/// The broken anchors of every parsed document of a corpus whose judgement reads no entry Core
/// cannot open.
pub(super) fn in_corpus(corpus: &Corpus) -> Vec<Broken> {
    corpus
        .readings
        .iter()
        .filter(|(path, _)| !corpus.unjudged.contains_key(*path))
        .filter_map(|(_, r)| r.document())
        .flat_map(|doc| of_document(corpus, doc))
        .collect()
}

/// The problems a corpus's broken anchors stand for after a change set: each one at its own
/// path and at the path a move takes its document to, with its target as written and as the
/// change set rewrites it to the document a moved or retired target goes to.
pub(super) fn baseline(
    before: &[Broken],
    moves: &BTreeMap<String, String>,
    destinations: &BTreeMap<String, String>,
) -> Vec<Problem> {
    let mut found = Vec::new();
    for broken in before {
        let mut paths = vec![broken.problem.path.clone()];
        paths.extend(moves.get(&broken.problem.path).cloned());
        let mut constraints = vec![broken.problem.constraint.clone()];
        if !broken.target.is_empty()
            && let Some(new) = destinations.get(&broken.resolved)
        {
            constraints.push(Some(constraint(
                &links::rewritten_target(new, &broken.target),
                &broken.anchor,
            )));
        }
        for path in &paths {
            for constraint in &constraints {
                found.push(Problem {
                    path: path.clone(),
                    constraint: constraint.clone(),
                    ..broken.problem.clone()
                });
            }
        }
    }
    found
}
