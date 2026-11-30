//! Shared helpers of the golden-fixture tests.

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use sb_core::documents::{Corpus, JudgeRules, Problem, Source, Verdict, check_candidate, survey};
use serde_json::{Value, json};

/// A problem in the fixtures' JSON form.
pub fn problem_json(p: &Problem) -> Value {
    json!({
        "code": p.code.as_str(),
        "effect": p.effect().as_str(),
        "path": p.path,
        "line": p.line,
        "field": p.field,
        "constraint": p.constraint,
        "quantity": p.quantity,
        "detail": p.detail,
    })
}

/// Problems as a sorted multiset of JSON texts.
pub fn sorted_problems<'a>(problems: impl IntoIterator<Item = &'a Problem>) -> Vec<String> {
    let mut out: Vec<String> = problems
        .into_iter()
        .map(|p| problem_json(p).to_string())
        .collect();
    out.sort();
    out
}

/// Expected problems as a sorted multiset of JSON texts.
pub fn sorted_expected(value: &Value) -> Vec<String> {
    let mut out: Vec<String> = value
        .as_array()
        .expect("problem list")
        .iter()
        .map(|p| {
            // Re-serialize through the same key order as `problem_json`.
            json!({
                "code": p["code"],
                "effect": p["effect"],
                "path": p["path"],
                "line": p["line"],
                "field": p["field"],
                "constraint": p["constraint"],
                "quantity": p["quantity"],
                "detail": p["detail"],
            })
            .to_string()
        })
        .collect();
    out.sort();
    out
}

/// A fixture file's source: `{text}`, `{hex}` or `{unreadable: true}`.
pub fn source(path: &str, file: &Value) -> Source {
    if let Some(text) = file.get("text").and_then(Value::as_str) {
        return Source::Bytes(text.as_bytes().to_vec());
    }
    if let Some(hex) = file.get("hex").and_then(Value::as_str) {
        return Source::Bytes(from_hex(hex));
    }
    if file.get("unreadable").and_then(Value::as_bool) == Some(true) {
        return Source::Unreadable(format!("{path} cannot be opened: permission denied"));
    }
    panic!("unknown file form {file}");
}

pub fn from_hex(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex"))
        .collect()
}

/// Surveys a fixture's files.
pub fn corpus_of(files: &Value) -> Corpus {
    let entries = files
        .as_object()
        .expect("files")
        .iter()
        .map(|(path, file)| (path.clone(), source(path, file)));
    survey(entries, Arc::new(JudgeRules::default()))
}

fn string_map(value: &Value) -> BTreeMap<String, String> {
    value
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.clone(), v.as_str().expect("string").to_owned()))
                .collect()
        })
        .unwrap_or_default()
}

/// Runs a change-set case (`base_files`, `changes`, `successors`, `moves`, `started`).
pub fn run_case(case: &Value) -> Verdict {
    let corpus = corpus_of(&case["base_files"]);
    let changes: Vec<(String, Option<Vec<u8>>)> = case["changes"]
        .as_object()
        .expect("changes")
        .iter()
        .map(|(path, change)| {
            let data = if change.is_null() {
                None
            } else {
                match source(path, change) {
                    Source::Bytes(b) => Some(b),
                    Source::Unreadable(_) => panic!("an unreadable change"),
                }
            };
            (path.clone(), data)
        })
        .collect();
    let started: BTreeMap<String, bool> = case["started"]
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.clone(), v.as_bool().expect("bool")))
                .collect()
        })
        .unwrap_or_default();
    let started_fn = move |path: &str| started.get(path).copied().unwrap_or(false);
    check_candidate(
        &changes,
        &corpus,
        &started_fn,
        &string_map(&case["successors"]),
        &string_map(&case["moves"]),
    )
}

/// Compares a verdict with a case's `expected`; returns the differences.
pub fn compare_verdict(verdict: &Verdict, expected: &Value) -> Vec<String> {
    let mut diffs = Vec::new();
    let accepted = verdict.accepted();
    if Some(accepted) != expected["accepted"].as_bool() {
        diffs.push(format!("accepted {accepted} != {}", expected["accepted"]));
    }
    for (name, got) in [
        ("problems", &verdict.problems),
        ("existing", &verdict.existing),
        ("reported", &verdict.reported),
    ] {
        let (g, e) = (
            sorted_problems(got.iter()),
            sorted_expected(&expected[name]),
        );
        if g != e {
            diffs.push(format!("{name}:\n  got      {g:?}\n  expected {e:?}"));
        }
    }
    let approvals: BTreeMap<String, BTreeSet<String>> = verdict
        .gated_approvals()
        .iter()
        .map(|(p, k)| (p.clone(), k.iter().map(|k| k.as_str().to_owned()).collect()))
        .collect();
    let expected_approvals: BTreeMap<String, BTreeSet<String>> = expected["approvals"]
        .as_object()
        .expect("approvals")
        .iter()
        .map(|(p, k)| {
            (
                p.clone(),
                k.as_array()
                    .expect("kinds")
                    .iter()
                    .map(|k| k.as_str().expect("kind").to_owned())
                    .collect(),
            )
        })
        .collect();
    if approvals != expected_approvals {
        diffs.push(format!("approvals {approvals:?} != {expected_approvals:?}"));
    }
    if let Some(soft) = expected.get("soft_advisory").and_then(Value::as_bool)
        && soft == verdict.size.advisories.is_empty()
    {
        diffs.push(format!(
            "soft_advisory {:?} != {soft}",
            verdict.size.advisories
        ));
    }
    diffs
}

/// Runs every case of a list, collecting failures by name.
pub fn run_all(cases: &[Value]) -> Vec<String> {
    cases
        .iter()
        .filter_map(|case| {
            let diffs = compare_verdict(&run_case(case), &case["expected"]);
            (!diffs.is_empty()).then(|| format!("{}: {}", case["name"], diffs.join("; ")))
        })
        .collect()
}
