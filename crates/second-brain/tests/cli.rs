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
        Some("second-brain release 2")
    );
}
