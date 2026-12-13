//! Write, investigate and resolve a disagreement without losing the original sources.

mod support;

use serde_json::{Value, json};
use support::{Sandbox, ok, refused};

const FIRST: &str = "Notes/relay-contract.md";
const OTHER: &str = "Notes/relay-minutes.md";

fn put(path: &str, revision: Value, title: &str, records: &[Value]) -> Value {
    let lines = records
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    let text = format!(
        "# {title}\n\nDated observations for {title}.\n\n[[System/System]]\n\n## Terms\n\n```sb-evidence\n{lines}\n```\n"
    );
    json!({"kind":"put", "path":path, "revision":revision, "text":text})
}

fn request(id: &str, changes: &[Value]) -> String {
    json!({"request_id":id, "reason":"Record the relay terms", "changes": changes}).to_string()
}

fn price(value: &str, source: &str, start: &str) -> Value {
    json!({"key":"relay.price", "kind":"decision", "value":value, "source":source, "valid_from":start})
}

#[test]
fn a_later_record_does_not_resolve_a_conflict_but_an_explicit_end_does() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let mut old = price("42", "Contract p. 4", "2022-01-01");
    let new = price("47", "Minutes p. 2", "2023-01-01");
    let mut question = json!({"key":"relay.price","question":"Did the amendment take effect?",
        "source":"Contract p. 9","valid_from":"2022-12-15","observed_at":"2023-03-01"});
    let create = request(
        "relay-open",
        &[
            put(
                FIRST,
                Value::Null,
                "Relay Contract",
                &[old.clone(), question.clone()],
            ),
            put(
                OTHER,
                Value::Null,
                "Relay Minutes",
                std::slice::from_ref(&new),
            ),
        ],
    );
    ok(&sb.run_stdin(&["write", "-"], &create));

    let at = |day: &str| ok(&sb.run(&["evidence", "relay.price", "--as-of", day]));
    let before = at("2022-12-14");
    assert_eq!(before["total"], 1);
    assert_eq!(before["results"][0]["value"], "42");
    let during = at("2023-01-01");
    assert_eq!(during["total"], 3);
    for i in 0..2 {
        assert_eq!(during["results"][i]["state"], "conflict");
    }
    assert_eq!(during["results"][2]["state"], "open");
    let queue = ok(&sb.run(&["evidence", "--view", "queue", "--limit", "2"]));
    assert_eq!(queue["next_offset"], 2);
    let rest = ok(&sb.run(&["evidence", "--view", "queue", "--offset", "2"]));
    assert_eq!(rest["next_offset"], Value::Null);
    assert_eq!(rest["results"][0]["question"], question["question"]);
    let health = ok(&sb.run(&["health"]));
    let items = health["advisories"].as_array().unwrap();
    let finding = items
        .iter()
        .find(|f| f["kind"] == "evidence_conflict")
        .unwrap();
    assert_eq!(finding["paths"], json!([FIRST, OTHER]));
    for value in ["Contract p. 4", "Minutes p. 2", "2022-01-01", "2023-01-01"] {
        assert!(finding["detail"].as_str().unwrap().contains(value));
    }
    assert!(items.iter().any(|f| f["kind"] == "open_question"));

    let rev = ok(&sb.run(&["pull", FIRST]))["revision"].clone();
    let loss = request(
        "relay-overwrite",
        &[put(FIRST, rev.clone(), "Relay Contract", &[new])],
    );
    let refusal = refused(&sb.run_stdin(&["write", "-"], &loss));
    assert_eq!(refusal["code"], "approval_required");
    ok(&sb.run_stdin(&["propose", "-"], &loss));
    let diff = ok(&sb.run(&["proposals", "show", "relay-overwrite"]));
    assert_eq!(
        diff["manifest"]["approvals"][FIRST],
        json!(["evidence_loss"])
    );
    assert_eq!(at("2023-01-01")["total"], 3);

    old["valid_to"] = json!("2023-01-01");
    let unsupported = request(
        "relay-unsupported",
        &[put(
            FIRST,
            rev.clone(),
            "Relay Contract",
            &[old.clone(), question.clone()],
        )],
    );
    assert_eq!(
        refused(&sb.run_stdin(&["write", "-"], &unsupported))["code"],
        "approval_required"
    );
    old["resolution"] = json!("The amendment replaces the rate");
    old["resolved_source"] = json!("Signed amendment p. 1");
    question["valid_to"] = json!("2023-03-02");
    question["resolution"] = json!("Effective January 1");
    question["resolved_source"] = json!("Signed amendment p. 1");
    let close = request(
        "relay-close",
        &[put(FIRST, rev, "Relay Contract", &[old, question])],
    );
    ok(&sb.run_stdin(&["write", "-"], &close));
    assert_eq!(at("2022-12-31")["results"][0]["value"], "42");
    assert_eq!(at("2023-01-01")["results"][0]["value"], "47");
    assert_eq!(at("2023-03-02")["total"], 1);
    assert_eq!(ok(&sb.run(&["evidence", "--view", "queue"]))["total"], 0);
    let history = ok(&sb.run(&["evidence", "relay.price", "--view", "timeline"]));
    assert_eq!(history["results"][0]["state"], "current");
    assert_eq!(history["results"][1]["state"], "historical");
    assert_eq!(history["results"][2]["state"], "resolved");
    assert_eq!(
        history["results"][2]["resolved_source"],
        "Signed amendment p. 1"
    );
    let map = ok(&sb.run(&["pull", FIRST, "--map"]));
    assert_eq!(map["text"], "");
    assert_eq!(
        map["map"]["within_note"]["records"][0]["state"],
        "historical"
    );
    assert_eq!(map["map"]["within_note"]["records"][0]["line"], 10);
    for day in ["2021-12-31", "2022-12-31", "2023-01-01", "2023-03-02"] {
        let records = ok(&sb.run(&[
            "evidence",
            "relay.price",
            "--scope",
            FIRST,
            "--view",
            "timeline",
            "--as-of",
            day,
        ]));
        let map = ok(&sb.run(&["pull", FIRST, "--map", "--as-of", day]));
        let hits = ok(&sb.run(&["search", "relay price", "--scope", FIRST, "--as-of", day]));
        let picture = &map["map"]["within_note"];
        let hints = &hits["results"][0]["evidence"];
        assert_eq!(picture["as_of"], day);
        assert_eq!(hits["as_of"], day);
        assert_eq!(hints["as_of"], day);
        assert_eq!(records["total"], 2);
        for (i, record) in records["results"].as_array().unwrap().iter().enumerate() {
            for view in [picture, hints] {
                for field in ["key", "line", "state"] {
                    assert_eq!(view["records"][i][field], record[field], "{day}: {field}");
                }
            }
        }
    }
    let advisories = ok(&sb.run(&["health"]))["advisories"].clone();
    assert!(
        advisories
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["kind"] != "evidence_conflict" && f["kind"] != "open_question")
    );
}

#[test]
fn a_split_must_retain_evidence_in_the_same_search_partition_and_standing() {
    let sb = Sandbox::new();
    sb.init();
    let record = price("42", "Order p. 1", "2022-01-01");
    let create = request(
        "relay-origin",
        &[put(
            FIRST,
            Value::Null,
            "Relay",
            std::slice::from_ref(&record),
        )],
    );
    ok(&sb.run_stdin(&["write", "-"], &create));
    let rev = ok(&sb.run(&["pull", FIRST]))["revision"].clone();
    let split = |id: &str, path: &str| {
        let mut destination = put(
            path,
            Value::Null,
            "Relay Terms",
            std::slice::from_ref(&record),
        );
        destination["text"] = json!(
            destination["text"]
                .as_str()
                .unwrap()
                .replace("## Terms", "## Outcome")
        );
        request(id, &[put(FIRST, rev.clone(), "Relay", &[]), destination])
    };
    for (id, path) in [
        ("relay-log", "Projects/acme-api/logs/2024-04-03-relay.md"),
        ("relay-system", "System/relay-terms.md"),
    ] {
        let change = split(id, path);
        assert_eq!(
            refused(&sb.run_stdin(&["write", "-"], &change))["code"],
            "approval_required"
        );
        ok(&sb.run_stdin(&["propose", "-"], &change));
        let diff = ok(&sb.run(&["proposals", "show", id]));
        assert_eq!(
            diff["manifest"]["approvals"][FIRST],
            json!(["evidence_loss"])
        );
    }
    ok(&sb.run_stdin(&["write", "-"], &split("relay-note", OTHER)));
    let current = ok(&sb.run(&["evidence", "relay.price"]));
    assert_eq!(current["total"], 1);
    assert_eq!(current["results"][0]["path"], OTHER);
}

#[test]
fn lookup_and_search_apply_scope_before_comparing_claims() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let local = price("42", "Order p. 1", "2022-01-01");
    let hidden = price("47", "Private memo", "2022-01-01");
    let absent = json!({"key":"relay.price","kind":"absence","value":"Not in the appendix",
        "source":"Appendix p. 3","valid_from":"2022-01-01"});
    let inferred = json!({"key":"relay.cost","kind":"inference","value":"Estimate",
        "source":"Costs p. 2","valid_from":"2022-01-01"});
    let create = request(
        "relay-scope",
        &[
            put(
                FIRST,
                Value::Null,
                "Relay Contract",
                &[local, absent, inferred],
            ),
            put(
                "System/relay-budget.md",
                Value::Null,
                "Relay Budget",
                &[hidden],
            ),
        ],
    );
    ok(&sb.run_stdin(&["write", "-"], &create));
    let found = ok(&sb.run(&["evidence", "relay.price"]));
    assert_eq!(found["total"], 2);
    assert_eq!(found["results"][0]["state"], "current");
    assert_eq!(found["results"][1]["state"], "absence");
    assert_eq!(found["unsearched"]["System"], 1);
    assert!(!found.to_string().contains("Private memo"));
    assert_eq!(
        ok(&sb.run(&["evidence", "relay.cost"]))["results"][0]["state"],
        "inferred"
    );
    let queue = ok(&sb.run(&["evidence", "--view", "queue"]));
    assert_eq!(queue["total"], 1);
    assert_eq!(queue["results"][0]["state"], "absence");
    let system = ok(&sb.run(&["evidence", "relay.price", "--area", "System"]));
    assert_eq!(system["total"], 1);
    assert_eq!(system["results"][0]["state"], "current");
    assert_eq!(system["results"][0]["source"], "Private memo");
    // Vault-wide Health can see a disagreement that neither scoped queue can see.
    let health = ok(&sb.run(&["health"]));
    let conflict = health["advisories"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["kind"] == "evidence_conflict")
        .unwrap();
    assert_eq!(conflict["paths"], json!([FIRST, "System/relay-budget.md"]));
    assert!(
        conflict["next_step"]
            .as_str()
            .unwrap()
            .contains("--area System")
    );
    let owner = ok(&sb.run(&["health", "System"]));
    assert!(
        owner["advisories"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["kind"] != "evidence_conflict")
    );
    let search = ok(&sb.run(&["search", "relay.price"]));
    assert!(search["scope_hint"].is_string());
    assert!(!search.to_string().contains("Private memo"));
    let hit = search["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["path"] == FIRST)
        .unwrap();
    assert_eq!(hit["evidence"]["records"][0]["state"], "current");
    let old = ok(&sb.run(&["evidence", "--view", "timeline", "--as-of", "2021-12-31"]));
    assert!(
        old["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["state"] == "future")
    );
    for args in [
        &["--as-of", "2021-02-29"],
        &["--area", "Typo"],
        &["--limit", "0"],
    ] {
        let out = sb.run(&["evidence", args[0], args[1]]);
        assert!(!out.status.success());
        let error: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(error["code"], "invalid_request");
    }
}
