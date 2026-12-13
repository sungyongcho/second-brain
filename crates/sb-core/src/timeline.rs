//! Effective dates describe the claim, not the revision, verification or observation date.
//! Classify only after selecting the caller's scope: a hidden note must not affect a verdict.

use serde::Serialize;

use crate::documents::time::Date;
use crate::evidence::{Record, Row};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Conflict,
    Current,
    Open,
    Absence,
    Inferred,
    Historical,
    Resolved,
    Future,
}

impl State {
    pub fn pending(self) -> bool {
        matches!(self, Self::Conflict | Self::Open | Self::Absence)
    }

    pub fn active(self) -> bool {
        !matches!(self, Self::Historical | Self::Resolved | Self::Future)
    }

    /// Only effective claims participate in a comparison or a ranking signal.
    pub fn asserts_value(self) -> bool {
        matches!(self, Self::Current | Self::Inferred | Self::Conflict)
    }
}

pub(crate) fn state(r: &Record, day: &str) -> State {
    if day < r.valid_from.as_str() {
        State::Future
    } else if r.valid_to.as_deref().is_some_and(|end| day >= end) {
        if r.question.is_some() {
            State::Resolved
        } else {
            State::Historical
        }
    } else if r.question.is_some() {
        State::Open
    } else {
        match r.kind.as_deref() {
            Some("absence") => State::Absence,
            Some("inference") => State::Inferred,
            _ => State::Current,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Entry {
    pub state: State,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub historical_source: bool,
    pub path: String,
    pub revision: String,
    pub line: usize,
    #[serde(flatten)]
    pub record: Record,
}

/// Classify a single disk revision, including when the index is stale or absent.
pub fn within_note(
    records: impl IntoIterator<Item = (usize, Record)>,
    path: &str,
    revision: &str,
    day: Date,
    historical_source: bool,
) -> Vec<Entry> {
    let rows = records.into_iter().map(|(line, record)| Row {
        note_id: 0,
        historical_source,
        path: path.to_owned(),
        revision: revision.to_owned(),
        line,
        record,
    });
    classify(rows, day)
}

/// A key identifies a single-valued property. Agreement by several sources is not a
/// conflict; a later start date never breaks a tie. An absence is local to its source.
pub fn classify(rows: impl IntoIterator<Item = Row>, day: Date) -> Vec<Entry> {
    let day = day.to_string();
    let mut entries: Vec<_> = rows
        .into_iter()
        .map(|r| {
            let mut state = state(&r.record, &day);
            if r.historical_source && state.active() {
                state = State::Historical;
            }
            Entry {
                state,
                historical_source: r.historical_source,
                path: r.path,
                revision: r.revision,
                line: r.line,
                record: r.record,
            }
        })
        .collect();
    entries.sort_by(|a, b| {
        a.record
            .key
            .cmp(&b.record.key)
            .then_with(|| b.record.valid_from.cmp(&a.record.valid_from))
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.line.cmp(&b.line))
    });
    for group in entries.chunk_by_mut(|a, b| a.record.key == b.record.key) {
        let mut values = group
            .iter()
            .filter(|e| e.state.asserts_value())
            .map(|e| &e.record.value);
        if let Some(first) = values.next()
            && values.any(|v| v != first)
        {
            for e in group.iter_mut().filter(|e| e.state.asserts_value()) {
                e.state = State::Conflict;
            }
        }
    }
    entries.sort_by_key(|e| e.state);
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_claims_change_state_together_regardless_of_order_or_observation_time() {
        let row = |path: &str, value: &str, observed: &str| {
            let text = format!(
                "```sb-evidence\n{{\"key\":\"route.id\",\"value\":\"{value}\",\"source\":\"{path}\",\
                 \"valid_from\":\"2024-01-01\",\"observed_at\":\"{observed}\"}}\n```\n"
            );
            Row {
                note_id: 1,
                historical_source: false,
                path: path.into(),
                revision: "r".into(),
                line: 2,
                record: crate::evidence::parse(&text).unwrap().remove(0).1,
            }
        };
        let a = row("Notes/a.md", "AA", "2024-01-02");
        let b = row("Notes/b.md", "AA", "2024-02-02");
        let mut c = row("Notes/c.md", "aa", "2024-01-03");
        c.record.valid_from = "2024-02-01".into();
        c.record.valid_to = Some("2024-03-01".into());
        let mut rows = [a, b, c];
        for _ in 0..3 {
            for (month, expected) in [
                (1, [State::Current, State::Current, State::Future]),
                (2, [State::Conflict; 3]),
                (3, [State::Current, State::Current, State::Historical]),
            ] {
                let results = classify(rows.clone(), Date::new(2024, month, 1).unwrap());
                for entry in results {
                    let index = ["Notes/a.md", "Notes/b.md", "Notes/c.md"]
                        .iter()
                        .position(|path| *path == entry.path)
                        .unwrap();
                    assert_eq!(entry.state, expected[index]);
                }
            }
            rows.rotate_left(1);
        }
    }
}
