//! `second-brain record status` and `record skip`, black box: a Vault from `init-vault`, a
//! project with a scratch repository, commits in it, records and reasons.

mod support;

use std::fs;
use std::path::Path;

use serde_json::{Value, json};
use support::{Sandbox, ok, refused, stdout};

/// A sandbox with a starter Vault, an index and the project `work` owning a scratch repository.
fn project(sb: &Sandbox) -> std::path::PathBuf {
    sb.init();
    ok(&sb.run(&["index"]));
    let repo = sb.scratch_repo("work repo");
    ok(&sb.run(&["project", "add", "work", "--repo", repo.to_str().unwrap()]));
    repo
}

fn commit(sb: &Sandbox, repo: &Path, file: &str, subject: &str) -> String {
    fs::write(repo.join(file), format!("{subject}\n")).unwrap();
    sb.git(repo, &["add", "-A"]);
    sb.git(repo, &["commit", "-q", "--no-gpg-sign", "-m", subject]);
    sb.git(repo, &["rev-parse", "HEAD"]).trim().to_owned()
}

/// Writes a new note under the project through the binary.
fn record(sb: &Sandbox, dir: &Path, id: &str) -> Value {
    let req = json!({
        "request_id": id,
        "reason": format!("Record {id}"),
        "changes": [{"kind": "put", "path": format!("Projects/work/{id}.md"), "revision": null,
                     "text": format!("# {id}\n\nA record of the work called {id}.\n")}],
    });
    let mut child = sb
        .cmd()
        .current_dir(dir)
        .args(["write", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(req.to_string().as_bytes())
        .unwrap();
    ok(&child.wait_with_output().unwrap())
}

fn status(sb: &Sandbox, dir: &Path) -> Value {
    ok(&sb.run_in(dir, &["record", "status"]))
}

#[test]
fn status_shows_the_mark_the_head_and_the_work_past_it() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    let first = sb.git(&repo, &["rev-parse", "HEAD"]).trim().to_owned();

    // `project add` is a write under the owner: it acknowledged the repository's HEAD.
    let s = status(&sb, &repo);
    assert_eq!(s["status"], "ok");
    assert_eq!(s["owner"], "Projects/work");
    assert_eq!(s["repository"], repo.to_str().unwrap());
    assert_eq!(s["checkout"], repo.to_str().unwrap());
    assert_eq!(s["recorded"], true, "{s}");
    assert_eq!(s["head"], first.as_str());
    assert_eq!(s["mark"]["commit"], first.as_str());
    assert_eq!(s["mark"]["by"], "record");
    assert_eq!(s["mark"]["subject"], "Add the project work");
    assert_eq!(s["mark"]["digest"], "clean");
    assert_eq!(
        s["mark"]["vault_commit"],
        sb.git(&sb.vault(), &["rev-parse", "HEAD"]).trim()
    );
    assert_eq!(
        s["mark"]["when"], "2026-01-01T00:00:00Z",
        "the fixture's clock"
    );
    assert_eq!(s["unrecorded_commits"], json!({"count": 0, "first": []}));
    assert_eq!(s["edited"], false);
    assert_eq!(s["reasons"], json!([]));

    // Two commits and an edit past the mark, read from a subdirectory.
    let second = commit(&sb, &repo, "parser.rs", "Add the parser");
    let third = commit(&sb, &repo, "lexer.rs", "Add the lexer");
    fs::write(repo.join("README.md"), "edited\n").unwrap();
    let sub = repo.join("src");
    fs::create_dir_all(&sub).unwrap();
    let s = status(&sb, &sub);
    assert_eq!(s["recorded"], false);
    assert_eq!(s["head"], third.as_str());
    assert_eq!(s["mark"]["commit"], first.as_str());
    assert_eq!(
        s["unrecorded_commits"],
        json!({"count": 2, "first": [
            {"commit": third, "subject": "Add the lexer"},
            {"commit": second, "subject": "Add the parser"},
        ]})
    );
    assert_eq!(s["edited"], true);
    assert_eq!(
        s["edited_files"],
        json!({"count": 1, "first": ["README.md"], "unrecorded": true})
    );

    // `--repo` names the repository from elsewhere; a relative path is taken from here.
    let named = ok(&sb.run(&["record", "status", "--repo", repo.to_str().unwrap()]));
    assert_eq!(named, s);
    let relative = ok(&sb.run(&["record", "status", "--repo", "work repo/src"]));
    assert_eq!(relative, s);

    // A write under the owner acknowledges the commit and the edit.
    let receipt = record(&sb, &repo, "parser-and-lexer");
    assert_eq!(
        receipt["acknowledged"][0]["repository"],
        repo.to_str().unwrap()
    );
    assert_eq!(receipt["acknowledged"][0]["commit"], third.as_str());
    let digest = receipt["acknowledged"][0]["digest"].as_str().unwrap();
    assert_eq!(digest.len(), 64, "{receipt}");
    let s = status(&sb, &repo);
    assert_eq!(s["recorded"], true, "{s}");
    assert_eq!(s["mark"]["commit"], third.as_str());
    assert_eq!(s["mark"]["digest"], digest);
    assert_eq!(s["mark"]["subject"], "Record parser-and-lexer");
    assert_eq!(s["edited"], true, "still edited, and acknowledged");
    assert_eq!(s["edited_files"]["unrecorded"], false);
}

#[test]
fn status_refuses_outside_a_registered_repository_and_lists_all() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    let elsewhere = sb.scratch_repo("elsewhere");
    let out = refused(&sb.run_in(&elsewhere, &["record", "status"]));
    assert_eq!(out["code"], "not_registered");
    assert!(out["next_step"].as_str().unwrap().contains("project add"));
    let out = refused(&sb.run_in(&sb.root(), &["record", "status"]));
    assert_eq!(out["code"], "not_registered");
    // The Vault is never a registered repository, even from inside it.
    let out = refused(&sb.run_in(&sb.vault(), &["record", "status"]));
    assert_eq!(out["code"], "not_registered");

    // A hub that lists a path with no repository behind it, beside a real one.
    let gone = sb.root().join("gone");
    let hub = format!(
        "---\nstatus: planned\nrepositories:\n  - local: {}\n  - local: {}\n---\n# Second\n\n\
         A second project.\n",
        gone.display(),
        elsewhere.display()
    );
    let req = json!({
        "request_id": "hub-second",
        "reason": "Create the second hub",
        "changes": [{"kind": "put", "path": "Projects/second/second.md", "revision": null,
                     "text": hub}],
    });
    ok(&sb.run_stdin(&["write", "-"], &req.to_string()));
    commit(&sb, &repo, "a.rs", "Add a");

    let all = ok(&sb.run(&["record", "status", "--all"]));
    let rows = all["repositories"].as_array().unwrap();
    assert_eq!(rows.len(), 3, "{all}");
    assert_eq!(rows[0]["owner"], "Projects/second");
    assert_eq!(rows[0]["repository"], gone.to_str().unwrap());
    assert_eq!(rows[0]["registered"], false);
    assert_eq!(rows[1]["repository"], elsewhere.to_str().unwrap());
    assert_eq!(
        rows[1]["recorded"], true,
        "the hub's own write acknowledged it"
    );
    assert_eq!(rows[2]["owner"], "Projects/work");
    assert_eq!(rows[2]["recorded"], false);
    assert_eq!(rows[2]["unrecorded_commits"]["count"], 1);
    // `--all` and `--repo` exclude each other.
    let out = sb.run(&["record", "status", "--all", "--repo", "x"]);
    assert_eq!(out.status.code(), Some(2));

    // A project that ended no longer claims its repository.
    ok(&sb.run(&["project", "archive", "work", "--status", "completed"]));
    let out = refused(&sb.run_in(&repo, &["record", "status"]));
    assert_eq!(out["code"], "not_registered");
}

#[test]
fn skip_puts_a_reason_on_record_and_commits_nothing_when_nothing_is_unrecorded() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    let vault = sb.vault();
    let head_before = sb.git(&vault, &["rev-parse", "HEAD"]);

    // Nothing is unrecorded: it says so, exits 0 and commits nothing.
    let out = ok(&sb.run_in(
        &repo,
        &["record", "skip", "--reason", "Nothing happened here yet"],
    ));
    assert_eq!(out["status"], "recorded", "{out}");
    assert!(
        out["detail"]
            .as_str()
            .unwrap()
            .contains("no commit was made")
    );
    assert_eq!(sb.git(&vault, &["rev-parse", "HEAD"]), head_before);

    let work = commit(&sb, &repo, "fmt.rs", "Reformat");
    let reason = "Formatting only: no behaviour changed";
    let out = ok(&sb.run_in(
        &repo,
        &["record", "skip", "--reason", &format!("  {reason} ")],
    ));
    assert_eq!(out["status"], "committed", "{out}");
    assert_eq!(out["reason"], reason, "the reason is trimmed");
    assert_eq!(out["owner"], "Projects/work");
    assert_eq!(out["changed_paths"], json!([]));
    assert_eq!(
        out["acknowledged"],
        json!([{"repository": repo.to_str().unwrap(), "commit": work, "digest": "clean"}])
    );
    assert!(
        out["request_id"]
            .as_str()
            .unwrap()
            .starts_with("record-skip-")
    );
    // The reason is a commit of the Vault that changes no file.
    let log = sb.git(&vault, &["log", "-1", "--format=%s%n%b"]);
    assert!(log.starts_with(&format!("{reason}\n")), "{log}");
    assert!(log.contains("\nRecord-Skip: Projects/work\n"), "{log}");
    assert!(
        log.contains(&format!(
            "\nAcknowledged: {work} clean {}\n",
            repo.display()
        )),
        "{log}"
    );
    assert_eq!(sb.git(&vault, &["diff", "--stat", "HEAD~1", "HEAD"]), "");
    assert_eq!(sb.git(&vault, &["status", "--porcelain"]), "");

    let s = status(&sb, &repo);
    assert_eq!(s["recorded"], true);
    assert_eq!(s["mark"]["by"], "reason");
    assert_eq!(s["mark"]["subject"], reason);
    assert_eq!(s["reasons"].as_array().unwrap().len(), 1);
    assert_eq!(s["reasons"][0]["reason"], reason);
    assert_eq!(s["reasons"][0]["commit"], work.as_str());
    assert_eq!(s["reasons"][0]["vault_commit"], out["commit_sha"]);

    // The reason must be one line of 10 to 200 characters.
    for bad in ["short", &"x".repeat(201), "two\nlines of a reason"] {
        let out = sb.run_in(&repo, &["record", "skip", "--reason", bad]);
        assert_eq!(out.status.code(), Some(1));
        let err: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(err["code"], "invalid_request", "{bad:?}: {err}");
    }
    // A repository no hub claims is refused.
    let elsewhere = sb.scratch_repo("elsewhere");
    let out = refused(&sb.run_in(
        &elsewhere,
        &[
            "record",
            "skip",
            "--reason",
            "This repository is not listed",
        ],
    ));
    assert_eq!(out["code"], "not_registered");
    let out = refused(&sb.run(&[
        "record",
        "skip",
        "--reason",
        "This repository is not listed",
        "--repo",
        elsewhere.to_str().unwrap(),
    ]));
    assert_eq!(out["code"], "not_registered");

    // `--repo` names the repository from elsewhere.
    let more = commit(&sb, &repo, "typo.rs", "Fix a typo");
    let out = ok(&sb.run(&[
        "record",
        "skip",
        "--reason",
        "A typo fix needs no record",
        "--repo",
        repo.to_str().unwrap(),
    ]));
    assert_eq!(out["acknowledged"][0]["commit"], more.as_str());
    let s = status(&sb, &repo);
    let reasons: Vec<&str> = s["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["reason"].as_str().unwrap())
        .collect();
    assert_eq!(
        reasons,
        ["A typo fix needs no record", reason],
        "newest first"
    );
}

#[test]
fn recover_rebuilds_the_marks_a_deleted_cache_lost() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    commit(&sb, &repo, "a.rs", "Add a");
    record(&sb, &repo, "work-on-a");
    commit(&sb, &repo, "b.rs", "Reformat b");
    ok(&sb.run_in(
        &repo,
        &[
            "record",
            "skip",
            "--reason",
            "Formatting only, nothing to record",
        ],
    ));
    let before = status(&sb, &repo);
    assert_eq!(before["recorded"], true);

    // The cache is deleted with its checkpoint.
    let state = rusqlite::Connection::open(sb.state().join("state.sqlite")).unwrap();
    state.execute("DELETE FROM acknowledgements", []).unwrap();
    state
        .execute("DELETE FROM meta WHERE key = 'acknowledged_through'", [])
        .unwrap();
    let rows = |conn: &rusqlite::Connection| -> i64 {
        conn.query_row("SELECT count(*) FROM acknowledgements", [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(rows(&state), 0);
    // The status reads the history meanwhile, and writes nothing.
    assert_eq!(status(&sb, &repo), before);
    assert_eq!(rows(&state), 0);

    let recovered = ok(&sb.run(&["recover"]));
    assert_eq!(recovered["status"], "recovered");
    assert_eq!(recovered["acknowledgements_rebuilt"], true);
    assert_eq!(recovered["acknowledgements_added"], 3);
    assert_eq!(rows(&state), 3);
    assert_eq!(status(&sb, &repo), before);
    let through: String = state
        .query_row(
            "SELECT value FROM meta WHERE key = 'acknowledged_through'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(through, sb.git(&sb.vault(), &["rev-parse", "HEAD"]).trim());
}

#[test]
fn without_an_index_status_is_an_error_not_a_guess() {
    let sb = Sandbox::new();
    sb.init();
    let repo = sb.scratch_repo("work");
    let out = sb.run_in(&repo, &["record", "status"]);
    assert_eq!(out.status.code(), Some(1));
    let err: Value = serde_json::from_slice(&out.stderr).unwrap_or_else(|_| stdout(&out));
    assert_eq!(err["code"], "index_not_ready", "{err}");
}
