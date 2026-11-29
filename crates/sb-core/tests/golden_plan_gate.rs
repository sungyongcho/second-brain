//! The plan-gate golden gate: every case of `tests/golden/plan_gate_cases.json`, and the
//! transition table.

mod common;

use sb_core::documents::SliceState;
use sb_core::plan_gate::states::legal;
use serde_json::Value;

fn cases() -> Value {
    sb_testkit::read_json(&sb_testkit::golden_dir().join("plan_gate_cases.json"))
}

#[test]
fn transition_table_matches_the_fixtures() {
    let all = cases();
    let table = all["transition_table"].as_array().unwrap();
    assert_eq!(
        table.len() as u64,
        all["counts"]["transitions"].as_u64().unwrap()
    );
    let mut legal_count = 0;
    for row in table {
        let from = SliceState::from_name(row["from"].as_str().unwrap()).unwrap();
        let to = SliceState::from_name(row["to"].as_str().unwrap()).unwrap();
        let want = row["legal"].as_bool().unwrap();
        assert_eq!(legal(from, to), want, "{from} -> {to}");
        legal_count += usize::from(want);
    }
    assert_eq!(
        legal_count as u64,
        all["counts"]["legal_transitions"].as_u64().unwrap()
    );
}

#[test]
fn plan_gate_cases_match_the_fixtures() {
    let all = cases();
    let list = all["cases"].as_array().unwrap();
    assert_eq!(list.len(), 89);
    assert_eq!(list.len() as u64, all["counts"]["cases"].as_u64().unwrap());
    let failures = common::run_all(list);
    assert!(
        failures.is_empty(),
        "{} failing:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
