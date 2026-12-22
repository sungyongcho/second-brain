//! `replace`: a change that names an exact passage of a document at a revision and leaves the
//! rest of the document alone.

mod support;

use sb_core::documents::ApprovalKind;
use sb_core::proposals::{self, ProposeOutcome};
use sb_core::session::SessionIdentity;
use sb_core::turn::request::replace_passages;
use sb_core::turn::{ApprovedVia, Change, Outcome, Passage, RefusalCode};
use support::*;

const LONG: &str = "Notes/long.md";

fn passage(old: &str, new: &str) -> Passage {
    Passage {
        old: old.to_owned(),
        new: new.to_owned(),
    }
}

fn replace(path: &str, revision: &str, passages: &[(&str, &str)]) -> Change {
    Change::Replace {
        path: path.to_owned(),
        revision: revision.to_owned(),
        passages: passages.iter().map(|(o, n)| passage(o, n)).collect(),
    }
}

/// A note of 16,000 characters with one count in the middle.
fn long_note() -> String {
    let line = "Another sentence that says something else about the shelf.\n\n";
    let mut text =
        "# Shelf\n\nWhat stands on the shelf. See [[Notes/embedding-models]].\n\n".to_owned();
    while text.chars().count() < 7_900 {
        text.push_str(line);
    }
    text.push_str("The shelf holds 223 parts in all.\n\n");
    while text.chars().count() + line.len() < 16_000 {
        text.push_str(line);
    }
    text
}

fn fixture() -> Fixture {
    let long = long_note();
    let fx = Fixture::corpus(&[(LONG, long.as_str())]);
    fx.core().index(false).unwrap().unwrap();
    fx
}

#[test]
fn one_number_in_a_long_note_takes_a_small_request() {
    let fx = fixture();
    let before = fx.read(LONG);
    assert!(before.chars().count() > 15_900);
    let req = request(
        "count",
        vec![replace(
            LONG,
            &fx.rev(LONG),
            &[("holds 223 parts", "holds 225 parts")],
        )],
    );
    let sent = req.to_json().to_string();
    assert!(sent.chars().count() < 2_000, "{sent}");
    let first = fx.write(&req);
    let receipt = committed(&first);
    assert_eq!(fx.read(LONG), before.replace("223", "225"));
    assert_eq!(receipt.changed_paths, [LONG]);
    // The receipt names the revision the next change builds on, and a replay names it again.
    assert_eq!(receipt.revisions[LONG], fx.rev(LONG));
    let next = request(
        "door",
        vec![replace(
            LONG,
            &receipt.revisions[LONG],
            &[
                ("# Shelf\n", "# Tall Shelf\n"),
                ("225 parts in all", "225 parts"),
            ],
        )],
    );
    committed(&fx.write(&next));
    assert!(
        fx.read(LONG).starts_with("# Tall Shelf\n") && fx.read(LONG).contains("holds 225 parts.\n")
    );
    let again = fx.write(&req);
    let replayed = committed(&again);
    assert!(replayed.replayed);
    assert_eq!(replayed.revisions, receipt.revisions);
}

#[test]
fn a_passage_that_is_missing_or_not_unique_is_refused() {
    let fx = fixture();
    let (before, head, revision) = (fx.read(LONG), fx.head(), fx.rev(LONG));
    let refused = |id: &str, revision: &str, passages: &[(&str, &str)]| {
        let outcome = fx.write(&request(id, vec![replace(LONG, revision, passages)]));
        let refusal = refusal(&outcome).clone();
        assert_eq!(refusal.paths, [LONG]);
        (refusal.code, refusal.detail, refusal.next_step)
    };
    let (code, detail, next_step) = refused("gone", &revision, &[("holds 999 parts", "x")]);
    assert_eq!(code, RefusalCode::PassageMismatch);
    assert!(
        detail.contains("\"holds 999 parts\"") && detail.contains("stands nowhere"),
        "{detail}"
    );
    assert!(next_step.contains("copy each passage exactly"));
    // A passage whose first line is there says where.
    let (_, detail, _) = refused("near", &revision, &[("# Shelf\nWhat stands", "x")]);
    assert!(
        detail.contains("its first line stands on line 1"),
        "{detail}"
    );
    let (code, detail, _) = refused("twice", &revision, &[("says something else", "x")]);
    assert_eq!(code, RefusalCode::PassageMismatch);
    assert!(detail.contains("times, on lines 5, 7, 9"), "{detail}");
    // One good passage does not go in without the other.
    let (_, detail, _) = refused("half", &revision, &[("223", "225"), ("nowhere", "x")]);
    assert!(detail.contains("passage 2"), "{detail}");
    let (code, ..) = refused("old", &"0".repeat(64), &[("223", "225")]);
    assert_eq!(code, RefusalCode::Stale);
    assert_eq!((fx.read(LONG), fx.head()), (before, head));
}

#[test]
fn passages_are_looked_for_in_the_text_that_was_read() {
    let swap = |text: &str, passages: &[(&str, &str)]| {
        let passages: Vec<Passage> = passages.iter().map(|(o, n)| passage(o, n)).collect();
        replace_passages(text, &passages)
    };
    // Neither replacement sees the other's result, whatever the order.
    assert_eq!(swap("a b", &[("a", "b"), ("b", "a")]).unwrap(), "b a");
    assert_eq!(swap("a b", &[("b", "a"), ("a", "b")]).unwrap(), "b a");
    assert_eq!(swap("one\ntwo\n", &[("one\n", "")]).unwrap(), "two\n");
    assert_eq!(
        swap("caf\u{e9} \u{e9}", &[("f\u{e9}", "fe")]).unwrap(),
        "cafe \u{e9}"
    );
    let overlapping = swap("abc", &[("ab", "x"), ("bc", "y")]).unwrap_err();
    assert!(overlapping[0].contains("overlap"), "{overlapping:?}");
    let twice = swap("aaa", &[("aa", "b")]).unwrap_err();
    assert!(twice[0].contains("stands 2 times"), "{twice:?}");
}

#[test]
fn a_malformed_replacement_is_an_input_error() {
    let zero = "0".repeat(64);
    for (passages, why) in [
        (vec![], "1 to 50 passages"),
        (vec![("", "x")], "empty"),
        (vec![("x", "x")], "replaces itself"),
        (vec![("x", "\0")], "NUL"),
    ] {
        let err = request("bad", vec![replace(LONG, &zero, &passages)])
            .validate()
            .unwrap_err();
        assert!(err.0.contains(why), "{err}");
    }
    let both = request(
        "both",
        vec![
            replace(LONG, &zero, &[("a", "b")]),
            put(LONG, Some(zero.clone()), "x"),
        ],
    );
    assert!(
        both.validate()
            .unwrap_err()
            .0
            .contains("more than one change")
    );
}

/// A replacement is gated, reviewed and approved as the document it leaves.
#[test]
fn a_replacement_in_a_rule_file_waits_for_the_owner_with_its_whole_diff() {
    let fx = fixture();
    let path = "Projects/acme-api/RULES.md";
    let before = fx.read(path);
    let line = before.lines().rev().find(|l| l.len() > 20).unwrap();
    let req = request(
        "rule",
        vec![replace(path, &fx.rev(path), &[(line, "A new rule.")])],
    );
    assert_eq!(refusal(&fx.write(&req)).code, RefusalCode::ApprovalRequired);
    let who = SessionIdentity::persistent("test-session");
    let staged = proposals::propose(&fx.core(), &req, &who).unwrap();
    assert!(matches!(staged, ProposeOutcome::Proposed(_)), "{staged:?}");
    let shown = proposals::get_proposal(&fx.core(), "rule")
        .unwrap()
        .unwrap();
    let change = &shown.manifest.as_ref().unwrap().changes[0];
    assert_eq!((&*change.kind, &*change.path), ("put", path));
    assert_eq!(change.before_text.as_deref(), Some(before.as_str()));
    let after = before.replace(line, "A new rule.");
    assert_eq!(change.after_text.as_deref(), Some(after.as_str()));
    let done = proposals::approve_proposal(&fx.core(), "rule", ApprovedVia::Tty).unwrap();
    assert!(matches!(done, Outcome::Committed(_)), "{done:?}");
    assert_eq!(fx.read(path), after);
}

/// Taking every line out of a document empties it, which is a deletion however it is sent.
#[test]
fn a_replacement_that_empties_a_document_is_gated_as_a_deletion() {
    let fx = fixture();
    let path = "Life/reading-list.md";
    let outcome = fx.write(&request(
        "empty",
        vec![replace(path, &fx.rev(path), &[(&fx.read(path), "\n")])],
    ));
    let refusal = refusal(&outcome);
    assert_eq!(refusal.code, RefusalCode::ApprovalRequired);
    assert!(refusal.approvals[path].contains(&ApprovalKind::Deletion));
}
