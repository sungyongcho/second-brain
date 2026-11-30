//! Golden fixtures (`tests/golden/`): schema, counts and internal consistency.

use std::collections::{BTreeMap, BTreeSet};

use sb_testkit::{ROLES, golden_dir, read_json};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

const FILES: [&str; 4] = [
    "finding_codes.json",
    "documents_cases.json",
    "plan_gate_cases.json",
    "digest_cases.json",
];

fn load(name: &str) -> Value {
    read_json(&golden_dir().join(name))
}

fn arr<'a>(v: &'a Value, key: &str) -> &'a Vec<Value> {
    v[key]
        .as_array()
        .unwrap_or_else(|| panic!("{key} is an array"))
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key} is a string in {v}"))
}

fn codes(v: &Value, key: &str) -> BTreeSet<String> {
    arr(v, key)
        .iter()
        .map(|c| s(c, "code").to_owned())
        .collect()
}

fn judge_codes() -> BTreeSet<String> {
    codes(&load("finding_codes.json"), "judge_codes")
}

fn gate_codes() -> BTreeSet<String> {
    codes(&load("finding_codes.json"), "plan_gate_codes")
}

/// Every problem list inside a candidate case's `expected`.
fn problem_lists(expected: &Value) -> Vec<&Value> {
    ["problems", "existing", "reported", "own_problems"]
        .iter()
        .filter_map(|k| expected.get(*k))
        .flat_map(|v| v.as_array().unwrap().iter())
        .collect()
}

fn expected_codes(expected: &Value, key: &str) -> Vec<String> {
    arr(expected, key)
        .iter()
        .map(|p| s(p, "code").to_owned())
        .collect()
}

fn case<'a>(cases: &'a [Value], name: &str) -> &'a Value {
    cases
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("case {name} exists"))
}

#[test]
fn every_golden_file_parses_and_is_hygienic() {
    for name in FILES {
        let path = golden_dir().join(name);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.is_ascii(),
            "{name}: written ASCII-only (non-ASCII as escapes)"
        );
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["schema"], 1, "{name}");
        assert_eq!(v["about"]["inputs"], "synthetic only", "{name}");
        for banned in ["/home/", "/Users/", "/run/user/", "C:\\"] {
            assert!(!text.contains(banned), "{name} contains {banned}");
        }
    }
}

#[test]
fn finding_codes_catalog_is_complete() {
    let v = load("finding_codes.json");
    let judge = arr(&v, "judge_codes");
    let gate = arr(&v, "plan_gate_codes");
    assert_eq!(judge.len(), 29);
    assert_eq!(gate.len(), 19);
    assert_eq!(
        v["counts"],
        json!({"judge_codes": 29, "plan_gate_codes": 19})
    );
    assert_eq!(judge_codes().len(), 29, "judge codes are unique");
    assert_eq!(gate_codes().len(), 19, "gate codes are unique");
    assert!(judge_codes().is_disjoint(&gate_codes()));
    let mut by_effect: BTreeMap<String, usize> = BTreeMap::new();
    for c in judge {
        *by_effect.entry(s(c, "effect").to_owned()).or_default() += 1;
    }
    assert_eq!(
        by_effect,
        BTreeMap::from([
            ("reject".to_owned(), 9),
            ("block".to_owned(), 19),
            ("report".to_owned(), 1)
        ])
    );
    for c in gate {
        assert_eq!(c["effect"], "block");
    }
    for code in [
        "frontmatter_invalid",
        "text_invalid",
        "size_exceeded",
        "link_unrewritable",
        "auth_account_unresolved",
        "markdown_link",
    ] {
        assert!(judge_codes().contains(code), "{code}");
    }
    for code in [
        "finished_changed",
        "done_when_changed",
        "state_reason_missing",
        "dependency_cycle",
        "transition_invalid",
    ] {
        assert!(gate_codes().contains(code), "{code}");
    }
    let roles: Vec<&str> = arr(&v, "roles").iter().map(|r| s(r, "role")).collect();
    assert_eq!(roles, ROLES.to_vec());
    assert_eq!(arr(&v, "slice_states").len(), 8);
    assert_eq!(arr(&v, "field_names").len(), 10);
    assert_eq!(v["lead_max_chars"], 300);
}

#[test]
fn documents_cases_have_expected_shape_and_coverage() {
    let v = load("documents_cases.json");
    let groups = [
        "parse_cases",
        "rewrite_cases",
        "size_cases",
        "corpus_cases",
        "survey_cases",
    ];
    let mut total = 0;
    for g in groups {
        let cases = arr(&v, g);
        assert_eq!(v["counts"][g], cases.len(), "{g} count");
        let names: BTreeSet<&str> = cases.iter().map(|c| s(c, "name")).collect();
        assert_eq!(names.len(), cases.len(), "{g} names are unique");
        total += cases.len();
    }
    assert!(total >= 120, "{total} document cases");
    assert_eq!(v["limits"]["soft_doc_chars"], 8000);
    assert_eq!(v["limits"]["max_doc_chars"], 16000);

    let known: BTreeSet<String> = judge_codes().union(&gate_codes()).cloned().collect();
    let mut seen = BTreeSet::new();
    for g in ["parse_cases", "size_cases", "corpus_cases"] {
        for c in arr(&v, g) {
            for p in problem_lists(&c["expected"]) {
                let code = s(p, "code");
                assert!(known.contains(code), "{}: unknown code {code}", c["name"]);
                assert!(["reject", "block", "report"].contains(&s(p, "effect")));
                seen.insert(code.to_owned());
            }
        }
    }
    for c in arr(&v, "survey_cases") {
        for p in arr(&c["expected"], "outside") {
            seen.insert(s(p, "code").to_owned());
        }
        for list in c["expected"]["problems"].as_object().unwrap().values() {
            for p in list.as_array().unwrap() {
                seen.insert(s(p, "code").to_owned());
            }
        }
    }
    for c in arr(&v, "rewrite_cases") {
        for p in arr(&c["expected"], "problems") {
            seen.insert(s(p, "code").to_owned());
        }
    }
    let not_exercised: BTreeSet<String> = v["not_exercised"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    let missing: Vec<_> = judge_codes()
        .difference(&seen)
        .filter(|c| !not_exercised.contains(*c))
        .cloned()
        .collect();
    assert!(
        missing.is_empty(),
        "judge codes never exercised: {missing:?}"
    );
    assert_eq!(not_exercised, BTreeSet::from(["body_unparsed".to_owned()]));
}

#[test]
fn strict_yaml_and_text_hygiene_cases() {
    let v = load("documents_cases.json");
    let parse = arr(&v, "parse_cases");
    for name in [
        "yaml_anchor",
        "yaml_alias",
        "yaml_explicit_tag",
        "yaml_custom_tag",
        "yaml_duplicate_key",
        "yaml_merge_key",
        "yaml_too_deep",
        "unterminated_header",
    ] {
        let c = case(parse, name);
        assert_eq!(c["expected"]["admitted"], false, "{name}");
        assert_eq!(
            expected_codes(&c["expected"], "own_problems"),
            vec!["frontmatter_invalid"],
            "{name}"
        );
    }
    for name in [
        "body_nbsp_u00a0",
        "body_ideographic_space_u3000",
        "body_narrow_nbsp_u202f",
    ] {
        let c = case(parse, name);
        assert_eq!(
            expected_codes(&c["expected"], "own_problems"),
            vec!["text_invalid"],
            "{name}"
        );
    }
    for name in [
        "path_nbsp_u00a0",
        "path_ideographic_space_u3000",
        "path_nfd_rejected",
    ] {
        let c = case(parse, name);
        assert_eq!(
            expected_codes(&c["expected"], "own_problems"),
            vec!["path_syntax"],
            "{name}"
        );
    }
    assert!(s(&case(parse, "path_nfd_rejected")["expected"], "path_error").ends_with("not NFC"));
    for name in ["path_nfc_accepted", "body_non_ascii_prose", "body_nfd_text"] {
        assert_eq!(case(parse, name)["expected"]["admitted"], true, "{name}");
    }
    let forbidden = s(&v, "forbidden_text_characters");
    assert!(forbidden.contains('\u{a0}') && forbidden.contains('\u{3000}'));
}

#[test]
fn baseline_aware_size_cases() {
    let v = load("documents_cases.json");
    let size = arr(&v, "size_cases");
    let outcome = |name: &str| {
        let e = &case(size, name)["expected"];
        (
            e["accepted"].as_bool().unwrap(),
            expected_codes(e, "problems"),
            expected_codes(e, "existing"),
            e["soft_advisory"].as_bool().unwrap(),
        )
    };
    let none: Vec<String> = vec![];
    let size_exceeded = vec!["size_exceeded".to_owned()];
    assert_eq!(
        outcome("create_soft_8000"),
        (true, none.clone(), none.clone(), false)
    );
    assert_eq!(
        outcome("create_soft_8001"),
        (true, none.clone(), none.clone(), true)
    );
    assert_eq!(
        outcome("create_hard_16000"),
        (true, none.clone(), none.clone(), true)
    );
    assert_eq!(
        outcome("create_hard_16001"),
        (false, size_exceeded.clone(), none.clone(), true)
    );
    assert_eq!(
        outcome("shrink_17000_to_16500"),
        (true, none.clone(), size_exceeded.clone(), true)
    );
    assert_eq!(
        outcome("grow_17000_to_17500"),
        (false, size_exceeded.clone(), none.clone(), true)
    );
    assert_eq!(
        outcome("shrink_17000_to_15000"),
        (true, none.clone(), none.clone(), true)
    );
    assert_eq!(
        outcome("same_17000_touch"),
        (true, none.clone(), size_exceeded, true)
    );
    // The character count is measured in Unicode scalar values of the whole document.
    for c in size {
        let text = s(&c["changes"]["Notes/sized.md"], "text");
        assert_eq!(
            text.chars().count() as u64,
            c["chars"].as_u64().unwrap(),
            "{}",
            c["name"]
        );
    }
}

#[test]
fn latin_sign_in_provider_cases() {
    let v = load("documents_cases.json");
    let corpus = arr(&v, "corpus_cases");
    for (name, refused) in [
        ("sign_in_github", true),
        ("sign_in_google", true),
        ("sign_in_apple_id", true),
        ("sign_in_x", true),
        ("sign_in_twitter", true),
        ("sign_in_xbox", false),
        ("sign_in_own_service", false),
        ("sign_in_password", false),
        ("sign_in_github_resolved", false),
    ] {
        let e = &case(corpus, name)["expected"];
        assert_eq!(e["accepted"], !refused, "{name}");
        if refused {
            assert_eq!(
                expected_codes(e, "problems"),
                vec!["auth_account_unresolved"],
                "{name}"
            );
        }
    }
}

#[test]
fn rewrite_cases_have_consistent_byte_spans() {
    let v = load("documents_cases.json");
    let cases = arr(&v, "rewrite_cases");
    let mut multibyte = false;
    for c in cases {
        let text = s(c, "text");
        let chars: Vec<char> = text.chars().collect();
        for o in arr(c, "occurrences") {
            for (ck, bk) in [
                ("char_span", "byte_span"),
                ("occurrence_char_span", "occurrence_byte_span"),
            ] {
                if o[ck].is_null() {
                    assert!(o[bk].is_null());
                    continue;
                }
                let cs: Vec<usize> = serde_json::from_value(o[ck].clone()).unwrap();
                let bs: Vec<usize> = serde_json::from_value(o[bk].clone()).unwrap();
                let by_chars: String = chars[cs[0]..cs[1]].iter().collect();
                assert_eq!(&text[bs[0]..bs[1]], by_chars, "{}", c["name"]);
                multibyte |= bs[0] != cs[0];
            }
        }
    }
    assert!(multibyte, "at least one span sits after multi-byte text");
    let folded = case(cases, "rewrite_folded_unrewritable");
    assert_eq!(folded["expected"]["changed"], false);
    assert_eq!(
        expected_codes(&folded["expected"], "problems"),
        vec!["link_unrewritable"]
    );
    let main = case(cases, "rewrite_frontmatter_and_body");
    let out = s(&main["expected"], "text");
    assert!(out.contains("[[Accounts/dev/github/new-name/account|old]]"));
    assert!(
        out.contains("`[[Accounts/dev/github/old-name/account]]`"),
        "code spans are untouched"
    );
}

#[test]
fn plan_gate_cases_cover_every_code_and_the_transition_table() {
    let v = load("plan_gate_cases.json");
    let cases = arr(&v, "cases");
    assert_eq!(v["counts"]["cases"], cases.len());
    let table = arr(&v, "transition_table");
    assert_eq!(table.len(), 56, "8 states x 7 targets");
    assert_eq!(v["counts"]["legal_transitions"], 29);
    let legal = table.iter().filter(|t| t["legal"] == true).count();
    assert_eq!(legal, 29);
    for t in table {
        let from = s(t, "from");
        let to = s(t, "to");
        let e = &case(cases, &format!("transition_{from}_to_{to}"))["expected"];
        if ["completed", "cancelled"].contains(&from) {
            assert_eq!(
                t["legal"], false,
                "{from} -> {to}: finished slices never move"
            );
            assert!(expected_codes(e, "problems").contains(&"finished_changed".to_owned()));
        }
        if to == "planned" {
            assert_eq!(t["legal"], false, "{from} -> planned");
        }
    }
    let gate = gate_codes();
    let mut seen = BTreeSet::new();
    for c in cases {
        for p in problem_lists(&c["expected"]) {
            seen.insert(s(p, "code").to_owned());
        }
    }
    let missing: Vec<_> = gate.difference(&seen).collect();
    assert!(
        missing.is_empty(),
        "gate codes never exercised: {missing:?}"
    );

    let accepted = |name: &str| case(cases, name)["expected"]["accepted"].as_bool().unwrap();
    let refused_with = |name: &str, code: &str| {
        let e = &case(cases, name)["expected"];
        assert_eq!(e["accepted"], false, "{name}");
        assert!(
            expected_codes(e, "problems").contains(&code.to_owned()),
            "{name} lacks {code}"
        );
    };
    assert!(accepted("finished_mechanical_rewrite_on_move"));
    assert!(accepted("finished_mechanical_rewrite_on_retire"));
    refused_with("finished_rewrite_plus_edit_refused", "finished_changed");
    refused_with("finished_changed_edit", "finished_changed");
    refused_with("finished_deleted", "finished_changed");
    refused_with("done_when_changed_running", "done_when_changed");
    assert!(accepted("done_when_changed_planned_ok"));
    refused_with("state_reason_missing_no_paragraph", "state_reason_missing");
    refused_with("state_reason_removed_same_state", "state_reason_missing");
    refused_with("held_not_started_to_implemented", "transition_invalid");
    assert!(accepted("held_started_to_implemented"));
    refused_with("slice_cycle_same_plan", "dependency_cycle");
    refused_with("cross_plan_slice_cycle", "dependency_cycle");
    refused_with("plan_cycle", "dependency_cycle");
    assert!(accepted("cross_plan_ok"));
}

fn canonical(request: &Value) -> String {
    let changes: Vec<Value> = arr(request, "changes")
        .iter()
        .map(|c| {
            let mut m: Map<String, Value> = c.as_object().unwrap().clone();
            if m.get("successor") == Some(&Value::Null) {
                m.remove("successor");
            }
            Value::Object(m)
        })
        .collect();
    // serde_json's default map is ordered by key: the canonical form sorts its keys.
    let object = json!({
        "reason": request["reason"],
        "sources": request["sources"],
        "observed": request["observed"],
        "changes": changes,
    });
    serde_json::to_string(&object).unwrap()
}

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[test]
fn digest_vectors_reproduce_in_rust() {
    let v = load("digest_cases.json");
    let vectors = arr(&v, "vectors");
    assert_eq!(v["counts"]["vectors"], vectors.len());
    assert!(vectors.len() >= 10);
    let mut by_name = BTreeMap::new();
    for vec in vectors {
        let name = s(vec, "name");
        let canon = canonical(&vec["request"]);
        assert_eq!(canon, s(vec, "canonical_json"), "{name}: canonical JSON");
        let digest = sha256_hex(&canon);
        assert_eq!(digest, s(vec, "input_digest"), "{name}: digest");
        assert_eq!(digest.len(), 64);
        by_name.insert(name.to_owned(), digest);
    }
    assert_eq!(
        by_name["put_create"], by_name["put_create_other_request_id"],
        "request_id and session are excluded from the digest"
    );
    assert_ne!(
        by_name["multi_change_order_matters"],
        by_name["multi_change_order_swapped"]
    );
    assert_ne!(
        by_name["delete_without_successor"],
        by_name["delete_with_successor"]
    );
    let raw = vectors
        .iter()
        .find(|x| x["name"] == "non_ascii_unescaped")
        .unwrap();
    assert!(
        !s(raw, "canonical_json").is_ascii(),
        "non-ASCII is written raw"
    );
}
