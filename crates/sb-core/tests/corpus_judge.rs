//! The canonical English corpus (`tests/corpus`) judges clean: every document admitted, with no
//! finding of any effect.

use std::sync::Arc;

use sb_core::documents::{JudgeRules, Source, survey};

#[test]
fn corpus_judges_with_zero_findings() {
    let root = sb_testkit::corpus_dir();
    let manifest = sb_testkit::read_json(&root.join("manifest.json"));
    let files: Vec<String> = sb_testkit::list_files(&root)
        .into_iter()
        .filter(|p| p != "manifest.json")
        .collect();
    let entries = files.iter().map(|path| {
        let data = std::fs::read(root.join(path)).expect("corpus file");
        (path.clone(), Source::Bytes(data))
    });
    let corpus = survey(entries, Arc::new(JudgeRules::default()));
    assert!(corpus.clean());
    assert!(corpus.outside.is_empty(), "{:?}", corpus.outside);
    assert!(corpus.others.is_empty(), "{:?}", corpus.others);
    let findings: Vec<String> = corpus
        .problems
        .values()
        .flatten()
        .map(ToString::to_string)
        .collect();
    assert!(findings.is_empty(), "{}", findings.join("\n"));
    let admitted: Vec<&str> = corpus.documents().map(|d| d.path()).collect();
    let documents = manifest["documents"].as_array().expect("documents");
    assert_eq!(admitted.len(), documents.len());
    assert_eq!(admitted.len(), 27);
    for entry in documents {
        let path = entry["path"].as_str().unwrap();
        let doc = corpus
            .reading(path)
            .and_then(|r| r.document())
            .unwrap_or_else(|| panic!("{path} is not admitted"));
        assert_eq!(
            doc.role().as_str(),
            entry["role"].as_str().unwrap(),
            "{path}"
        );
    }
}

#[test]
fn corpus_notes_stay_under_the_soft_size() {
    let root = sb_testkit::corpus_dir();
    let rules = JudgeRules::default();
    for path in sb_testkit::list_files(&root) {
        let text = std::fs::read_to_string(root.join(&path)).unwrap();
        assert!(text.chars().count() < rules.soft_doc_chars, "{path}");
    }
}
