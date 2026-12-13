//! Evidence records end to end: a write or proposal that adds a malformed record is refused, the
//! index holds the records of every note and follows edits, moves and deletions exactly as a
//! rebuild would, and an index an earlier build created reads as empty until it is rebuilt.

mod support;

use std::collections::BTreeSet;

use sb_core::documents::{ApprovalKind, Source, corpus, survey};
use sb_core::evidence::{self, Row};
use sb_core::proposals::propose;
use sb_core::session::SessionIdentity;
use sb_core::storage::Db;
use sb_core::turn::{Change, Core, RefusalCode};
use support::*;

const CONTRACT: &str = "Notes/contract-terms.md";
const MOVED: &str = "Notes/contract-history.md";

const PRICE: &str = r#"{"key":"contract.price","value":"44.00","source":"agreement p.4","valid_from":"2024-05-13","valid_to":"2024-09-09","kind":"decision"}"#;
const REPRICE: &str = r#"{"key":"contract.price","value":"47.50","source":"amendment p.2","valid_from":"2024-09-09","observed_at":"2024-09-12"}"#;
const TERM: &str = r#"{"key":"contract.term","question":"Which renewal term applies?","source":"agreement p.7","valid_from":"2024-05-13"}"#;
const TWICE: &str = r#"{"key":"contract.price","key":"contract.cost","value":"44.00","source":"agreement p.4","valid_from":"2024-05-13"}"#;
const UNDATED: &str =
    r#"{"key":"contract.price","value":"44.00","source":"agreement p.4","valid_from":"May 2024"}"#;

/// A note whose `## Details` holds an evidence block of `lines`, after a quoted and a nested
/// example that are no records.
fn contract(lines: &[&str]) -> String {
    note(
        "Contract Terms",
        &format!(
            "The terms as the agreement states them.\n\n> ```sb-evidence\n> {TWICE}\n> ```\n\n\
             ````markdown\n```sb-evidence\n{UNDATED}\n```\n````\n\n```sb-evidence\n{}\n```",
            lines.join("\n")
        ),
    )
}

fn rows(fx: &Fixture) -> Vec<Row> {
    evidence::load(&fx.db(Db::Search)).unwrap()
}

fn values(fx: &Fixture) -> Vec<(String, String, Option<String>)> {
    rows(fx)
        .into_iter()
        .map(|r| (r.path, r.record.key, r.record.value))
        .collect()
}

fn is_fault(p: &sb_core::documents::Problem, path: &str) -> bool {
    p.code == evidence::FAULT_CODE && p.path == path && p.field.as_deref() == Some(evidence::INFO)
}

/// Syncs the index incrementally, rebuilds a second index of the same Vault, and asserts both
/// hold the same rows, the evidence among them.
fn assert_sync_equals_rebuild(fx: &Fixture, other_state: &tempfile::TempDir) {
    let report = fx.core().index(false).unwrap().unwrap();
    if let Some(r) = &report {
        assert!(!r.rebuilt, "the step was incremental");
    }
    let incremental = sb_core::index::logical_dump(&fx.db(Db::Search)).unwrap();
    let mut opts = fx.options();
    opts.state_path = other_state.path().join("state");
    let core = Core::open(opts).unwrap();
    assert!(core.index(true).unwrap().unwrap().unwrap().rebuilt);
    let search = core.storage().unwrap().open(Db::Search).unwrap();
    let fresh = sb_core::index::logical_dump(&search).unwrap();
    assert_eq!(
        incremental["evidence"], fresh["evidence"],
        "evidence differs"
    );
    assert_eq!(incremental, fresh);
    let strip = |rows: Vec<Row>| -> Vec<(String, String, usize, evidence::Record)> {
        rows.into_iter()
            .map(|r| (r.path, r.revision, r.line, r.record))
            .collect()
    };
    assert_eq!(strip(rows(fx)), strip(evidence::load(&search).unwrap()));
}

#[test]
fn a_written_note_projects_its_records_and_its_examples_stay_examples() {
    let fx = Fixture::corpus(&[]);
    fx.core().index(true).unwrap().unwrap();
    assert!(rows(&fx).is_empty(), "the corpus holds no evidence block");

    let text = contract(&[PRICE, "", REPRICE, TERM]);
    committed(&fx.write(&request("req-evidence", vec![put(CONTRACT, None, &text)])));
    let found = rows(&fx);
    assert_eq!(found.len(), 3, "{found:?}");
    let line_of = |needle: &str| {
        text.lines()
            .enumerate()
            .filter(|(_, l)| *l == needle)
            .map(|(i, _)| i + 1)
            .next()
            .unwrap()
    };
    for (row, written) in found.iter().zip([PRICE, REPRICE, TERM]) {
        assert_eq!(row.path, CONTRACT);
        assert_eq!(row.revision, fx.rev(CONTRACT));
        assert_eq!(row.line, line_of(written));
        assert_eq!(
            fx.read(CONTRACT).lines().nth(row.line - 1).unwrap(),
            written
        );
    }
    let note_id: i64 = fx
        .db(Db::Search)
        .query_row("SELECT id FROM notes WHERE path = ?1", [CONTRACT], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(found.iter().all(|r| r.note_id == note_id));
    let (price, reprice, term) = (&found[0].record, &found[1].record, &found[2].record);
    assert_eq!(price.kind.as_deref(), Some("decision"));
    assert_eq!(price.valid_to.as_deref(), Some("2024-09-09"));
    // The later assertion stands beside the decision: neither replaces the other.
    assert_eq!(reprice.kind.as_deref(), Some("observation"));
    assert_eq!(reprice.valid_from, "2024-09-09");
    assert_eq!(reprice.observed_at.as_deref(), Some("2024-09-12"));
    assert!(reprice.is_open());
    assert!(term.is_question() && term.kind.is_none());
    // The write left nothing for a refresh, and the block is searchable text like any other.
    assert!(fx.core().index(false).unwrap().unwrap().is_none());
    let hits: i64 = fx
        .db(Db::Search)
        .query_row(
            "SELECT count(*) FROM chunks_fts f JOIN chunks c ON c.id = f.rowid \
             JOIN notes n ON n.id = c.note_id WHERE chunks_fts MATCH 'amendment' AND n.path = ?1",
            [CONTRACT],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(hits, 1);
}

#[test]
fn finishing_the_last_slice_also_changes_the_standing_of_the_plans_evidence() {
    let plan = "Projects/acme-api/plans/search-index/search-index.md";
    let reading = |state: &str| {
        let slice = FINISHED_SLICE_TEXT.replace("state: completed", &format!("state: {state}"));
        survey(
            [
                (plan.into(), Source::Bytes(contract(&[TERM]).into_bytes())),
                (FINISHED_SLICE.into(), Source::Bytes(slice.into_bytes())),
            ],
            Default::default(),
        )
    };
    let before = reading("planned");
    let changed = BTreeSet::from([FINISHED_SLICE.to_owned()]);
    for (state, gated) in [("held", false), ("completed", true), ("cancelled", true)] {
        let approvals = corpus::approvals(&before, &reading(state), &changed, &BTreeSet::new());
        assert_eq!(
            approvals
                .get(FINISHED_SLICE)
                .is_some_and(|kinds| kinds.contains(&ApprovalKind::EvidenceLoss)),
            gated,
            "{state}"
        );
    }
}

#[test]
fn a_write_or_proposal_that_adds_a_malformed_record_is_refused() {
    let fx = Fixture::corpus(&[]);
    fx.core().index(true).unwrap().unwrap();
    let head = fx.head();
    for (n, bad) in [
        TWICE,
        UNDATED,
        "not json",
        r#"{"key":"contract.price","value":"44.00","question":"Which?","source":"s","valid_from":"2024-05-13"}"#,
        r#"{"key":"contract.price","value":"44.00","source":"s","valid_from":"2024-05-13","valid_to":"2024-05-13"}"#,
        r#"{"key":"contract.term","question":"Which?","source":"s","valid_from":"2024-05-13","valid_to":"2024-06-01"}"#,
    ]
    .iter()
    .enumerate()
    {
        let req = request(
            &format!("req-bad-evidence-{n}"),
            vec![put(CONTRACT, None, &contract(&[PRICE, bad]))],
        );
        let out = fx.write(&req);
        let r = refusal(&out);
        assert_eq!(r.code, RefusalCode::Judged, "{bad}");
        let found: Vec<_> = r.problems.iter().filter(|p| is_fault(p, CONTRACT)).collect();
        assert_eq!(found.len(), 1, "{bad}: {:?}", r.problems);
        assert!(found[0].line.is_some());
        assert!(
            found[0].detail.starts_with("sb-evidence line "),
            "{}",
            found[0].detail
        );
        let out = propose(&fx.core(), &req, &SessionIdentity::persistent("test-session")).unwrap();
        let r = out
            .refused()
            .expect("a malformed record is never proposed");
        assert_eq!(r.code, RefusalCode::Judged, "{bad}");
        assert!(r.problems.iter().any(|p| is_fault(p, CONTRACT)), "{bad}");
    }
    assert_eq!(fx.head(), head);
    assert!(!fx.exists(CONTRACT));
    assert!(rows(&fx).is_empty());
    // An edit that turns a record of a committed note into a malformed one is refused too.
    committed(&fx.write(&request(
        "req-good-evidence",
        vec![put(CONTRACT, None, &contract(&[PRICE]))],
    )));
    let out = fx.write(&request(
        "req-worse-evidence",
        vec![put(
            CONTRACT,
            Some(fx.rev(CONTRACT)),
            &contract(&[&PRICE.replace("2024-09-09", "2024-01-01")]),
        )],
    ));
    assert!(refusal(&out).problems.iter().any(|p| is_fault(p, CONTRACT)));
    assert_eq!(values(&fx).len(), 1);
}

#[test]
fn evidence_follows_edits_moves_and_deletions_like_a_rebuild() {
    let fx = Fixture::corpus(&[]);
    let other = tempfile::tempdir().unwrap();
    fx.core().index(true).unwrap().unwrap();
    let price = |value: &str| ("contract.price".to_owned(), Some(value.to_owned()));
    let at =
        |path: &str, found: &[(String, Option<String>)]| -> Vec<(String, String, Option<String>)> {
            found
                .iter()
                .map(|(k, v)| (path.to_owned(), k.clone(), v.clone()))
                .collect()
        };

    // 1. A person adds a note with records, uncommitted.
    fx.edit(CONTRACT, &contract(&[PRICE, TERM]));
    assert_sync_equals_rebuild(&fx, &other);
    assert_eq!(
        values(&fx),
        at(
            CONTRACT,
            &[price("44.00"), ("contract.term".to_owned(), None)]
        )
    );

    // 2. The block changes: a record is added above, so every line moves.
    fx.edit(CONTRACT, &contract(&[REPRICE, PRICE, TERM]));
    assert_sync_equals_rebuild(&fx, &other);
    assert_eq!(values(&fx).len(), 3);
    assert_eq!(values(&fx)[0], at(CONTRACT, &[price("47.50")])[0]);
    fx.human_commit("Record the contract terms");
    assert_sync_equals_rebuild(&fx, &other);

    // 3. Core moves the note: its records follow it to the new path.
    committed(&fx.write(&request(
        "req-move-evidence",
        vec![Change::Move {
            path: CONTRACT.into(),
            to: MOVED.into(),
            revision: fx.rev(CONTRACT),
        }],
    )));
    assert_eq!(values(&fx).len(), 3);
    assert!(values(&fx).iter().all(|(path, _, _)| path == MOVED));
    assert_sync_equals_rebuild(&fx, &other);

    // 4. A person renames it back in Git, and drops a record on the way.
    fx.git(&["mv", MOVED, CONTRACT]);
    fx.edit(CONTRACT, &contract(&[REPRICE, PRICE]));
    fx.human_commit("Rename the contract note back");
    assert_sync_equals_rebuild(&fx, &other);
    assert_eq!(values(&fx), at(CONTRACT, &[price("47.50"), price("44.00")]));

    // 5. The block goes: the note stays, its records do not.
    fx.edit(CONTRACT, &note("Contract Terms", "No terms are recorded."));
    assert_sync_equals_rebuild(&fx, &other);
    assert!(rows(&fx).is_empty());

    // 6. And comes back before the note is deleted.
    fx.edit(CONTRACT, &contract(&[PRICE]));
    assert_sync_equals_rebuild(&fx, &other);
    assert_eq!(values(&fx).len(), 1);
    std::fs::remove_file(fx.path(CONTRACT)).unwrap();
    assert_sync_equals_rebuild(&fx, &other);
    assert!(rows(&fx).is_empty());
}

#[test]
fn a_fault_a_person_left_is_reported_and_keeps_the_valid_records() {
    let fx = Fixture::corpus(&[]);
    let other = tempfile::tempdir().unwrap();
    fx.core().index(true).unwrap().unwrap();
    fx.edit(CONTRACT, &contract(&[PRICE, TWICE, TERM]));
    fx.human_commit("Record the contract terms by hand");
    assert_sync_equals_rebuild(&fx, &other);
    // The note is indexed with the records that read, and the fault stands as a finding.
    assert_eq!(values(&fx).len(), 2);
    let finding = |fx: &Fixture| -> Vec<(String, String, String)> {
        let search = fx.db(Db::Search);
        let mut stmt = search
            .prepare(
                "SELECT f.severity, f.code, f.detail FROM note_findings f \
                 JOIN notes n ON n.id = f.note_id WHERE n.path = ?1 ORDER BY f.ord",
            )
            .unwrap();
        stmt.query_map([CONTRACT], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let found = finding(&fx);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(
        (found[0].0.as_str(), found[0].1.as_str()),
        ("block", evidence::FAULT_CODE.as_str())
    );
    assert!(
        found[0].2.starts_with("sb-evidence line ") && found[0].2.ends_with("key is written twice"),
        "{}",
        found[0].2
    );

    // A write that leaves the standing fault as it is passes, even as its line moves.
    let out = fx.write(&request(
        "req-keep-fault",
        vec![put(
            CONTRACT,
            Some(fx.rev(CONTRACT)),
            &contract(&[REPRICE, PRICE, TWICE, TERM]),
        )],
    ));
    committed(&out);
    assert_eq!(values(&fx).len(), 3);
    assert_eq!(finding(&fx).len(), 1);
    assert_sync_equals_rebuild(&fx, &other);

    // One that repeats the fault, or adds another, is refused.
    for (n, lines) in [
        vec![REPRICE, PRICE, TWICE, TWICE, TERM],
        vec![REPRICE, PRICE, TWICE, UNDATED, TERM],
    ]
    .iter()
    .enumerate()
    {
        let out = fx.write(&request(
            &format!("req-more-faults-{n}"),
            vec![put(CONTRACT, Some(fx.rev(CONTRACT)), &contract(lines))],
        ));
        let r = refusal(&out);
        assert_eq!(r.code, RefusalCode::Judged);
        assert!(r.problems.iter().any(|p| is_fault(p, CONTRACT)));
    }

    // And one that repairs it clears the finding.
    committed(&fx.write(&request(
        "req-repair-fault",
        vec![put(
            CONTRACT,
            Some(fx.rev(CONTRACT)),
            &contract(&[REPRICE, PRICE, TERM]),
        )],
    )));
    assert!(finding(&fx).is_empty());
    assert_eq!(values(&fx).len(), 3);
}

#[test]
fn an_index_an_earlier_build_created_reads_empty_until_it_is_rebuilt() {
    let fx = Fixture::corpus(&[(CONTRACT, &contract(&[PRICE, TERM]))]);
    fx.core().index(true).unwrap().unwrap();
    assert_eq!(rows(&fx).len(), 2);
    let storage = fx.core().storage().unwrap();

    // The index as the build before this one left it: no evidence table, the earlier stamp.
    let search = storage.open(Db::Search).unwrap();
    search
        .execute_batch(
            "DROP TABLE note_evidence; \
             UPDATE meta SET value = '6' WHERE key = 'projection_version';",
        )
        .unwrap();
    drop(search);
    let reader = storage.open_read_only(Db::Search).unwrap();
    assert_eq!(evidence::load(&reader).unwrap(), Vec::new());
    assert!(!sb_core::index::projection_current(&reader).unwrap());
    let dump = sb_core::index::logical_dump(&reader).unwrap();
    assert_eq!(dump["evidence"], serde_json::json!([]));
    assert!(!dump["notes"].as_array().unwrap().is_empty());
    drop(reader);

    // The next refresh rebuilds it, and the records are back.
    let report = fx.core().index(false).unwrap().unwrap().unwrap();
    assert!(report.rebuilt);
    assert_eq!(rows(&fx).len(), 2);
    let reader = storage.open_read_only(Db::Search).unwrap();
    assert_eq!(evidence::load(&reader).unwrap().len(), 2);
    assert!(fx.core().index(false).unwrap().unwrap().is_none());
}
