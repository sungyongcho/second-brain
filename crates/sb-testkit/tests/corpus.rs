//! Canonical synthetic English corpus (`tests/corpus/`) against its independent manifest.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use sb_testkit::{AREAS, ROLES, corpus_dir, list_files, read_json, role_of, wikilink_targets};
use serde_json::Value;

const MANIFEST: &str = "manifest.json";

fn manifest() -> Value {
    read_json(&corpus_dir().join(MANIFEST))
}

fn documents() -> Vec<String> {
    list_files(&corpus_dir())
        .into_iter()
        .filter(|p| p != MANIFEST)
        .collect()
}

fn read(path: &str) -> String {
    fs::read_to_string(corpus_dir().join(path)).unwrap()
}

/// The body after an optional `---` frontmatter block.
fn body(text: &str) -> &str {
    if let Some(rest) = text.strip_prefix("---\n") {
        let end = rest.find("\n---\n").expect("frontmatter is closed");
        &rest[end + 5..]
    } else {
        text
    }
}

fn headings(text: &str, level: usize) -> Vec<String> {
    let marker = format!("{} ", "#".repeat(level));
    body(text)
        .lines()
        .filter_map(|l| l.strip_prefix(&marker).map(str::to_owned))
        .collect()
}

#[test]
fn manifest_matches_the_tree_exactly() {
    let m = manifest();
    let listed: Vec<String> = m["documents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["path"].as_str().unwrap().to_owned())
        .collect();
    let mut sorted = listed.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), listed.len(), "manifest paths are unique");
    assert_eq!(sorted, documents(), "manifest and tree differ");
    assert_eq!(m["counts"]["documents"], listed.len());
}

#[test]
fn roles_and_areas_match_the_path_classifier() {
    let m = manifest();
    let mut by_role: BTreeMap<String, u64> = BTreeMap::new();
    let mut by_area: BTreeMap<String, u64> = BTreeMap::new();
    for d in m["documents"].as_array().unwrap() {
        let path = d["path"].as_str().unwrap();
        let role = d["role"].as_str().unwrap();
        assert_eq!(role_of(path), Some(role), "{path}");
        let area = path.split_once('/').map(|(a, _)| a);
        assert_eq!(d["area"].as_str(), area, "{path}");
        *by_role.entry(role.to_owned()).or_default() += 1;
        *by_area
            .entry(area.unwrap_or("root").to_owned())
            .or_default() += 1;
    }
    let want_roles: BTreeMap<String, u64> =
        serde_json::from_value(m["counts"]["by_role"].clone()).unwrap();
    let want_areas: BTreeMap<String, u64> =
        serde_json::from_value(m["counts"]["by_area"].clone()).unwrap();
    assert_eq!(by_role, want_roles);
    assert_eq!(by_area, want_areas);
    let roles: BTreeSet<&str> = by_role.keys().map(String::as_str).collect();
    assert_eq!(roles, ROLES.iter().copied().collect(), "all 8 roles");
    let areas: Vec<&str> = m["areas"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert_eq!(areas, AREAS.to_vec());
    for area in AREAS {
        assert!(by_area.contains_key(area), "area {area} is covered");
    }
    assert!(by_area.contains_key("root"), "PRINCIPAL.md");
}

#[test]
fn every_document_has_one_title_a_short_lead_and_its_sections() {
    for path in documents() {
        let text = read(&path);
        assert!(text.is_ascii(), "{path}: the corpus is English-only ASCII");
        assert!(text.ends_with('\n') && !text.contains('\r'), "{path}");
        let b = body(&text);
        let mut lines = b.lines().skip_while(|l| l.trim().is_empty());
        let title = lines.next().unwrap_or_default();
        assert!(title.starts_with("# "), "{path}: first body line is the H1");
        assert_eq!(headings(&text, 1).len(), 1, "{path}: exactly one H1");
        let lead: Vec<&str> = lines
            .skip_while(|l| l.trim().is_empty())
            .take_while(|l| !l.trim().is_empty())
            .collect();
        let lead = lead.join("\n");
        assert!(!lead.is_empty() && !lead.starts_with('#'), "{path}: lead");
        assert!(lead.chars().count() <= 300, "{path}: lead <= 300");
        assert!(text.chars().count() < 8000, "{path}: under the soft limit");
        let h2 = headings(&text, 2);
        let required: &[&str] = match role_of(&path).unwrap() {
            "slice" => &["Scope", "Done When"],
            "log" => &["Outcome"],
            _ => &[],
        };
        for section in required {
            assert!(h2.iter().any(|h| h == section), "{path}: ## {section}");
        }
        if text.contains("state: in_progress") {
            assert!(h2.iter().any(|h| h == "State Changes"), "{path}");
        }
    }
}

#[test]
fn every_wikilink_resolves_to_a_corpus_document() {
    let docs: BTreeSet<String> = documents().into_iter().collect();
    let mut links = 0;
    for path in &docs {
        for target in wikilink_targets(&read(path)) {
            links += 1;
            let file = format!("{target}.md");
            assert!(
                docs.contains(&file),
                "{path}: [[{target}]] does not resolve"
            );
        }
    }
    assert!(links >= 15, "{links} links");
}

#[test]
fn feature_notes_exist_and_carry_their_content() {
    let m = manifest();
    let f = &m["features"];
    let docs: BTreeSet<String> = documents().into_iter().collect();

    let root = f["device_root"].as_str().unwrap();
    let history = f["device_change_history"].as_str().unwrap();
    let device = root.split('/').nth(1).unwrap();
    assert_eq!(root, format!("Devices/{device}/{device}.md"));
    assert_eq!(
        history,
        format!("Devices/{device}/{device}-change-history.md")
    );
    assert!(docs.contains(root) && docs.contains(history));

    let sign_in = &f["latin_sign_in_link"];
    let account = read(sign_in["account"].as_str().unwrap());
    assert!(account.contains("login_method: Sign in with GitHub"));
    let auth = sign_in["auth_account"].as_str().unwrap();
    assert!(account.contains(&format!("[[{}]]", auth.trim_end_matches(".md"))));
    assert!(auth.contains("/github/"));

    let hub = f["multi_hop_graph"]["hub"].as_str().unwrap();
    let hub_link = hub.trim_end_matches(".md");
    for source in f["multi_hop_graph"]["inbound"].as_array().unwrap() {
        let source = source.as_str().unwrap();
        assert!(
            wikilink_targets(&read(source))
                .iter()
                .any(|t| t == hub_link),
            "{source} links the hub"
        );
    }
    assert!(
        f["multi_hop_graph"]["inbound"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p.as_str().unwrap().starts_with("Deployments/"))
    );

    let rh = &f["repeated_heading_note"];
    let text = read(rh["path"].as_str().unwrap());
    let count = headings(&text, 3)
        .iter()
        .filter(|h| *h == rh["heading"].as_str().unwrap())
        .count();
    assert_eq!(count as u64, rh["occurrences"].as_u64().unwrap());

    for pair in f["conflation_pairs"].as_array().unwrap() {
        let query = pair["query"].as_str().unwrap();
        if let Some(expects) = pair["expects"].as_str() {
            for p in pair["paths"].as_array().unwrap() {
                let t = read(p.as_str().unwrap()).to_lowercase();
                assert!(t.contains(expects), "{p} contains {expects}");
            }
        } else {
            let exact = read(pair["exact_path"].as_str().unwrap()).to_lowercase();
            assert!(exact.contains(query), "exact note contains {query}");
            let other_key = if pair["stem_collision_path"].is_string() {
                "stem_collision_path"
            } else {
                "phrase_path"
            };
            let other = read(pair[other_key].as_str().unwrap()).to_lowercase();
            let distinct = pair["distinct_from"].as_str().unwrap();
            assert!(other.contains(distinct), "{other_key} contains {distinct}");
        }
    }
    assert!(!read("Notes/foo-and-bar.md").contains("foo-bar"));
    assert!(!read("Notes/organization-chart.md").contains("organ "));
}
