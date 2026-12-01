//! The change-set judge refuses a broken heading or block anchor a change set adds or worsens,
//! outbound in a written document or inbound in a document that links to one it changes, and
//! leaves alone the broken anchors the Vault already holds.

use std::collections::BTreeMap;
use std::sync::Arc;

use sb_core::documents::{
    Code, Corpus, JudgeRules, Problem, Source, Verdict, check_candidate, survey,
};

const TARGET: &str = "Notes/target.md";
const TARGET_TEXT: &str = "# Target\n\nA synthetic target note.\n\n## Present\n\nA section.\n\n\
### Deep\n\nA nested section.\n\nA paragraph with a block id. ^kept-block\n";

fn corpus(files: &[(&str, &str)]) -> Corpus {
    let mut entries: Vec<(String, Source)> = vec![(
        "PRINCIPAL.md".to_owned(),
        Source::Bytes(b"# Principal\n\nOperating principles.\n".to_vec()),
    )];
    entries.extend(
        files
            .iter()
            .map(|(p, t)| ((*p).to_owned(), Source::Bytes(t.as_bytes().to_vec()))),
    );
    survey(entries, Arc::new(JudgeRules::default()))
}

fn judge_with(
    corpus: &Corpus,
    changes: &[(&str, Option<&str>)],
    successors: &[(&str, &str)],
    moves: &[(&str, &str)],
) -> Verdict {
    let changes: Vec<(String, Option<Vec<u8>>)> = changes
        .iter()
        .map(|(p, t)| ((*p).to_owned(), t.map(|t| t.as_bytes().to_vec())))
        .collect();
    let map = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
            .collect()
    };
    check_candidate(&changes, corpus, &|_| false, &map(successors), &map(moves))
}

fn judge(corpus: &Corpus, changes: &[(&str, Option<&str>)]) -> Verdict {
    judge_with(corpus, changes, &[], &[])
}

fn anchors(found: &[Problem]) -> Vec<(&str, &str, Option<usize>)> {
    found
        .iter()
        .filter(|p| p.code == Code::BrokenAnchor)
        .map(|p| {
            (
                p.path.as_str(),
                p.constraint.as_deref().unwrap_or(""),
                p.quantity,
            )
        })
        .collect()
}

fn caller(links: &str) -> String {
    format!("# Caller\n\nA synthetic caller note.\n\n{links}\n")
}

#[test]
fn valid_anchors_pass() {
    let base = corpus(&[(TARGET, TARGET_TEXT)]);
    let text = caller(
        "See [[Notes/target#Present]], [[Notes/target#Present#Deep]], \
         [[Notes/target#Target]], [[Notes/target#^kept-block]] and [[#Caller]].",
    );
    let verdict = judge(&base, &[("Notes/caller.md", Some(&text))]);
    assert!(verdict.accepted(), "{:?}", verdict.problems);
}

#[test]
fn outbound_broken_anchors_are_refused() {
    let base = corpus(&[(TARGET, TARGET_TEXT)]);
    for (link, constraint) in [
        ("[[Notes/target#Missing]]", "Notes/target#Missing"),
        (
            "[[Notes/target#Present#Missing]]",
            "Notes/target#Present#Missing",
        ),
        ("[[Notes/target#Deep#Present]]", "Notes/target#Deep#Present"),
        (
            "[[Notes/target#^missing-block]]",
            "Notes/target#^missing-block",
        ),
        ("[[#Missing]]", "#Missing"),
    ] {
        let text = caller(&format!("See [[Notes/target]] and {link}."));
        let verdict = judge(&base, &[("Notes/caller.md", Some(&text))]);
        assert!(!verdict.accepted(), "{link}");
        assert_eq!(
            anchors(&verdict.problems),
            [("Notes/caller.md", constraint, Some(1))],
            "{link}"
        );
        let problem = &verdict.problems[0];
        assert_eq!(problem.line, Some(5));
        assert!(problem.detail.contains(link), "{}", problem.detail);
        assert!(problem.detail.contains("drop the anchor"));
        assert!(problem.detail.contains("resolves to Notes/"));
    }
}

#[test]
fn occurrences_of_one_broken_anchor_are_counted() {
    let base = corpus(&[(TARGET, TARGET_TEXT)]);
    let text = caller("See [[Notes/target#Gone]], [[Notes/target#Gone|again]] and [[#Nowhere]].");
    let verdict = judge(&base, &[("Notes/caller.md", Some(&text))]);
    let mut found = anchors(&verdict.problems);
    found.sort();
    assert_eq!(
        found,
        [
            ("Notes/caller.md", "#Nowhere", Some(1)),
            ("Notes/caller.md", "Notes/target#Gone", Some(2)),
        ]
    );
}

#[test]
fn renaming_or_removing_a_linked_heading_or_block_is_refused() {
    let held = caller(
        "See [[Notes/target#Present]], [[Notes/target#Present#Deep]] and [[Notes/target#^kept-block]].",
    );
    let base = corpus(&[(TARGET, TARGET_TEXT), ("Notes/caller.md", &held)]);
    assert!(judge(&base, &[]).accepted());
    for (from, to, constraints) in [
        (
            "## Present",
            "## Renamed",
            vec!["Notes/target#Present", "Notes/target#Present#Deep"],
        ),
        ("### Deep", "### Shallow", vec!["Notes/target#Present#Deep"]),
        (" ^kept-block", "", vec!["Notes/target#^kept-block"]),
    ] {
        let text = TARGET_TEXT.replace(from, to);
        let verdict = judge(&base, &[(TARGET, Some(&text))]);
        assert!(!verdict.accepted(), "{from}");
        let mut found: Vec<&str> = anchors(&verdict.problems)
            .into_iter()
            .map(|(path, constraint, _)| {
                assert_eq!(path, "Notes/caller.md");
                constraint
            })
            .collect();
        found.sort();
        assert_eq!(found, constraints, "{from}");
        assert!(verdict.existing.is_empty());
    }
}

#[test]
fn a_log_that_links_to_a_renamed_heading_refuses_the_rename() {
    let log = "Projects/acme/logs/2026-01-02-decision.md";
    let log_text = "# Decision\n\nA synthetic decision record.\n\nSee [[Notes/target#Present]].\n";
    let base = corpus(&[(TARGET, TARGET_TEXT), (log, log_text)]);
    let text = TARGET_TEXT.replace("## Present", "## Renamed");
    let verdict = judge(&base, &[(TARGET, Some(&text))]);
    assert_eq!(
        anchors(&verdict.problems),
        [(log, "Notes/target#Present", Some(1))]
    );
}

#[test]
fn a_heading_renamed_with_every_caller_in_one_change_set_passes() {
    let held = caller("See [[Notes/target#Present]].");
    let base = corpus(&[(TARGET, TARGET_TEXT), ("Notes/caller.md", &held)]);
    let target = TARGET_TEXT.replace("## Present", "## Renamed");
    let updated = caller("See [[Notes/target#Renamed]].");
    let verdict = judge(
        &base,
        &[(TARGET, Some(&target)), ("Notes/caller.md", Some(&updated))],
    );
    assert!(verdict.accepted(), "{:?}", verdict.problems);
    // A caller that drops the anchor in the same change set heals it too.
    let dropped = caller("See [[Notes/target]].");
    let verdict = judge(
        &base,
        &[(TARGET, Some(&target)), ("Notes/caller.md", Some(&dropped))],
    );
    assert!(verdict.accepted(), "{:?}", verdict.problems);
}

#[test]
fn a_broken_anchor_already_held_blocks_nothing_but_its_worsening() {
    let held = caller("See [[Notes/target#Gone]].");
    let base = corpus(&[(TARGET, TARGET_TEXT), ("Notes/caller.md", &held)]);
    // An unrelated document is written: the held broken anchor is neither refused nor reported.
    let other = caller("Another note on [[Notes/target#Present]].").replace("Caller", "Other");
    let verdict = judge(&base, &[("Notes/other.md", Some(&other))]);
    assert!(verdict.accepted(), "{:?}", verdict.problems);
    assert!(anchors(&verdict.existing).is_empty());
    // The target is edited without touching the anchor's absence.
    let target = TARGET_TEXT.replace("A section.", "A section, edited.");
    let verdict = judge(&base, &[(TARGET, Some(&target))]);
    assert!(verdict.accepted(), "{:?}", verdict.problems);
    // The caller is edited elsewhere: the broken anchor stands as existing.
    let edited = held.replace(
        "A synthetic caller note.",
        "A synthetic caller note, edited.",
    );
    let verdict = judge(&base, &[("Notes/caller.md", Some(&edited))]);
    assert!(verdict.accepted(), "{:?}", verdict.problems);
    assert_eq!(
        anchors(&verdict.existing),
        [("Notes/caller.md", "Notes/target#Gone", Some(1))]
    );
    // Another occurrence of the same broken anchor worsens it.
    let worse = caller("See [[Notes/target#Gone]] and [[Notes/target#Gone|twice]].");
    let verdict = judge(&base, &[("Notes/caller.md", Some(&worse))]);
    assert_eq!(
        anchors(&verdict.problems),
        [("Notes/caller.md", "Notes/target#Gone", Some(2))]
    );
}

#[test]
fn a_moved_document_keeps_the_broken_anchors_it_held_and_was_held_by() {
    let held = caller("See [[Notes/target#Gone]] and [[#Nowhere]].");
    let base = corpus(&[(TARGET, TARGET_TEXT), ("Notes/caller.md", &held)]);
    // The target moves; the caller is rewritten to the new path.
    let rewritten = held.replace("Notes/target#Gone", "Notes/moved#Gone");
    let verdict = judge_with(
        &base,
        &[
            ("Notes/moved.md", Some(TARGET_TEXT)),
            (TARGET, None),
            ("Notes/caller.md", Some(&rewritten)),
        ],
        &[],
        &[(TARGET, "Notes/moved.md")],
    );
    assert!(verdict.accepted(), "{:?}", verdict.problems);
    // The caller moves with its broken anchors.
    let verdict = judge_with(
        &base,
        &[
            ("Notes/caller-moved.md", Some(&held)),
            ("Notes/caller.md", None),
        ],
        &[],
        &[("Notes/caller.md", "Notes/caller-moved.md")],
    );
    assert!(verdict.accepted(), "{:?}", verdict.problems);
    assert_eq!(anchors(&verdict.existing).len(), 2);
}

#[test]
fn a_successor_without_the_linked_heading_is_refused() {
    let held = caller("See [[Notes/target#Present]].");
    let base = corpus(&[(TARGET, TARGET_TEXT), ("Notes/caller.md", &held)]);
    let successor = "# Successor\n\nA synthetic successor note.\n\n## Other\n\nText.\n";
    let rewritten = held.replace("Notes/target#Present", "Notes/successor#Present");
    let verdict = judge_with(
        &base,
        &[
            ("Notes/successor.md", Some(successor)),
            (TARGET, None),
            ("Notes/caller.md", Some(&rewritten)),
        ],
        &[(TARGET, "Notes/successor.md")],
        &[],
    );
    assert_eq!(
        anchors(&verdict.problems),
        [("Notes/caller.md", "Notes/successor#Present", Some(1))]
    );
}

#[test]
fn a_target_that_is_no_document_has_no_anchor_to_break() {
    let base = corpus(&[
        (TARGET, TARGET_TEXT),
        ("Notes/views.base", "views:\n  - type: table\n"),
    ]);
    let text = caller("See [[Notes/target]] and [[Notes/views.base#Anything]].");
    let verdict = judge(&base, &[("Notes/caller.md", Some(&text))]);
    assert!(verdict.accepted(), "{:?}", verdict.problems);
}

#[test]
fn deleting_a_linked_document_is_an_unresolved_link_not_a_broken_anchor() {
    let held = caller("See [[Notes/target#Present]] and [[PRINCIPAL]].");
    let base = corpus(&[(TARGET, TARGET_TEXT), ("Notes/caller.md", &held)]);
    let verdict = judge(&base, &[(TARGET, None)]);
    assert!(anchors(&verdict.problems).is_empty());
    assert!(
        verdict
            .problems
            .iter()
            .any(|p| p.code == Code::LinkUnresolved && p.path == "Notes/caller.md"),
        "{:?}",
        verdict.problems
    );
}

#[test]
fn an_unreadable_document_is_never_judged_for_anchors() {
    let mut entries: Vec<(String, Source)> = vec![
        (
            TARGET.to_owned(),
            Source::Bytes(TARGET_TEXT.as_bytes().to_vec()),
        ),
        (
            "Notes/locked.md".to_owned(),
            Source::Unreadable("Notes/locked.md cannot be opened: permission denied".into()),
        ),
    ];
    entries.push((
        "PRINCIPAL.md".to_owned(),
        Source::Bytes(b"# Principal\n\nOperating principles.\n".to_vec()),
    ));
    let base = survey(entries, Arc::new(JudgeRules::default()));
    // A heading of the target is renamed while a document Core cannot read may link to it:
    // the unreadable one is no reading to judge, so nothing refuses on its behalf.
    let text = TARGET_TEXT.replace("## Present", "## Renamed");
    let verdict = judge(&base, &[(TARGET, Some(&text))]);
    assert!(
        anchors(&verdict.problems).is_empty(),
        "{:?}",
        verdict.problems
    );
    // A document that links to the unreadable one is unjudged, never refused for an anchor.
    let linked = caller("See [[Notes/target]] and [[Notes/locked#Anything]].");
    let verdict = judge(&base, &[("Notes/caller.md", Some(&linked))]);
    assert!(
        anchors(&verdict.problems).is_empty(),
        "{:?}",
        verdict.problems
    );
    assert!(verdict.unjudged.contains_key("Notes/caller.md"));
}
