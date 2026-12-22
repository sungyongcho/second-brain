//! Document-level weighted reciprocal rank fusion and the diversity rules.
//!
//! `score(d) = sum over lanes l of w_l / (K + r_l(d))`, with 1-based lane ranks; a lane a
//! document is missing from adds nothing. Ties break `score DESC, path ASC`. Two rules then
//! arrange the fused documents:
//!
//! - A record of a day, whose file name holds its date, says what held then. It often repeats the
//!   words of a question better than the document that owns the present answer, so at most
//!   [`DATED_SLOTS`] of the first [`HEAD`] results are such records. The others follow in the order
//!   of their score. A search that asks for records is left as it ranks.
//! - At most one device's change history and one dated part of a change history appear in a result
//!   set: the history itself leads to its other parts.

use std::collections::{BTreeMap, HashMap};

use sb_core::documents::time::parse_date;
use serde::Serialize;

/// The RRF constant.
pub const K: f64 = 60.0;
/// The most change histories in one result set, and the most dated parts of them.
pub const CHANGE_HISTORY_SLOTS: usize = 1;
/// The most dated records among the first [`HEAD`] results of a search that asks for none.
pub const DATED_SLOTS: usize = 2;
/// The first results: as many as a search returns by default and as carry an excerpt.
pub const HEAD: usize = 5;

/// A ranking lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Lane {
    Notes,
    Chunks,
    Prefix,
    Exact,
    Ppr,
    Vec,
    Current,
}

impl Lane {
    /// The lane's fusion weight.
    pub fn weight(self) -> f64 {
        match self {
            Lane::Notes => 1.75,
            Lane::Chunks => 1.0,
            Lane::Prefix => 0.45,
            Lane::Exact => 0.6,
            Lane::Ppr => 0.8,
            Lane::Vec => 1.0,
            Lane::Current => 0.15,
        }
    }

    /// The lexical lanes (Axis 1).
    pub const LEXICAL: [Lane; 4] = [Lane::Notes, Lane::Chunks, Lane::Prefix, Lane::Exact];
}

/// One fused document.
#[derive(Debug, Clone, PartialEq)]
pub struct Fused {
    pub note_id: i64,
    pub path: String,
    pub score: f64,
    /// The document's 1-based rank in each lane that holds it.
    pub ranks: BTreeMap<Lane, usize>,
}

/// Fuses ranked lanes of `(note_id, path)` documents.
pub fn fuse(lanes: &[(Lane, Vec<(i64, String)>)]) -> Vec<Fused> {
    let mut by_note: HashMap<i64, Fused> = HashMap::new();
    for (lane, docs) in lanes {
        for (i, (id, path)) in docs.iter().enumerate() {
            let rank = i + 1;
            let entry = by_note.entry(*id).or_insert_with(|| Fused {
                note_id: *id,
                path: path.clone(),
                score: 0.0,
                ranks: BTreeMap::new(),
            });
            if entry.ranks.contains_key(lane) {
                continue;
            }
            entry.ranks.insert(*lane, rank);
            entry.score += lane.weight() / (K + rank as f64);
        }
    }
    let mut out: Vec<Fused> = by_note.into_values().collect();
    out.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.path.cmp(&b.path))
    });
    out
}

/// Whether a path belongs to a device's change history: `Devices/<d>/<d>-change-history.md`, or a
/// part of it, `Devices/<d>/<d>-change-history-<part>.md`.
pub fn is_change_history(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    let [area, device, file] = parts[..] else {
        return false;
    };
    area == "Devices"
        && file
            .strip_prefix(device)
            .and_then(|rest| rest.strip_prefix("-change-history"))
            .and_then(|rest| rest.strip_suffix(".md"))
            .is_some_and(|part| part.is_empty() || part.starts_with('-'))
}

/// The day in a document's file name, `YYYY-MM-DD`, the first when it holds several: the document
/// is a record of that day, such as a log.
pub fn file_date(path: &str) -> Option<&str> {
    let name = path.rsplit('/').next()?;
    let bytes = name.as_bytes();
    let digit = |at: usize| bytes.get(at).is_some_and(u8::is_ascii_digit);
    (0..bytes.len().saturating_sub(9)).find_map(|at| {
        let shaped = (0..10).all(|i| match i {
            4 | 7 => bytes[at + i] == b'-',
            _ => digit(at + i),
        });
        let alone = !(at > 0 && digit(at - 1)) && !digit(at + 10);
        let text = name.get(at..at + 10)?;
        (shaped && alone && parse_date(text).is_some()).then_some(text)
    })
}

/// The first `limit` documents: at most [`CHANGE_HISTORY_SLOTS`] change histories and as many of
/// their dated parts, and at most `dated` records of a day among the first [`HEAD`], as far as
/// other documents match.
pub fn diversify(fused: Vec<Fused>, limit: usize, dated: usize) -> Vec<Fused> {
    let head = limit.min(HEAD);
    let (mut histories, mut parts, mut records) = (0, 0, 0);
    let mut first = Vec::with_capacity(limit);
    let mut rest = Vec::new();
    for doc in fused {
        if first.len() == head && first.len() + rest.len() >= limit {
            break;
        }
        let record = file_date(&doc.path).is_some();
        if is_change_history(&doc.path) {
            let taken = if record { &mut parts } else { &mut histories };
            if *taken == CHANGE_HISTORY_SLOTS {
                continue;
            }
            *taken += 1;
        }
        if first.len() < head && (!record || records < dated) {
            records += usize::from(record);
            first.push(doc);
        } else {
            rest.push(doc);
        }
    }
    first.append(&mut rest);
    first.truncate(limit);
    first
}

#[cfg(test)]
mod tests {
    use super::*;

    fn docs(paths: &[(i64, &str)]) -> Vec<(i64, String)> {
        paths.iter().map(|(i, p)| (*i, (*p).to_owned())).collect()
    }

    #[test]
    fn weighted_rrf_with_path_ties() {
        let fused = fuse(&[
            (Lane::Notes, docs(&[(1, "b.md"), (2, "a.md")])),
            (Lane::Chunks, docs(&[(2, "a.md"), (1, "b.md")])),
        ]);
        // b: 1.75/61 + 1/62; a: 1.75/62 + 1/61 -> b wins.
        assert_eq!(fused[0].path, "b.md");
        let expected = 1.75 / 61.0 + 1.0 / 62.0;
        assert!((fused[0].score - expected).abs() < 1e-12);
        assert_eq!(fused[0].ranks[&Lane::Notes], 1);
        let tie = fuse(&[(Lane::Exact, docs(&[(1, "b.md")])), (Lane::Ppr, docs(&[]))]);
        assert_eq!(tie.len(), 1);
        let even = fuse(&[
            (Lane::Chunks, docs(&[(1, "b.md")])),
            (Lane::Vec, docs(&[(2, "a.md")])),
        ]);
        assert_eq!(even[0].path, "a.md");
    }

    #[test]
    fn one_change_history_per_result_set() {
        assert!(is_change_history("Devices/ws/ws-change-history.md"));
        assert!(is_change_history(
            "Devices/ws/ws-change-history-2026-01-05-to-09.md"
        ));
        assert!(!is_change_history("Devices/ws/ws-change-historyless.md"));
        assert!(!is_change_history("Devices/ws/other-change-history.md"));
        assert!(!is_change_history("Notes/ws-change-history.md"));
        let fused = fuse(&[(
            Lane::Notes,
            docs(&[
                (1, "Devices/a/a-change-history.md"),
                (2, "Devices/b/b-change-history.md"),
                (3, "Devices/a/a-change-history-2026-01-05.md"),
                (4, "Devices/a/a-change-history-2026-01-06.md"),
                (5, "Devices/a/a.md"),
            ]),
        )]);
        let kept = diversify(fused, 5, DATED_SLOTS);
        let kept: Vec<String> = kept.into_iter().map(|f| f.path).collect();
        assert_eq!(
            kept,
            [
                "Devices/a/a-change-history.md",
                "Devices/a/a-change-history-2026-01-05.md",
                "Devices/a/a.md"
            ]
        );
    }

    #[test]
    fn a_file_name_dates_a_record() {
        for (path, day) in [
            ("Projects/a/logs/2026-01-05-outage.md", Some("2026-01-05")),
            ("Notes/review-2026-01-05.md", Some("2026-01-05")),
            (
                "Devices/a/a-change-history-2026-01-05-to-09.md",
                Some("2026-01-05"),
            ),
            ("Notes/2026-01-05-and-2026-02-01.md", Some("2026-01-05")),
            // The folder of a document does not date it, and not every number is a day.
            ("Notes/2026-01-05/plan.md", None),
            ("Notes/2026-01.md", None),
            ("Notes/2026-13-05.md", None),
            ("Notes/12026-01-05.md", None),
            ("Notes/2026-01-051.md", None),
            ("Notes/r\u{e9}sum\u{e9}-2026-01-05.md", Some("2026-01-05")),
            ("Notes/plan.md", None),
        ] {
            assert_eq!(file_date(path), day, "{path}");
        }
    }

    /// The records past the second give way to whatever else matches, keep their order behind the
    /// first five, and fill the list when little else matches.
    #[test]
    fn dated_records_give_way_among_the_first_results() {
        let ranked = |paths: &[&str], limit: usize, dated: usize| -> String {
            let docs: Vec<(i64, String)> = paths
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let name = match p.strip_prefix('d') {
                        Some(n) => format!("Projects/a/logs/2026-01-0{n}-x.md"),
                        None => format!("Notes/{p}.md"),
                    };
                    (i as i64, name)
                })
                .collect();
            let shown = |f: Fused| match file_date(&f.path) {
                Some(day) => format!("d{}", &day[9..]),
                None => f.path["Notes/".len()..f.path.len() - 3].to_owned(),
            };
            let kept = diversify(fuse(&[(Lane::Notes, docs)]), limit, dated);
            kept.into_iter().map(shown).collect::<Vec<_>>().join(" ")
        };
        let mixed = ["d1", "d2", "d3", "a", "d4", "b", "c", "e", "d5"];
        assert_eq!(ranked(&mixed, 5, DATED_SLOTS), "d1 d2 a b c");
        assert_eq!(ranked(&mixed, 8, DATED_SLOTS), "d1 d2 a b c d3 d4 e");
        assert_eq!(ranked(&mixed, 5, usize::MAX), "d1 d2 d3 a d4");
        assert_eq!(ranked(&mixed, 2, DATED_SLOTS), "d1 d2");
        assert_eq!(ranked(&mixed, 3, DATED_SLOTS), "d1 d2 a");
        assert_eq!(
            ranked(&["d1", "d2", "d3", "a"], 5, DATED_SLOTS),
            "d1 d2 a d3"
        );
        assert_eq!(ranked(&["a", "b"], 5, DATED_SLOTS), "a b");
    }
}
