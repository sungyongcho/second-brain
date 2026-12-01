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
                     "text": format!("# {id}\n\nA record of {id} for [[Projects/work/work]].\n")}],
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
        rows[1]["recorded"], false,
        "a hub written by hand acknowledges nothing: unrecorded from the first commit"
    );
    assert_eq!(rows[1]["unrecorded_commits"]["count"], 1);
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

/// A hub may list a linked work tree beside its repository: each checkout then stands under
/// the path the hub lists for it, for a reason, for a gate and for `--all` alike.
#[test]
fn a_listed_work_tree_is_acknowledged_under_its_own_path() {
    let sb = Sandbox::new();
    project(&sb);
    let main = sb.scratch_repo("main tree");
    let side = sb.root().join("side tree");
    sb.git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            side.to_str().unwrap(),
        ],
    );
    let hub = format!(
        "---\nstatus: active\nrepositories:\n  - local: '{}'\n  - local: '{}'\n---\n# Second\n\n\
         A second project.\n",
        main.display(),
        side.display()
    );
    let req = json!({
        "request_id": "hub-second",
        "reason": "Create the second hub",
        "changes": [{"kind": "put", "path": "Projects/second/second.md", "revision": null,
                     "text": hub}],
    });
    ok(&sb.run_stdin(&["write", "-"], &req.to_string()));
    // A hub written by hand acknowledges nothing: each checkout gets its starting point.
    for dir in [&main, &side] {
        let out = ok(&sb.run_in(
            dir,
            &[
                "record",
                "skip",
                "--reason",
                "The start of the record check",
            ],
        ));
        assert_eq!(out["acknowledged"][0]["repository"], dir.to_str().unwrap());
    }

    let work = commit(&sb, &side, "side.rs", "Work on the side");
    let s = status(&sb, &side);
    assert_eq!(s["repository"], side.to_str().unwrap(), "{s}");
    assert_eq!(s["recorded"], false);
    assert_eq!(s["unrecorded_commits"]["count"], 1);
    assert_eq!(status(&sb, &main)["repository"], main.to_str().unwrap());
    assert_eq!(status(&sb, &main)["recorded"], true);

    let out = ok(&sb.run_in(
        &side,
        &[
            "record",
            "skip",
            "--reason",
            "The side work needs no record",
        ],
    ));
    assert_eq!(
        out["acknowledged"],
        json!([{"repository": side.to_str().unwrap(), "commit": work, "digest": "clean"}])
    );
    let all = ok(&sb.run(&["record", "status", "--all"]));
    let second: Vec<&Value> = all["repositories"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["owner"] == "Projects/second")
        .collect();
    assert_eq!(second.len(), 2, "{all}");
    for row in second {
        assert_eq!(row["recorded"], true, "{row}");
    }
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

/// `status` lists the reasons of the last seven days, newest first, and no older one.
#[test]
fn status_lists_the_reasons_of_the_last_days() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    let report = ok(&sb.run(&["status"]));
    assert_eq!(report["recent_reasons"], json!([]));

    // A reason given on the fixture's clock, months ago.
    commit(&sb, &repo, "old.rs", "Old work");
    ok(&sb.run_in(
        &repo,
        &["record", "skip", "--reason", "An old reason, long ago"],
    ));
    // Two reasons given now.
    let now = |args: &[&str]| {
        let out = sb
            .cmd()
            .current_dir(&repo)
            .env_remove("GIT_AUTHOR_DATE")
            .env_remove("GIT_COMMITTER_DATE")
            .args(args)
            .output()
            .unwrap();
        ok(&out)
    };
    let first = commit(&sb, &repo, "fmt.rs", "Reformat");
    now(&[
        "record",
        "skip",
        "--reason",
        "Formatting only, nothing to record",
    ]);
    let second = commit(&sb, &repo, "typo.rs", "Fix a typo");
    let skipped = now(&["record", "skip", "--reason", "A typo fix needs no record"]);

    let report = ok(&sb.run(&["status"]));
    let reasons = report["recent_reasons"].as_array().unwrap();
    assert_eq!(reasons.len(), 2, "{report}");
    assert_eq!(reasons[0]["reason"], "A typo fix needs no record");
    assert_eq!(reasons[0]["commit"], second.as_str());
    assert_eq!(reasons[0]["repository"], repo.to_str().unwrap());
    assert_eq!(reasons[0]["vault_commit"], skipped["commit_sha"]);
    assert_eq!(reasons[1]["reason"], "Formatting only, nothing to record");
    assert_eq!(reasons[1]["commit"], first.as_str());

    // The human summary names them under their own heading.
    let out = sb
        .raw()
        .arg("--config")
        .arg(sb.config())
        .arg("status")
        .output()
        .unwrap();
    let printed = String::from_utf8(out.stdout).unwrap();
    let at = printed
        .find("Reasons given instead of a record (7 days)")
        .unwrap_or_else(|| panic!("{printed}"));
    let listed = &printed[at..];
    assert!(listed.contains("A typo fix needs no record"), "{printed}");
    assert!(listed.contains("Formatting only, nothing to record"));
    assert!(!listed.contains("An old reason, long ago"));
}

#[test]
fn doctor_distinguishes_the_vault_from_a_plain_directory_in_unregistered_claims() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let plain_dir = sb.root().join("plain directory");
    fs::create_dir_all(&plain_dir).unwrap();
    let hub = format!(
        "---\nstatus: active\nrepositories:\n  - local: {}\n  - local: {}\n---\n# Claims\n\n\
         A hub that claims the Vault and a plain directory.\n",
        sb.vault().display(),
        plain_dir.display()
    );
    let req = json!({
        "request_id": "hub-claims",
        "reason": "Create the claims hub",
        "changes": [{"kind": "put", "path": "Projects/claims/claims.md", "revision": null,
                     "text": hub}],
    });
    ok(&sb.run_stdin(&["write", "-"], &req.to_string()));

    let report = ok(&sb.run(&["doctor"]));
    let rows = report["record_check"]["repositories"].as_array().unwrap();
    let row = |repository: &Path| {
        rows.iter()
            .find(|r| r["repository"] == repository.to_str().unwrap())
            .cloned()
            .unwrap_or_else(|| panic!("no row for {}: {report}", repository.display()))
    };
    let vault = row(&sb.vault());
    assert_eq!(vault["registered"], false, "{vault}");
    assert_eq!(vault["reason"], "vault", "{vault}");
    let plain = row(&plain_dir);
    assert_eq!(plain["registered"], false, "{plain}");
    assert_eq!(plain["reason"], "no_work_tree", "{plain}");

    let out = sb
        .raw()
        .arg("--config")
        .arg(sb.config())
        .arg("doctor")
        .output()
        .unwrap();
    let printed = String::from_utf8(out.stdout).unwrap();
    let section = printed
        .split_once("Record check:")
        .unwrap_or_else(|| panic!("missing Record check section:\n{printed}"))
        .1;
    let line_for = |path: &Path| {
        let needle = path.file_name().unwrap().to_str().unwrap();
        section
            .lines()
            .find(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("no line for {needle}:\n{section}"))
    };
    assert!(
        line_for(&sb.vault()).contains("Vault itself (not registered)"),
        "{section}"
    );
    assert!(
        line_for(&plain_dir).contains("no Git work tree here"),
        "{section}"
    );
}

/// `doctor` says, for each registered repository, whether the pre-push hook is installed and
/// whether Claude Code's stop hook is configured, and reports each paragraph of an
/// instruction file that stands verbatim in a rule document, with both places and no text.
#[test]
fn doctor_reports_the_gates_and_the_instructions_that_copy_a_rule() {
    use std::os::unix::fs::PermissionsExt;
    let sb = Sandbox::new();
    let repo = project(&sb);
    let doctor = || {
        let out = sb
            .raw()
            .arg("--config")
            .arg(sb.config())
            .args(["--json", "doctor"])
            .output()
            .unwrap();
        stdout(&out)
    };
    let row = |report: &Value| report["record_check"]["repositories"][0].clone();
    let check = |report: &Value, name: &str| {
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("no check {name}: {report}"))
    };

    let stop_hook_of_claude = |report: &Value| {
        report["clients"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["file"] == "~/.claude/settings.json")
            .unwrap_or_else(|| panic!("{report}"))["stop_hook"]
            .clone()
    };

    let report = doctor();
    assert_eq!(report["status"], "ok", "{report}");
    assert_eq!(stop_hook_of_claude(&report), "missing");
    assert_eq!(
        report["record_check"]["stop_hook_read_for"],
        json!(["claude-code", "codex", "antigravity", "devin"])
    );
    assert_eq!(
        report["record_check"]["stop_hooks"],
        json!({"claude-code": "not_configured", "codex": "not_configured",
               "antigravity": "not_configured", "devin": "not_configured"})
    );
    assert_eq!(report["record_check"]["available"], true);
    assert_eq!(
        report["record_check"]["gates"],
        json!({"stop": "refuse", "pre_push": "refuse"})
    );
    assert_eq!(row(&report)["owner"], "Projects/work");
    assert_eq!(row(&report)["repository"], repo.to_str().unwrap());
    assert_eq!(row(&report)["pre_push_hook"], "missing");
    assert_eq!(row(&report)["claude_code_stop_hook"], "not_configured");
    assert_eq!(row(&report)["stop_hooks"]["codex"], "not_configured");
    assert_eq!(check(&report, "record_gates")["level"], "info");
    assert!(
        check(&report, "record_gates")["detail"]
            .as_str()
            .unwrap()
            .contains(
                "stop hook configured in the user settings of no client (read for \
                       claude-code, codex, antigravity, devin)"
            ),
        "{report}"
    );
    assert_eq!(check(&report, "instruction_copies")["level"], "ok");
    assert_eq!(report["record_check"]["copies"], json!([]));

    // The pre-push hook: another hook, the gate without its mode, the gate.
    let hook = repo.join(".git/hooks/pre-push");
    fs::write(&hook, "#!/bin/sh\nmake test\n").unwrap();
    assert_eq!(row(&doctor())["pre_push_hook"], "other_hook");
    fs::remove_file(&hook).unwrap();
    ok(&sb.run_in(&repo, &["hook", "install"]));
    assert_eq!(row(&doctor())["pre_push_hook"], "installed");
    assert_eq!(row(&doctor())["hook"], hook.to_str().unwrap());
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(row(&doctor())["pre_push_hook"], "not_executable");

    // The stop hook: in the repository's own settings, then in the user's.
    let stop = json!({"hooks": {"Stop": [{"hooks": [
        {"type": "command", "command": "second-brain hook stop"}]}]}});
    fs::create_dir_all(repo.join(".claude")).unwrap();
    fs::write(repo.join(".claude/settings.local.json"), stop.to_string()).unwrap();
    assert_eq!(
        row(&doctor())["claude_code_stop_hook"],
        "configured_in_repository"
    );
    let user = sb.env.home().join(".claude");
    fs::create_dir_all(&user).unwrap();
    fs::write(user.join("settings.json"), stop.to_string()).unwrap();
    assert_eq!(row(&doctor())["claude_code_stop_hook"], "configured");
    assert_eq!(row(&doctor())["stop_hooks"]["claude-code"], "configured");
    assert_eq!(stop_hook_of_claude(&doctor()), "configured");
    // Another client's stop hook in the user's settings: Antigravity's named hooks, where a
    // disabled name runs nothing, and Codex's hooks file.
    let gemini = sb.env.home().join(".gemini/config");
    fs::create_dir_all(&gemini).unwrap();
    let antigravity = |enabled: bool| {
        json!({"record": {"enabled": enabled, "Stop": [
            {"command": "second-brain hook stop --format antigravity"}]}})
        .to_string()
    };
    fs::write(gemini.join("hooks.json"), antigravity(false)).unwrap();
    assert_eq!(
        row(&doctor())["stop_hooks"]["antigravity"],
        "not_configured"
    );
    fs::write(gemini.join("hooks.json"), antigravity(true)).unwrap();
    let codex = sb.env.home().join(".codex");
    fs::create_dir_all(&codex).unwrap();
    fs::write(codex.join("hooks.json"), stop.to_string()).unwrap();
    let report = doctor();
    assert_eq!(row(&report)["stop_hooks"]["antigravity"], "configured");
    assert_eq!(row(&report)["stop_hooks"]["codex"], "configured");
    assert_eq!(row(&report)["stop_hooks"]["devin"], "not_configured");
    assert_eq!(
        report["record_check"]["stop_hooks"]["antigravity"],
        "configured"
    );
    assert!(
        check(&report, "record_gates")["detail"]
            .as_str()
            .unwrap()
            .contains("in the user settings of claude-code, codex, antigravity (read for"),
        "{report}"
    );
    fs::remove_file(gemini.join("hooks.json")).unwrap();
    fs::remove_file(codex.join("hooks.json")).unwrap();
    // A session-start hook alone is not the stop hook.
    let start = json!({"hooks": {"SessionStart": [{"hooks": [
        {"type": "command", "command": "second-brain hook session-start"}]}]}});
    fs::write(user.join("settings.json"), start.to_string()).unwrap();
    fs::remove_file(repo.join(".claude/settings.local.json")).unwrap();
    assert_eq!(row(&doctor())["claude_code_stop_hook"], "not_configured");
    assert_eq!(stop_hook_of_claude(&doctor()), "not_configured");

    // An instruction file of the repository that repeats a rule of the Vault word for word,
    // rewrapped, beside a paragraph of its own.
    let rule = sb.read("System/rules/shared.md");
    let lines: Vec<&str> = rule.lines().collect();
    let at = lines.iter().position(|l| *l == "## Language").unwrap() + 2;
    let copied = lines[at];
    assert!(copied.len() > 80, "{copied}");
    let rewrapped = copied.replacen(". ", ".\n", 1);
    fs::write(
        repo.join("AGENTS.md"),
        format!(
            "# Agents\n\nThis repository has its own paragraph about its build.\n\n{rewrapped}\n"
        ),
    )
    .unwrap();
    // And one the configuration names, outside every repository, that copies nothing.
    let named = sb.root().join("global agents.md");
    fs::write(
        &named,
        "# Global\n\nA rule that stands nowhere else, long enough to be hashed.\n",
    )
    .unwrap();
    let config = fs::read_to_string(sb.config()).unwrap();
    fs::write(
        sb.config(),
        format!(
            "{config}\n[record]\ninstruction_files = ['{}', '{}']\n",
            named.display(),
            sb.root().join("absent.md").display()
        ),
    )
    .unwrap();

    let report = doctor();
    assert_eq!(report["status"], "warn", "{report}");
    assert_eq!(check(&report, "instruction_copies")["level"], "warn");
    assert_eq!(
        report["record_check"]["copies"],
        json!([{
            "file": repo.join("AGENTS.md"),
            "line": 5,
            "rule": "System/rules/shared.md",
            "rule_line": at + 1,
        }])
    );
    let read = report["record_check"]["instruction_files"]
        .as_array()
        .unwrap();
    assert_eq!(read.len(), 3, "{report}");
    assert_eq!(
        read[0],
        json!({"file": named, "status": "read", "paragraphs": 1})
    );
    assert_eq!(read[1]["status"], "unreadable");
    assert_eq!(read[2]["paragraphs"], 2);
    // Places, never text: neither the JSON nor the summary holds the paragraph.
    assert!(!report.to_string().contains(&copied[..40]));
    let out = sb
        .raw()
        .arg("--config")
        .arg(sb.config())
        .arg("doctor")
        .output()
        .unwrap();
    let printed = String::from_utf8(out.stdout).unwrap();
    assert!(printed.contains("Record check:"), "{printed}");
    assert!(
        printed.contains(&format!(
            "copy: {}:5 stands in System/rules/shared.md:{}",
            repo.join("AGENTS.md").display(),
            at + 1
        )),
        "{printed}"
    );
    assert!(!printed.contains(&copied[..40]));
}
