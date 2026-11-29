//! The documents golden gate: every parse, rewrite, size, corpus and survey case of
//! `tests/golden/documents_cases.json` against its pinned expectations.

mod common;

use std::collections::BTreeMap;

use common::{corpus_of, from_hex, run_all, sorted_expected, sorted_problems};
use sb_core::documents::links::rewrite;
use sb_core::documents::lint::own_problems;
use sb_core::documents::{JudgeRules, Reading, link_occurrences, parse, place};
use serde_json::Value;

fn cases() -> Value {
    sb_testkit::read_json(&sb_testkit::golden_dir().join("documents_cases.json"))
}

fn list<'a>(value: &'a Value, key: &str) -> &'a Vec<Value> {
    value[key].as_array().unwrap_or_else(|| panic!("{key}"))
}

#[test]
fn case_counts_match_the_fixture() {
    let all = cases();
    for key in [
        "parse_cases",
        "rewrite_cases",
        "size_cases",
        "corpus_cases",
        "survey_cases",
    ] {
        assert_eq!(
            list(&all, key).len() as u64,
            all["counts"][key].as_u64().unwrap(),
            "{key}"
        );
    }
    assert_eq!(list(&all, "parse_cases").len(), 75);
    assert_eq!(list(&all, "corpus_cases").len(), 36);
}

#[test]
fn limits_match_the_judge_defaults() {
    let all = cases();
    let rules = JudgeRules::default();
    assert_eq!(all["limits"]["soft_doc_chars"], rules.soft_doc_chars);
    assert_eq!(all["limits"]["max_doc_chars"], rules.max_doc_chars);
    assert_eq!(
        all["limits"]["lead_max_chars"],
        sb_core::documents::roles::LEAD_MAX_CHARS
    );
    assert_eq!(
        all["forbidden_text_characters"].as_str().unwrap(),
        "\u{0}-\u{8}\u{b}\u{c}\u{e}-\u{1f}\u{7f}-\u{9f}\u{2028}\u{2029}\u{fffe}\u{ffff}\u{a0}\u{1680}\u{2000}-\u{200a}\u{202f}\u{205f}\u{3000}"
    );
}

fn input_bytes(input: &Value) -> Vec<u8> {
    match (input.get("text"), input.get("hex")) {
        (Some(text), _) => text.as_str().unwrap().as_bytes().to_vec(),
        (_, Some(hex)) => from_hex(hex.as_str().unwrap()),
        _ => panic!("input {input}"),
    }
}

fn parse_case(case: &Value) -> Vec<String> {
    let mut diffs = Vec::new();
    let path = case["path"].as_str().unwrap();
    let data = input_bytes(&case["input"]);
    let expected = &case["expected"];
    let rules = JudgeRules::default();
    match place(path) {
        Ok(placed) => {
            let want = &expected["place"];
            let got = serde_json::json!({
                "kind": placed.kind.as_str(),
                "role": placed.role.map(|r| r.as_str()),
                "owner_root": placed.owner_root,
            });
            if *want != got {
                diffs.push(format!("place {got} != {want}"));
            }
        }
        Err(e) => {
            if !expected["place"].is_null()
                || expected["path_error"].as_str() != Some(&e.to_string())
            {
                diffs.push(format!("path error {e} != {}", expected["path_error"]));
            }
        }
    }
    let (g, e) = (
        sorted_problems(own_problems(path, &data, &rules).iter()),
        sorted_expected(&expected["own_problems"]),
    );
    if g != e {
        diffs.push(format!("own_problems:\n  got      {g:?}\n  expected {e:?}"));
    }
    let reading = parse(path, &data).ok();
    let admitted = matches!(reading, Some(Reading::Document(_)));
    if Some(admitted) != expected["admitted"].as_bool() {
        diffs.push(format!("admitted {admitted} != {}", expected["admitted"]));
    }
    if let Some(revision) = expected.get("revision").and_then(Value::as_str) {
        let got = reading
            .as_ref()
            .and_then(|r| r.revision().map(str::to_owned));
        if got.as_deref() != Some(revision) {
            diffs.push(format!("revision {got:?} != {revision}"));
        }
    }
    diffs
}

#[test]
fn parse_cases_match_the_fixtures() {
    let all = cases();
    let failures: Vec<String> = list(&all, "parse_cases")
        .iter()
        .filter_map(|case| {
            let diffs = parse_case(case);
            (!diffs.is_empty()).then(|| format!("{}: {}", case["name"], diffs.join("; ")))
        })
        .collect();
    assert!(
        failures.is_empty(),
        "{} failing:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

fn rewrite_case(case: &Value) -> Vec<String> {
    let mut diffs = Vec::new();
    let text = case["text"].as_str().unwrap();
    let source = case["source"].as_str().unwrap();
    let links = link_occurrences(text);
    let got: Vec<Value> = links
        .iter()
        .map(|l| {
            serde_json::json!({
                "target": l.target,
                "anchor": l.anchor,
                "embed": l.embed,
                "line": l.line,
                "place": l.place,
                "style": l.style.and_then(|s| s.indicator()),
                "byte_span": l.span.map(|(s, e)| vec![s, e]),
                "occurrence_byte_span": l.start.zip(l.end).map(|(s, e)| vec![s, e]),
            })
        })
        .collect();
    let want: Vec<Value> = case["occurrences"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| {
            serde_json::json!({
                "target": o["target"],
                "anchor": o["anchor"],
                "embed": o["embed"],
                "line": o["line"],
                "place": o["place"],
                "style": o["style"],
                "byte_span": o["byte_span"],
                "occurrence_byte_span": o["occurrence_byte_span"],
            })
        })
        .collect();
    if got != want {
        diffs.push(format!(
            "occurrences:\n  got      {}\n  expected {}",
            Value::from(got),
            Value::from(want)
        ));
    }
    let moved: BTreeMap<String, String> = case["moved"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
        .collect();
    let (out, problems) = rewrite(source, text, &moved, &links);
    let expected = &case["expected"];
    if expected["text"].as_str() != Some(out.as_str()) {
        diffs.push(format!("text {out:?} != {}", expected["text"]));
    }
    if expected["changed"].as_bool() != Some(out != text) {
        diffs.push(format!("changed != {}", expected["changed"]));
    }
    let (g, e) = (
        sorted_problems(problems.iter()),
        sorted_expected(&expected["problems"]),
    );
    if g != e {
        diffs.push(format!("problems:\n  got      {g:?}\n  expected {e:?}"));
    }
    diffs
}

#[test]
fn rewrite_cases_match_the_fixtures() {
    let all = cases();
    let failures: Vec<String> = list(&all, "rewrite_cases")
        .iter()
        .filter_map(|case| {
            let diffs = rewrite_case(case);
            (!diffs.is_empty()).then(|| format!("{}: {}", case["name"], diffs.join("; ")))
        })
        .collect();
    assert!(
        failures.is_empty(),
        "{} failing:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn size_cases_match_the_fixtures() {
    let all = cases();
    for case in list(&all, "size_cases") {
        let text = case["changes"]["Notes/sized.md"]["text"].as_str().unwrap();
        assert_eq!(
            text.chars().count() as u64,
            case["chars"].as_u64().unwrap(),
            "{}",
            case["name"]
        );
    }
    let failures = run_all(list(&all, "size_cases"));
    assert!(
        failures.is_empty(),
        "{} failing:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn corpus_cases_match_the_fixtures() {
    let all = cases();
    let failures = run_all(list(&all, "corpus_cases"));
    assert!(
        failures.is_empty(),
        "{} failing:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

fn survey_case(case: &Value) -> Vec<String> {
    let mut diffs = Vec::new();
    let corpus = corpus_of(&case["files"]);
    let expected = &case["expected"];
    if expected["clean"].as_bool() != Some(corpus.clean()) {
        diffs.push(format!("clean {} != {}", corpus.clean(), expected["clean"]));
    }
    let (g, e) = (
        sorted_problems(corpus.outside.values()),
        sorted_expected(&expected["outside"]),
    );
    if g != e {
        diffs.push(format!("outside {g:?} != {e:?}"));
    }
    let others: Vec<&String> = corpus.others.keys().collect();
    let want_others: Vec<&str> = expected["others"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    if others != want_others {
        diffs.push(format!("others {others:?} != {want_others:?}"));
    }
    let admitted: Vec<&str> = corpus.documents().map(|d| d.path()).collect();
    let want_admitted: Vec<&str> = expected["admitted"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    if admitted != want_admitted {
        diffs.push(format!("admitted {admitted:?} != {want_admitted:?}"));
    }
    let problems: BTreeMap<&String, Vec<String>> = corpus
        .problems
        .iter()
        .filter(|(_, p)| !p.is_empty())
        .map(|(path, p)| (path, sorted_problems(p.iter())))
        .collect();
    let want_problems: BTreeMap<&String, Vec<String>> = expected["problems"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(path, p)| (path, sorted_expected(p)))
        .collect();
    if problems != want_problems {
        diffs.push(format!("problems {problems:?} != {want_problems:?}"));
    }
    diffs
}

#[test]
fn survey_cases_match_the_fixtures() {
    let all = cases();
    let failures: Vec<String> = list(&all, "survey_cases")
        .iter()
        .filter_map(|case| {
            let diffs = survey_case(case);
            (!diffs.is_empty()).then(|| format!("{}: {}", case["name"], diffs.join("; ")))
        })
        .collect();
    assert!(
        failures.is_empty(),
        "{} failing:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
