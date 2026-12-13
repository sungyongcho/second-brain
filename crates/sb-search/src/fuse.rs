//! Document-level weighted reciprocal rank fusion and the change-history diversity rule.
//!
//! `score(d) = sum over lanes l of w_l / (K + r_l(d))`, with 1-based lane ranks; a lane a
//! document is missing from adds nothing. Ties break `score DESC, path ASC`. At most one
//! `Devices/<d>/<d>-change-history.md` document appears in a result set.

use std::collections::{BTreeMap, HashMap};

use serde::Serialize;

/// The RRF constant.
pub const K: f64 = 60.0;
/// The most change-history documents in one result set.
pub const CHANGE_HISTORY_SLOTS: usize = 1;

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

/// Whether a path is a device change history (`Devices/<d>/<d>-change-history.md`).
pub fn is_change_history(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    parts.len() == 3
        && parts[0] == "Devices"
        && parts[2] == format!("{}-change-history.md", parts[1])
}

/// The first `limit` documents, with at most [`CHANGE_HISTORY_SLOTS`] change histories.
pub fn diversify(fused: Vec<Fused>, limit: usize) -> Vec<Fused> {
    let mut histories = 0;
    let mut out = Vec::with_capacity(limit);
    for doc in fused {
        if out.len() == limit {
            break;
        }
        if is_change_history(&doc.path) {
            if histories == CHANGE_HISTORY_SLOTS {
                continue;
            }
            histories += 1;
        }
        out.push(doc);
    }
    out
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
        assert!(!is_change_history("Devices/ws/other-change-history.md"));
        assert!(!is_change_history("Notes/ws-change-history.md"));
        let fused = fuse(&[(
            Lane::Notes,
            docs(&[
                (1, "Devices/a/a-change-history.md"),
                (2, "Devices/b/b-change-history.md"),
                (3, "Devices/a/a.md"),
            ]),
        )]);
        let kept: Vec<String> = diversify(fused, 2).into_iter().map(|f| f.path).collect();
        assert_eq!(kept, ["Devices/a/a-change-history.md", "Devices/a/a.md"]);
    }
}
