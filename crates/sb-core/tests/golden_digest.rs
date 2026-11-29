//! The `input_digest` golden vectors of `tests/golden/digest_cases.json`.

use sb_core::digest::{ChangeRequest, canonical_json, input_digest};

#[test]
fn digest_vectors_match_the_fixtures() {
    let all = sb_testkit::read_json(&sb_testkit::golden_dir().join("digest_cases.json"));
    let vectors = all["vectors"].as_array().unwrap();
    assert_eq!(vectors.len(), 11);
    assert_eq!(
        vectors.len() as u64,
        all["counts"]["vectors"].as_u64().unwrap()
    );
    for vector in vectors {
        let name = vector["name"].as_str().unwrap();
        let request: ChangeRequest = serde_json::from_value(vector["request"].clone())
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(
            canonical_json(&request),
            vector["canonical_json"].as_str().unwrap(),
            "{name}"
        );
        assert_eq!(
            input_digest(&request),
            vector["input_digest"].as_str().unwrap(),
            "{name}"
        );
    }
}

#[test]
fn request_id_and_session_do_not_change_the_digest() {
    let all = sb_testkit::read_json(&sb_testkit::golden_dir().join("digest_cases.json"));
    let vectors = all["vectors"].as_array().unwrap();
    let digest = |name: &str| {
        vectors
            .iter()
            .find(|v| v["name"] == name)
            .map(|v| v["input_digest"].as_str().unwrap().to_owned())
            .unwrap()
    };
    assert_eq!(digest("put_create"), digest("put_create_other_request_id"));
    assert_ne!(
        digest("multi_change_order_matters"),
        digest("multi_change_order_swapped")
    );
}
