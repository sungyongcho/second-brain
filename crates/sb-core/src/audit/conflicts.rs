//! Whether a change leaves the corpus with more conflicting evidence than it found.
//!
//! The verdict is the timeline's own: every record of both snapshots is classified by
//! [`timeline::classify`] for one day, across all areas at once, with the source standing each
//! snapshot gives its documents. Only what the change adds to a conflict counts, never a
//! conflict it merely leaves standing.

use std::collections::HashMap;

use crate::documents::Corpus;
use crate::documents::time::Date;
use crate::evidence::{self, Row};
use crate::plan_gate::Standing;
use crate::timeline::{self, State};

/// The claims in conflict on `day`, as `(key, value)`, with the number of records that state
/// each. A claim is counted by what it says, not by where it stands, so a moved or split note
/// counts the same.
fn conflicts(corpus: &Corpus, day: Date) -> HashMap<(String, String), usize> {
    let rows = corpus
        .documents()
        // Standing is only worked out for a document that states evidence.
        .filter(|doc| !doc.evidence.records.is_empty())
        .flat_map(|doc| {
            let finished = corpus.standing(doc) == Standing::Finished;
            let historical_source = evidence::historical_source(doc.role().as_str(), finished);
            doc.evidence.records.iter().map(move |(line, record)| Row {
                note_id: 0,
                path: doc.path().to_owned(),
                historical_source,
                revision: String::new(),
                line: *line,
                record: record.clone(),
            })
        });
    let mut found = HashMap::new();
    for entry in timeline::classify(rows, day) {
        if entry.state == State::Conflict {
            let claim = (entry.record.key, entry.record.value.unwrap_or_default());
            *found.entry(claim).or_default() += 1;
        }
    }
    found
}

/// Whether `after` holds a conflicting claim on `day` that `before` did not, or more records of
/// one. A new conflict, a conflict swapped for another and another copy of a competing claim
/// all count; a conflict left as it was, eased or resolved does not.
pub(super) fn worsened(before: &Corpus, after: &Corpus, day: Date) -> bool {
    let after = conflicts(after, day);
    if after.is_empty() {
        return false;
    }
    let before = conflicts(before, day);
    after
        .iter()
        .any(|(claim, count)| before.get(claim).is_none_or(|stood| count > stood))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::{Source, survey};

    const SYSTEM: &str = "System/rate.md";
    const NOTE: &str = "Notes/rate.md";
    const OTHER: &str = "Notes/other.md";
    const LOG: &str = "Projects/a/logs/2024-01-02-rate.md";
    const PLAN: &str = "Projects/a/plans/p/p.md";
    const SLICE: &str = "Projects/a/plans/p/slices/s.md";

    fn day() -> Date {
        Date::new(2024, 6, 1).unwrap()
    }

    /// An open fact from 2024-01-01, with `extra` fields (each written with its leading comma).
    fn fact(key: &str, value: &str, extra: &str) -> String {
        format!(
            r#"{{"key":"{key}","value":"{value}","source":"s","valid_from":"2024-01-01"{extra}}}"#
        )
    }

    fn note(records: &[String]) -> String {
        format!("# Note\n\n```sb-evidence\n{}\n```\n", records.join("\n"))
    }

    fn slice(state: &str) -> String {
        format!("---\nstate: {state}\n---\n# Slice\n")
    }

    fn corpus(files: &[(&str, String)]) -> Corpus {
        let corpus = survey(
            files
                .iter()
                .map(|(path, text)| ((*path).to_owned(), Source::Bytes(text.clone().into_bytes()))),
            Default::default(),
        );
        for (path, _) in files {
            let doc = corpus.reading(path).and_then(|r| r.document());
            assert!(
                doc.is_some_and(|d| d.evidence.faults.is_empty()),
                "{path} is not a document with well-formed evidence"
            );
        }
        corpus
    }

    fn base() -> Corpus {
        corpus(&[(SYSTEM, note(&[fact("rate", "5", "")]))])
    }

    fn with(text: String) -> Corpus {
        corpus(&[(SYSTEM, note(&[fact("rate", "5", "")])), (NOTE, text)])
    }

    #[test]
    fn a_competing_claim_in_another_area_worsens_and_what_asserts_nothing_today_does_not() {
        let before = base();
        assert!(conflicts(&before, day()).is_empty());
        let competing = with(note(&[fact("rate", "6", "")]));
        assert_eq!(conflicts(&competing, day()).len(), 2);
        assert!(worsened(&before, &competing, day()));
        // The same appended to the note that already states the key.
        let appended = corpus(&[(
            SYSTEM,
            note(&[fact("rate", "5", ""), fact("rate", "6", "")]),
        )]);
        assert!(worsened(&before, &appended, day()));

        let question =
            r#"{"key":"rate","question":"Which?","source":"s","valid_from":"2024-01-01"}"#;
        let future = r#"{"key":"rate","value":"6","source":"s","valid_from":"2024-07-01"}"#;
        for quiet in [
            fact("rate", "5", ""),
            fact("other", "6", ""),
            fact("rate", "6", r#","kind":"absence""#),
            fact("rate", "6", r#","valid_to":"2024-03-01""#),
            future.to_owned(),
            question.to_owned(),
        ] {
            assert!(
                !worsened(&before, &with(note(std::slice::from_ref(&quiet))), day()),
                "{quiet}"
            );
        }
        // The future claim competes once its period starts.
        let later = Date::new(2024, 7, 1).unwrap();
        assert!(worsened(&before, &with(note(&[future.to_owned()])), later));
    }

    #[test]
    fn a_standing_conflict_may_stay_but_not_grow_or_be_swapped() {
        let stood = with(note(&[fact("rate", "6", "")]));
        let after = |records: &[String], other: &[String]| {
            corpus(&[
                (SYSTEM, note(&[fact("rate", "5", "")])),
                (NOTE, note(records)),
                (OTHER, note(other)),
            ])
        };
        let six = fact("rate", "6", "");
        // Unchanged, and beside agreement on a key that is not in conflict.
        assert!(!worsened(&stood, &stood, day()));
        let agreed = [fact("term", "1y", "")];
        let unrelated = after(&[six.clone(), agreed[0].clone()], &agreed);
        assert!(!worsened(&stood, &unrelated, day()));
        // Another copy of either side, a third value, and a conflict on another key.
        for extra in [fact("rate", "5", ""), six.clone(), fact("rate", "7", "")] {
            assert!(
                worsened(
                    &stood,
                    &after(std::slice::from_ref(&six), std::slice::from_ref(&extra)),
                    day()
                ),
                "{extra}"
            );
        }
        let swapped_value = after(&[fact("rate", "7", "")], &agreed);
        assert!(worsened(&stood, &swapped_value, day()));
        let swapped_key = after(
            &[fact("rate", "5", ""), agreed[0].clone()],
            &[fact("term", "2y", "")],
        );
        assert!(worsened(&stood, &swapped_key, day()));
    }

    #[test]
    fn a_log_and_a_finished_plan_are_history_until_the_plan_reopens() {
        let before = base();
        let rival = || note(&[fact("rate", "6", "")]);
        assert!(!worsened(
            &before,
            &corpus(&[(SYSTEM, note(&[fact("rate", "5", "")])), (LOG, rival())]),
            day()
        ));
        let plan = |state: &str| {
            corpus(&[
                (SYSTEM, note(&[fact("rate", "5", "")])),
                (PLAN, rival()),
                (SLICE, slice(state)),
            ])
        };
        assert!(!worsened(&before, &plan("completed"), day()));
        assert!(worsened(&before, &plan("planned"), day()));
        // Standing belongs to the snapshot: the slice alone changes the plan's evidence.
        assert!(worsened(&plan("completed"), &plan("planned"), day()));
        assert!(!worsened(&plan("planned"), &plan("completed"), day()));
    }

    #[test]
    fn a_sourced_resolution_in_place_and_an_unchanged_move_or_split_pass() {
        let records = [fact("rate", "5", ""), fact("rate", "6", "")];
        let before = corpus(&[(NOTE, note(&records))]);
        assert!(!conflicts(&before, day()).is_empty());
        let closed = fact(
            "rate",
            "5",
            r#","valid_to":"2024-05-01","resolution":"superseded","resolved_source":"amendment""#,
        );
        let resolved = corpus(&[(NOTE, note(&[closed, records[1].clone()]))]);
        assert!(!worsened(&before, &resolved, day()));
        let moved = corpus(&[(OTHER, note(&records))]);
        assert!(!worsened(&before, &moved, day()));
        let split = corpus(&[(NOTE, note(&records[..1])), (SYSTEM, note(&records[1..]))]);
        assert!(!worsened(&before, &split, day()));
    }
}
