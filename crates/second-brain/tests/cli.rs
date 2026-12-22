//! The compiled `second-brain` binary end to end, under an isolated `HOME`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use sb_testkit::{TempVault, corpus_dir};
use serde_json::{Value, json};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_second-brain");

struct Env {
    vault: TempVault,
    state: TempDir,
}

fn copy_tree(from: &Path, to: &Path) {
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            fs::create_dir_all(&dest).unwrap();
            copy_tree(&entry.path(), &dest);
        } else {
            fs::copy(entry.path(), &dest).unwrap();
        }
    }
}

impl Env {
    fn corpus() -> Env {
        let src = tempfile::tempdir().unwrap();
        copy_tree(&corpus_dir(), src.path());
        fs::remove_file(src.path().join("manifest.json")).unwrap();
        Env {
            vault: TempVault::materialize(src.path()),
            state: tempfile::tempdir().unwrap(),
        }
    }

    fn root(&self) -> PathBuf {
        fs::canonicalize(self.vault.path()).unwrap()
    }

    fn state_dir(&self) -> PathBuf {
        self.state.path().join("state")
    }

    fn command(&self) -> Command {
        let mut cmd = self.vault.env().command(BIN);
        cmd.arg("--vault")
            .arg(self.root())
            .arg("--state")
            .arg(self.state_dir())
            .arg("--json")
            .arg("--session")
            .arg("cli-test");
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn run_stdin(&self, args: &[&str], input: &str) -> Output {
        let mut child = self
            .command()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }
}

fn stdout(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not JSON ({e}): {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn stderr(out: &Output) -> Value {
    serde_json::from_slice(&out.stderr).unwrap()
}

fn ok(out: &Output) -> Value {
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    stdout(out)
}

#[test]
fn every_command_runs_end_to_end() {
    let env = Env::corpus();

    let index = ok(&env.run(&["index"]));
    assert!(["indexed", "current"].contains(&index["status"].as_str().unwrap()));
    assert!(index["index_generation"].as_i64().unwrap() >= 1);
    assert_eq!(index["indexed_commit"].as_str().unwrap().len(), 40);
    let rebuilt = ok(&env.run(&["index", "--rebuild"]));
    assert_eq!(rebuilt["status"], "indexed");
    assert_eq!(rebuilt["rebuilt"], true);
    assert_eq!(rebuilt["upserted"].as_array().unwrap().len(), 27);

    let health = ok(&env.run(&["health"]));
    assert_eq!(health["status"], "ok");
    assert_eq!(health["error_count"], 0);
    assert_eq!(health["errors"], json!([]));
    assert_eq!(health["index_ready"], true);
    let owned = ok(&env.run(&["health", "acme-api"]));
    assert_eq!(owned["owner"], "Projects/acme-api");

    let overview = ok(&env.run(&["context"]));
    let owners: Vec<&str> = overview["owners"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["owner"].as_str().unwrap())
        .collect();
    assert_eq!(owners, ["Projects/acme-api", "System"]);
    assert_eq!(overview["open_followups"]["session"], "cli-test");
    let owner = ok(&env.run(&["context", "Projects/acme-api"]));
    assert_eq!(owner["hub"]["path"], "Projects/acme-api/acme-api.md");
    assert_eq!(owner["logs_truncated"], false);

    let rules = ok(&env.run(&["rules", "Notes/new-note.md"]));
    assert_eq!(rules["paths"][0]["role"], "note");
    assert_eq!(rules["paths"][0]["files"][0], "PRINCIPAL.md");
    assert!(
        rules["paths"][0]["card"]
            .as_str()
            .unwrap()
            .starts_with("# Role: note")
    );

    let revision = rules["files"]["PRINCIPAL.md"]["revision"].as_str().unwrap();
    let batch = ok(&env.run(&[
        "rules",
        "Notes/a.md",
        "Notes/b.md",
        "--known",
        revision,
        "--known",
        "stale",
    ]));
    assert_eq!(batch["paths"][1]["path"], "Notes/b.md");
    assert_eq!(
        batch["files"]["PRINCIPAL.md"],
        json!({"status":"omitted","revision":revision})
    );

    // A write from stdin commits; the same id with another input is a refusal on stdout.
    let request = json!({
        "request_id": "cli-1",
        "reason": "Add a note from the CLI",
        "changes": [{"kind": "put", "path": "Notes/new-note.md", "revision": null,
                     "text": "# New Note\n\nWritten through the CLI, linking [[Notes/embedding-models]].\n"}]
    });
    let receipt = ok(&env.run_stdin(&["write", "-"], &request.to_string()));
    assert_eq!(receipt["status"], "committed");
    assert_eq!(receipt["changed_paths"], json!(["Notes/new-note.md"]));
    let replay = ok(&env.run(&["write", &request.to_string()]));
    assert_eq!(replay["replayed"], true);
    let conflict = json!({
        "request_id": "cli-1",
        "reason": "Another input",
        "changes": [{"kind": "put", "path": "Notes/other.md", "revision": null,
                     "text": "# Other\n\nAnother note.\n"}]
    });
    let refused = env.run(&["write", &conflict.to_string()]);
    assert_eq!(refused.status.code(), Some(1));
    let refused = stdout(&refused);
    assert_eq!(refused["status"], "refused");
    assert_eq!(refused["code"], "request_conflict");

    let history = ok(&env.run(&["history", "Notes/new-note.md", "--limit", "5"]));
    let commits = history["commits"].as_array().unwrap();
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0]["author"], "core");
    assert_eq!(commits[0]["kinds"], json!(["created"]));
    assert!(
        commits[0]["trailers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["key"] == "Session" && t["value"] == "cli-test")
    );

    let recovered = ok(&env.run(&["recover"]));
    assert_eq!(recovered["status"], "recovered");
    assert_eq!(recovered["fast_path"], true);

    // Errors are JSON on stderr with exit code 1.
    let bad = env.run(&["history", "Notes/a.png"]);
    assert_eq!(bad.status.code(), Some(1));
    assert!(bad.stdout.is_empty());
    assert_eq!(stderr(&bad)["code"], "invalid_path");
    let bad = env.run(&["write", "{not json"]);
    assert_eq!(bad.status.code(), Some(1));
    assert_eq!(stderr(&bad)["code"], "invalid_request");
    let bad = env.run(&["context", "nobody"]);
    assert_eq!(stderr(&bad)["code"], "unknown_owner");
}

#[test]
fn status_describes_the_index_it_refreshed_and_counts_every_uncommitted_document() {
    let env = Env::corpus();
    let before = ok(&env.run(&["status"]));
    assert_eq!(before["index"]["index_ready"], false);
    assert_eq!(before["index"]["index_epoch"], "");
    assert_eq!(before["index"]["refreshed"], false);

    ok(&env.run(&["index"]));
    let built = ok(&env.run(&["status"]));
    let epoch = built["index"]["index_epoch"].as_str().unwrap().to_owned();
    assert!(!epoch.is_empty());
    assert_eq!(built["index"]["index_ready"], true);
    assert_eq!(built["index"]["index_stale"], false);
    assert_eq!(built["index"]["refreshed"], false);
    assert_eq!(built["index"]["indexed_commit"], built["vault"]["head"]);
    assert_eq!(built["health"]["available"], true);
    assert_eq!(built["health"]["uncommitted_documents"], 0);

    // More uncommitted documents than the report lists findings for.
    for n in 1..=7 {
        fs::write(
            env.root().join(format!("Notes/draft-{n}.md")),
            format!("# Draft {n}\n\nDraft {n} links [[Notes/embedding-models]].\n"),
        )
        .unwrap();
    }
    let live = ok(&env.run(&["status"]));
    assert_eq!(live["index"]["refreshed"], true);
    assert_eq!(live["index"]["index_stale"], false);
    assert_eq!(live["index"]["index_epoch"], epoch.as_str());
    assert!(
        live["index"]["index_generation"].as_i64().unwrap()
            > built["index"]["index_generation"].as_i64().unwrap()
    );
    // The graph and the findings are those of the refreshed index.
    assert!(
        live["graph"]["nodes"].as_u64().unwrap() >= built["graph"]["nodes"].as_u64().unwrap() + 7
    );
    assert_eq!(live["health"]["uncommitted_documents"], 7);
    assert_eq!(live["health"]["top_errors"].as_array().unwrap().len(), 5);
    let health = ok(&env.run(&["health"]));
    assert_eq!(health["refreshed"], false);
    assert_eq!(health["index_epoch"], epoch.as_str());
    assert_eq!(
        health["index_generation"],
        live["index"]["index_generation"]
    );
    assert_eq!(health["error_count"], live["health"]["errors"]);

    let again = ok(&env.run(&["status"]));
    assert_eq!(again["index"]["refreshed"], false);
    assert_eq!(again["index"], {
        let mut index = live["index"].clone();
        index["refreshed"] = json!(false);
        index
    });
    assert_eq!(again["graph"], live["graph"]);
    assert_eq!(again["health"]["uncommitted_documents"], 7);

    ok(&env.run(&["index", "--rebuild"]));
    let rebuilt = ok(&env.run(&["status"]));
    assert_ne!(rebuilt["index"]["index_epoch"], epoch.as_str());
    assert!(!rebuilt["index"]["index_epoch"].as_str().unwrap().is_empty());
}

#[test]
fn search_names_the_day_it_ranked_by_even_without_a_result() {
    let env = Env::corpus();
    ok(&env.run(&["index"]));
    let today = || sb_core::documents::time::Date::utc(sb_core::session::now()).to_string();
    for query in ["embedding models", "zzzqqqxxx", "!!!"] {
        let dated = ok(&env.run(&["search", query, "--as-of", "2021-06-01"]));
        assert_eq!(dated["as_of"], "2021-06-01", "{query}");
        let earliest = today();
        let undated = ok(&env.run(&["search", query]));
        let day = undated["as_of"].as_str().unwrap();
        assert!(day == earliest || day == today(), "{query}: {day}");
        assert_eq!(
            undated["results"].as_array().unwrap().is_empty(),
            query != "embedding models",
            "{query}"
        );
        assert_eq!(undated["vectors_used"], false, "{query}");
    }
}

/// Two notes written through the binary repeat a line of links and copy a paragraph that says
/// 40 characters of its own beside a link: `health` reports the copy and not the line of links.
#[test]
fn health_reports_a_copied_paragraph_but_not_a_repeated_line_of_links() {
    let env = Env::corpus();
    ok(&env.run(&["index"]));
    let trail =
        "[[Notes/search-glossary|Search glossary]] | [[Notes/embedding-models|Embedding models]]";
    let copied = "The terms used here are defined in [[Notes/search-glossary|the search \
                  glossary]] and nowhere else.";
    assert!(trail.chars().count() >= 40);
    for (id, path, title) in [
        ("cli-trail-a", "Notes/trail-a.md", "Trail A"),
        ("cli-trail-b", "Notes/trail-b.md", "Trail B"),
    ] {
        let text = format!("# {title}\n\nA note under a trail of links.\n\n{trail}\n\n{copied}\n");
        let request = json!({
            "request_id": id,
            "reason": "Add a note under a trail of links",
            "changes": [{"kind": "put", "path": path, "revision": null, "text": text}]
        });
        let receipt = ok(&env.run(&["write", &request.to_string()]));
        assert_eq!(receipt["status"], "committed");
    }
    let health = ok(&env.run(&["health"]));
    let errors = health["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{health}");
    assert_eq!(errors[0]["kind"], "shared_paragraph");
    assert_eq!(
        errors[0]["paths"],
        json!(["Notes/trail-a.md", "Notes/trail-b.md"])
    );
    let detail = errors[0]["detail"].as_str().unwrap();
    assert!(
        detail.ends_with("at Notes/trail-a.md:7, Notes/trail-b.md:7."),
        "{detail}"
    );
}

fn large_text(path: &str, field: &str) -> String {
    let header = if field.is_empty() {
        String::new()
    } else {
        format!("---\n{field}\n---\n")
    };
    format!(
        "{header}# Record\n\nSource for {path} under [[PRINCIPAL]].\n\n{}\n",
        path.repeat(8_001 / path.len() + 1)
    )
}

#[test]
fn size_findings_follow_the_role_state_and_typed_reason() {
    let env = Env::corpus();
    let cases = [
        ("Notes/topic.md", "", "split it by responsibility", false),
        (
            "Projects/acme-api/acme-api.md",
            "",
            "split it by responsibility",
            false,
        ),
        (
            "Projects/acme-api/plans/search-index/search-index.md",
            "",
            "link it here",
            false,
        ),
        ("Projects/acme-api/TODO.md", "", "link it here", false),
        (
            "Projects/acme-api/RULES.md",
            "",
            "principal's approval",
            false,
        ),
        (
            "Projects/acme-api/logs/2026-01-20-move.md",
            "",
            "one event",
            true,
        ),
        (
            "Projects/acme-api/plans/search-index/slices/a.md",
            "state: completed",
            "keep their state",
            true,
        ),
        (
            "Projects/acme-api/plans/search-index/slices/b.md",
            "state: cancelled",
            "keep their state",
            true,
        ),
        (
            "Projects/acme-api/plans/search-index/slices/c.md",
            "state: planned",
            "split it by responsibility",
            false,
        ),
        ("Life/record.md", "", "original material", true),
        (
            "Notes/source.md",
            "kept_whole: Received original",
            "Received original",
            true,
        ),
        (
            "Notes/empty.md",
            "kept_whole: '  '",
            "split it by responsibility",
            false,
        ),
        (
            "Notes/boolean.md",
            "kept_whole: true",
            "split it by responsibility",
            false,
        ),
        (
            "Notes/date.md",
            "kept_whole: 2026-01-01",
            "split it by responsibility",
            false,
        ),
    ];
    for (path, field, _, _) in cases {
        let file = env.root().join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, large_text(path, field)).unwrap();
    }
    env.vault.git(&["add", "."]);
    env.vault.git(&["commit", "-qm", "Record large documents"]);
    ok(&env.run(&["index"]));
    let health = ok(&env.run(&["health"]));
    let advisories: Vec<_> = health["advisories"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["kind"] == "doc_soft_limit")
        .collect();
    let information = health["information"].as_array().unwrap();
    assert_eq!(advisories.len(), 9);
    assert_eq!(health["information_count"], 5);
    assert_eq!(information.len(), 5);
    for (path, field, meaning, protected) in cases {
        if protected {
            let item = information.iter().find(|i| i["path"] == path).unwrap();
            assert!(item["detail"].as_str().unwrap().contains(meaning), "{item}");
            assert_eq!(item["chars"], large_text(path, field).chars().count());
            assert_eq!(item["soft_limit"], 8000);
        } else {
            let item = advisories.iter().find(|a| a["paths"][0] == path).unwrap();
            let step = item["next_step"].as_str().unwrap();
            assert!(step.contains(meaning), "{step}");
            let rules = ok(&env.run(&["rules", path]));
            assert!(rules["paths"][0]["card"].as_str().unwrap().contains(step));
        }
    }
    for path in ["Notes/empty.md", "Notes/boolean.md", "Notes/date.md"] {
        assert!(
            health["errors"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["code"] == "field_invalid" && e["paths"][0] == path)
        );
    }
    let scoped = ok(&env.run(&["health", "acme-api"]));
    assert_eq!(scoped["information_count"], 3);
    let status = ok(&env.run(&["status"]));
    assert_eq!(status["health"]["advisories"], health["advisory_count"]);
    assert_eq!(status["health"]["information"], health["information_count"]);
}

#[test]
fn a_write_and_its_replay_agree_with_health_and_the_cards_on_size() {
    let env = Env::corpus();
    let topic = "Notes/topic.md";
    let source = "Notes/source.md";
    let request = json!({
        "request_id": "cli-large-write", "reason": "Record a topic and its original source",
        "changes": [
            {"kind": "put", "path": topic, "revision": null, "text": large_text(topic, "")},
            {"kind": "put", "path": source, "revision": null, "text": large_text(source, "kept_whole: Received original")}
        ]
    });
    let args = request.to_string();
    let receipt = ok(&env.run(&["write", &args]));
    let replay = ok(&env.run(&["write", &args]));
    assert_eq!(replay["replayed"], true);
    assert_eq!(receipt["advisories"], replay["advisories"]);
    assert_eq!(receipt["information"], replay["information"]);
    let health = ok(&env.run(&["health"]));
    assert_eq!(health["information"], receipt["information"]);
    assert_eq!(receipt["information"][0]["detail"], "Received original");
    let step = health["advisories"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["kind"] == "doc_soft_limit")
        .unwrap();
    let notes: Vec<_> = receipt["advisories"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["code"] == "doc_soft_limit")
        .collect();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0]["path"], topic);
    assert_eq!(
        notes[0]["detail"],
        format!(
            "{} {}",
            step["detail"].as_str().unwrap(),
            step["next_step"].as_str().unwrap()
        )
    );
    let rules = ok(&env.run(&["rules", topic, "Life/record.md"]));
    let note = rules["paths"][0]["card"].as_str().unwrap();
    assert!(note.contains(step["next_step"].as_str().unwrap()));
    assert!(note.contains("`kept_whole`: a non-empty text"));
    assert!(
        rules["paths"][1]["card"]
            .as_str()
            .unwrap()
            .contains("reports the size as information")
    );
}

#[test]
fn a_config_file_and_the_default_location_work() {
    let env = Env::corpus();
    let config = env.vault.env().home().join("custom.toml");
    fs::write(
        &config,
        format!(
            "vault_path = {:?}\nstate_path = {:?}\nsoft_doc_chars = 100\n",
            env.root().to_str().unwrap(),
            env.state_dir().to_str().unwrap()
        ),
    )
    .unwrap();
    let run = |args: &[&str], with_config: bool| {
        let mut cmd = env.vault.env().command(BIN);
        if with_config {
            cmd.arg("--config").arg(&config);
        }
        cmd.arg("--json").args(args).output().unwrap()
    };
    ok(&run(&["index"], true));
    let health = ok(&run(&["health"], true));
    // The configured soft limit applies: corpus documents are longer than 100 characters.
    assert!(
        health["advisories"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["kind"] == "doc_soft_limit")
    );
    // Without flags the default location under the isolated HOME is read.
    let missing = run(&["health"], false);
    assert_eq!(missing.status.code(), Some(1));
    assert_eq!(stderr(&missing)["code"], "config");
    let default = env
        .vault
        .env()
        .home()
        .join(".config/second-brain/config.toml");
    fs::create_dir_all(default.parent().unwrap()).unwrap();
    fs::copy(&config, &default).unwrap();
    ok(&run(&["health"], false));
}

#[test]
fn a_grace_override_updates_health_role_cards_and_the_write_limit() {
    let env = Env::corpus();
    let path = "Projects/acme-api/source.md";
    let mut source = String::from(
        "---\nkept_whole: Original record\n---\n# Source\n\nSource for [[PRINCIPAL]].\n\n",
    );
    source.push_str(&"x".repeat(16_300 - source.len()));
    fs::write(env.root().join(path), &source).unwrap();
    env.vault.git(&["add", path]);
    env.vault.git(&["commit", "-qm", "Record the source"]);
    let config = env.state.path().join("limits.toml");
    let set_grace = |chars| {
        fs::write(
            &config,
            format!(
                "vault_path = {:?}\nstate_path = {:?}\ngrace_doc_chars = {chars}\n",
                env.root(),
                env.state_dir()
            ),
        )
        .unwrap()
    };
    let run = |args: &[&str]| {
        env.command()
            .arg("--config")
            .arg(&config)
            .args(args)
            .output()
            .unwrap()
    };
    set_grace(0);
    ok(&run(&["index"]));
    let strict = ok(&run(&["health", "acme-api"]));
    assert!(
        strict["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["code"] == "size_exceeded" && f["paths"][0] == path)
    );

    let update = json!({
        "request_id": "custom-grace", "reason": "Add the remaining source material",
        "changes": [{"kind": "put", "path": path, "revision": sb_core::vault::revision(source.as_bytes()),
                     "text": format!("{source}{}", "x".repeat(400))}]
    }).to_string();
    let refused = run(&["write", &update]);
    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(stdout(&refused)["problems"][0]["code"], "size_exceeded");

    set_grace(700);
    let context = ok(&run(&["context", "--index-only", "acme-api"]));
    assert_eq!(context["health"]["error_count"], 0);
    let health = ok(&run(&["health", "acme-api"]));
    assert_eq!(health["refreshed"], true);
    assert_eq!(health["errors"], json!([]));
    assert!(
        health["advisories"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["kind"] == "doc_soft_limit"
                && f["paths"][0] == path
                && f["detail"].as_str().unwrap().contains("16700"))
    );
    let rules = ok(&run(&["rules", path]));
    assert!(
        rules["paths"][0]["card"]
            .as_str()
            .unwrap()
            .contains("Existing documents may grow to 16,700 characters")
    );
    let receipt = ok(&run(&["write", &update]));
    assert_eq!(receipt["status"], "committed");
    assert!(receipt.get("split_hints").is_none());
    assert_eq!(receipt["advisories"][0]["code"], "doc_soft_limit");
}

#[test]
fn index_only_context_runs_without_git() {
    let env = Env::corpus();
    ok(&env.run(&["index"]));
    let empty = tempfile::tempdir().unwrap();
    let no_git = |args: &[&str]| {
        env.command()
            .env("PATH", empty.path())
            .args(args)
            .output()
            .unwrap()
    };
    let overview = ok(&no_git(&["context", "--index-only"]));
    assert_eq!(overview["index_ready"], true);
    assert_eq!(overview["index_stale"], false);
    assert_eq!(overview["owners"].as_array().unwrap().len(), 2);
    let owner = ok(&no_git(&["context", "acme-api", "--index-only"]));
    assert_eq!(owner["running_slices"].as_array().unwrap().len(), 1);
    // The live path needs Git, which proves the index-only path never called it.
    let live = no_git(&["context"]);
    assert_eq!(live.status.code(), Some(1));
    assert_eq!(stderr(&live)["status"], "error");
}

#[test]
fn version_needs_no_configuration() {
    let env = Env::corpus();
    let out = env
        .vault
        .env()
        .command(BIN)
        .arg("version")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).lines().next(),
        Some("second-brain release 12")
    );
}

#[test]
fn pull_batch_and_include_rules_on_the_command_line() {
    let env = Env::corpus();
    assert!(env.run(&["index"]).status.success());
    let rules = ok(&env.run(&["rules", "Notes/a.md"]));
    let known = rules["files"]["PRINCIPAL.md"]["revision"].as_str().unwrap();

    let out = env.run(&[
        "pull",
        "Notes/search-glossary",
        "Notes/repeated-headings.md",
        "--include-rules",
        "--known-rule",
        known,
    ]);
    let batch = ok(&out);
    assert_eq!(batch["status"], "ok");
    assert_eq!(batch["results"].as_array().unwrap().len(), 2);
    assert_eq!(batch["results"][0]["status"], "ok");
    assert_eq!(batch["results"][0]["path"], "Notes/search-glossary.md");
    assert_eq!(batch["results"][1]["path"], "Notes/repeated-headings.md");
    assert_eq!(
        batch["rules"]["files"]["PRINCIPAL.md"],
        json!({"status":"omitted","revision":known})
    );

    let plain = ok(&env.run(&[
        "pull",
        "Notes/search-glossary.md",
        "Notes/repeated-headings.md",
    ]));
    assert!(plain.get("rules").is_none(), "{plain}");

    let single = ok(&env.run(&[
        "pull",
        "Notes/search-glossary.md",
        "--include-rules",
        "--known-rule",
        known,
    ]));
    assert_eq!(single["status"], "ok");
    assert_eq!(single["path"], "Notes/search-glossary.md");
    assert_eq!(
        single["rules"]["files"]["PRINCIPAL.md"],
        json!({"status":"omitted","revision":known})
    );

    for args in [
        &["pull", "Notes/a.md", "Notes/b.md", "--section", "A"][..],
        &["pull", "Notes/a.md", "Notes/b.md", "--lines", "1:2"][..],
        &["pull", "Notes/a.md", "Notes/b.md", "--revision", "abc"][..],
    ] {
        let out = env.run(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
        let err = stderr(&out);
        assert_eq!(err["code"], "invalid_request", "{args:?}: {err}");
    }
    let out = env.run(&["pull", "Notes/a.md", "--known-rule", known]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stderr(&out)["code"], "invalid_request");
}

#[test]
fn pull_lines_are_validated_before_lookup_or_revision_checks() {
    let env = Env::corpus();
    assert!(env.run(&["index"]).status.success());
    for args in [
        &["pull", "Notes/missing.md", "--lines", "0:1"][..],
        &[
            "pull",
            "Notes/search-glossary.md",
            "--lines",
            "5:2",
            "--revision",
            "0000000000000000000000000000000000000000000000000000000000000000",
        ][..],
    ] {
        let out = env.run(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
        assert_eq!(stderr(&out)["code"], "invalid_request", "{args:?}");
    }
    let shorthand = env.run(&["pull", "Notes/search-glossary.md", "--lines", "3"]);
    assert!(shorthand.status.success());
    assert_eq!(stdout(&shorthand)["start_line"], 3);
    assert_eq!(stdout(&shorthand)["end_line"], 3);
}
