//! `tests/fixtures/utf8_neutrality.md`: non-English prose reads and round-trips byte for byte, an
//! NFC path is accepted, an NFD path is refused naming NFC, and `U+00A0` and `U+3000` in a text
//! are refused.

use sb_core::documents::{Code, Reading, parse, place};
use serde_json::Value;

fn fixture() -> (Vec<u8>, String) {
    let path = sb_testkit::fixtures_dir().join("utf8_neutrality.md");
    let data = std::fs::read(path).expect("fixture");
    let text = String::from_utf8(data.clone()).expect("UTF-8");
    (data, text)
}

fn cases(text: &str) -> Value {
    let start = text.find("```json\n").expect("json block") + "```json\n".len();
    let end = start + text[start..].find("```").expect("block end");
    serde_json::from_str(&text[start..end]).expect("cases")
}

fn document(path: &str, data: &[u8]) -> sb_core::documents::Document {
    match parse(path, data).expect("a document path") {
        Reading::Document(d) => d,
        Reading::Rejected(r) => panic!("{path}: {:?}", r.problems),
    }
}

#[test]
fn body_round_trips_byte_for_byte() {
    let (data, text) = fixture();
    let doc = document("Notes/utf8-neutrality.md", &data);
    assert_eq!(doc.text.as_bytes(), data.as_slice());
    assert_eq!(doc.body.title().unwrap().text, "UTF-8 Neutrality Fixture");
    let cases = cases(&text);
    for name in cases["round_trip_sections"].as_array().unwrap() {
        let name = name.as_str().unwrap();
        let heading = doc
            .body
            .section_named(name)
            .unwrap_or_else(|| panic!("{name}"));
        let section = &doc.text[heading.content_start..heading.section_end];
        assert!(text.contains(section));
        // Each section holds non-ASCII prose, kept verbatim.
        assert!(!section.is_ascii(), "{name}");
    }
}

#[test]
fn nfc_path_is_accepted_and_nfd_refused() {
    let (_, text) = fixture();
    let cases = cases(&text);
    let nfc = cases["nfc_path"].as_str().unwrap();
    let nfd = cases["nfd_path_escaped"].as_str().unwrap();
    assert_ne!(nfc, nfd);
    assert!(place(nfc).is_ok());
    let error = place(nfd).unwrap_err();
    assert!(error.is_not_nfc());
    assert!(error.to_string().ends_with(": not NFC"));
    let body = b"# Diary\n\nA synthetic diary entry.\n";
    assert!(matches!(parse(nfc, body), Ok(Reading::Document(_))));
}

#[test]
fn invisible_spaces_are_refused() {
    let (_, text) = fixture();
    let cases = cases(&text);
    let rejected = cases["rejected_characters"].as_array().unwrap();
    assert_eq!(rejected.len(), 2);
    for case in rejected {
        let sample = case["sample"].as_str().unwrap();
        let codepoint = case["codepoint"].as_str().unwrap();
        let body = format!("# Sample\n\nA line with {sample} inside.\n");
        let Reading::Rejected(r) = parse("Notes/sample.md", body.as_bytes()).unwrap() else {
            panic!("{codepoint} was admitted");
        };
        assert_eq!(r.problems.len(), 1);
        assert_eq!(r.problems[0].code, Code::TextInvalid);
        assert_eq!(
            r.problems[0].detail,
            format!("{codepoint} is outside the character range")
        );
        assert_eq!(r.problems[0].line, Some(3));
    }
}

#[test]
fn nfd_body_text_reads() {
    // Body text is not normalized or refused for being NFD; only paths are.
    let body = "# Cafe\n\nA cafe\u{301} visit.\n";
    let doc = document("Notes/cafe.md", body.as_bytes());
    assert_eq!(doc.text, body);
}
