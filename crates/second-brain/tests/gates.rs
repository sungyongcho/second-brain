//! The two gates of the record check, black box: `hook stop` with a `Stop` hook's input, and
//! `hook pre-push` under a real `git push` through the hook `hook install` writes.

mod support;

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use support::{Sandbox, ok, refused, text};

/// A sandbox with a starter Vault, an index and the project `work` owning a scratch repository.
fn project(sb: &Sandbox) -> PathBuf {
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

fn piped(mut cmd: Command, input: &str) -> Output {
    let mut child = cmd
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

/// A write of a new note under the project, made from `dir`.
fn record(sb: &Sandbox, dir: &Path, id: &str) -> Value {
    let req = json!({
        "request_id": id,
        "reason": format!("Record {id}"),
        "changes": [{"kind": "put", "path": format!("Projects/work/{id}.md"), "revision": null,
                     "text": format!("# {id}\n\nA record of {id} for [[Projects/work/work]].\n")}],
    });
    let mut cmd = sb.cmd();
    cmd.current_dir(dir).args(["write", "-"]);
    ok(&piped(cmd, &req.to_string()))
}

/// Git run by the session `session`, whose hooks note it.
fn git_as(sb: &Sandbox, repo: &Path, args: &[&str], session: &str) {
    let out = sb
        .env
        .command("git")
        .env("SECOND_BRAIN_SESSION", session)
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// [`commit`] by the session `session`.
fn commit_as(sb: &Sandbox, repo: &Path, file: &str, subject: &str, session: &str) -> String {
    fs::write(repo.join(file), format!("{subject}\n")).unwrap();
    sb.git(repo, &["add", "-A"]);
    git_as(
        sb,
        repo,
        &["commit", "-q", "--no-gpg-sign", "-m", subject],
        session,
    );
    sb.git(repo, &["rev-parse", "HEAD"]).trim().to_owned()
}

/// The command of the session `session`, run in `dir`.
fn run_as(sb: &Sandbox, dir: &Path, session: &str, args: &[&str], input: &str) -> Value {
    let mut cmd = sb.raw();
    cmd.current_dir(dir)
        .arg("--config")
        .arg(sb.config())
        .args(["--json", "--session", session])
        .args(args);
    ok(&piped(cmd, input))
}

/// [`record`] by the session `session`.
fn record_as(sb: &Sandbox, dir: &Path, id: &str, session: &str) -> Value {
    let req = json!({
        "request_id": id,
        "reason": format!("Record {id}"),
        "changes": [{"kind": "put", "path": format!("Projects/work/{id}.md"), "revision": null,
                     "text": format!("# {id}\n\nA record of {id} for [[Projects/work/work]].\n")}],
    });
    run_as(sb, dir, session, &["write", "-"], &req.to_string())
}

/// How many commits the stop gate would ask `session` for in `dir`.
fn owes(sb: &Sandbox, dir: &Path, session: &str) -> u64 {
    let status = run_as(sb, dir, session, &["record", "status"], "");
    assert_eq!(status["asked_at_stop"]["by"], "author", "{status}");
    status["asked_at_stop"]["count"].as_u64().unwrap()
}

fn acknowledged(receipt: &Value) -> Vec<&str> {
    let all = receipt["acknowledged"].as_array();
    all.into_iter()
        .flatten()
        .map(|a| a["commit"].as_str().unwrap())
        .collect()
}

/// The stop hook as a client runs it in `dir`: the sandbox configuration, no `--session`.
fn stop_cmd(sb: &Sandbox, dir: &Path, extra: &[&str]) -> Command {
    let mut cmd = sb.raw();
    cmd.current_dir(dir)
        .arg("--config")
        .arg(sb.config())
        .args(["hook", "stop"])
        .args(extra);
    cmd
}

fn stop_input(session: &str, active: bool) -> String {
    json!({
        "session_id": session,
        "transcript_path": "/tmp/transcript.jsonl",
        "hook_event_name": "Stop",
        "stop_hook_active": active,
    })
    .to_string()
}

fn stop(sb: &Sandbox, dir: &Path, session: &str) -> Output {
    piped(stop_cmd(sb, dir, &[]), &stop_input(session, false))
}

/// The hook let the turn end and said nothing.
fn passed(out: &Output) {
    assert_eq!(
        (out.status.code(), text(out).as_str()),
        (Some(0), ""),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The hook sent the agent back to work: the reason it gave.
fn blocked(out: &Output) -> String {
    assert_eq!(out.status.code(), Some(0), "a JSON answer exits 0");
    let value: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {:?}", String::from_utf8_lossy(&out.stdout)));
    assert_eq!(value["decision"], "block", "{value}");
    value["reason"].as_str().unwrap().to_owned()
}

/// The hook let the turn end with a warning: its text.
fn warned(out: &Output) -> String {
    assert_eq!(out.status.code(), Some(0));
    let value: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {:?}", String::from_utf8_lossy(&out.stdout)));
    assert!(
        value.get("decision").is_none(),
        "a warning never blocks: {value}"
    );
    value["systemMessage"].as_str().unwrap().to_owned()
}

fn set_gates(sb: &Sandbox, stop: &str, pre_push: &str) {
    let config = fs::read_to_string(sb.config()).unwrap();
    let base = config
        .split("\n[record]")
        .next()
        .unwrap()
        .trim_end()
        .to_owned();
    fs::write(
        sb.config(),
        format!("{base}\n\n[record]\nstop = \"{stop}\"\npre_push = \"{pre_push}\"\n"),
    )
    .unwrap();
}

// ---------------------------------------------------------------------------------------------
// R6: the stop gate

#[test]
fn stop_refuses_once_for_each_state_in_a_session() {
    let sb = Sandbox::new();
    let repo = project(&sb);

    // Recorded: the turn ends, silently.
    passed(&stop(&sb, &repo, "session-a"));

    // A commit past the mark: the first stop of the session is sent back to work.
    let first = commit(&sb, &repo, "parser.rs", "Add the parser");
    let reason = blocked(&stop(&sb, &repo, "session-a"));
    assert!(
        reason.starts_with(&format!(
            "Second Brain: {} holds 1 commit that no record and no reason acknowledges (owner \
             Projects/work):",
            repo.display()
        )),
        "{reason}"
    );
    assert!(
        reason.contains(&format!("- {} Add the parser", &first[..12])),
        "{reason}"
    );
    assert!(reason.contains("MCP tool `write`"), "{reason}");
    assert!(
        reason.contains("second-brain record skip --reason"),
        "{reason}"
    );
    // Unfinished work needs no reason, and without its hooks a repository cannot tell sessions.
    assert!(
        reason.contains("end the turn again, without a reason"),
        "{reason}"
    );
    assert!(reason.contains("second-brain hook install"), "{reason}");

    // The same state again in the same session: the turn ends. Never twice.
    passed(&stop(&sb, &repo, "session-a"));
    passed(&stop(&sb, &repo, "session-a"));
    // Another session has not been told yet; then it has.
    blocked(&stop(&sb, &repo, "session-b"));
    passed(&stop(&sb, &repo, "session-b"));

    // A new state of the repository is refused once again, and names both commits.
    commit(&sb, &repo, "lexer.rs", "Add the lexer");
    let reason = blocked(&stop(&sb, &repo, "session-a"));
    assert!(
        reason.contains("holds 2 commits that no record"),
        "{reason}"
    );
    assert!(reason.contains("Add the lexer") && reason.contains("Add the parser"));
    passed(&stop(&sb, &repo, "session-a"));

    // An edit is work in hand and no commit: nobody is asked for it.
    fs::write(repo.join("README.md"), "edited\n").unwrap();
    passed(&stop(&sb, &repo, "session-a"));
    // From a subdirectory it is the same repository and the same state.
    let sub = repo.join("src");
    fs::create_dir_all(&sub).unwrap();
    passed(&stop(&sb, &sub, "session-a"));

    // The first way out: a record under the owner. Every session passes then.
    record(&sb, &repo, "parser-and-lexer");
    passed(&stop(&sb, &repo, "session-a"));
    passed(&stop(&sb, &repo, "session-c"));

    // The second way out: one line of reason.
    commit(&sb, &repo, "fmt.rs", "Reformat");
    blocked(&stop(&sb, &repo, "session-c"));
    ok(&sb.run_in(
        &repo,
        &[
            "record",
            "skip",
            "--reason",
            "Formatting only, nothing to record",
        ],
    ));
    passed(&stop(&sb, &repo, "session-c"));
    passed(&stop(&sb, &repo, "session-d"));
}

/// Antigravity's `Stop` hook: camelCase input from a global hook that runs in the client's own
/// folder, `{"decision": "continue"}` to send the agent back, `{}` otherwise, always exit 0,
/// and never a continuation of a turn the agent did not end on its own.
#[test]
fn stop_speaks_antigravity() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    let folder = sb.root().join("antigravity-config");
    fs::create_dir_all(&folder).unwrap();
    let ag = || stop_cmd(&sb, &folder, &["--format", "antigravity"]);
    let input = |conversation: &str, extra: Value| {
        let mut value = json!({
            "conversationId": conversation,
            "workspacePaths": [repo],
        });
        value
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        value.to_string()
    };
    let answer = |out: &Output| -> Value {
        assert_eq!(out.status.code(), Some(0));
        serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{e}: {:?}", String::from_utf8_lossy(&out.stdout)))
    };

    // Recorded: `{}` and nothing on standard error.
    let out = piped(ag(), &input("conv-a", json!({})));
    assert_eq!(answer(&out), json!({}));
    assert!(out.stderr.is_empty());

    commit(&sb, &repo, "a.rs", "Add a");
    // A turn the user cancelled, an error ended or a budget cut short ends as it is.
    for reason in [
        "USER_CANCELED",
        "ERROR",
        "MAX_INVOCATIONS",
        "MAX_TOKEN_BUDGET_EXCEEDED",
    ] {
        let out = piped(ag(), &input("conv-a", json!({"terminationReason": reason})));
        assert_eq!(answer(&out), json!({}), "{reason}");
    }
    // The client is already continuing because of a stop hook.
    let out = piped(ag(), &input("conv-a", json!({"continuationActive": true})));
    assert_eq!(answer(&out), json!({}));
    // The agent ended its turn on its own: back to work, once for this state.
    let out = piped(
        ag(),
        &input("conv-a", json!({"terminationReason": "NO_TOOL_CALL"})),
    );
    let value = answer(&out);
    assert_eq!(value["decision"], "continue", "{value}");
    assert!(
        value["reason"]
            .as_str()
            .unwrap()
            .contains("holds 1 commit that no record"),
        "{value}"
    );
    assert_eq!(value.as_object().unwrap().len(), 2, "{value}");
    let out = piped(
        ag(),
        &input("conv-a", json!({"terminationReason": "NO_TOOL_CALL"})),
    );
    assert_eq!(answer(&out), json!({}));
    // Another conversation is told once too, with no termination reason at all.
    assert_eq!(
        answer(&piped(ag(), &input("conv-b", json!({}))))["decision"],
        "continue"
    );

    // A warning: `{}` on standard output, the warning on standard error.
    set_gates(&sb, "warn", "refuse");
    commit(&sb, &repo, "b.rs", "Add b");
    let out = piped(ag(), &input("conv-c", json!({})));
    assert_eq!(answer(&out), json!({}));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("holds 2 commits that no record"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Without a configuration the check did not run: still `{}` and exit 0.
    let mut cmd = sb.raw();
    cmd.current_dir(&folder)
        .args(["hook", "stop", "--format", "antigravity"]);
    let out = piped(cmd, &input("conv-d", json!({})));
    assert_eq!(answer(&out), json!({}));
    assert!(String::from_utf8_lossy(&out.stderr).contains("did not run"));
}

#[test]
fn stop_honours_the_clients_flag_and_stays_silent_elsewhere() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    commit(&sb, &repo, "a.rs", "Add a");

    // A continuation in refusal mode skips the assessment, including its Git calls.
    let trace = sb.root().join("continuation.trace");
    let mut cmd = stop_cmd(&sb, &repo, &[]);
    cmd.env("GIT_TRACE", &trace);
    passed(&piped(cmd, &stop_input("session-a", true)));
    assert!(!trace.exists());
    // That stop was not a refusal: the next one, outside a continuation, is.
    let mut cmd = stop_cmd(&sb, &repo, &[]);
    cmd.env("GIT_TRACE", &trace);
    blocked(&piped(cmd, &stop_input("session-a", false)));
    assert!(fs::read_to_string(trace).unwrap().contains("git status"));

    // Outside a registered repository: nothing, in a repository no hub lists, in a plain
    // directory and in the Vault itself.
    let elsewhere = sb.scratch_repo("elsewhere");
    commit(&sb, &elsewhere, "x.rs", "Unrelated work");
    passed(&stop(&sb, &elsewhere, "session-a"));
    passed(&stop(&sb, &sb.root(), "session-a"));
    passed(&stop(&sb, &sb.vault(), "session-a"));

    // The input names the working directory of the session: it wins over the hook's own.
    let input = json!({"session_id": "session-e", "cwd": repo, "stop_hook_active": false});
    blocked(&piped(stop_cmd(&sb, &elsewhere, &[]), &input.to_string()));
    // No input at all, or text that is no JSON: one shared session.
    blocked(&piped(stop_cmd(&sb, &repo, &[]), ""));
    passed(&piped(stop_cmd(&sb, &repo, &[]), "not json"));
    // `--session` names the session when the client's input does not.
    let mut named = sb.raw();
    named
        .current_dir(&repo)
        .arg("--config")
        .arg(sb.config())
        .args(["--session", "session-f", "hook", "stop"]);
    blocked(&piped(named, ""));
    // So does the environment, for a client that gives the hook no input; the input's own
    // session comes before it.
    for key in ["SECOND_BRAIN_SESSION", "CLAUDE_CODE_SESSION_ID"] {
        let with_env = || {
            let mut cmd = stop_cmd(&sb, &repo, &[]);
            cmd.env(key, format!("from-{key}"));
            cmd
        };
        blocked(&piped(with_env(), ""));
        passed(&piped(with_env(), ""));
        blocked(&piped(
            with_env(),
            &stop_input(&format!("input-beside-{key}"), false),
        ));
    }
    // Standard input that never ends does not keep the hook: it answers as with no input.
    let mut cmd = stop_cmd(&sb, &repo, &[]);
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let held = child.stdin.take().unwrap();
    let began = Instant::now();
    let out = child.wait_with_output().unwrap();
    drop(held);
    passed(&out);
    assert!(
        began.elapsed() < Duration::from_secs(20),
        "{:?}",
        began.elapsed()
    );

    // A project that ended no longer claims the repository.
    ok(&sb.run(&["project", "archive", "work", "--status", "completed"]));
    passed(&stop(&sb, &repo, "session-g"));
}

#[test]
fn stop_in_text_format_answers_with_an_exit_status() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    passed(&piped(
        stop_cmd(&sb, &repo, &["--format", "text"]),
        &stop_input("session-a", false),
    ));
    commit(&sb, &repo, "a.rs", "Add a");
    let out = piped(
        stop_cmd(&sb, &repo, &["--format", "text"]),
        &stop_input("session-a", false),
    );
    assert_eq!(out.status.code(), Some(2), "exit 2 sends the agent back");
    assert!(out.stdout.is_empty());
    let message = String::from_utf8(out.stderr).unwrap();
    assert!(
        message.contains("holds 1 commit that no record"),
        "{message}"
    );
    assert!(message.contains("record skip --reason"), "{message}");
    // Once only, in this format too.
    passed(&piped(
        stop_cmd(&sb, &repo, &["--format", "text"]),
        &stop_input("session-a", false),
    ));
}

#[test]
fn a_gate_set_to_warn_or_off_never_refuses() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    commit(&sb, &repo, "a.rs", "Add a");

    set_gates(&sb, "warn", "refuse");
    for active in [false, true] {
        // The warning is no refusal, so it is not remembered either: it shows each time.
        let warning = warned(&piped(
            stop_cmd(&sb, &repo, &[]),
            &stop_input("session-a", active),
        ));
        assert!(
            warning.contains("holds 1 commit that no record"),
            "{warning}"
        );
    }
    let out = piped(
        stop_cmd(&sb, &repo, &["--format", "text"]),
        &stop_input("session-a", false),
    );
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stderr).contains("holds 1 commit that no record"));

    set_gates(&sb, "off", "refuse");
    passed(&stop(&sb, &repo, "session-a"));

    // Back to the default: it refuses, and the session was never told before.
    set_gates(&sb, "refuse", "refuse");
    blocked(&stop(&sb, &repo, "session-a"));
}

#[test]
fn stop_in_a_linked_work_tree_is_about_that_work_tree() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    let side = sb.root().join("side tree");
    sb.git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature",
            side.to_str().unwrap(),
        ],
    );
    passed(&stop(&sb, &side, "session-a"));
    let head = commit(&sb, &side, "feature.rs", "Start the feature");
    let reason = blocked(&stop(&sb, &side, "session-a"));
    assert!(reason.contains(&side.display().to_string()), "{reason}");
    assert!(reason.contains("Start the feature"), "{reason}");
    // The main checkout has nothing unrecorded.
    passed(&stop(&sb, &repo, "session-a"));

    // A record written from inside the work tree acknowledges the work tree.
    let receipt = record(&sb, &side, "feature-start");
    let acknowledged: Vec<&str> = receipt["acknowledged"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["commit"].as_str().unwrap())
        .collect();
    assert!(acknowledged.contains(&head.as_str()), "{receipt}");
    passed(&stop(&sb, &side, "session-b"));
    // `record status` and `record skip` take the work tree for its repository as well.
    let status = ok(&sb.run_in(&side, &["record", "status"]));
    assert_eq!(status["repository"], repo.to_str().unwrap());
    assert_eq!(status["checkout"], side.to_str().unwrap());
    assert_eq!(status["recorded"], true);
    commit(&sb, &side, "more.rs", "More of the feature");
    let skipped = ok(&sb.run_in(
        &side,
        &["record", "skip", "--reason", "A spike that needs no record"],
    ));
    assert_eq!(skipped["checkout"], side.to_str().unwrap());
    passed(&stop(&sb, &side, "session-c"));
}

// ---------------------------------------------------------------------------------------------
// The session that made a commit

/// With the hooks installed a session is asked for what it made itself, whatever the others do in
/// the same checkout and whatever they acknowledge.
#[test]
fn stop_asks_the_session_that_made_the_commit() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    install(&sb, &repo);
    let one = commit_as(&sb, &repo, "one.rs", "Add the parser", "one");
    let two = commit_as(&sb, &repo, "two.rs", "Add the lexer", "two");
    fs::write(repo.join("README.md"), "work in hand\n").unwrap();
    // A session that made no commit is not asked for the others' commits or edits.
    passed(&stop(&sb, &repo, "three"));
    // The later commit is recorded, and with it the earlier one's checkout: its session is asked
    // all the same, for its own commit alone.
    let receipt = record_as(&sb, &repo, "lexer", "two");
    assert_eq!(acknowledged(&receipt), [two.as_str()]);
    passed(&stop(&sb, &repo, "two"));
    let reason = blocked(&stop(&sb, &repo, "one"));
    assert!(
        reason.starts_with("Second Brain: this session made 1 commit in the repository of "),
        "{reason}"
    );
    assert!(
        reason.contains(&one[..12]) && !reason.contains(&two[..12]),
        "{reason}"
    );
    assert!(!reason.contains("hook install"), "{reason}");
    // Once: the turn may end again without a reason.
    passed(&stop(&sb, &repo, "one"));
    assert_eq!(owes(&sb, &repo, "one"), 1);
    // A reason of another session answers for that session only.
    let skip = ["record", "skip", "--reason", "The other session records it"];
    let nothing = run_as(&sb, &repo, "two", &skip, "");
    assert_eq!(nothing["status"], "recorded", "{nothing}");
    assert_eq!(owes(&sb, &repo, "one"), 1);
    // Its own counts, although `HEAD` was acknowledged before.
    let given = run_as(&sb, &repo, "one", &skip, "");
    assert_eq!(given["status"], "committed", "{given}");
    assert_eq!(owes(&sb, &repo, "one"), 0);
    // The next commit is asked for again, and only that one, also while it stays unrecorded.
    let next = commit_as(&sb, &repo, "three.rs", "Add the printer", "one");
    let reason = blocked(&stop(&sb, &repo, "one"));
    assert!(
        reason.contains(&next[..12]) && !reason.contains(&one[..12]),
        "{reason}"
    );
    let last = commit_as(&sb, &repo, "four.rs", "Add the runner", "one");
    let reason = blocked(&stop(&sb, &repo, "one"));
    assert!(
        reason.contains("made 1 commit in")
            && reason.contains(&last[..12])
            && !reason.contains(&next[..12]),
        "{reason}"
    );
    assert_eq!(owes(&sb, &repo, "one"), 2);
}

/// A session's commits are its own in every work tree, and its record answers for them wherever it
/// is written from.
#[test]
fn a_session_owes_and_records_its_commits_in_every_work_tree() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    install(&sb, &repo);
    let side = sb.root().join("side tree");
    sb.git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature",
            side.to_str().unwrap(),
        ],
    );
    let start = commit_as(&sb, &side, "a.rs", "Start the feature", "one");
    let end = commit_as(&sb, &side, "b.rs", "Finish the feature", "one");
    let theirs = commit_as(&sb, &repo, "c.rs", "Fix a typo", "two");
    let reason = blocked(&stop(&sb, &repo, "one"));
    // A session that starts here owes none of it and hears nothing of it.
    let mut begin = sb.raw();
    begin.current_dir(&repo).arg("--config").arg(sb.config());
    let shown = begin
        .args(["hook", "session-start", "--format", "text"])
        .output()
        .unwrap();
    let shown = String::from_utf8_lossy(&shown.stdout).into_owned();
    assert!(
        shown.contains("Projects/work") && !shown.contains("Record check:"),
        "{shown}"
    );
    assert!(
        reason.contains(&start[..12]) && reason.contains(&end[..12]),
        "{reason}"
    );
    assert!(!reason.contains(&theirs[..12]), "{reason}");
    // The other session's record names nothing of it; its own names the newest commit.
    let receipt = record_as(&sb, &repo, "typo", "two");
    assert_eq!(acknowledged(&receipt), [theirs.as_str()]);
    let receipt = record_as(&sb, &sb.root(), "feature", "one");
    assert_eq!(acknowledged(&receipt), [end.as_str()], "{receipt}");
    assert_eq!(owes(&sb, &repo, "one"), 0);
    // The push check, which is the repository's, passes it as well.
    remote(&sb, &repo);
    let out = push(&sb, &side, &["-q", "origin", "feature"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// What was recorded stays recorded through an amend and a rebase, for the turn and for the push,
/// and a rebase does not take over another session's commit.
#[test]
fn a_rewritten_commit_that_was_recorded_is_not_asked_for_again() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    install(&sb, &repo);
    let bare = remote(&sb, &repo);
    sb.git(&repo, &["checkout", "-q", "-b", "feature"]);
    let first = commit_as(&sb, &repo, "a.rs", "Add the parser", "one");
    record_as(&sb, &repo, "parser", "one");
    let amend = [
        "commit",
        "-q",
        "--no-gpg-sign",
        "--amend",
        "-m",
        "Add the whole parser",
    ];
    git_as(&sb, &repo, &amend, "one");
    let amended = sb.git(&repo, &["rev-parse", "HEAD"]).trim().to_owned();
    assert_ne!(amended, first);
    assert_eq!(owes(&sb, &repo, "one"), 0);

    // Another session's unrecorded commit on the same branch, then a new base below both.
    let theirs = commit_as(&sb, &repo, "b.rs", "Add the lexer", "two");
    sb.git(&repo, &["checkout", "-q", "main"]);
    commit_as(&sb, &repo, "c.rs", "Move the base", "three");
    record_as(&sb, &repo, "base", "three");
    sb.git(&repo, &["checkout", "-q", "feature"]);
    git_as(&sb, &repo, &["rebase", "-q", "main"], "one");
    let rebased = sb.git(&repo, &["rev-parse", "HEAD", "HEAD~1"]);
    let mut ids = rebased.lines();
    let (new_theirs, new_mine) = (ids.next().unwrap(), ids.next().unwrap());
    assert!(new_theirs != theirs && new_mine != amended);
    assert_eq!(
        owes(&sb, &repo, "one"),
        0,
        "neither its own nor the one it moved"
    );
    assert_eq!(owes(&sb, &repo, "two"), 1);
    // The push asks for the unrecorded commit alone.
    let out = push(&sb, &repo, &["-q", "origin", "feature"]);
    let message = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success());
    assert!(
        message.contains("refs/heads/feature: 1 commit is unrecorded:"),
        "{message}"
    );
    assert!(message.contains(&new_theirs[..12]) && !message.contains(&new_mine[..12]));
    record_as(&sb, &repo, "lexer", "two");
    assert!(
        push(&sb, &repo, &["-q", "origin", "feature"])
            .status
            .success()
    );
    assert_eq!(
        remote_ref(&sb, &bare, "refs/heads/feature").as_deref(),
        Some(new_theirs)
    );
}

/// `HEAD` of a checkout.
fn head(sb: &Sandbox, repo: &Path) -> String {
    sb.git(repo, &["rev-parse", "HEAD"]).trim().to_owned()
}

/// The push check's answer for `branch`, or nothing when the push passed.
fn push_refusal(sb: &Sandbox, repo: &Path, branch: &str) -> Option<String> {
    let out = push(sb, repo, &["-q", "origin", branch]);
    (!out.status.success()).then(|| String::from_utf8_lossy(&out.stderr).into_owned())
}

/// Git drops a replaced commit after some weeks. What nobody recorded is no less unrecorded then,
/// and what was recorded stays so.
#[test]
fn a_dropped_version_of_a_commit_covers_nothing() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    install(&sb, &repo);
    remote(&sb, &repo);
    let amend = |subject: &str| {
        let args = ["commit", "-q", "--no-gpg-sign", "--amend", "-m", subject];
        git_as(&sb, &repo, &args, "one");
        head(&sb, &repo)
    };
    let prune = || {
        let expire = ["--expire=now", "--expire-unreachable=now", "--all"];
        sb.git(&repo, &[&["reflog", "expire"][..], &expire].concat());
        sb.git(&repo, &["gc", "-q", "--prune=now"]);
    };
    let first = commit_as(&sb, &repo, "a.rs", "Add the parser", "one");
    let amended = amend("Add the whole parser");
    prune();
    let gone = sb
        .env
        .command("git")
        .arg("-C")
        .arg(&repo)
        .args(["cat-file", "-e", &first])
        .output()
        .unwrap();
    assert!(!gone.status.success(), "the first version is dropped");
    assert_eq!(owes(&sb, &repo, "one"), 1);
    let refused = push_refusal(&sb, &repo, "main").expect("a refusal");
    assert!(refused.contains(&amended[..12]), "{refused}");
    // Recorded, amended and dropped: still recorded.
    record_as(&sb, &repo, "parser", "one");
    amend("Add the parser and its tests");
    prune();
    assert_eq!(owes(&sb, &repo, "one"), 0);
    assert_eq!(push_refusal(&sb, &repo, "main"), None);
}

/// Git pairs a commit made while a rebase stops with the commit it stopped at. That is new work on
/// top of the other, or of what the other was amended to, and nobody has recorded it.
#[test]
fn a_commit_made_while_a_rebase_stops_is_new() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    install(&sb, &repo);
    remote(&sb, &repo);
    let edit_last = [
        "-c",
        "sequence.editor=sed -i.bak -e 1s/pick/edit/",
        "rebase",
        "-q",
        "-i",
        "HEAD~1",
    ];
    let go_on = ["-c", "core.editor=true", "rebase", "--continue"];
    let recorded = commit_as(&sb, &repo, "a.rs", "Add the parser", "one");
    record_as(&sb, &repo, "parser", "one");
    git_as(&sb, &repo, &edit_last, "one");
    let new = commit_as(&sb, &repo, "b.rs", "Add the lexer", "one");
    git_as(&sb, &repo, &go_on, "one");
    assert_eq!(head(&sb, &repo), new);
    assert_eq!(owes(&sb, &repo, "one"), 1);
    let refused = push_refusal(&sb, &repo, "main").expect("a refusal");
    assert!(
        refused.contains(&new[..12]) && !refused.contains(&recorded[..12]),
        "{refused}"
    );

    // The same after an amend at the stop: the amended commit is recorded, the next one is not.
    record_as(&sb, &repo, "lexer", "one");
    git_as(&sb, &repo, &edit_last, "one");
    let amend = ["commit", "-q", "--no-gpg-sign", "--amend", "-m", "Lexer"];
    git_as(&sb, &repo, &amend, "one");
    let amended = head(&sb, &repo);
    let new = commit_as(&sb, &repo, "c.rs", "Add the printer", "one");
    git_as(&sb, &repo, &go_on, "one");
    assert_eq!(owes(&sb, &repo, "one"), 1);
    let refused = push_refusal(&sb, &repo, "main").expect("a refusal");
    assert!(
        refused.contains(&new[..12]) && !refused.contains(&amended[..12]),
        "{refused}"
    );
}

/// A merge is a commit of the session that merged. A fast-forward makes none, whoever made the
/// commits it brings.
#[test]
fn a_merge_is_asked_for_and_a_fast_forward_is_not() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    install(&sb, &repo);
    let merge = |session: &str, args: &[&str]| {
        let all = [&["merge", "-q", "--no-edit"][..], args].concat();
        git_as(&sb, &repo, &all, session);
        head(&sb, &repo)
    };
    sb.git(&repo, &["checkout", "-q", "-b", "side"]);
    commit_as(&sb, &repo, "a.rs", "Add the parser", "one");
    record_as(&sb, &repo, "parser", "one");
    sb.git(&repo, &["checkout", "-q", "-b", "work", "main"]);
    commit_as(&sb, &repo, "b.rs", "Add the lexer", "one");
    record_as(&sb, &repo, "lexer", "one");
    let merged = merge("one", &["side"]);
    let reason = blocked(&stop(&sb, &repo, "one"));
    assert!(reason.contains(&merged[..12]), "{reason}");
    sb.git(&repo, &["checkout", "-q", "main"]);
    assert_eq!(merge("two", &["--ff-only", "work"]), merged);
    passed(&stop(&sb, &repo, "two"));
    // A squash is committed by hand, and noted then.
    sb.git(&repo, &["checkout", "-q", "-b", "extra", "HEAD~1"]);
    commit_as(&sb, &repo, "c.rs", "Add the printer", "three");
    sb.git(&repo, &["checkout", "-q", "main"]);
    assert_eq!(merge("two", &["--squash", "extra"]), merged);
    passed(&stop(&sb, &repo, "two"));
    let squashed = commit_as(&sb, &repo, "d.rs", "Take the printer over", "two");
    let reason = blocked(&stop(&sb, &repo, "two"));
    assert!(
        reason.contains(&squashed[..12]) && !reason.contains(&merged[..12]),
        "{reason}"
    );
}

/// A branch that starts from what the remote already holds is asked for its own commits only,
/// although the remote has never seen the branch.
#[test]
fn a_new_branch_is_not_asked_for_what_the_remote_holds() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    remote(&sb, &repo);
    // Pushed before the check was installed, and never acknowledged.
    let old = commit(&sb, &repo, "a.rs", "Add the parser");
    assert!(push(&sb, &repo, &["-q", "origin", "main"]).status.success());
    install(&sb, &repo);
    sb.git(&repo, &["checkout", "-q", "-b", "feature"]);
    let out = push(&sb, &repo, &["-q", "origin", "feature"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let new = commit(&sb, &repo, "b.rs", "Add the lexer");
    sb.git(&repo, &["checkout", "-q", "-b", "second"]);
    let out = push(&sb, &repo, &["-q", "origin", "second"]);
    let message = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success());
    assert!(
        message.contains(&new[..12]) && !message.contains(&old[..12]),
        "{message}"
    );
    // To an address Git knows no refs of, every unacknowledged commit counts.
    let address = sb
        .git(&repo, &["remote", "get-url", "origin"])
        .trim()
        .to_owned();
    let out = push(&sb, &repo, &["-q", &address, "second"]);
    let message = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        !out.status.success() && message.contains(&old[..12]),
        "{message}"
    );
}

/// The hooks that note a commit never fail it and never speak, whatever is wrong.
#[test]
fn noting_a_commit_never_gets_in_its_way() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    install(&sb, &repo);
    let _ = fs::remove_dir_all(sb.state().join("authors"));
    fs::write(sb.state().join("authors"), "a file in the way").unwrap();
    commit_as(&sb, &repo, "a.rs", "Add the parser", "one");
    fs::write(sb.config(), "not = [toml").unwrap();
    commit_as(&sb, &repo, "b.rs", "Add the lexer", "one");
    for args in [
        &["hook", "post-commit"][..],
        &["hook", "post-merge", "0"],
        &["hook", "post-rewrite", "amend"],
        &["hook", "post-commit", "--nope"],
    ] {
        let mut cmd = sb.raw();
        cmd.current_dir(&repo)
            .arg("--config")
            .arg(sb.config())
            .args(args);
        let out = piped(cmd, "not two ids\n");
        assert!(out.status.success(), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
    }
}

// ---------------------------------------------------------------------------------------------
// R8: a gate never locks its owner out

/// A directory holding a `git` that sleeps on a call with the argument `on`, and is Git
/// otherwise: `--porcelain` is the read of a checkout's state, `--ignore-missing` the
/// listing of unrecorded commits.
fn slow_git(sb: &Sandbox, on: &str) -> PathBuf {
    let real = String::from_utf8(
        sb.env
            .command("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let dir = sb.root().join("slow-bin");
    fs::create_dir_all(&dir).unwrap();
    let script = format!(
        "#!/bin/sh\ncase \" $* \" in *\" {on} \"*) exec sleep 60 ;; esac\nexec {} \"$@\"\n",
        real.trim()
    );
    fs::write(dir.join("git"), script).unwrap();
    fs::set_permissions(dir.join("git"), fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

fn path_with(sb: &Sandbox, first: &Path) -> String {
    format!(
        "{}:{}",
        first.display(),
        sb.env.vars()["PATH"].to_string_lossy()
    )
}

#[test]
fn stop_lets_the_turn_end_whenever_it_cannot_check() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    commit(&sb, &repo, "a.rs", "Add a");
    let input = stop_input("session-a", false);
    let did_not_run = |out: &Output, what: &str| {
        let warning = warned(out);
        assert!(
            warning.starts_with("second-brain: the record check did not run, so the turn ends"),
            "{what}: {warning}"
        );
        warning
    };

    // No configuration at all.
    let mut cmd = sb.raw();
    cmd.current_dir(&repo).args(["hook", "stop"]);
    did_not_run(&piped(cmd, &input), "no configuration");
    // A configuration that does not parse.
    let broken = sb.root().join("broken.toml");
    fs::write(&broken, "vault_path = 3\n").unwrap();
    let mut cmd = sb.raw();
    cmd.current_dir(&repo)
        .arg("--config")
        .arg(&broken)
        .args(["hook", "stop"]);
    did_not_run(&piped(cmd, &input), "a broken configuration");
    // In the text format the warning goes to standard error and the status is 0, not 2.
    let mut cmd = sb.raw();
    cmd.current_dir(&repo)
        .args(["hook", "stop", "--format", "text"]);
    let out = piped(cmd, &input);
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("did not run"));

    // Git does not answer in time.
    let mut cmd = stop_cmd(&sb, &repo, &[]);
    cmd.env("PATH", path_with(&sb, &slow_git(&sb, "--porcelain")));
    let began = Instant::now();
    let warning = did_not_run(&piped(cmd, &input), "a slow git");
    assert!(warning.contains("did not answer in time"), "{warning}");
    assert!(
        began.elapsed() < Duration::from_secs(20),
        "bounded: {:?}",
        began.elapsed()
    );
    // Git cannot run at all.
    let empty = sb.root().join("empty-bin");
    fs::create_dir_all(&empty).unwrap();
    let mut cmd = stop_cmd(&sb, &repo, &[]);
    cmd.env("PATH", &empty);
    did_not_run(&piped(cmd, &input), "no git");

    // A database that is locked: the hook does not wait for it.
    let search = rusqlite::Connection::open(sb.state().join("search.sqlite")).unwrap();
    search
        .execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE;")
        .unwrap();
    let began = Instant::now();
    did_not_run(&stop(&sb, &repo, "session-a"), "a locked index");
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );
    search.execute_batch("COMMIT;").unwrap();
    drop(search);

    // The memory of refusals cannot be written: without it the hook must not refuse.
    let memory = sb.state().join("stop-hook");
    fs::write(&memory, "in the way\n").unwrap();
    let warning = did_not_run(&stop(&sb, &repo, "session-a"), "no memory");
    assert!(warning.contains("cannot be written"), "{warning}");
    assert!(
        warning.contains("holds 1 commit that no record"),
        "it still says what: {warning}"
    );
    fs::remove_file(&memory).unwrap();

    // A command line that does not parse: a warning on standard error, never status 2.
    let out = piped(stop_cmd(&sb, &repo, &["--format", "nope"]), &input);
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("the record check did not run"));
    let out = piped(stop_cmd(&sb, &repo, &["--unknown-flag"]), &input);
    assert_eq!(out.status.code(), Some(0));

    // The index was never built: a warning, in a second sandbox.
    let fresh = Sandbox::new();
    fresh.init();
    let other = fresh.scratch_repo("work");
    did_not_run(&stop(&fresh, &other, "session-a"), "no index");

    // After all of that the hook still works, and nothing was remembered as a refusal.
    blocked(&stop(&sb, &repo, "session-a"));
}

/// A record acknowledges the checkout its writer works in and no other: one that another
/// session writes from elsewhere, under the same owner, passes neither gate.
#[test]
fn a_record_written_elsewhere_passes_no_gate() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    let bare = remote(&sb, &repo);
    install(&sb, &repo);
    let work = commit_as(&sb, &repo, "parser.rs", "Add the parser", "session-a");

    // From the sandbox root, and from a repository no hub lists, by a session that made nothing.
    let stray = sb.scratch_repo("stray");
    for (id, from) in [
        ("from-the-root", sb.root()),
        ("from-a-stray-repository", stray),
    ] {
        let receipt = record(&sb, &from, id);
        assert_eq!(receipt["status"], "committed");
        assert!(receipt.get("acknowledged").is_none(), "{id}: {receipt}");
    }
    let status = ok(&sb.run_in(&repo, &["record", "status"]));
    assert_eq!(status["recorded"], false);
    blocked(&stop(&sb, &repo, "session-a"));
    let out = push(&sb, &repo, &["-q", "origin", "main"]);
    assert!(!out.status.success(), "the push is refused");
    assert_eq!(remote_ref(&sb, &bare, "refs/heads/main"), None);

    // The writer that works in the repository acknowledges it, and both gates pass.
    let receipt = record(&sb, &repo, "from-the-repository");
    assert_eq!(
        receipt["acknowledged"],
        json!([{"repository": repo.to_str().unwrap(), "commit": work, "digest": "clean"}])
    );
    passed(&stop(&sb, &repo, "session-b"));
    let out = push(&sb, &repo, &["-q", "origin", "main"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(remote_ref(&sb, &bare, "refs/heads/main"), Some(work));
}

#[test]
fn a_write_commits_when_a_repository_does_not_answer() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    commit(&sb, &repo, "a.rs", "Add a");
    let req = json!({
        "request_id": "slow-repository",
        "reason": "Record while Git hangs",
        "changes": [{"kind": "put", "path": "Projects/work/slow.md", "revision": null,
                     "text": "# Slow\n\nWritten while [[Projects/work/work]] did not answer.\n"}],
    });
    // The writer works in the repository, so the write reads its state.
    let mut cmd = sb.cmd();
    cmd.current_dir(&repo)
        .env("PATH", path_with(&sb, &slow_git(&sb, "--porcelain")))
        .args(["write", "-"]);
    let began = Instant::now();
    let receipt = ok(&piped(cmd, &req.to_string()));
    assert!(
        began.elapsed() < Duration::from_secs(20),
        "bounded: {:?}",
        began.elapsed()
    );
    assert_eq!(receipt["status"], "committed");
    assert!(receipt.get("acknowledged").is_none(), "{receipt}");
    let advisory = receipt["advisories"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["code"] == "repository_unread")
        .unwrap_or_else(|| panic!("{receipt}"));
    assert_eq!(advisory["path"], "Projects/work/work.md");
    assert!(
        advisory["detail"]
            .as_str()
            .unwrap()
            .contains("did not answer in time"),
        "{advisory}"
    );
    // The write stands, and the repository is still unrecorded.
    assert!(sb.vault().join("Projects/work/slow.md").is_file());
    let status = ok(&sb.run_in(&repo, &["record", "status"]));
    assert_eq!(status["recorded"], false);
}

// ---------------------------------------------------------------------------------------------
// R7 and R8: the push gate and its installer

/// A bare repository to push to, added as `origin`.
fn remote(sb: &Sandbox, repo: &Path) -> PathBuf {
    let bare = sb.root().join("remote.git");
    sb.git(
        &sb.root(),
        &["init", "-q", "--bare", bare.to_str().unwrap()],
    );
    sb.git(repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    bare
}

fn push(sb: &Sandbox, dir: &Path, args: &[&str]) -> Output {
    sb.env
        .command("git")
        .arg("-C")
        .arg(dir)
        .arg("push")
        .args(args)
        .output()
        .unwrap()
}

fn remote_ref(sb: &Sandbox, bare: &Path, name: &str) -> Option<String> {
    let out = sb
        .env
        .command("git")
        .arg("-C")
        .arg(bare)
        .args(["rev-parse", "--verify", "-q", name])
        .output()
        .unwrap();
    out.status
        .success()
        .then(|| String::from_utf8(out.stdout).unwrap().trim().to_owned())
}

fn install(sb: &Sandbox, dir: &Path) -> Value {
    ok(&sb.run_in(dir, &["hook", "install"]))
}

#[test]
fn a_push_of_an_unacknowledged_commit_is_refused_until_it_is_acknowledged() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    let bare = remote(&sb, &repo);
    let installed = install(&sb, &repo);
    assert_eq!(installed["status"], "installed", "{installed}");
    let hook = repo.join(".git/hooks/pre-push");
    assert_eq!(installed["hook"], hook.to_str().unwrap());
    assert_eq!(
        fs::metadata(&hook).unwrap().permissions().mode() & 0o777,
        0o755
    );

    // The acknowledged commit goes through.
    let first = sb.git(&repo, &["rev-parse", "HEAD"]).trim().to_owned();
    let out = push(&sb, &repo, &["-q", "origin", "main"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        remote_ref(&sb, &bare, "refs/heads/main"),
        Some(first.clone())
    );

    // A commit nothing acknowledges does not.
    let second = commit(&sb, &repo, "parser.rs", "Add the parser");
    let out = push(&sb, &repo, &["-q", "origin", "main"]);
    assert!(!out.status.success(), "the push is refused");
    let message = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        message.contains("this push holds commits that no record and no reason acknowledges"),
        "{message}"
    );
    assert!(
        message.contains("refs/heads/main: 1 commit is unrecorded:"),
        "{message}"
    );
    assert!(
        message.contains(&format!("- {} Add the parser", &second[..12])),
        "{message}"
    );
    assert!(
        message.contains("second-brain record skip --reason"),
        "{message}"
    );
    assert_eq!(
        remote_ref(&sb, &bare, "refs/heads/main"),
        Some(first.clone()),
        "nothing reached the remote"
    );
    // Asked again, it refuses again: a push is not an agent's turn.
    assert!(!push(&sb, &repo, &["-q", "origin", "main"]).status.success());

    // One line of reason, and the push passes.
    ok(&sb.run_in(
        &repo,
        &[
            "record",
            "skip",
            "--reason",
            "A parser stub, recorded with the next change",
        ],
    ));
    let out = push(&sb, &repo, &["-q", "origin", "main"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stderr.is_empty(), "a passing push says nothing");
    assert_eq!(
        remote_ref(&sb, &bare, "refs/heads/main"),
        Some(second.clone())
    );

    // A record acknowledges as well, and several commits go at once.
    commit(&sb, &repo, "lexer.rs", "Add the lexer");
    let fourth = commit(&sb, &repo, "ast.rs", "Add the syntax tree");
    let out = push(&sb, &repo, &["-q", "origin", "main"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("2 commits are unrecorded"));
    record(&sb, &repo, "lexer-and-tree");
    assert!(push(&sb, &repo, &["-q", "origin", "main"]).status.success());
    assert_eq!(remote_ref(&sb, &bare, "refs/heads/main"), Some(fourth));
}

#[test]
fn deletions_pass_and_tags_follow_their_commit() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    let bare = remote(&sb, &repo);
    install(&sb, &repo);
    sb.git(&repo, &["branch", "old"]);
    assert!(
        push(&sb, &repo, &["-q", "origin", "main", "old"])
            .status
            .success()
    );

    // HEAD holds an unacknowledged commit; deleting a remote branch pushes no commit.
    let ahead = commit(&sb, &repo, "a.rs", "Add a");
    let out = push(&sb, &repo, &["-q", "origin", ":old"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(remote_ref(&sb, &bare, "refs/heads/old"), None);

    // A tag of an acknowledged commit passes, light or annotated.
    sb.git(&repo, &["tag", "one", "HEAD~1"]);
    sb.git(
        &repo,
        &["tag", "-a", "one-notes", "-m", "Release notes", "HEAD~1"],
    );
    let out = push(&sb, &repo, &["-q", "origin", "one", "one-notes"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(remote_ref(&sb, &bare, "refs/tags/one").is_some());
    assert!(remote_ref(&sb, &bare, "refs/tags/one-notes").is_some());

    // A tag of the unacknowledged commit does not, light or annotated.
    sb.git(&repo, &["tag", "two"]);
    sb.git(&repo, &["tag", "-a", "two-notes", "-m", "Release notes"]);
    for tag in ["two", "two-notes"] {
        let out = push(&sb, &repo, &["-q", "origin", tag]);
        assert!(!out.status.success(), "{tag}");
        let message = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            message.contains(&format!("refs/tags/{tag}: 1 commit is unrecorded")),
            "{message}"
        );
        assert_eq!(remote_ref(&sb, &bare, &format!("refs/tags/{tag}")), None);
    }
    // One refused ref stops the whole push, as Git's hook protocol has it.
    assert!(
        !push(&sb, &repo, &["-q", "origin", "two", ":one"])
            .status
            .success()
    );
    assert!(remote_ref(&sb, &bare, "refs/tags/one").is_some());

    ok(&sb.run_in(
        &repo,
        &[
            "record",
            "skip",
            "--reason",
            "A release tag needs no record",
        ],
    ));
    assert!(
        push(&sb, &repo, &["-q", "origin", "two", "two-notes", "main"])
            .status
            .success()
    );
    assert_eq!(remote_ref(&sb, &bare, "refs/heads/main"), Some(ahead));

    // Commits the remote already holds are not pushed again: a branch that points back at
    // them passes, although nothing acknowledges a commit made meanwhile.
    commit(&sb, &repo, "b.rs", "Add b");
    sb.git(&repo, &["branch", "release", "HEAD~1"]);
    assert!(
        push(&sb, &repo, &["-q", "origin", "release"])
            .status
            .success()
    );
}

#[test]
fn a_linked_work_tree_pushes_as_its_repository_and_other_repositories_pass() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    let bare = remote(&sb, &repo);
    install(&sb, &repo);
    let side = sb.root().join("side");
    sb.git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature",
            side.to_str().unwrap(),
        ],
    );
    // The hooks directory is the repository's: the work tree runs the same hook.
    let again = install(&sb, &side);
    assert_eq!(again["status"], "already_installed", "{again}");

    assert!(
        push(&sb, &side, &["-q", "origin", "feature"])
            .status
            .success()
    );
    let head = commit(&sb, &side, "feature.rs", "Start the feature");
    let out = push(&sb, &side, &["-q", "origin", "feature"]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("refs/heads/feature: 1 commit is unrecorded"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    ok(&sb.run_in(
        &side,
        &["record", "skip", "--reason", "A spike that needs no record"],
    ));
    assert!(
        push(&sb, &side, &["-q", "origin", "feature"])
            .status
            .success()
    );
    assert_eq!(remote_ref(&sb, &bare, "refs/heads/feature"), Some(head));

    // The same hook in a repository no hub lists: silent, the push passes.
    let elsewhere = sb.scratch_repo("elsewhere");
    let other = sb.root().join("other.git");
    sb.git(
        &sb.root(),
        &["init", "-q", "--bare", other.to_str().unwrap()],
    );
    sb.git(
        &elsewhere,
        &["remote", "add", "origin", other.to_str().unwrap()],
    );
    fs::copy(
        repo.join(".git/hooks/pre-push"),
        elsewhere.join(".git/hooks/pre-push"),
    )
    .unwrap();
    commit(&sb, &elsewhere, "x.rs", "Unrelated work");
    let out = push(&sb, &elsewhere, &["-q", "origin", "main"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // `hook install` refuses a repository no hub lists.
    let out = refused(&sb.run_in(&elsewhere, &["hook", "install"]));
    assert_eq!(out["code"], "not_registered");
}

#[test]
fn a_push_passes_whenever_the_check_cannot_run() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    let bare = remote(&sb, &repo);
    install(&sb, &repo);
    let mut n = 0;
    let mut next = |what: &str| -> String {
        n += 1;
        commit(&sb, &repo, &format!("f{n}.rs"), what)
    };
    let warned_and_passed = |out: &Output, head: &str, what: &str| {
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{what}: {stderr}");
        assert!(
            stderr.contains("the record check did not run, so the push passes"),
            "{what}: {stderr}"
        );
        assert_eq!(
            remote_ref(&sb, &bare, "refs/heads/main").as_deref(),
            Some(head),
            "{what}"
        );
    };

    // Set to warn: the message, and the push passes.
    set_gates(&sb, "refuse", "warn");
    let head = next("Warned about");
    let out = push(&sb, &repo, &["-q", "origin", "main"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("1 commit is unrecorded"));
    assert_eq!(remote_ref(&sb, &bare, "refs/heads/main"), Some(head));
    // Set to off: nothing at all.
    set_gates(&sb, "refuse", "off");
    next("Switched off");
    let out = push(&sb, &repo, &["-q", "origin", "main"]);
    assert!(out.status.success() && out.stderr.is_empty());
    set_gates(&sb, "refuse", "refuse");

    // Git does not answer the check in time. Git puts its own directory first on a hook's
    // PATH, so the hook is run here as Git runs it, with the line Git would write.
    let head = next("While Git hangs");
    let line = format!(
        "refs/heads/main {head} refs/heads/main {}\n",
        remote_ref(&sb, &bare, "refs/heads/main").unwrap()
    );
    let hook_cmd = |path: String| {
        let mut cmd = sb.raw();
        cmd.current_dir(&repo)
            .env("PATH", path)
            .arg("--config")
            .arg(sb.config())
            .args(["hook", "pre-push", "origin", bare.to_str().unwrap()]);
        cmd
    };
    let began = Instant::now();
    let out = piped(
        hook_cmd(path_with(&sb, &slow_git(&sb, "--ignore-missing"))),
        &line,
    );
    assert_eq!(out.status.code(), Some(0), "a slow git");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        stderr.contains("the record check did not run, so the push passes")
            && stderr.contains("did not answer in time"),
        "{stderr}"
    );
    assert!(
        began.elapsed() < Duration::from_secs(20),
        "bounded: {:?}",
        began.elapsed()
    );
    // Git cannot run at all.
    let empty = sb.root().join("empty-bin");
    fs::create_dir_all(&empty).unwrap();
    let out = piped(hook_cmd(empty.display().to_string()), &line);
    assert_eq!(out.status.code(), Some(0), "no git");
    assert!(String::from_utf8_lossy(&out.stderr).contains("did not run"));
    // The same call with Git at hand refuses: the line does name an unacknowledged commit.
    let out = piped(
        hook_cmd(sb.env.vars()["PATH"].to_string_lossy().into_owned()),
        &line,
    );
    assert_eq!(out.status.code(), Some(1));
    // A word that is no object id never reaches `git rev-list --stdin` as an option.
    for bad in [
        format!("refs/heads/main --all refs/heads/main {head}\n"),
        format!("refs/heads/main {head} refs/heads/main --not\n"),
        format!(
            "refs/heads/main {} refs/heads/main {head}\n",
            head.to_uppercase()
        ),
    ] {
        let out = piped(
            hook_cmd(sb.env.vars()["PATH"].to_string_lossy().into_owned()),
            &bad,
        );
        assert_eq!(out.status.code(), Some(0), "{bad}");
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            stderr.contains("did not run") && stderr.contains("instead of an object id"),
            "{stderr}"
        );
    }

    // The index is locked.
    let search = rusqlite::Connection::open(sb.state().join("search.sqlite")).unwrap();
    search
        .execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE;")
        .unwrap();
    let head = next("While the index is locked");
    warned_and_passed(
        &push(&sb, &repo, &["-q", "origin", "main"]),
        &head,
        "a lock",
    );
    search.execute_batch("COMMIT;").unwrap();
    drop(search);

    // The configuration the hook names is gone.
    let config = fs::read_to_string(sb.config()).unwrap();
    fs::remove_file(sb.config()).unwrap();
    let head = next("Without a configuration");
    warned_and_passed(
        &push(&sb, &repo, &["-q", "origin", "main"]),
        &head,
        "no configuration",
    );
    fs::write(sb.config(), config).unwrap();

    // The hook's command line is broken.
    let hook = repo.join(".git/hooks/pre-push");
    let script = fs::read_to_string(&hook).unwrap();
    fs::write(
        &hook,
        script.replace("hook pre-push", "--nope hook pre-push"),
    )
    .unwrap();
    let head = next("With a broken command line");
    let out = push(&sb, &repo, &["-q", "origin", "main"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("the record check did not run"));
    assert_eq!(remote_ref(&sb, &bare, "refs/heads/main"), Some(head));

    // The binary the hook names is gone. The hook runs that binary or nothing: it never
    // looks one up by name, so it warns and the push passes.
    assert!(!script.contains("command -v"), "{script}");
    fs::write(
        &hook,
        script.replace(support::BIN, "/nonexistent/second-brain"),
    )
    .unwrap();
    let head = next("Without the binary");
    let out = push(&sb, &repo, &["-q", "origin", "main"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("/nonexistent/second-brain is gone, so the record check did not run"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(remote_ref(&sb, &bare, "refs/heads/main"), Some(head));
    // `hook install` rewrites its own outdated script.
    let updated = ok(&sb.run_in(&repo, &["hook", "install"]));
    assert_eq!(updated["status"], "updated", "{updated}");
    assert_eq!(fs::read_to_string(&hook).unwrap(), script);
    assert_eq!(install(&sb, &repo)["status"], "already_installed");

    // The check ends in a way that is no refusal: it exits with another status, or it is
    // killed. Only its own refusal, status 1, stops a push.
    let stand_in = sb.root().join("stand-in");
    let stands_in = |body: &str| {
        fs::write(&stand_in, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&stand_in, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            &hook,
            script.replace(support::BIN, stand_in.to_str().unwrap()),
        )
        .unwrap();
    };
    for (body, status) in [("exit 3", "3"), ("kill -9 $$", "137"), ("exit 127", "127")] {
        stands_in(body);
        let head = next(&format!("While the check ends with {status}"));
        let out = push(&sb, &repo, &["-q", "origin", "main"]);
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{body}: {stderr}");
        assert!(
            stderr.contains(&format!(
                "second-brain: the record check ended with status {status}, so the push passes"
            )),
            "{body}: {stderr}"
        );
        assert_eq!(
            remote_ref(&sb, &bare, "refs/heads/main"),
            Some(head),
            "{body}"
        );
    }
    stands_in("exit 1");
    next("While the check refuses");
    assert!(
        !push(&sb, &repo, &["-q", "origin", "main"]).status.success(),
        "status 1 is the refusal"
    );
    stands_in("exit 0");
    let out = push(&sb, &repo, &["-q", "origin", "main"]);
    assert!(out.status.success() && out.stderr.is_empty());
    fs::write(&hook, &script).unwrap();

    // Standard input that never ends: the hook does not wait for it.
    next("While standard input stays open");
    let mut cmd = sb.raw();
    cmd.current_dir(&repo)
        .arg("--config")
        .arg(sb.config())
        .args(["hook", "pre-push", "origin", bare.to_str().unwrap()]);
    let began = Instant::now();
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let held = child.stdin.take().unwrap();
    let out = child.wait_with_output().unwrap();
    drop(held);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("the pushed refs were not read from standard input in time"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        began.elapsed() < Duration::from_secs(20),
        "{:?}",
        began.elapsed()
    );

    // After all of that the gate refuses again.
    next("Checked again");
    assert!(!push(&sb, &repo, &["-q", "origin", "main"]).status.success());
}

#[test]
fn git_runs_without_injected_configuration_or_vault_hooks() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    // Configuration injected through the environment would move the hooks elsewhere.
    let elsewhere = sb.root().join("injected-hooks");
    let mut cmd = sb.cmd();
    cmd.current_dir(&repo)
        .args(["hook", "install"])
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "core.hooksPath")
        .env("GIT_CONFIG_VALUE_0", &elsewhere)
        .env(
            "GIT_CONFIG_PARAMETERS",
            format!("'core.hookspath={}'", elsewhere.display()),
        );
    let out = ok(&cmd.output().unwrap());
    assert_eq!(
        out["hook"],
        repo.join(".git/hooks/pre-push").to_str().unwrap()
    );
    assert!(!elsewhere.exists());

    // A hook in the Vault's repository never runs on a Core commit.
    let marker = sb.root().join("vault-hook-ran");
    let hooks = sb.vault().join(".git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    for name in ["reference-transaction", "post-commit"] {
        let hook = hooks.join(name);
        fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    record(&sb, &repo, "hookless");
    assert!(sb.vault().join("Projects/work/hookless.md").is_file());
    assert!(!marker.exists(), "a Vault hook ran");
}

#[test]
fn install_rewrites_only_a_script_it_wrote() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    install(&sb, &repo);
    let hook = repo.join(".git/hooks/pre-push");
    let script = fs::read_to_string(&hook).unwrap();
    assert_eq!(script.lines().nth(1), Some("# second-brain record check"));

    // Its own script changed by hand: left alone, and it still runs this binary's gate.
    let edited = format!("{script}echo pushed >&2\n");
    fs::write(&hook, &edited).unwrap();
    let out = install(&sb, &repo);
    assert_eq!(out["status"], "already_installed", "{out}");
    assert!(
        out.get("detail").is_none() && out.get("line").is_none(),
        "{out}"
    );
    assert_eq!(fs::read_to_string(&hook).unwrap(), edited);

    // Changed by hand and naming another binary: left alone, with the line for this one.
    let elsewhere = edited.replace(support::BIN, "/opt/elsewhere/second-brain");
    fs::write(&hook, &elsewhere).unwrap();
    let out = install(&sb, &repo);
    assert_eq!(out["status"], "already_installed", "{out}");
    assert!(
        out["detail"].as_str().unwrap().contains("another binary"),
        "{out}"
    );
    assert!(
        out["line"]
            .as_str()
            .unwrap()
            .starts_with(&format!("'{}' ", support::BIN)),
        "{out}"
    );
    assert_eq!(fs::read_to_string(&hook).unwrap(), elsewhere);

    // Unchanged but for the binary it names: its own, rewritten for this one.
    fs::write(
        &hook,
        script.replace(support::BIN, "/opt/elsewhere/second-brain"),
    )
    .unwrap();
    let out = install(&sb, &repo);
    assert_eq!(out["status"], "updated", "{out}");
    assert_eq!(fs::read_to_string(&hook).unwrap(), script);
}

#[test]
fn install_never_overwrites_a_hook_and_honours_the_hooks_path() {
    let sb = Sandbox::new();
    let repo = project(&sb);
    let bare = remote(&sb, &repo);

    // An existing hook stays as it is; the answer holds the line to add.
    let hook = repo.join(".git/hooks/pre-push");
    let theirs = "#!/bin/sh\necho their own hook >&2\n";
    fs::write(&hook, theirs).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let out = refused(&sb.run_in(&repo, &["hook", "install"]));
    assert_eq!(out["code"], "hook_exists", "{out}");
    assert_eq!(fs::read_to_string(&hook).unwrap(), theirs, "left as it was");
    let line = out["line"].as_str().unwrap().to_owned();
    assert!(
        line.starts_with(&format!("'{}' '--config' '", support::BIN)),
        "{line}"
    );
    assert!(
        line.ends_with("hook pre-push \"$@\" || [ $? -ne 1 ] || exit 1"),
        "{line}"
    );
    assert!(
        out["next_step"]
            .as_str()
            .unwrap()
            .contains("standard input")
    );

    // The line, added by hand, makes it the gate, and installing again finds it there.
    fs::write(
        &hook,
        format!("#!/bin/sh\n{line}\necho their own hook >&2\n"),
    )
    .unwrap();
    let again = ok(&sb.run_in(&repo, &["hook", "install"]));
    assert_eq!(again["status"], "already_installed");
    commit(&sb, &repo, "a.rs", "Add a");
    let out = push(&sb, &repo, &["-q", "origin", "main"]);
    assert!(!out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("their own hook"));
    ok(&sb.run_in(
        &repo,
        &["record", "skip", "--reason", "A stub that needs no record"],
    ));
    let out = push(&sb, &repo, &["-q", "origin", "main"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("their own hook"));
    assert!(remote_ref(&sb, &bare, "refs/heads/main").is_some());
    // The line stops their hook only on the check's own refusal: a check that ends any
    // other way, or a binary that is gone, lets it go on.
    let stand_in = sb.root().join("stand-in");
    fs::write(&stand_in, "#!/bin/sh\nexit 3\n").unwrap();
    fs::set_permissions(&stand_in, fs::Permissions::from_mode(0o755)).unwrap();
    let programs = [stand_in.to_str().unwrap(), "/nonexistent/second-brain"];
    for (n, program) in programs.into_iter().enumerate() {
        fs::write(
            &hook,
            format!(
                "#!/bin/sh\n{}\necho their own hook >&2\n",
                line.replace(support::BIN, program)
            ),
        )
        .unwrap();
        commit(&sb, &repo, &format!("more{n}.rs"), "More work");
        let out = push(&sb, &repo, &["-q", "origin", "main"]);
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{program}: {stderr}");
        assert!(stderr.contains("their own hook"), "{program}: {stderr}");
    }

    // `core.hooksPath`, relative: the hook goes where Git looks, and the answer says that the
    // place lies in the work tree.
    fs::remove_file(&hook).unwrap();
    sb.git(&repo, &["config", "core.hooksPath", ".githooks"]);
    let out = ok(&sb.run_in(&repo, &["hook", "install"]));
    assert_eq!(out["status"], "installed");
    assert_eq!(
        out["hook"],
        repo.join(".githooks/pre-push").to_str().unwrap()
    );
    assert!(out["note"].as_str().unwrap().contains("work tree"), "{out}");
    assert!(
        !hook.exists(),
        "nothing was written where Git does not look"
    );
    commit(&sb, &repo, "b.rs", "Add b");
    assert!(!push(&sb, &repo, &["-q", "origin", "main"]).status.success());

    // `core.hooksPath`, absolute, named from elsewhere with `--repo`.
    let shared = sb.root().join("shared hooks");
    sb.git(
        &repo,
        &["config", "core.hooksPath", shared.to_str().unwrap()],
    );
    let out = ok(&sb.run(&["hook", "install", "--repo", repo.to_str().unwrap()]));
    assert_eq!(out["status"], "installed");
    assert_eq!(out["hook"], shared.join("pre-push").to_str().unwrap());
    assert!(out.get("note").is_none());
    assert!(!push(&sb, &repo, &["-q", "origin", "main"]).status.success());
}
