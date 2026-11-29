//! Temp-Vault Git materializer, isolated environment and UTF-8 neutrality fixture.

use std::fs;

use rusqlite::Connection;
use sb_testkit::{
    FIXTURE_EMAIL, FIXTURE_NAME, IsolatedEnv, TempVault, corpus_dir, fixtures_dir, golden_dir,
    list_files, read_json, workspace_root,
};
use serde_json::Value;
use unicode_normalization::{UnicodeNormalization, is_nfc};

#[test]
fn isolated_env_swaps_home_and_preserves_toolchains() {
    let env = IsolatedEnv::new();
    let vars = env.vars();
    assert_eq!(vars["HOME"], env.home().as_os_str());
    assert_ne!(Some(&vars["HOME"]), std::env::var_os("HOME").as_ref());
    assert!(vars.contains_key("CARGO_HOME"), "CARGO_HOME preserved");
    assert!(vars.contains_key("RUSTUP_HOME"), "RUSTUP_HOME preserved");
    if let Some(cargo_home) = std::env::var_os("CARGO_HOME") {
        assert_eq!(vars["CARGO_HOME"], cargo_home);
    }
    for key in [
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "GIT_AUTHOR_DATE",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "GIT_COMMITTER_DATE",
    ] {
        assert!(vars.contains_key(key), "{key}");
    }
    // The child sees the temp HOME and no inherited Git identity configuration.
    let out = env
        .command("sh")
        .args(["-c", "printf %s \"$HOME\""])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        env.home().to_str().unwrap()
    );
    let out = env
        .command("git")
        .args(["config", "--global", "--get", "user.email"])
        .output()
        .unwrap();
    assert!(!out.status.success(), "no global Git identity leaks in");
}

#[test]
fn materialized_corpus_vault_is_a_clean_git_repository() {
    let vault = TempVault::materialize(&corpus_dir());
    assert!(!vault.path().starts_with(workspace_root()));
    let tracked: Vec<String> = vault
        .git(&["-c", "core.quotepath=false", "ls-files"])
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(tracked, list_files(&corpus_dir()));
    assert_eq!(vault.git(&["status", "--porcelain"]), "");
    assert_eq!(
        vault.git(&["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
        "main"
    );
    let who = vault.git(&["log", "-1", "--format=%an <%ae>|%cn <%ce>|%at"]);
    let expected = format!("{FIXTURE_NAME} <{FIXTURE_EMAIL}>");
    assert_eq!(who.trim(), format!("{expected}|{expected}|1767225600"));
    // Deterministic identity and date give a deterministic tree and commit.
    let again = TempVault::materialize(&corpus_dir());
    assert_eq!(
        vault.git(&["rev-parse", "HEAD"]),
        again.git(&["rev-parse", "HEAD"])
    );
    let common = vault.git(&["rev-parse", "--git-common-dir"]);
    assert_eq!(common.trim(), ".git");
}

fn neutrality_cases(text: &str) -> Value {
    let start = text.find("```json\n").expect("cases block") + "```json\n".len();
    let end = start + text[start..].find("\n```").expect("closed block");
    serde_json::from_str(&text[start..end]).expect("cases JSON")
}

fn section<'a>(text: &'a str, name: &str) -> &'a str {
    let head = format!("## {name}\n");
    let start = text.find(&head).expect("section") + head.len();
    let rest = &text[start..];
    let end = rest.find("\n## ").unwrap_or(rest.len());
    rest[..end].trim()
}

#[test]
fn utf8_neutrality_fixture() {
    let path = fixtures_dir().join("utf8_neutrality.md");
    let text = fs::read_to_string(&path).unwrap();
    assert!(is_nfc(&text), "the fixture itself is NFC");
    let cases = neutrality_cases(&text);
    assert_eq!(cases["schema"], 1);

    // NFC path accepted, NFD spelling of the same name refused.
    let nfc_path = cases["nfc_path"].as_str().unwrap();
    let nfd_path = cases["nfd_path_escaped"].as_str().unwrap();
    assert!(is_nfc(nfc_path));
    assert!(!nfc_path.is_ascii());
    assert!(!is_nfc(nfd_path), "NFD path must be detected");
    assert_eq!(nfd_path.nfc().collect::<String>(), nfc_path);
    assert_ne!(nfd_path, nfc_path);

    // Disallowed invisible spaces: rejected by the forbidden character class of the golden
    // fixtures, while the ordinary non-English prose of the fixture passes it.
    let golden = read_json(&golden_dir().join("documents_cases.json"));
    let forbidden: Vec<char> = expand_class(golden["forbidden_text_characters"].as_str().unwrap());
    let rejected = cases["rejected_characters"].as_array().unwrap();
    assert_eq!(rejected.len(), 2);
    for r in rejected {
        let cp = u32::from_str_radix(&r["codepoint"].as_str().unwrap()[2..], 16).unwrap();
        let ch = char::from_u32(cp).unwrap();
        assert!(forbidden.contains(&ch), "U+{cp:04X} is forbidden");
        assert!(r["sample"].as_str().unwrap().contains(ch));
    }
    for name in cases["round_trip_sections"].as_array().unwrap() {
        let body = section(&text, name.as_str().unwrap());
        assert!(!body.is_ascii(), "{name} holds non-ASCII prose");
        assert!(
            !body.chars().any(|c| forbidden.contains(&c)),
            "{name} passes hygiene"
        );
    }

    // Byte-for-byte round-trip through Git at the NFC path.
    let src = tempfile::tempdir().unwrap();
    let dest = src.path().join(nfc_path);
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::write(&dest, &text).unwrap();
    let vault = TempVault::materialize(src.path());
    let listed = vault.git(&["-c", "core.quotepath=false", "ls-files"]);
    assert_eq!(listed.trim(), nfc_path);
    let shown = vault.git_output(&["show", &format!("HEAD:{nfc_path}")]);
    assert!(shown.status.success());
    assert_eq!(shown.stdout, text.as_bytes());

    // Non-ASCII and mixed-script prefix search through FTS5 (porter unicode61).
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE VIRTUAL TABLE t USING fts5(body, tokenize = 'porter unicode61 remove_diacritics 2');",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO t(body) VALUES (?1)",
        [section(&text, "Body Round-Trip")],
    )
    .unwrap();
    for q in cases["prefix_search"].as_array().unwrap() {
        let query = q["query"].as_str().unwrap();
        let hits: i64 = conn
            .query_row(
                "SELECT count(*) FROM t WHERE t MATCH ?1",
                [format!(
                    "\"{}\"{}",
                    query.trim_end_matches('*'),
                    if query.ends_with('*') { "*" } else { "" }
                )],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            hits > 0,
            q["expect_hit"].as_bool().unwrap(),
            "query {query}"
        );
    }
}

/// Expands a regex character-class body such as `\x00-\x08\xa0` into its characters.
fn expand_class(class: &str) -> Vec<char> {
    let chars: Vec<char> = class.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if i + 2 < chars.len() && chars[i + 1] == '-' {
            for c in chars[i] as u32..=chars[i + 2] as u32 {
                if let Some(c) = char::from_u32(c) {
                    out.push(c);
                }
            }
            i += 3;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}
