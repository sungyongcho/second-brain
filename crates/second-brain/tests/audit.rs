//! Semantic drift audits, scheduled fixes, manual review and the audit subprocess guardrails.

mod support;

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;

use sb_core::audit::{self, AuditRunRequest, AuditStatus};
use sb_core::config::{Config, Environment};
use sb_core::proposals;
use sb_core::turn::{Core, CoreOptions, Outcome};
use serde_json::{Value, json};
use support::{Sandbox, ok, refused, revision_of};

fn request(id: &str, path: &str, revision: Value, text: &str) -> Value {
    json!({
        "request_id": id,
        "reason": "Audit integration test change",
        "changes": [{"kind": "put", "path": path, "revision": revision, "text": text}]
    })
}

fn note_text(title: &str, detail: &str) -> String {
    format!(
        "# {title}\n\nA short lead for {title}.\n\n[[System/System]]\n\n## Details\n\n{detail}\n"
    )
}

fn load_config(sb: &Sandbox) -> Config {
    Config::load(&sb.config(), &Environment::from_process()).unwrap()
}

fn core(sb: &Sandbox) -> Core {
    Core::open(CoreOptions::from_config(&load_config(sb)).unwrap()).unwrap()
}

fn stderr_json(out: &std::process::Output) -> Value {
    serde_json::from_slice(&out.stderr).unwrap_or_else(|e| {
        panic!(
            "stderr is not JSON ({e}): {}\nstdout: {}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

#[test]
fn manual_review_proposals_approve_cleanly_and_still_catch_drift() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));

    let path = "Notes/manual-review-target.md";
    let req = request(
        "manual-review-create",
        path,
        Value::Null,
        &note_text("Manual Review Target", "The first verified fact."),
    );
    let proposed = ok(&sb.run_stdin(&["propose", "--manual-review", "-"], &req.to_string()));
    assert_eq!(proposed["status"], "proposed");
    let shown = ok(&sb.run(&["proposals", "show", "manual-review-create"]));
    assert_eq!(shown["manifest"]["manual_review"], true);
    assert_eq!(
        shown["manifest"]["approvals"][path],
        json!(["manual_review"])
    );

    let outcome = proposals::approve_proposal(
        &core(&sb),
        "manual-review-create",
        sb_core::turn::ApprovedVia::Tty,
    )
    .unwrap();
    assert!(matches!(outcome, Outcome::Committed(_)), "{outcome:?}");
    assert!(sb.vault().join(path).is_file());

    let first = revision_of(&sb.vault().join(path));
    let req = request(
        "manual-review-stale",
        path,
        json!(first),
        &note_text("Manual Review Target", "The second verified fact."),
    );
    ok(&sb.run_stdin(&["propose", "--manual-review", "-"], &req.to_string()));
    let current = revision_of(&sb.vault().join(path));
    let drift = request(
        "manual-review-drift-write",
        path,
        json!(current),
        &note_text("Manual Review Target", "A concurrent verified fact."),
    );
    let committed = ok(&sb.run_stdin(&["write", "-"], &drift.to_string()));
    assert_eq!(committed["status"], "committed");
    let outcome = proposals::approve_proposal(
        &core(&sb),
        "manual-review-stale",
        sb_core::turn::ApprovedVia::Tty,
    )
    .unwrap();
    let Outcome::Refused(refusal) = outcome else {
        panic!("the stale approval committed: {outcome:?}")
    };
    assert_eq!(refusal.code.as_str(), "stale");
}

#[test]
fn audit_environment_gates_writes_and_blocks_human_actions() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let path = "Notes/audit-environment.md";
    let req = request(
        "audit-env-write",
        path,
        Value::Null,
        &note_text("Audit Environment", "A routine note."),
    );

    let mut audit_cmd = sb.cmd();
    audit_cmd.env("SECOND_BRAIN_AUDIT", "1");
    let write = audit_cmd
        .args(["write", &req.to_string()])
        .output()
        .unwrap();
    let refusal = refused(&write);
    assert_eq!(refusal["code"], "approval_required");

    let mut child = sb
        .cmd()
        .env("SECOND_BRAIN_AUDIT", "1")
        .args(["propose", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(req.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(ok(&out)["status"], "proposed");
    let shown = ok(&sb.run(&["proposals", "show", "audit-env-write"]));
    assert_eq!(shown["manifest"]["manual_review"], true);

    for args in [
        vec!["approve", "audit-env-write"],
        vec!["reject", "audit-env-write", "--reason", "not now"],
    ] {
        let out = sb
            .cmd()
            .env("SECOND_BRAIN_AUDIT", "1")
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(refused(&out)["code"], "human_presence_required");
    }
    #[cfg(feature = "ui")]
    {
        let out = sb
            .cmd()
            .env("SECOND_BRAIN_AUDIT", "1")
            .args(["ui", "--until-empty"])
            .output()
            .unwrap();
        assert_eq!(support::stdout(&out)["code"], "human_presence_required");
        assert_eq!(out.status.code(), Some(1));
    }
}

fn mcp_roundtrip(sb: &Sandbox, lines: &[String]) -> Vec<Value> {
    mcp_roundtrip_args(sb, &[], lines)
}

fn mcp_roundtrip_args(sb: &Sandbox, args: &[&str], lines: &[String]) -> Vec<Value> {
    let mut child = sb
        .cmd()
        .arg("mcp")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        for line in lines {
            writeln!(stdin, "{line}").unwrap();
        }
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect()
}

fn rpc(id: u64, method: &str, params: Value) -> String {
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string()
}

fn call(id: u64, tool: &str, arguments: Value) -> String {
    rpc(
        id,
        "tools/call",
        json!({"name": tool, "arguments": arguments}),
    )
}

fn payload(response: &Value) -> (Value, bool) {
    let result = &response["result"];
    (
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap(),
        result["isError"].as_bool().unwrap(),
    )
}

#[test]
fn mcp_propose_accepts_manual_review_but_write_schema_rejects_it() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let req = request(
        "mcp-manual-review",
        "Notes/mcp-manual-review.md",
        Value::Null,
        &note_text("MCP Manual Review", "A routine note."),
    );
    let responses = mcp_roundtrip(
        &sb,
        &[
            rpc(
                1,
                "initialize",
                json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}),
            ),
            rpc(2, "tools/list", json!({})),
            call(3, "propose", {
                let mut value = req.clone();
                value["manual_review"] = json!(true);
                value
            }),
            call(4, "write", {
                let mut value = request(
                    "mcp-write-manual-review",
                    "Notes/mcp-write.md",
                    Value::Null,
                    &note_text("MCP Write", "A routine note."),
                );
                value["manual_review"] = json!(true);
                value
            }),
        ],
    );
    let tools = responses[1]["result"]["tools"].as_array().unwrap();
    let propose = tools.iter().find(|t| t["name"] == "propose").unwrap();
    let write = tools.iter().find(|t| t["name"] == "write").unwrap();
    assert!(propose["inputSchema"]["properties"]["manual_review"].is_object());
    assert!(!write["inputSchema"]["properties"]["manual_review"].is_object());
    let (proposed, err) = payload(&responses[2]);
    assert!(!err, "{proposed}");
    assert_eq!(proposed["status"], "proposed");
    let (write, err) = payload(&responses[3]);
    assert!(err, "{write}");
    assert_eq!(write["code"], "invalid_request");
}

fn shell_quote(path: &std::path::Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

fn write_proposing_stub(sb: &Sandbox) -> std::path::PathBuf {
    let stub = sb.root().join("audit-stub.sh");
    let counter = sb.root().join("stub-count");
    let prompt = sb.root().join("stub-prompt.txt");
    let out_log = sb.root().join("stub-propose-out.json");
    let err_log = sb.root().join("stub-propose-err.txt");
    let script = format!(
        r##"#!/bin/sh
set -u
count=0
if [ -f {counter} ]; then count=$(cat {counter}); fi
count=$((count + 1))
echo "$count" > {counter}
cat > {prompt}
if [ "${{SECOND_BRAIN_AUDIT:-}}" != "1" ]; then
  echo "SECOND_BRAIN_AUDIT is missing" >&2
  exit 41
fi
if ! grep -q "semantic drift audit" {prompt}; then
  echo "the audit prompt was not piped to stdin" >&2
  exit 42
fi
request=$(printf '%s' "{{\"request_id\":\"audit-stub-$count\",\"reason\":\"Fix drift found by the audit stub\",\"changes\":[{{\"kind\":\"put\",\"path\":\"Notes/audit-stub-$count.md\",\"revision\":null,\"text\":\"# Audit Stub $count\\n\\nA short lead for Audit Stub $count.\\n\\n[[System/System]]\\n\\n## Details\\n\\nVerified by the audit stub.\\n\"}}]}}")
printf '%s' "$request" | {bin} --config {config} --json --session audit-stub propose --manual-review - > {out_log} 2> {err_log}
code=$?
if [ "$code" -ne 0 ]; then
  cat {err_log} >&2
  exit "$code"
fi
printf 'SECOND_BRAIN_AUDIT_RESULT: {{"outcome":"proposed","proposals":["audit-stub-%s"],"summary":"Submitted the audit proposal."}}\n' "$count"
exit 0
"##,
        counter = shell_quote(&counter),
        prompt = shell_quote(&prompt),
        bin = shell_quote(&sb.bin),
        config = shell_quote(&sb.config()),
        out_log = shell_quote(&out_log),
        err_log = shell_quote(&err_log),
    );
    fs::write(&stub, script).unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    stub
}

fn configure_stub(sb: &Sandbox, stub: &std::path::Path) {
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(sb.config())
        .unwrap();
    writeln!(
        config,
        "\n[audit]\nprovider = \"custom\"\ncommand = [{}]\n",
        serde_json::to_string(&stub.display().to_string()).unwrap()
    )
    .unwrap();
}

fn stub_count(sb: &Sandbox) -> usize {
    fs::read_to_string(sb.root().join("stub-count"))
        .unwrap_or_else(|_| "0".to_owned())
        .trim()
        .parse()
        .unwrap()
}

fn audit_sandbox() -> Sandbox {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let stub = write_proposing_stub(&sb);
    configure_stub(&sb, &stub);
    sb
}

#[test]
fn audit_custom_stub_proposes_skips_forces_and_reports_incremental_changes() {
    let sb = audit_sandbox();

    let first = ok(&sb.run(&["audit"]));
    assert_eq!(first["status"], "proposed");
    assert_eq!(first["run"]["status"], "proposed");
    assert_eq!(stub_count(&sb), 1);
    let created = first["run"]["proposals_created"].as_array().unwrap();
    assert_eq!(created.len(), 1);
    assert!(created[0].as_str().unwrap().starts_with("audit-stub-"));
    let state: Value =
        serde_json::from_slice(&fs::read(sb.state().join("audit/state.json")).unwrap()).unwrap();
    assert_eq!(state["last_run_id"], first["run"]["id"]);
    assert_eq!(state["last_fingerprint"], first["run"]["fingerprint"]);

    let second = ok(&sb.run(&["audit", "run"]));
    assert_eq!(second["status"], "skipped_unchanged");
    assert_eq!(stub_count(&sb), 1, "the unchanged run invoked the stub");

    let dry = ok(&sb.run(&["audit", "--dry-run"]));
    assert_eq!(dry["status"], "dry_run");
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["would_skip"], true);
    assert!(
        dry.get("command").is_none(),
        "dry-run output must not expose the command"
    );
    assert!(
        dry["prompt"]
            .as_str()
            .unwrap()
            .contains("semantic drift audit")
    );
    assert_eq!(stub_count(&sb), 1, "the dry run invoked the stub");

    let forced = ok(&sb.run(&["audit", "run", "--force"]));
    assert_eq!(forced["status"], "proposed");
    assert_eq!(stub_count(&sb), 2);

    let changed_path = "Notes/audit-input.md";
    let change = request(
        "audit-input-write",
        changed_path,
        Value::Null,
        &note_text("Audit Input", "A verified vault change."),
    );
    assert_eq!(
        ok(&sb.run_stdin(&["write", "-"], &change.to_string()))["status"],
        "committed"
    );
    let third = ok(&sb.run(&["audit"]));
    assert_eq!(third["status"], "proposed");
    assert_eq!(stub_count(&sb), 3);
    let prompt = fs::read_to_string(sb.root().join("stub-prompt.txt")).unwrap();
    assert!(prompt.contains(changed_path), "{prompt}");
}

#[test]
fn audit_lock_is_busy_and_timeout_fails_without_advancing_the_watermark() {
    let sb = audit_sandbox();
    let first = ok(&sb.run(&["audit"]));
    assert_eq!(first["status"], "proposed");

    let lock = audit::try_lock(&sb.state()).unwrap().unwrap();
    let busy = sb.run(&["audit", "run", "--force"]);
    assert_eq!(busy.status.code(), Some(1));
    assert_eq!(stderr_json(&busy)["code"], "busy");
    assert_eq!(stub_count(&sb), 1);
    drop(lock);

    let sleeper = sb.root().join("sleeping-audit-stub.sh");
    fs::write(&sleeper, "#!/bin/sh\ncat >/dev/null\nsleep 30\n").unwrap();
    fs::set_permissions(&sleeper, fs::Permissions::from_mode(0o755)).unwrap();
    let config_text = fs::read_to_string(sb.config()).unwrap().replace(
        &serde_json::to_string(&sb.root().join("audit-stub.sh").display().to_string()).unwrap(),
        &serde_json::to_string(&sleeper.display().to_string()).unwrap(),
    );
    fs::write(sb.config(), config_text).unwrap();

    let config = load_config(&sb);
    let mut request = AuditRunRequest::new("cli");
    request.forced = true;
    request.timeout_secs = Some(1);
    request.config_path = Some(sb.config());
    let outcome = audit::run(&config, &request).unwrap();
    assert_eq!(outcome.run.status, AuditStatus::Failed);
    assert!(
        outcome
            .run
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("timed out"),
        "{:?}",
        outcome.run.error
    );
    let watermark = audit::load_watermark(&sb.state()).unwrap();
    assert_eq!(
        watermark.last_run_id.as_deref(),
        Some(first["run"]["id"].as_str().unwrap())
    );
}

#[test]
fn audit_configure_validates_and_writes_private_settings() {
    let sb = audit_sandbox();
    let providers = ok(&sb.run(&["audit", "providers"]));
    assert!(
        providers["providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == "custom")
    );
    let status = ok(&sb.run(&["audit", "status", "--limit", "5"]));
    assert_eq!(status["running"], false);
    assert!(status["runs"].is_array());
    for args in [
        vec!["audit", "configure", "--provider", "bad"],
        vec!["audit", "configure", "--model", "-bad"],
        vec!["audit", "configure", "--effort", "extreme"],
        vec!["audit", "configure", "--scope", "everything"],
    ] {
        let out = sb.run(&args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert_eq!(stderr_json(&out)["code"], "invalid_request", "{args:?}");
    }

    let out = ok(&sb.run(&[
        "audit",
        "configure",
        "--provider",
        "custom",
        "--model",
        "model-1",
        "--effort",
        "high",
        "--scope",
        "full",
    ]));
    assert_eq!(out["status"], "configured");
    let settings = sb.state().join("audit/settings.json");
    assert_eq!(
        fs::metadata(&settings).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let saved: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    assert_eq!(saved["provider"], "custom");
    assert_eq!(saved["model"], "model-1");
    assert_eq!(saved["effort"], "high");
    assert_eq!(saved["scope"], "full");

    let config = load_config(&sb);
    for settings in [
        audit::AuditSettings {
            provider: Some("bad".to_owned()),
            ..Default::default()
        },
        audit::AuditSettings {
            model: Some("-bad".to_owned()),
            ..Default::default()
        },
        audit::AuditSettings {
            effort: Some("extreme".to_owned()),
            ..Default::default()
        },
        audit::AuditSettings {
            scope: Some("everything".to_owned()),
            ..Default::default()
        },
    ] {
        assert!(audit::save_settings(&sb.state(), &config, &settings).is_err());
    }

    let bare = Sandbox::new();
    bare.init();
    let bare_config = load_config(&bare);
    let custom = audit::AuditSettings {
        provider: Some("custom".to_owned()),
        ..Default::default()
    };
    assert!(audit::save_settings(&bare.state(), &bare_config, &custom).is_err());
}

#[test]
fn audit_mcp_profile_exposes_exact_tools_and_forces_attribution() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let req = request(
        "mcp-audit-profile-proposal",
        "Notes/mcp-audit-profile.md",
        Value::Null,
        &note_text("MCP Audit Profile", "A note proposed by the audit profile."),
    );
    let responses = mcp_roundtrip_args(
        &sb,
        &["--profile", "audit", "--audit-run-id", "test-audit-run"],
        &[
            rpc(
                1,
                "initialize",
                json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}),
            ),
            rpc(2, "tools/list", json!({})),
            call(3, "propose", req),
        ],
    );
    let instructions = responses[0]["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("never write") && instructions.contains("staged ids"));
    let tools = responses[1]["result"]["tools"].as_array().unwrap();
    let mut names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        vec![
            "context",
            "evidence",
            "health",
            "history",
            "list_documents",
            "propose",
            "pull_note",
            "rules",
            "search_vault"
        ]
    );
    assert!(!names.contains(&"write"));
    assert!(!names.contains(&"withdraw"));
    let (proposed, err) = payload(&responses[2]);
    assert!(!err, "{proposed}");
    assert_eq!(proposed["status"], "proposed");
    let shown = ok(&sb.run(&["proposals", "show", "mcp-audit-profile-proposal"]));
    assert_eq!(shown["manifest"]["manual_review"], true);
    assert_eq!(shown["manifest"]["audit_run_id"], "test-audit-run");
}

#[test]
fn record_skip_is_refused_in_audit_mode() {
    let sb = Sandbox::new();
    sb.init();
    let out = sb
        .cmd()
        .env("SECOND_BRAIN_AUDIT", "1")
        .args(["record", "skip", "--reason", "test"])
        .output()
        .unwrap();
    let refusal = refused(&out);
    assert_eq!(refusal["code"], "approval_required");
    assert_eq!(refusal["detail"], "record skip is disabled during an audit");
}

fn write_shell_stub(sb: &Sandbox, name: &str, body: &str) -> std::path::PathBuf {
    let stub = sb.root().join(name);
    fs::write(&stub, format!("#!/bin/sh\nset -u\n{body}\n")).unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    stub
}

const NOOP_NOTIFICATION: &str = "[governance]\non_proposal = [\"true\"]";

fn configure_audit_command(sb: &Sandbox, stub: &std::path::Path, extra: &str) {
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(sb.config())
        .unwrap();
    writeln!(
        config,
        "\n[audit]\nprovider = \"custom\"\ncommand = [{}]\n{}",
        serde_json::to_string(&stub.display().to_string()).unwrap(),
        extra
    )
    .unwrap();
}

fn timer_sandbox() -> Sandbox {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    sb
}

fn routine_fix() -> Value {
    request(
        "routine-fix",
        "Notes/routine.md",
        Value::Null,
        &note_text("Routine", "Verified by the scheduled inspection."),
    )
}

// Run the real scheduled submission and finalization paths. The child may correct
// a refused candidate; its terminal report names only the accepted requests.
fn maintenance_run(sb: &Sandbox, cases: &[(&Value, &str)]) -> Value {
    let mut body = format!("cat > {}\n", shell_quote(&sb.root().join("prompt")));
    let mut staged = Vec::new();
    for (i, (req, expected)) in cases.iter().enumerate() {
        if *expected == "staged" {
            staged.push(&req["request_id"]);
        }
        body.push_str(&format!(
            "printf '%s' {} | {} --json propose - > {}\n",
            shell_quote_str(&req.to_string()),
            shell_quote(&sb.bin),
            shell_quote(&sb.root().join(format!("receipt-{i}"))),
        ));
    }
    let terminal = json!({
        "outcome": if staged.is_empty() { "clean" } else { "staged" },
        "summary": "Inspected the sources.", "staged": staged,
    });
    body.push_str(&format!(
        "printf '%s\\n' 'SECOND_BRAIN_AUDIT_RESULT: {terminal}'"
    ));
    let stub = write_shell_stub(sb, "maintenance.sh", &body);
    if !fs::read_to_string(sb.config()).unwrap().contains("[audit]") {
        configure_audit_command(sb, &stub, "");
    }
    let out = sb.run(&["audit", "--trigger", "timer"]);
    for (i, (_, expected)) in cases.iter().enumerate() {
        let receipt: Value =
            serde_json::from_slice(&fs::read(sb.root().join(format!("receipt-{i}"))).unwrap())
                .unwrap();
        assert_eq!(receipt["status"], *expected, "case {i}: {receipt}");
    }
    ok(&out)
}

fn fresh_edit(sb: &Sandbox, id: &str, path: &str, text: &str) -> Value {
    request(id, path, json!(revision_of(&sb.vault().join(path))), text)
}

fn seed_notes(sb: &Sandbox, notes: &[(&str, &str)]) {
    for (path, text) in notes {
        let file = sb.vault().join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }
    sb.commit_vault("Seed maintenance sources");
    ok(&sb.run(&["index"]));
}

#[test]
fn timer_keeps_one_copy_links_to_it_preserves_instructions_and_skips_its_own_commit() {
    let sb = timer_sandbox();
    let owner = "Notes/lesson.md";
    let copy = "Notes/drills/exercise.md";
    let repeated = "Compare the recorded sample with the full transcript before answering.";
    let original = note_text("Lesson", repeated);
    let exercise = note_text(
        "Exercise",
        &format!("{repeated}\n\nRepeat step four twice."),
    );
    seed_notes(&sb, &[(owner, &original), (copy, &exercise)]);
    let initial = ok(&sb.run(&["health"]));
    assert_eq!(initial["errors"][0]["kind"], "shared_paragraph");
    let without_link = fresh_edit(
        &sb,
        "paraphrase",
        copy,
        &exercise.replace(repeated, "Compare both."),
    );
    let lost = fresh_edit(
        &sb,
        "lost",
        copy,
        &note_text("Exercise", "[[Notes/lesson]]"),
    );
    let rewritten = fresh_edit(
        &sb,
        "rewrite-with-link",
        copy,
        &exercise.replace(
            repeated,
            "[[Notes/lesson]]\n\nCompare only the first sample.",
        ),
    );
    let another = request(
        "multiply",
        "Notes/another.md",
        Value::Null,
        &note_text("Another", repeated),
    );
    let fixed = exercise.replace(repeated, "See [[Notes/lesson#Details]].");
    let repair = fresh_edit(&sb, "deduplicate", copy, &fixed);
    let run = maintenance_run(
        &sb,
        &[
            (&without_link, "refused"),
            (&lost, "refused"),
            (&another, "refused"),
            (&rewritten, "refused"),
            (&repair, "staged"),
        ],
    );
    assert_eq!(run["status"], "applied");
    assert_eq!(run["maintenance"]["before"]["shared_paragraphs"], 1);
    assert_eq!(run["maintenance"]["after"]["shared_paragraphs"], 0);
    assert_eq!(run["maintenance"]["after"]["errors"], 0);
    assert_eq!(sb.read(owner), original);
    assert_eq!(sb.read(copy), fixed);
    assert!(!sb.vault().join("Notes/another.md").exists());
    let history = ok(&sb.run(&["audit", "status"]));
    assert_eq!(history["runs"][0]["maintenance"], run["maintenance"]);
    let head = sb.git(&sb.vault(), &["rev-parse", "HEAD"]);
    let next = ok(&sb.run(&["audit", "--trigger", "timer"]));
    assert_eq!(next["status"], "skipped_unchanged");
    assert_eq!(sb.git(&sb.vault(), &["rev-parse", "HEAD"]), head);
    assert!(
        proposals::list_proposals(&core(&sb), false)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_grouping_candidate_is_no_work_for_the_timer() {
    let sb = timer_sandbox();
    let paragraph = "The field guide and workbook use the same procedure for the last exercise.";
    let path = "Notes/workbook.md";
    let workbook = note_text("Workbook", paragraph);
    seed_notes(
        &sb,
        &[
            (path, &workbook),
            ("Notes/guide.md", &note_text("Guide", paragraph)),
        ],
    );
    let change = fresh_edit(
        &sb,
        "link",
        path,
        &workbook.replace(paragraph, "[[Notes/guide]]"),
    );
    let first = maintenance_run(&sb, &[(&change, "staged")]);
    assert_eq!(first["maintenance"]["after"]["errors"], 0);
    let status = ok(&sb.run(&["audit", "status"]));
    assert_eq!(status["runs"][0]["group_candidates"], 0);
    let next = ok(&sb.run(&["audit", "--trigger", "timer", "--dry-run"]));
    assert_eq!(next["would_skip"], true);
    // The report on request still names it.
    let grouped = ok(&sb.run(&["organize"]));
    assert_eq!(
        grouped["group_suggestions"][0]["kind"],
        "consolidate_fragments"
    );
}

#[test]
fn a_verified_repair_does_not_replay_for_an_unrelated_standing_error() {
    let sb = timer_sandbox();
    let path = "Notes/workbook.md";
    let repeated = "Read the complete lesson before attempting the independent exercises.";
    let workbook = note_text("Workbook", repeated);
    let untouched = note_text("Unresolved", "[[Notes/missing]]");
    seed_notes(
        &sb,
        &[
            (path, &workbook),
            ("Notes/source/lesson.md", &note_text("Lesson", repeated)),
            ("Notes/unresolved.md", &untouched),
        ],
    );
    let fix = fresh_edit(
        &sb,
        "reference",
        path,
        &workbook.replace(repeated, "[[Notes/source/lesson]]"),
    );
    let first = maintenance_run(&sb, &[(&fix, "staged")]);
    assert_eq!(first["maintenance"]["before"]["errors"], 2);
    assert_eq!(first["maintenance"]["after"]["errors"], 1);
    assert_eq!(first["maintenance"]["after"]["shared_paragraphs"], 0);
    assert_eq!(first["maintenance"]["after"]["unresolved_links"], 1);
    assert_eq!(
        ok(&sb.run(&["audit", "--trigger", "timer"]))["status"],
        "skipped_unchanged"
    );
    assert_eq!(sb.read("Notes/unresolved.md"), untouched);
}

#[test]
fn timer_closes_only_a_cited_period_and_keeps_unanswered_questions_open() {
    let sb = timer_sandbox();
    let path = "Notes/contract.md";
    let first = json!({"key":"meter.rate","value":"42","source":"Agreement p. 1","valid_from":"2023-01-01"});
    let second = json!({"key":"meter.rate","value":"45","source":"Amendment p. 9","valid_from":"2024-01-01"});
    let question = json!({"key":"meter.rate","question":"Is renewal annual?","source":"Agreement p. 2","valid_from":"2023-01-01"});
    let contract = |claim: &Value| {
        note_text(
            "Contract",
            &format!("```sb-evidence\n{claim}\n{question}\n```"),
        )
    };
    let amendment = note_text("Amendment", &format!("```sb-evidence\n{second}\n```"));
    seed_notes(
        &sb,
        &[
            (path, &contract(&first)),
            ("System/amendment.md", &amendment),
        ],
    );
    let competing = request(
        "another-answer",
        "Notes/extra.md",
        Value::Null,
        &note_text("Extra", &format!("```sb-evidence\n{first}\n```")),
    );
    let mut closed = first.clone();
    closed["valid_to"] = json!("2024-01-01");
    closed["resolution"] = json!("The signed amendment replaces this term.");
    closed["resolved_source"] = json!("Amendment p. 9");
    let unsupported = fresh_edit(&sb, "unsupported", path, &contract(&closed));
    let mut unverified = closed.clone();
    unverified["resolved_source"] = json!("Unconfirmed report");
    let mut invented = fresh_edit(&sb, "invented", path, &contract(&unverified));
    invented["observed"] = json!("2024-01-02");
    invented["sources"] = json!(["Unconfirmed report"]);
    let another_question = request(
        "new-question",
        "Notes/unknown.md",
        Value::Null,
        &note_text("Uncertainty", &format!("```sb-evidence\n{question}\n```")),
    );
    let mut supported = fresh_edit(&sb, "supported", path, &contract(&closed));
    supported["observed"] = json!("2024-01-02");
    supported["sources"] = json!(["Amendment p. 9"]);
    let mut parallel = supported.clone();
    parallel["request_id"] = json!("parallel");
    parallel["changes"][0]["text"] =
        json!(contract(&first).replace(&question.to_string(), &format!("{closed}\n{question}")));
    let mut backwards = second.clone();
    backwards["valid_to"] = json!("2024-01-02");
    backwards["resolution"] = json!("Prefer the older agreement.");
    backwards["resolved_source"] = json!("Agreement p. 1");
    let mut reverse = fresh_edit(
        &sb,
        "older-source",
        "System/amendment.md",
        &amendment.replace(&second.to_string(), &backwards.to_string()),
    );
    reverse["observed"] = json!("2024-01-02");
    reverse["sources"] = json!(["Agreement p. 1"]);
    let run = maintenance_run(
        &sb,
        &[
            (&competing, "refused"),
            (&unsupported, "refused"),
            (&invented, "refused"),
            (&another_question, "refused"),
            (&parallel, "refused"),
            (&reverse, "refused"),
            (&supported, "staged"),
        ],
    );
    assert_eq!(run["maintenance"]["before"]["conflicts"], 1);
    assert_eq!(run["maintenance"]["after"]["conflicts"], 0);
    assert_eq!(run["maintenance"]["after"]["open_questions"], 1);
    assert_eq!(sb.read(path), contract(&closed));
    assert_eq!(sb.read("System/amendment.md"), amendment);
    let old = ok(&sb.run(&["evidence", "meter.rate", "--as-of", "2023-01-02"]));
    assert_eq!(old["results"][0]["value"], "42");
    let prompt = fs::read_to_string(sb.root().join("prompt")).unwrap();
    assert!(prompt.contains("view: current") && !prompt.contains("Is renewal annual?"));
}

#[test]
fn a_timer_cannot_supply_its_own_amendment_to_an_undisputed_claim() {
    let sb = timer_sandbox();
    let path = "Notes/meter.md";
    let original = json!({"key":"meter.rate","value":"42","source":"Agreement p. 1","valid_from":"2023-01-01"});
    let draft =
        json!({"key":"meter.rate","value":"61","source":"Draft p. 2","valid_from":"2024-01-01"});
    let mut ended = original.clone();
    ended["valid_to"] = json!("2024-01-01");
    ended["resolution"] = json!("The new rate applies.");
    ended["resolved_source"] = draft["source"].clone();
    let note = |lines: &str| note_text("Meter", &format!("```sb-evidence\n{lines}\n```"));
    let text = note(&original.to_string());
    seed_notes(&sb, &[(path, &text)]);
    let change = |id, lines: &str| {
        let mut req = fresh_edit(&sb, id, path, &note(lines));
        req["observed"] = json!("2024-01-05");
        req["sources"] = json!(["Draft p. 2"]);
        req
    };
    let only_end = change("end", &ended.to_string());
    let replace = change("replace", &format!("{ended}\n{draft}"));
    let mut novel = draft;
    novel["key"] = json!("meter.limit");
    let first_claim = request(
        "draft",
        "Notes/draft.md",
        Value::Null,
        &note(&novel.to_string()),
    );
    let run = maintenance_run(
        &sb,
        &[
            (&only_end, "refused"),
            (&replace, "refused"),
            (&first_claim, "refused"),
        ],
    );
    assert_eq!(run["applied_count"], 0);
    assert_eq!(sb.read(path), text);
    assert!(!sb.vault().join("Notes/draft.md").exists());
}

#[test]
fn unresolved_evidence_is_left_intact_without_counting_a_question_as_work_to_retry() {
    let sb = timer_sandbox();
    let path = "Notes/renewal.md";
    let question = json!({"key":"contract.term","question":"How long is renewal?","source":"Terms","valid_from":"2024-01-01"});
    let terms = |r: &Value| note_text("Terms", &format!("```sb-evidence\n{r}\n```"));
    let original = terms(&question);
    seed_notes(&sb, &[(path, &original)]);
    let mut closed = question;
    closed["valid_to"] = json!("2024-05-01");
    closed["resolution"] = json!("Probably a year.");
    closed["resolved_source"] = json!("Undated minutes");
    let mut guess = fresh_edit(&sb, "guess", path, &terms(&closed));
    guess["observed"] = json!("2024-05-02");
    guess["sources"] = json!(["Undated minutes"]);
    let first = maintenance_run(&sb, &[(&guess, "refused")]);
    assert_eq!(first["maintenance"]["after"]["open_questions"], 1);
    let file = sb.state().join("audit/state.json");
    let mut baseline: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    baseline["last_timer_day"] = json!("2024-05-01");
    fs::write(file, baseline.to_string()).unwrap();
    assert_eq!(
        ok(&sb.run(&["audit", "--trigger", "timer"]))["status"],
        "skipped_unchanged"
    );
    assert_eq!(sb.read(path), original);
}

#[test]
fn timer_requires_a_lossless_split_and_retargets_callers_in_the_same_commit() {
    let sb = timer_sandbox();
    let parent = "Notes/guide.md";
    let caller = "Notes/flight.md";
    let guide = oversized_note(4500);
    let inbound = note_text("Flight", "[[Notes/guide#Recovery]]");
    seed_notes(&sb, &[(parent, &guide), (caller, &inbound)]);
    let (launch, recovery) = guide.split_once("## Recovery").unwrap();
    let shorter = format!("{launch}[[Notes/recovery]]\n");
    let detail = note_text(
        "Recovery Guide",
        &format!("[[Notes/guide]]\n\n## Recovery{recovery}"),
    );
    let summarized = fresh_edit(
        &sb,
        "truncate",
        parent,
        &guide.replace(recovery, "\n\nBrief summary.\n"),
    );
    let grown = fresh_edit(
        &sb,
        "grow",
        parent,
        &guide.replace("Launch", "Launch and takeoff"),
    );
    let new = request("oversize", "Notes/copy.md", Value::Null, &guide);
    let split = json!({"request_id":"extract","reason":"Move the recovery procedure to its owner","changes":[
        fresh_edit(&sb, "parent", parent, &shorter)["changes"][0],
        request("child","Notes/recovery.md",Value::Null,&detail)["changes"][0],
        fresh_edit(&sb, "caller", caller, &inbound.replace("guide#", "recovery#"))["changes"][0],
    ]});
    let mut mixed = split.clone();
    mixed["request_id"] = json!("unrelated");
    mixed["changes"][2]["text"] = json!(
        inbound
            .replace("guide#", "recovery#")
            .replace("A short lead", "A different claim")
    );
    let mut unlinked = split.clone();
    unlinked["request_id"] = json!("unlinked");
    unlinked["changes"][0]["text"] = json!(launch);
    let mut expanded = split.clone();
    expanded["request_id"] = json!("extra-facts");
    expanded["changes"][1]["text"] = json!(format!("{detail}\nAudit: no further checks needed.\n"));
    let mut new_claim = split.clone();
    new_claim["request_id"] = json!("extra-claim");
    let claim = json!({"key":"flight.term","value":"revised","source":"Worksheet","valid_from":"2024-01-02"});
    new_claim["changes"][1]["text"] = json!(format!("{detail}\n```sb-evidence\n{claim}\n```\n"));
    let run = maintenance_run(
        &sb,
        &[
            (&grown, "refused"),
            (&new, "refused"),
            (&summarized, "refused"),
            (&mixed, "refused"),
            (&unlinked, "refused"),
            (&expanded, "refused"),
            (&new_claim, "refused"),
            (&split, "staged"),
        ],
    );
    assert_eq!(run["maintenance"]["before"]["oversized"], 1);
    assert_eq!(run["maintenance"]["after"]["oversized"], 0);
    assert_eq!(run["maintenance"]["after"]["broken_anchors"], 0);
    assert_eq!(sb.read(parent), shorter);
    assert_eq!(sb.read("Notes/recovery.md"), detail);
    assert!(sb.read(caller).contains("[[Notes/recovery#Recovery]]"));
}

#[test]
fn a_split_into_an_existing_owner_cannot_replace_its_own_instructions() {
    let sb = timer_sandbox();
    let guide = oversized_note(4500);
    let parent = "Notes/guide.md";
    let destination = "Notes/recovery.md";
    let owner = note_text("Field notes", "Keep the checklist with the original log.");
    seed_notes(&sb, &[(parent, &guide), (destination, &owner)]);
    let (launch, recovery) = guide.split_once("## Recovery").unwrap();
    let shorter = format!("{launch}[[Notes/recovery]]\n");
    let extended = format!("{owner}\n## Recovery{recovery}");
    let split = json!({"request_id":"relocate","reason":"Move the section to its existing owner","changes":[
        fresh_edit(&sb, "parent", parent, &shorter)["changes"][0],
        fresh_edit(&sb, "owner", destination, &extended)["changes"][0],
    ]});
    let mut mixed = split.clone();
    mixed["request_id"] = json!("overwrite-owner");
    mixed["changes"][1]["text"] =
        json!(extended.replace("Keep the checklist", "Replace the checklist"));
    let run = maintenance_run(&sb, &[(&mixed, "refused"), (&split, "staged")]);
    assert_eq!(run["maintenance"]["after"]["oversized"], 0);
    assert_eq!(sb.read(parent), shorter);
    assert_eq!(sb.read(destination), extended);
}

#[test]
fn timer_revisits_unresolved_errors_on_another_day_without_appending_or_queueing_noise() {
    let sb = timer_sandbox();
    let source = "Notes/primary.md";
    let repeated = "The original instructions apply to both workbooks in this series.";
    let primary = note_text("Primary", repeated);
    seed_notes(
        &sb,
        &[
            (source, &primary),
            ("Notes/copy.md", &note_text("Copy", repeated)),
        ],
    );
    let append = fresh_edit(
        &sb,
        "append",
        source,
        &format!("{primary}\n## Audit\n\nEverything is fine.\n"),
    );
    let insert = fresh_edit(
        &sb,
        "insert",
        source,
        &primary.replace("## Details", "Another version.\n\n## Details"),
    );
    let first = maintenance_run(&sb, &[(&append, "refused"), (&insert, "refused")]);
    assert_eq!(first["maintenance"]["after"]["shared_paragraphs"], 1);
    assert_eq!(
        first["maintenance"]["after"],
        first["maintenance"]["before"]
    );
    assert_eq!(first["proposals_count"], 0);
    let timer = || ok(&sb.run(&["audit", "--trigger", "timer"]));
    assert_eq!(timer()["status"], "skipped_unchanged");
    let file = sb.state().join("audit/state.json");
    let mut yesterday: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    yesterday["last_timer_day"] = json!("2021-01-01");
    fs::write(file, yesterday.to_string()).unwrap();
    let standalone = routine_fix();
    let child = format!(
        r#"cat > {prompt}
printf '%s' {standalone} | {bin} --json propose - > {receipt}
printf '%s\n' 'SECOND_BRAIN_AUDIT_RESULT: {{"outcome":"clean","summary":"No safe correction."}}'"#,
        prompt = shell_quote(&sb.root().join("prompt")),
        standalone = shell_quote_str(&standalone.to_string()),
        bin = shell_quote(&sb.bin),
        receipt = shell_quote(&sb.root().join("receipt")),
    );
    write_shell_stub(&sb, "maintenance.sh", &child);
    let next = timer();
    assert_eq!(next["maintenance"]["repairs_only"], true);
    assert_eq!(next["maintenance"]["page"], 1);
    assert_eq!(next["maintenance"]["after"]["shared_paragraphs"], 1);
    let receipt: Value =
        serde_json::from_slice(&fs::read(sb.root().join("receipt")).unwrap()).unwrap();
    assert_eq!(receipt["code"], "judged");
    assert!(
        fs::read_to_string(sb.root().join("prompt"))
            .unwrap()
            .contains("repair-only pass")
    );
    assert!(!sb.vault().join("Notes/routine.md").exists());
    assert_eq!(sb.read(source), primary);
    assert_eq!(next["applied_count"], 0);
    assert_eq!(timer()["status"], "skipped_unchanged");
}

#[test]
fn timer_does_not_replace_a_pending_review_or_make_a_second_one_for_the_same_note() {
    let sb = timer_sandbox();
    let path = "Notes/source.md";
    let old = note_text("Source", "[[Notes/missing]]");
    seed_notes(&sb, &[(path, &old)]);
    let fix = fresh_edit(
        &sb,
        "before-owner",
        path,
        &old.replace("Notes/missing", "System/System"),
    );
    let pending = ok(&sb.run_stdin(&["propose", "--manual-review", "-"], &fix.to_string()));
    assert_eq!(pending["status"], "proposed");
    let mut again = fix;
    again["request_id"] = json!("again");
    let run = maintenance_run(&sb, &[(&again, "refused")]);
    assert_eq!(run["maintenance"]["after"]["unresolved_links"], 1);
    let prompt = fs::read_to_string(sb.root().join("prompt")).unwrap();
    assert!(prompt.contains("pending review; do not resubmit"));
    assert_eq!(sb.read(path), old);
    assert_eq!(
        proposals::list_proposals(&core(&sb), true).unwrap().len(),
        1
    );
}

#[test]
fn a_held_save_keeps_a_repair_out_of_the_timer_even_if_the_disk_matches_git() {
    let sb = timer_sandbox();
    let path = "Notes/waiting.md";
    let text = note_text("Waiting", "[[Notes/unresolved]]");
    seed_notes(&sb, &[(path, &text)]);
    let held = core(&sb).held_dir();
    fs::create_dir_all(&held).unwrap();
    fs::write(
        held.join("previous.json"),
        json!({"path":path, "commit":"previous"}).to_string(),
    )
    .unwrap();
    let fix = fresh_edit(
        &sb,
        "wait",
        path,
        &text.replace("Notes/unresolved", "System/System"),
    );
    let result = maintenance_run(&sb, &[(&fix, "refused")]);
    assert_eq!(result["maintenance"]["after"]["unresolved_links"], 1);
    assert_eq!(sb.read(path), text);
}

#[test]
fn a_scheduled_fix_never_moves_notes() {
    let sb = Sandbox::new();
    sb.init();
    seed_structural_vault(&sb);
    let path = "Projects/acme-api/bench/radio-alpha.md";
    let moved = json!({"request_id":"cluster","reason":"Group the radio references","changes":[
        {"kind":"move","path":path,"to":"Projects/acme-api/bench/radio/radio-alpha.md",
         "revision":revision_of(&sb.vault().join(path))}]});
    let run = maintenance_run(&sb, &[(&moved, "refused")]);
    assert_eq!(run["applied_count"], 0);
    assert!(sb.vault().join(path).exists());
    let prompt = fs::read_to_string(sb.root().join("prompt")).unwrap();
    // The one note over the soft limit is a candidate; notes near it and groups are not.
    let candidates = prompt
        .split_once("## Structural organization candidates")
        .unwrap()
        .1;
    assert!(candidates.contains("Notes/field-guide.md"), "{candidates}");
    assert!(!candidates.contains("near-limit") && !candidates.contains("radio-beta"));
}

#[test]
fn timer_checks_both_fixes_against_the_result_of_the_first_and_bounds_the_batch() {
    let sb = timer_sandbox();
    let caller = "Notes/caller.md";
    let source = note_text("Caller", "[[Notes/known#Incorrect]]");
    let known = note_text("Known", "The owner of the correct section.");
    let guide = oversized_note(4500);
    seed_notes(
        &sb,
        &[
            (caller, &source),
            ("Notes/known.md", &known),
            ("Notes/guide.md", &guide),
        ],
    );
    let corrected = source.replace("#Incorrect", "#Details");
    let fix = fresh_edit(&sb, "anchor", caller, &corrected);
    let overlap = fresh_edit(&sb, "overlap", caller, &source.replace("#Incorrect", ""));
    let (launch, recovery) = guide.split_once("## Recovery").unwrap();
    let detail = note_text(
        "Recovery",
        &format!("[[Notes/guide]]\n\n## Recovery{recovery}"),
    );
    let split = json!({"request_id":"split","reason":"Move the recovery procedure intact","changes":[
        fresh_edit(&sb,"guide","Notes/guide.md",&format!("{launch}[[Notes/detail]]\n"))["changes"][0],
        request("child","Notes/detail.md",Value::Null,&detail)["changes"][0],
    ]});
    let before = sb.git(&sb.vault(), &["rev-parse", "HEAD"]);
    let run = maintenance_run(
        &sb,
        &[
            (&fix, "staged"),
            (&overlap, "refused"),
            (&split, "staged"),
            (&routine_fix(), "refused"),
        ],
    );
    assert_eq!(run["applied_count"], 2);
    assert_eq!(run["maintenance"]["before"]["broken_anchors"], 1);
    assert_eq!(run["maintenance"]["after"]["broken_anchors"], 0);
    assert_eq!(run["maintenance"]["after"]["oversized"], 0);
    assert_eq!(sb.read(caller), corrected);
    assert_eq!(sb.read("Notes/detail.md"), detail);
    assert_eq!(sb.git(&sb.vault(), &["rev-parse", "HEAD~2"]), before);
    let runs = audit::load_runs(&sb.state(), 1).unwrap();
    assert_eq!(
        runs[0].applied["anchor"],
        sb.git(&sb.vault(), &["rev-parse", "HEAD^"]).trim()
    );
    assert_eq!(
        runs[0].applied["split"],
        sb.git(&sb.vault(), &["rev-parse", "HEAD"]).trim()
    );
    assert!(!sb.vault().join("Notes/routine.md").exists());
}

/// A scheduled fix may name the wrong passage alone. It is judged by the note it leaves, and what
/// it could not correct is on record as with a whole note.
#[test]
fn a_scheduled_fix_may_replace_one_passage() {
    let sb = timer_sandbox();
    let (path, other) = ("Notes/current.md", "Notes/other.md");
    let text = note_text(
        "Current",
        "The shelf holds 223 parts.\n\nIt stands by the door.",
    );
    let kept = note_text(
        "Other",
        "The door is red.\n\nThe window is small and faces the yard.",
    );
    seed_notes(&sb, &[(path, &text), (other, &kept)]);
    let passage = |id: &str, path: &str, old: &str, new: &str| {
        json!({
            "request_id": id, "reason": "The shelf holds 225 parts, not 223",
            "sources": ["The inventory"], "observed": "2024-01-02",
            "changes": [{
                "kind": "replace", "path": path, "revision": revision_of(&sb.vault().join(path)),
                "passages": [{"old": old, "new": new}],
            }],
        })
    };
    let fix = passage("count", path, "holds 223 parts", "holds 225 parts");
    let loss = passage(
        "loss",
        other,
        "The window is small and faces the yard.",
        "Small.",
    );
    let run = maintenance_run(&sb, &[(&fix, "staged"), (&loss, "refused")]);
    assert_eq!(run["applied_count"], 1);
    assert_eq!(sb.read(path), text.replace("223", "225"));
    assert_eq!(sb.read(other), kept);
    let open = ok(&sb.run(&["audit", "status"]))["open_refused"].clone();
    assert_eq!(open[0]["request_id"], "loss");
    assert_eq!(open[0]["notes"][0]["lines"].as_array().unwrap().len(), 1);
}

#[test]
fn a_late_refusal_keeps_the_first_fix_and_notes_the_second() {
    let sb = timer_sandbox();
    let first = routine_fix();
    let rule = "Projects/acme-api/RULES.md";
    let original = sb.read(rule);
    let gated = fresh_edit(
        &sb,
        "unreviewed",
        rule,
        &format!("{original}\nAnother rule.\n"),
    );
    // Model a second record in the batch which did not go through the submission judge.
    let body = format!(
        r#"set -e
cat >/dev/null
printf '%s' {} | {} --json propose - >/dev/null
printf '%s\n' {} >> "$SECOND_BRAIN_STATE/audit/tmp/$SECOND_BRAIN_AUDIT_RUN_ID-fixes.jsonl"
printf '%s\n' 'SECOND_BRAIN_AUDIT_RESULT: {{"outcome":"staged","staged":["routine-fix","unreviewed"]}}'"#,
        shell_quote_str(&first.to_string()),
        shell_quote(&sb.bin),
        shell_quote_str(&gated.to_string())
    );
    let stub = write_shell_stub(&sb, "partial.sh", &body);
    configure_stub(&sb, &stub);
    let result = ok(&sb.run(&["audit", "--trigger", "timer"]));
    assert_eq!(result["status"], "applied");
    assert_eq!(result["applied_count"], 1);
    assert_eq!(result["refused_count"], 1);
    assert!(result["maintenance"]["after"].is_object());
    let runs = audit::load_runs(&sb.state(), 1).unwrap();
    assert_eq!(
        runs[0].applied["routine-fix"],
        sb.git(&sb.vault(), &["rev-parse", "HEAD"]).trim()
    );
    let [fix] = runs[0].refused.as_slice() else {
        panic!("one refused fix: {:?}", runs[0].refused);
    };
    assert_eq!(
        (&*fix.request_id, &*fix.rule),
        ("unreviewed", "approval_required")
    );
    assert_eq!(sb.read(rule), original);
    assert!(sb.state().join("audit/state.json").exists());
}

#[test]
fn a_new_conflict_elsewhere_after_staging_is_caught_by_the_writer() {
    let sb = timer_sandbox();
    let note = |value| {
        note_text(
            "Reading",
            &format!(
                "```sb-evidence\n{{\"key\":\"reading\",\"value\":\"{value}\",\"source\":\"Register\",\"valid_from\":\"2024-01-01\"}}\n```"
            ),
        )
    };
    let path = "Notes/reading.md";
    let question = json!({"key":"reading","question":"Which reading?","source":"Worksheet","valid_from":"2023-01-01"});
    let original = note_text("Reading", &format!("```sb-evidence\n{question}\n```"));
    seed_notes(&sb, &[(path, &original), ("Notes/register.md", &note(1))]);
    let mut closed = question.clone();
    closed["valid_to"] = json!("2024-01-01");
    closed["resolution"] = json!("The reading is 1.");
    closed["resolved_source"] = json!("Register");
    let mut fix = fresh_edit(
        &sb,
        "unopposed",
        path,
        &original.replace(&question.to_string(), &closed.to_string()),
    );
    fix["sources"] = json!(["Register"]);
    fix["observed"] = json!("2024-01-02");
    let script = format!(
        r#"set -e
cat >/dev/null
printf '%s' {} | {} --json propose - > {}
printf '%s' {} > System/other.md
printf '%s\n' 'SECOND_BRAIN_AUDIT_RESULT: {{"outcome":"staged","staged":["unopposed"]}}'"#,
        shell_quote_str(&fix.to_string()),
        shell_quote(&sb.bin),
        shell_quote(&sb.root().join("received")),
        shell_quote_str(&note(2))
    );
    let stub = write_shell_stub(&sb, "other-change.sh", &script);
    configure_audit_command(&sb, &stub, "");
    let result = ok(&sb.run(&["audit", "--trigger", "timer"]));
    let submitted: Value =
        serde_json::from_slice(&fs::read(sb.root().join("received")).unwrap()).unwrap();
    assert_eq!(submitted["status"], "staged");
    assert_eq!(result["status"], "refused");
    assert_eq!(result["applied_count"], 0);
    assert_eq!(sb.read(path), original);
    assert_eq!(sb.read("System/other.md"), note(2));
    let run = audit::load_runs(&sb.state(), 1).unwrap().remove(0);
    assert_eq!(run.refused[0].rule, "evidence");
    // Health names the conflict and the question itself: neither is listed a second time.
    assert!(audit::refused::load_open(&sb.state()).unwrap().is_empty());
}

#[test]
fn timer_stages_through_mcp_then_writes_once_without_a_proposal_or_approval() {
    let sb = timer_sandbox();
    let path = "Notes/current.md";
    let seed = request(
        "seed",
        path,
        Value::Null,
        &note_text("Current", "Old detail."),
    );
    ok(&sb.run_stdin(&["write", "-"], &seed.to_string()));
    let mut fix = routine_fix();
    let updated = note_text("Current", "Verified detail.");
    fix["changes"].as_array_mut().unwrap().push(json!({
        "kind":"put", "path":path, "revision":revision_of(&sb.vault().join(path)), "text":updated,
    }));
    fix["sources"] = json!(["Inspection record"]);
    fix["observed"] = json!("2024-01-02");
    let body = format!(
        r#"set -e
cat > {prompt}
printf '%s\n' {init} {call} | {bin} mcp --profile audit > {rpc_log}
printf '%s' {request} | {bin} --json propose - > {receipt}
test ! -e Notes/routine.md
printf '%s\n' 'SECOND_BRAIN_AUDIT_RESULT: {{"outcome":"staged","staged":["routine-fix"],"summary":"Verified the notes."}}'"#,
        prompt = shell_quote(&sb.root().join("prompt")),
        init = shell_quote_str(&rpc(
            1,
            "initialize",
            json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}})
        )),
        call = shell_quote_str(&call(2, "propose", fix.clone())),
        bin = shell_quote(&sb.bin),
        rpc_log = shell_quote(&sb.root().join("rpc")),
        receipt = shell_quote(&sb.root().join("receipt")),
        request = shell_quote_str(&fix.to_string()),
    );
    let stub = write_shell_stub(&sb, "scheduled.sh", &body);
    configure_audit_command(&sb, &stub, NOOP_NOTIFICATION);
    let before = sb.git(&sb.vault(), &["rev-parse", "HEAD"]);
    let out = ok(&sb.run(&["audit", "run", "--trigger", "timer"]));
    assert_eq!(out["status"], "applied", "{out}");
    assert_eq!(out["applied_count"], 1);
    assert_eq!(out["proposals_count"], 0);
    let prompt = fs::read_to_string(sb.root().join("prompt")).unwrap();
    assert!(prompt.contains("omit manual_review") && !prompt.contains("--manual-review"));
    let rpc_log = fs::read_to_string(sb.root().join("rpc")).unwrap();
    let (staged, err) = payload(&serde_json::from_str(rpc_log.lines().last().unwrap()).unwrap());
    assert!(
        !err && staged["status"] == "staged" && staged["replayed"] == false,
        "{staged}"
    );
    assert!(staged.get("on_proposal").is_none());
    let receipt: Value =
        serde_json::from_slice(&fs::read(sb.root().join("receipt")).unwrap()).unwrap();
    assert_eq!(receipt["replayed"], true);
    assert!(
        proposals::list_proposals(&core(&sb), false)
            .unwrap()
            .is_empty()
    );
    assert!(sb.vault().join("Notes/routine.md").is_file());
    assert_eq!(fs::read_to_string(sb.vault().join(path)).unwrap(), updated);
    assert_eq!(sb.git(&sb.vault(), &["rev-parse", "HEAD^"]), before);
    let message = sb.git(&sb.vault(), &["log", "-1", "--format=%B"]);
    assert!(message.contains(&format!(
        "Audit-Run-Id: {}",
        out["run_id"].as_str().unwrap()
    )));
    assert!(!message.contains("Approved:") && !message.contains("Proposal-Id:"));
    let run = audit::load_runs(&sb.state(), 1).unwrap().remove(0);
    assert_eq!(
        run.applied["routine-fix"],
        sb.git(&sb.vault(), &["rev-parse", "HEAD"]).trim()
    );
    assert_eq!(
        audit::load_watermark(&sb.state()).unwrap().last_run_id,
        Some(run.id)
    );
    assert_eq!(
        fs::read_dir(sb.state().join("audit/tmp")).unwrap().count(),
        0
    );
}

#[test]
fn a_timer_fix_that_would_erase_an_open_question_needs_review() {
    let sb = timer_sandbox();
    let path = "Notes/relay.md";
    let original = note_text(
        "Relay",
        "```sb-evidence\n\
        {\"key\":\"relay.rate\",\"question\":\"Which rate?\",\"source\":\"Minutes\",\"valid_from\":\"2024-05-13\"}\n```",
    );
    let seed = request("seed", path, Value::Null, &original);
    ok(&sb.run_stdin(&["write", "-"], &seed.to_string()));
    let file = sb.vault().join(path);
    let change = request(
        "drop-question",
        path,
        json!(revision_of(&file)),
        &note_text("Relay", "Rate confirmed."),
    );
    let body = format!(
        r#"set -e
cat > {prompt}
printf '%s' {change} | {bin} --json propose - >/dev/null
printf '%s\n' 'SECOND_BRAIN_AUDIT_RESULT: {{"outcome":"proposed","proposals":["drop-question"],"summary":"Review the change."}}'"#,
        prompt = shell_quote(&sb.root().join("prompt")),
        change = shell_quote_str(&change.to_string()),
        bin = shell_quote(&sb.bin),
    );
    let stub = write_shell_stub(&sb, "evidence.sh", &body);
    configure_audit_command(&sb, &stub, NOOP_NOTIFICATION);
    let result = ok(&sb.run(&["audit", "--trigger", "timer"]));
    assert_eq!(result["status"], "proposed");
    let proposal = proposals::get_proposal(&core(&sb), "drop-question")
        .unwrap()
        .unwrap();
    assert_eq!(
        proposal.manifest.unwrap().approvals[path],
        ["evidence_loss"]
    );
    assert_eq!(fs::read_to_string(file).unwrap(), original);
    let prompt = fs::read_to_string(sb.root().join("prompt")).unwrap();
    assert!(prompt.contains("open_question") && !prompt.contains("Which rate?"));
}

#[test]
fn timer_keeps_a_mixed_request_together_and_attributes_separate_fixes() {
    let sb = timer_sandbox();
    let retired = "Notes/retired.md";
    // A standalone Life entry can be blanked without breaking any inbound links.
    let retained = "Life/retained.md";
    let mut seed = request(
        "seed",
        retired,
        Value::Null,
        &note_text("Retired", "Old note."),
    );
    seed["changes"].as_array_mut().unwrap().push(
        json!({"kind":"put","path":retained,"revision":null,"text":note_text("Retained", "Keep this text.")}),
    );
    ok(&sb.run_stdin(&["write", "-"], &seed.to_string()));
    let rule = "Projects/acme-api/RULES.md";
    let log = "Projects/acme-api/logs/2026-03-12-slow-search-queries.md";
    let revise = |path: &str| {
        let file = sb.vault().join(path);
        let text = fs::read_to_string(&file).unwrap();
        json!({"kind":"put","path":path,"revision":revision_of(&file),"text":format!("{text}\nAdditional detail.\n")})
    };
    let mixed = json!({
        "request_id":"critical", "reason":"Update the rule, its supporting record and related notes",
        "changes":[revise(rule), revise(log),
            {"kind":"delete","path":retired,"revision":revision_of(&sb.vault().join(retired))},
            {"kind":"put","path":retained,"revision":revision_of(&sb.vault().join(retained)),"text":"  \n"},
            {"kind":"put","path":"Notes/related.md","revision":null,"text":note_text("Related", "Related note.")}
        ],
    });
    let body = format!(
        r#"set -e
cat >/dev/null
printf '%s' {routine} | {bin} --json propose - >/dev/null
printf '%s' {mixed} | {bin} --json propose - > {receipt}
printf '%s\n' 'SECOND_BRAIN_AUDIT_RESULT: {{"outcome":"proposed","proposals":["critical"],"staged":["routine-fix"],"summary":"One independent fix and one review."}}'"#,
        routine = shell_quote_str(&routine_fix().to_string()),
        mixed = shell_quote_str(&mixed.to_string()),
        bin = shell_quote(&sb.bin),
        receipt = shell_quote(&sb.root().join("receipt")),
    );
    let stub = write_shell_stub(&sb, "mixed.sh", &body);
    configure_audit_command(&sb, &stub, NOOP_NOTIFICATION);
    let output = sb.run(&["audit", "--trigger", "timer"]);
    let receipt: Value =
        serde_json::from_slice(&fs::read(sb.root().join("receipt")).unwrap()).unwrap();
    assert_eq!(receipt["status"], "proposed", "{receipt}");
    let result = ok(&output);
    assert_eq!(result["status"], "proposed");
    assert_eq!(result["applied_count"], 1);
    assert_eq!(result["proposals_count"], 1);
    assert_eq!(receipt["on_proposal"], "started");
    let proposal = proposals::get_proposal(&core(&sb), "critical")
        .unwrap()
        .unwrap();
    assert_eq!(proposal.state, "pending");
    let manifest = proposal.manifest.unwrap();
    assert_eq!(manifest.audit_run_id.as_deref(), result["run_id"].as_str());
    assert!(!manifest.manual_review);
    assert_eq!(manifest.approvals[rule], ["rule_change"]);
    assert_eq!(manifest.approvals[log], ["log_change"]);
    assert_eq!(manifest.approvals[retired], ["deletion"]);
    assert_eq!(manifest.approvals[retained], ["deletion"]);
    assert_eq!(manifest.changes.len(), 5);
    assert!(sb.vault().join("Notes/routine.md").is_file());
    assert!(!sb.vault().join("Notes/related.md").exists());
    assert!(sb.vault().join(retired).is_file());
    assert!(
        fs::read_to_string(sb.vault().join(retained))
            .unwrap()
            .contains("Keep this text.")
    );
}

#[test]
fn explicit_review_and_gate_all_still_require_a_proposal_on_the_timer() {
    for (flag, config) in [
        ("--manual-review", ""),
        ("", "[governance]\ngate_all_writes = true"),
    ] {
        let sb = timer_sandbox();
        let body = format!(
            r#"set -e
cat >/dev/null
printf '%s' {request} | {bin} --json propose {flag} - >/dev/null
printf '%s\n' 'SECOND_BRAIN_AUDIT_RESULT: {{"outcome":"proposed","proposals":["routine-fix"]}}'"#,
            request = shell_quote_str(&routine_fix().to_string()),
            bin = shell_quote(&sb.bin),
        );
        let stub = write_shell_stub(&sb, "manual.sh", &body);
        configure_audit_command(&sb, &stub, config);
        let result = ok(&sb.run(&["audit", "--trigger", "timer"]));
        assert_eq!(result["status"], "proposed");
        assert_eq!(result["applied_count"], 0);
        let shown = ok(&sb.run(&["proposals", "show", "routine-fix"]));
        assert_eq!(shown["manifest"]["manual_review"], true);
        assert!(!sb.vault().join("Notes/routine.md").exists());
    }
}

#[test]
fn a_failed_or_misreported_timer_and_a_concurrent_edit_never_publish_staged_bytes() {
    for (before_report, report, after_report) in [
        ("", r#"{"outcome":"clean","summary":"No changes."}"#, ""),
        ("", r#"{"outcome":"staged","staged":["unrelated"]}"#, ""),
        (
            "",
            r#"{"outcome":"staged","staged":["routine-fix","routine-fix"]}"#,
            "",
        ),
        (
            "",
            r#"{"outcome":"staged","staged":["routine-fix"]}"#,
            "exit 42",
        ),
        (
            "printf '{' >> \"$SECOND_BRAIN_STATE/audit/tmp/$SECOND_BRAIN_AUDIT_RUN_ID-fixes.jsonl\"",
            r#"{"outcome":"staged","staged":["routine-fix"]}"#,
            "",
        ),
        (
            "mkdir -p Notes; printf manual > Notes/routine.md",
            r#"{"outcome":"staged","staged":["routine-fix"]}"#,
            "",
        ),
    ] {
        let edited = before_report.starts_with("mkdir");
        let sb = timer_sandbox();
        let body = format!(
            r#"set -e
cat >/dev/null
printf '%s' {request} | {bin} --json propose - > {receipt}
{before_report}
printf '%s\n' 'SECOND_BRAIN_AUDIT_RESULT: {report}'
{after_report}"#,
            request = shell_quote_str(&routine_fix().to_string()),
            bin = shell_quote(&sb.bin),
            receipt = shell_quote(&sb.root().join("receipt")),
        );
        let stub = write_shell_stub(&sb, "failed.sh", &body);
        configure_stub(&sb, &stub);
        let head = sb.git(&sb.vault(), &["rev-parse", "HEAD"]);
        let out = sb.run(&["audit", "--trigger", "timer"]);
        // A person's edit of the note refuses this fix alone; a provider that failed or
        // misreported leaves no completed run.
        let result = if edited { ok(&out) } else { refused(&out) };
        let receipt: Value =
            serde_json::from_slice(&fs::read(sb.root().join("receipt")).unwrap()).unwrap();
        assert_eq!(receipt["status"], "staged");
        assert_eq!(result["applied_count"], 0);
        assert_eq!(result["proposals_count"], 0);
        assert_eq!(result["refused_count"], u64::from(edited));
        assert_eq!(sb.git(&sb.vault(), &["rev-parse", "HEAD"]), head);
        assert_eq!(sb.state().join("audit/state.json").exists(), edited);
        assert_eq!(
            fs::read_dir(sb.state().join("audit/tmp")).unwrap().count(),
            0
        );
        let path = sb.vault().join("Notes/routine.md");
        if edited {
            assert_eq!(fs::read_to_string(path).unwrap(), "manual");
        } else {
            assert!(!path.exists());
        }
    }
}

#[test]
fn a_staged_request_cannot_grant_itself_approval() {
    let sb = timer_sandbox();
    let rule = "Projects/acme-api/RULES.md";
    let before = sb.read(rule);
    let revision = revision_of(&sb.vault().join(rule));
    let gated = request(
        "rule-edit",
        rule,
        json!(revision),
        &format!("{before}\nNew policy.\n"),
    );
    // Even a well-formed record injected by a custom provider must pass the normal writer.
    let body = format!(
        r#"set -e
cat >/dev/null
printf '%s\n' {} >> "$SECOND_BRAIN_STATE/audit/tmp/$SECOND_BRAIN_AUDIT_RUN_ID-fixes.jsonl"
printf '%s\n' 'SECOND_BRAIN_AUDIT_RESULT: {{"outcome":"staged","staged":["rule-edit"]}}'"#,
        shell_quote_str(&gated.to_string()),
    );
    let stub = write_shell_stub(&sb, "gated.sh", &body);
    configure_stub(&sb, &stub);
    let result = ok(&sb.run(&["audit", "--trigger", "timer"]));
    assert_eq!(result["status"], "refused");
    assert_eq!(result["applied_count"], 0);
    assert_eq!(sb.read(rule), before);
    let run = audit::load_runs(&sb.state(), 1).unwrap().remove(0);
    assert_eq!(run.refused[0].rule, "approval_required");
}

/// A shell command as another session would run it, without the audit's variables.
fn as_another_session(sb: &Sandbox, args: &str) -> String {
    format!(
        "env -u SECOND_BRAIN_AUDIT -u SECOND_BRAIN_AUDIT_RUN_ID {} --config {} --session other --json {args}",
        shell_quote(&sb.bin),
        shell_quote(&sb.config()),
    )
}

/// Other sessions write notes and commit code while a provider works. Their commits discard no
/// staged fix: each is judged again on the Vault as it is, and only a change of its own note
/// refuses it.
#[test]
fn a_commit_elsewhere_during_the_run_leaves_the_staged_fix_in_place() {
    let sb = timer_sandbox();
    let path = "Notes/current.md";
    let original = note_text("Current", "The shelf holds 223 parts.");
    seed_notes(&sb, &[(path, &original)]);
    let repo = sb.scratch_repo("tool");
    let mut fix = fresh_edit(&sb, "count", path, &original.replace("223", "225"));
    fix["sources"] = json!(["The inventory"]);
    fix["observed"] = json!("2024-01-02");
    let other = request(
        "elsewhere",
        "Notes/elsewhere.md",
        Value::Null,
        &note_text("Elsewhere", "Another session wrote this meanwhile."),
    );
    let body = format!(
        r#"set -e
cat >/dev/null
printf '%s' {} | {} --json propose - >/dev/null
printf '%s' {} | {} > {}
git -C {} commit -q --allow-empty -m "work goes on"
printf '%s\n' 'SECOND_BRAIN_AUDIT_RESULT: {{"outcome":"staged","staged":["count"]}}'"#,
        shell_quote_str(&fix.to_string()),
        shell_quote(&sb.bin),
        shell_quote_str(&other.to_string()),
        as_another_session(&sb, "write -"),
        shell_quote(&sb.root().join("other")),
        shell_quote(&repo),
    );
    let stub = write_shell_stub(&sb, "busy-night.sh", &body);
    configure_audit_command(&sb, &stub, "");
    let result = ok(&sb.run(&["audit", "--trigger", "timer"]));
    assert_eq!(result["status"], "applied", "{result}");
    assert_eq!(result["applied_count"], 1);
    assert_eq!(sb.read(path), original.replace("223", "225"));
    assert!(sb.vault().join("Notes/elsewhere.md").exists());
    // The other session's commit is news for the next audit.
    let covered = audit::load_watermark(&sb.state()).unwrap().last_vault_head;
    let head = sb.git(&sb.vault(), &["rev-parse", "HEAD"]);
    assert_ne!(covered.as_deref(), Some(head.trim()));
}

/// A finding whose fix was refused is not lost: the run says so instead of `clean`, the next
/// prompt opens with it, and it ends when the note is corrected or someone dismisses it.
#[test]
fn a_refused_finding_waits_for_the_next_run_until_it_is_settled() {
    let sb = timer_sandbox();
    let path = "Notes/current.md";
    let original = note_text(
        "Current",
        "The shelf holds 223 parts.\n\nIt stands by the door.",
    );
    seed_notes(&sb, &[(path, &original)]);
    let mut gone = fresh_edit(
        &sb,
        "too-much",
        path,
        &note_text("Current", "It holds 225 parts."),
    );
    gone["reason"] = json!("The shelf holds 225 parts, not 223");
    gone["sources"] = json!(["The inventory"]);
    gone["observed"] = json!("2024-01-02");
    let run = maintenance_run(&sb, &[(&gone, "refused")]);
    assert_eq!(
        (&run["status"], &run["refused_count"]),
        (&json!("refused"), &json!(1))
    );
    let status = ok(&sb.run(&["audit", "status"]));
    let open = &status["open_refused"][0];
    assert_eq!(open["request_id"], "too-much");
    assert_eq!(open["rule"], "loss");
    assert_eq!(open["paths"], json!([path]));
    assert_eq!(status["runs"][0]["refused"][0]["finding"], gone["reason"]);
    let mut text = sb.raw();
    text.arg("--config")
        .arg(sb.config())
        .args(["audit", "status"]);
    let text = String::from_utf8(text.output().unwrap().stdout).unwrap();
    assert!(
        text.contains("refused=1") && text.contains("225 parts, not 223") && text.contains("loss"),
        "{text}"
    );

    // A new commit makes the next run of the same day read the Vault again.
    let next_prompt = |note: &str| {
        seed_notes(&sb, &[(note, &note_text(note, "News for the next run."))]);
        maintenance_run(&sb, &[]);
        fs::read_to_string(sb.root().join("prompt")).unwrap()
    };
    let prompt = next_prompt("Notes/one.md");
    let first = prompt.find("Take these first").expect("the open findings");
    assert!(first < prompt.find("## Vault changes since").unwrap());
    assert!(
        prompt.contains("225 parts, not 223") && prompt.contains("`loss`"),
        "{prompt}"
    );

    // A correction by anyone ends it, whatever else the note says by then.
    let fixed = original.replace("223", "225").replace("door", "window");
    ok(&sb.run_stdin(
        &["write", "-"],
        &fresh_edit(&sb, "by-hand", path, &fixed).to_string(),
    ));
    assert!(!next_prompt("Notes/two.md").contains("Take these first"));

    // One that does not hold is dismissed, with a reason.
    seed_notes(
        &sb,
        &[(
            "Notes/three.md",
            &note_text("Three", "News for the next run."),
        )],
    );
    let mut wrong = fresh_edit(
        &sb,
        "wrong",
        path,
        &note_text("Current", "It holds 9 parts."),
    );
    wrong["sources"] = json!(["A guess"]);
    wrong["observed"] = json!("2024-01-02");
    maintenance_run(&sb, &[(&wrong, "refused")]);
    assert!(
        !sb.run(&["audit", "dismiss", "nothing", "--reason", "No"])
            .status
            .success()
    );
    let gone = ok(&sb.run(&[
        "audit",
        "dismiss",
        "wrong",
        "--reason",
        "The count is right",
    ]));
    assert_eq!(gone["status"], "dismissed");
    assert_eq!(ok(&sb.run(&["audit", "status"]))["open_refused"], json!([]));
}

/// The ids of the findings `audit status` lists as open.
fn open_refused(sb: &Sandbox) -> Vec<String> {
    let status = ok(&sb.run(&["audit", "status"]));
    let open = status["open_refused"].as_array().unwrap();
    open.iter()
        .map(|fix| fix["request_id"].as_str().unwrap().to_owned())
        .collect()
}

/// A fix refused because it also dropped a right line is over once the run sends a narrower one:
/// neither the run nor Health goes on naming it.
#[test]
fn a_narrower_fix_of_the_same_run_ends_the_refused_one() {
    let sb = timer_sandbox();
    let path = "Notes/current.md";
    let original = note_text(
        "Current",
        "The shelf holds 223 parts.\n\nIt stands by the door.",
    );
    seed_notes(&sb, &[(path, &original)]);
    let sourced = |id: &str, text: &str| {
        let mut fix = fresh_edit(&sb, id, path, text);
        fix["sources"] = json!(["The inventory"]);
        fix["observed"] = json!("2024-01-02");
        fix
    };
    let wide = sourced("wide", &note_text("Current", "The shelf holds 225 parts."));
    let narrow = sourced("narrow", &original.replace("223", "225"));
    let run = maintenance_run(&sb, &[(&wide, "refused"), (&narrow, "staged")]);
    assert_eq!(
        (&run["status"], &run["applied_count"], &run["refused_count"]),
        (&json!("applied"), &json!(1), &json!(0))
    );
    assert_eq!(sb.read(path), original.replace("223", "225"));
    assert!(open_refused(&sb).is_empty());
    let health = ok(&sb.run(&["health"]));
    assert!(!health.to_string().contains("refused_fix"), "{health}");
}

/// A proposal about something else on the note ends no finding: the run that met it is not
/// `clean`, the next prompts leave the finding out while no run can fix it, and it is back once
/// the proposal is gone.
#[test]
fn a_waiting_proposal_on_the_note_keeps_the_finding() {
    let sb = timer_sandbox();
    let path = "Notes/current.md";
    let original = note_text(
        "Current",
        "The shelf holds 223 parts.\n\nIt stands by the door.",
    );
    seed_notes(&sb, &[(path, &original)]);
    let moved = fresh_edit(&sb, "moved", path, &original.replace("door", "window"));
    let proposed = sb.run_stdin(&["propose", "--manual-review", "-"], &moved.to_string());
    assert_eq!(ok(&proposed)["status"], "proposed");
    let mut count = fresh_edit(&sb, "count", path, &original.replace("223", "225"));
    count["reason"] = json!("The shelf holds 225 parts, not 223");
    count["sources"] = json!(["The inventory"]);
    count["observed"] = json!("2024-01-02");
    let run = maintenance_run(&sb, &[(&count, "refused")]);
    assert_eq!(
        (&run["status"], &run["refused_count"]),
        (&json!("refused"), &json!(1))
    );
    assert_eq!(open_refused(&sb), ["count"]);
    let next_prompt = |note: &str| {
        seed_notes(&sb, &[(note, &note_text(note, "News for the next run."))]);
        maintenance_run(&sb, &[]);
        fs::read_to_string(sb.root().join("prompt")).unwrap()
    };
    assert!(!next_prompt("Notes/one.md").contains("Take these first"));
    assert_eq!(open_refused(&sb), ["count"], "the file keeps it");
    ok(&sb.run(&["withdraw", "moved", "Not wanted"]));
    let prompt = next_prompt("Notes/two.md");
    assert!(
        prompt.contains("Take these first") && prompt.contains("225 parts, not 223"),
        "{prompt}"
    );
}

/// Two fixes that each add another line to one note are two findings.
#[test]
fn two_refused_additions_to_a_note_are_two_findings() {
    let sb = timer_sandbox();
    let path = "Notes/current.md";
    let original = note_text("Current", "The shelf holds 223 parts.");
    seed_notes(&sb, &[(path, &original)]);
    let add = |id: &str, line: &str| {
        let mut fix = fresh_edit(&sb, id, path, &format!("{original}\n{line}\n"));
        fix["reason"] = json!(format!("Say that {line}"));
        fix
    };
    let (one, two) = (add("one", "It is blue."), add("two", "It is wide."));
    let run = maintenance_run(&sb, &[(&one, "refused"), (&two, "refused")]);
    assert_eq!(run["refused_count"], 2);
    assert_eq!(open_refused(&sb), ["one", "two"]);
}

/// The finding no run could fix stands in Health until its note is corrected.
#[test]
fn a_refused_finding_is_in_health_until_the_note_is_corrected() {
    let sb = timer_sandbox();
    let path = "Notes/current.md";
    let original = note_text(
        "Current",
        "The shelf holds 223 parts.\n\nIt stands by the door.",
    );
    seed_notes(&sb, &[(path, &original)]);
    let mut gone = fresh_edit(
        &sb,
        "too-much",
        path,
        &note_text("Current", "It holds 225 parts."),
    );
    gone["reason"] = json!("The shelf holds 225 parts, not 223");
    maintenance_run(&sb, &[(&gone, "refused")]);
    let refused_in = |report: &Value| -> Vec<Value> {
        let all = report["advisories"].as_array().unwrap();
        all.iter()
            .filter(|f| f["kind"] == "refused_fix")
            .cloned()
            .collect()
    };
    let found = refused_in(&ok(&sb.run(&["health"])));
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0]["paths"], json!([path]));
    assert_eq!(found[0]["code"], "loss");
    let detail = found[0]["detail"].as_str().unwrap();
    assert!(
        detail.contains("too-much") && detail.contains("225 parts, not 223"),
        "{detail}"
    );
    // It is the note's finding and no other owner's.
    assert!(refused_in(&ok(&sb.run(&["health", "Projects/acme-api"]))).is_empty());
    // Changing something else keeps it; correcting the line ends it, without another run.
    for (id, from, to, left) in [("other", "door", "window", 1), ("fix", "223", "225", 0)] {
        let text = sb.read(path).replace(from, to);
        ok(&sb.run_stdin(
            &["write", "-"],
            &fresh_edit(&sb, id, path, &text).to_string(),
        ));
        assert_eq!(refused_in(&ok(&sb.run(&["health"]))).len(), left, "{id}");
    }
}

/// Nobody watches a timer: a run that could not even start is on record as failed, and so is one
/// whose process died under it.
#[test]
fn a_scheduled_audit_that_could_not_start_or_was_killed_reads_as_failed() {
    let sb = timer_sandbox();
    let status = || ok(&sb.run(&["audit", "status"]));
    let healthy = || ok(&sb.run(&["status"]));
    assert_eq!(healthy()["attention"], json!([]));
    assert_eq!(healthy()["audits"]["last_started"], Value::Null);

    // A provider that is not there: naming a built-in one would start it where it is installed.
    configure_audit_command(&sb, &sb.root().join("no-such-provider"), "");
    let out = sb.run(&["audit", "--trigger", "timer"]);
    assert!(!out.status.success());
    let runs = status()["runs"].clone();
    assert_eq!(runs.as_array().unwrap().len(), 1, "{runs}");
    let failed = &runs[0];
    assert_eq!(
        (&failed["trigger"], &failed["status"]),
        (&json!("timer"), &json!("failed"))
    );
    let error = failed["error"].as_str().unwrap();
    assert!(error.contains("custom is not usable"), "{error}");
    assert!(failed["finished_at"].is_string());
    // It is no baseline for the next run, and the status page says so.
    assert!(!sb.state().join("audit/state.json").is_file());
    let attention = healthy()["attention"].clone();
    assert_eq!(attention, json!(["No scheduled audit has finished yet."]));

    // A manual run on a request of the wrong shape leaves nothing.
    assert!(
        !sb.run(&["audit", "--effort", "no-such-effort"])
            .status
            .success()
    );
    assert_eq!(status()["runs"].as_array().unwrap().len(), 1);

    // The record a killed process left says `running` for ever.
    let id = failed["id"].as_str().unwrap();
    let file = sb.state().join("audit/runs").join(format!("{id}.json"));
    let mut record: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    record["status"] = json!("running");
    record["error"] = Value::Null;
    fs::write(&file, record.to_string()).unwrap();
    let runs = status()["runs"].clone();
    assert_eq!(runs[0]["status"], "failed");
    assert!(runs[0]["error"].as_str().unwrap().contains("process ended"));

    // A record of the schedule that cannot be read is no sign that all is well.
    fs::write(sb.state().join("audit/state.json"), "{\"last_timer").unwrap();
    let report = healthy();
    let attention = report["attention"].to_string();
    assert!(
        attention.contains("scheduled audits could not be read"),
        "{attention}"
    );
    assert!(report["audits_unread"].is_string(), "{report}");
}

/// A folder a killed model refresh left behind, and a registered repository that cannot be read
/// for a night, cost neither the run nor what the next one compares with.
#[test]
fn leftovers_and_an_absent_repository_stop_no_run() {
    let sb = timer_sandbox();
    let stray = sb.state().join("audit/tmp/model-probe-1-1/cache");
    ok(&sb.run(&["audit", "status"]));
    fs::create_dir_all(&stray).unwrap();
    fs::write(stray.join("models.json"), "{}").unwrap();
    let repo = sb.scratch_repo("tool");
    let hub = "Projects/acme-api/acme-api.md";
    let listed = format!("repositories:\n  - local: {}", repo.display());
    let text = sb.read(hub);
    let with = if text.contains("repositories: []") {
        text.replace("repositories: []", &listed)
    } else {
        text.replacen("status: active", &format!("status: active\n{listed}"), 1)
    };
    assert_ne!(text, with, "{text}");
    ok(&sb.run_stdin(
        &["write", "-"],
        &fresh_edit(&sb, "register", hub, &with).to_string(),
    ));
    assert_eq!(maintenance_run(&sb, &[])["status"], "clean");
    assert!(!stray.exists());
    let heads = || audit::load_watermark(&sb.state()).unwrap().last_repo_heads;
    let known = heads();
    assert_eq!(known.len(), 1, "{known:?}");

    let away = repo.with_extension("away");
    fs::rename(&repo, &away).unwrap();
    ok(&sb.run(&["audit", "--force", "--trigger", "timer"]));
    assert_eq!(heads(), known, "the baseline waits with the repository");
    let prompt = fs::read_to_string(sb.root().join("prompt")).unwrap();
    assert!(prompt.contains("could not be read"), "{prompt}");
}

#[test]
fn clean_exit_without_terminal_marker_fails_and_does_not_advance_watermark() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let stub = write_shell_stub(&sb, "empty-audit.sh", "cat >/dev/null\nexit 0");
    configure_audit_command(&sb, &stub, "");
    let out = sb.run(&["audit", "run"]);
    let refusal = refused(&out);
    assert_eq!(refusal["run"]["status"], "failed");
    assert_eq!(
        refusal["run"]["error"],
        "provider exited 0 without a terminal SECOND_BRAIN_AUDIT_RESULT marker"
    );
    assert!(!sb.state().join("audit/state.json").is_file());
}

#[test]
fn clean_terminal_marker_succeeds_and_timer_output_hides_sensitive_configuration() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let secret = "secret-extra-argument";
    let stub = write_shell_stub(
        &sb,
        "clean-audit.sh",
        "cat >/dev/null\nprintf '%s\\n' 'SECOND_BRAIN_AUDIT_RESULT: {\"outcome\":\"clean\",\"summary\":\"No semantic drift found.\"}'\nexit 0",
    );
    configure_audit_command(&sb, &stub, &format!("extra_args = [\"{secret}\"]\n"));
    let out = ok(&sb.run(&["audit", "--trigger", "timer"]));
    assert_eq!(out["status"], "clean");
    assert!(out.get("effective").is_none());
    assert!(out.get("run").is_none());
    assert!(!out.to_string().contains(secret));
    let status = ok(&sb.run(&["audit", "status"]));
    assert!(!status.to_string().contains(secret));
    assert!(!status.to_string().contains("extra_args"));
    let providers = ok(&sb.run(&["audit", "providers"]));
    assert!(!providers.to_string().contains(secret));
}

#[test]
fn dry_run_does_not_write_metrics_or_audit_state() {
    let sb = audit_sandbox();
    let metrics = sb.state().join("metrics.sqlite");
    let audit_dir = sb.state().join("audit");
    if audit_dir.exists() {
        fs::remove_dir_all(&audit_dir).unwrap();
    }
    if metrics.exists() {
        fs::remove_file(&metrics).unwrap();
    }
    let out = ok(&sb.run(&["audit", "--dry-run"]));
    assert_eq!(out["dry_run"], true);
    assert!(!metrics.exists(), "dry-run wrote metrics.sqlite");
    assert!(!audit_dir.exists(), "dry-run wrote audit state");
}

#[test]
fn bare_child_propose_uses_the_audited_vault_and_state() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let vault2 = sb.root().join("vault2");
    let state2 = sb.root().join("state2");
    let init = sb
        .raw()
        .args(["--json", "--state"])
        .arg(&state2)
        .args(["init-vault"])
        .arg(&vault2)
        .output()
        .unwrap();
    ok(&init);
    let indexed = sb
        .raw()
        .args(["--json", "--session", "alt-index", "--vault"])
        .arg(&vault2)
        .arg("--state")
        .arg(&state2)
        .arg("index")
        .output()
        .unwrap();
    ok(&indexed);

    let request_json = format!(
        "{{\"request_id\":\"audit-alt-proposal\",\"reason\":\"Audit must use the exact Vault\",\"changes\":[{{\"kind\":\"put\",\"path\":\"Notes/audit-alt.md\",\"revision\":null,\"text\":\"{}\"}}]}}",
        note_text("Audit Alt", "The exact audited Vault.")
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
    );
    let body = format!(
        "cat >/dev/null\nprintf '%s' '{request}' | {bin} --json --session audit-child propose - >/dev/null 2>{err}\ncode=$?\nif [ \"$code\" -ne 0 ]; then cat {err} >&2; exit \"$code\"; fi\nprintf '%s\\n' 'SECOND_BRAIN_AUDIT_RESULT: {{\"outcome\":\"proposed\",\"proposals\":[\"audit-alt-proposal\"],\"summary\":\"Submitted the exact-Vault proposal.\"}}'\nexit 0",
        request = request_json.replace('\'', "'\\''"),
        bin = shell_quote(&sb.bin),
        err = shell_quote(&sb.root().join("alt-child-error.log")),
    );
    let stub = write_shell_stub(&sb, "alt-audit.sh", &body);
    configure_audit_command(&sb, &stub, "");
    let out = sb
        .raw()
        .args(["--config"])
        .arg(sb.config())
        .args(["--json", "--session", "audit-parent", "--vault"])
        .arg(&vault2)
        .arg("--state")
        .arg(&state2)
        .args(["audit", "run"])
        .output()
        .unwrap();
    let result = ok(&out);
    assert_eq!(result["status"], "proposed", "{result}");
    let shown = sb
        .raw()
        .args(["--json", "--session", "alt-show", "--vault"])
        .arg(&vault2)
        .arg("--state")
        .arg(&state2)
        .args(["proposals", "show", "audit-alt-proposal"])
        .output()
        .unwrap();
    let shown = ok(&shown);
    assert_eq!(shown["manifest"]["manual_review"], true);
    assert!(shown["manifest"]["audit_run_id"].is_string());
    let wrong = sb.run(&["proposals", "show", "audit-alt-proposal"]);
    assert_eq!(
        wrong.status.code(),
        Some(1),
        "the proposal reached the default Vault"
    );
}

#[test]
fn timed_out_process_group_is_killed_and_the_lock_is_released() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let stub = write_shell_stub(&sb, "hanging-audit.sh", "sleep 30 &\nsleep 30\nexit 0");
    configure_audit_command(&sb, &stub, "");
    let config = load_config(&sb);
    let request = AuditRunRequest {
        timeout_secs: Some(1),
        config_path: Some(sb.config()),
        ..AuditRunRequest::default()
    };
    let started = std::time::Instant::now();
    let outcome = audit::run(&config, &request).unwrap();
    let elapsed = started.elapsed();
    assert_eq!(outcome.run.status, AuditStatus::Failed);
    assert!(
        outcome.run.error.as_deref().unwrap().contains("timed out"),
        "{:?}",
        outcome.run
    );
    assert!(
        elapsed < std::time::Duration::from_secs(8),
        "audit hung for {elapsed:?}"
    );
    assert!(
        !audit::is_running(&sb.state()),
        "the audit lock remains held"
    );
    assert!(!sb.state().join("audit/state.json").is_file());
}

#[test]
fn proposal_replay_with_different_review_routing_conflicts() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let req = request(
        "review-routing-replay",
        "Notes/review-routing.md",
        Value::Null,
        &note_text("Review Routing", "A replayed proposal."),
    )
    .to_string();
    assert_eq!(
        ok(&sb.run_stdin(&["propose", "--manual-review", "-"], &req))["status"],
        "proposed"
    );
    let replay = sb.run_stdin(&["propose", "-"], &req);
    let refusal = refused(&replay);
    assert_eq!(refusal["code"], "request_conflict");
    assert!(
        refusal["detail"]
            .as_str()
            .unwrap()
            .contains("different review routing")
    );
}

#[test]
fn proposals_for_audit_run_is_exact_and_survives_settlement() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let req = request(
        "audit-attributed",
        "Notes/audit-attributed.md",
        Value::Null,
        &note_text("Audit Attributed", "An audit-attributed proposal."),
    )
    .to_string();
    let mut child = sb
        .cmd()
        .env("SECOND_BRAIN_AUDIT", "1")
        .env("SECOND_BRAIN_AUDIT_RUN_ID", "run-attribution")
        .args(["propose", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(req.as_bytes())
        .unwrap();
    assert_eq!(ok(&child.wait_with_output().unwrap())["status"], "proposed");
    let other = request(
        "concurrent-proposal",
        "Notes/concurrent.md",
        Value::Null,
        &note_text("Concurrent", "A concurrent non-audit proposal."),
    )
    .to_string();
    assert_eq!(
        ok(&sb.run_stdin(&["propose", "--manual-review", "-"], &other))["status"],
        "proposed"
    );
    let core = core(&sb);
    let before = proposals::proposals_for_audit_run(&core, "run-attribution").unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].request_id, "audit-attributed");
    let outcome =
        proposals::approve_proposal(&core, "audit-attributed", sb_core::turn::ApprovedVia::Tty)
            .unwrap();
    assert!(matches!(outcome, Outcome::Committed(_)), "{outcome:?}");
    let after = proposals::proposals_for_audit_run(&core, "run-attribution").unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].request_id, "audit-attributed");
    assert_eq!(after[0].state, "committed");
    let message = sb.git(&sb.vault(), &["log", "-1", "--format=%B"]);
    for trailer in [
        "Audit-Run-Id: run-attribution",
        "Approved: tty",
        "Proposal-Id: audit-attributed",
    ] {
        assert!(message.contains(trailer), "{message}");
    }
}

#[test]
fn more_than_thirty_vault_commits_advance_only_to_the_thirtieth_covered_commit() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let stub = write_shell_stub(
        &sb,
        "bounded-clean-audit.sh",
        "cat >/dev/null\nprintf '%s\\n' 'SECOND_BRAIN_AUDIT_RESULT: {\"outcome\":\"clean\",\"summary\":\"No semantic drift found.\"}'\nexit 0",
    );
    configure_audit_command(&sb, &stub, "");
    assert_eq!(ok(&sb.run(&["audit", "run"]))["status"], "clean");
    fs::create_dir_all(sb.vault().join("Notes")).unwrap();
    let mut revisions = Vec::new();
    for index in 1..=31 {
        fs::write(
            sb.vault().join(format!("Notes/bounded-{index}.md")),
            note_text(&format!("Bounded {index}"), "A bounded coverage input."),
        )
        .unwrap();
        sb.commit_vault(&format!("bounded commit {index}"));
        revisions.push(
            sb.git(&sb.vault(), &["rev-parse", "HEAD"])
                .trim()
                .to_owned(),
        );
    }
    let head = revisions.last().unwrap().clone();
    assert_eq!(ok(&sb.run(&["audit", "run", "--force"]))["status"], "clean");
    let state: Value =
        serde_json::from_slice(&fs::read(sb.state().join("audit/state.json")).unwrap()).unwrap();
    assert_eq!(state["last_vault_head"], revisions[29]);
    assert_ne!(state["last_vault_head"], json!(head));
    assert_eq!(state["last_fingerprint"], Value::Null);
}

fn shell_quote_str(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn oversized_note(chars_per_section: usize) -> String {
    format!(
        "# Field Guide\n\nFlight procedures linked to [[Projects/acme-api/acme-api]].\n\n## Launch\n\n{}\n\n## Recovery\n\n{}\n",
        "Check the launch pressure. ".repeat(chars_per_section / 28 + 1),
        "Pack the recovery parachute. ".repeat(chars_per_section / 29 + 1)
    )
}

fn seed_structural_vault(sb: &Sandbox) {
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(sb.config())
        .unwrap();
    writeln!(config, "soft_doc_chars = 1000").unwrap();
    drop(config);

    fs::create_dir_all(sb.vault().join("Notes")).unwrap();
    fs::write(sb.vault().join("Notes/field-guide.md"), oversized_note(700)).unwrap();
    fs::write(
        sb.vault().join("Notes/flight-log.md"),
        "# Flight Log\n\nFlight record for [[Projects/acme-api/acme-api]].\n\nSee [[Notes/field-guide#Recovery]].\n",
    )
    .unwrap();
    fs::write(
        sb.vault().join("Notes/near-limit.md"),
        oversized_note(430).replace("Field Guide", "Near Limit"),
    )
    .unwrap();
    fs::write(
        sb.vault().join("Notes/crossing.md"),
        oversized_note(300).replace("Field Guide", "Crossing"),
    )
    .unwrap();

    let bench = sb.vault().join("Projects/acme-api/bench");
    fs::create_dir_all(&bench).unwrap();
    let names = ["alpha", "beta", "gamma", "delta", "epsilon", "zeta"];
    for (i, name) in names.iter().enumerate() {
        let next = names[(i + 1) % names.len()];
        fs::write(
            bench.join(format!("radio-{name}.md")),
            format!(
                "# Radio {name}\n\nBench note for [[Projects/acme-api/acme-api]].\n\nUse [[Projects/acme-api/bench/radio-{next}]].\n"
            ),
        )
        .unwrap();
    }
    sb.commit_vault("seed structural organization candidates");
    ok(&sb.run(&["index"]));
}

#[test]
fn organize_cli_prints_human_and_json_reports_and_validates_folder_minimum() {
    let sb = Sandbox::new();
    sb.init();
    seed_structural_vault(&sb);

    let human_out = sb
        .raw()
        .arg("--config")
        .arg(sb.config())
        .arg("organize")
        .output()
        .unwrap();
    assert_eq!(
        human_out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&human_out.stderr)
    );
    let human = String::from_utf8(human_out.stdout).unwrap();
    for needle in [
        "Split candidates:",
        "Notes/field-guide.md",
        "strategy: extract_topics",
        "inbound anchor callers:",
        "Notes/flight-log.md:5 occurrence 1 #Recovery",
        "Grouping candidates:",
        "subfolder_cluster in Projects/acme-api/bench",
        "suggested folder:",
        "connecting edges:",
        "direct link",
    ] {
        assert!(human.contains(needle), "{needle}\n{human}");
    }

    let json = ok(&sb.run(&["organize", "--near-limit", "--min-folder-notes", "3"]));
    assert_eq!(json["status"], "ok");
    let splits = json["split_plans"].as_array().unwrap();
    assert!(splits.iter().any(|p| p["path"] == "Notes/field-guide.md"));
    assert!(splits.iter().any(|p| p["path"] == "Notes/near-limit.md"));
    assert!(
        json["group_suggestions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["folder"] == "Projects/acme-api/bench" && g["kind"] == "subfolder_cluster")
    );
    let without_near = ok(&sb.run(&["organize"]));
    assert!(
        !without_near["split_plans"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["path"] == "Notes/near-limit.md")
    );

    let invalid = sb.run(&["organize", "--min-folder-notes", "2"]);
    assert_eq!(invalid.status.code(), Some(1));
    assert_eq!(stderr_json(&invalid)["code"], "invalid_request");
}

#[test]
fn audit_dry_run_includes_or_omits_structural_candidates_with_the_override() {
    let sb = Sandbox::new();
    sb.init();
    seed_structural_vault(&sb);
    let stub = write_shell_stub(
        &sb,
        "clean-organize-audit.sh",
        "cat >/dev/null\nprintf '%s\\n' 'SECOND_BRAIN_AUDIT_RESULT: {\"outcome\":\"clean\",\"summary\":\"No semantic drift found.\"}'\nexit 0",
    );
    configure_audit_command(&sb, &stub, "");

    let dry = ok(&sb.run(&["audit", "--dry-run"]));
    let prompt = dry["prompt"].as_str().unwrap();
    assert!(
        prompt.contains("## Structural organization candidates"),
        "{prompt}"
    );
    assert!(prompt.contains("Notes/field-guide.md"), "{prompt}");
    assert_eq!(dry["run"]["organize"], true);
    assert!(dry["run"]["split_candidates"].as_u64().unwrap() >= 1);
    assert!(dry["run"]["group_candidates"].as_u64().unwrap() >= 1);

    assert!(prompt.contains("Anchor callers") && prompt.contains("Notes/flight-log.md:5"));
    assert!(
        prompt.contains("Notes/field-guide/launch.md")
            && prompt.contains("Notes/field-guide/recovery.md"),
        "{prompt}"
    );
    assert!(
        prompt.contains("Members (6):") && prompt.contains("Projects/acme-api/bench/radio-beta.md")
    );
    let off = ok(&sb.run(&["audit", "--dry-run", "--no-organize"]));
    let prompt = off["prompt"].as_str().unwrap();
    assert!(
        !prompt.contains("## Structural organization candidates"),
        "{prompt}"
    );
    assert!(!prompt.contains("subfolder clustering"), "{prompt}");
    assert_eq!(off["run"]["organize"], false);
    assert_eq!(off["run"]["split_candidates"], 0);
    assert_eq!(off["run"]["group_candidates"], 0);
}

const TWO_PROPOSALS: &str = r#"SECOND_BRAIN_AUDIT_RESULT: {"outcome":"proposed","proposals":["audit-factual-fix","audit-structural-fix"],"summary":"Submitted separate factual and structural proposals."}"#;

fn write_two_proposal_stub(sb: &Sandbox, terminal: &str) -> std::path::PathBuf {
    let factual = request(
        "audit-factual-fix",
        "Notes/audit-factual-fix.md",
        Value::Null,
        &note_text("Audit Factual Fix", "A verified factual audit fix."),
    )
    .to_string();
    let names = ["alpha", "beta", "gamma", "delta", "epsilon", "zeta"];
    let moves: Vec<Value> = names
        .iter()
        .map(|name| {
            let path = format!("Projects/acme-api/bench/radio-{name}.md");
            json!({
                "kind": "move",
                "path": path,
                "to": format!("Projects/acme-api/bench/radio/radio-{name}.md"),
                "revision": revision_of(&sb.vault().join(path)),
            })
        })
        .collect();
    let structural = json!({
        "request_id": "audit-structural-fix",
        "reason": "Move corroborated radio bench notes into their suggested subfolder",
        "changes": moves,
    })
    .to_string();
    let prompt = sb.root().join("two-proposal-prompt.txt");
    let body = format!(
        r##"cat > {prompt}
printf '%s' {factual} | {bin} --config {config} --json --session audit-two propose --manual-review - >/dev/null
printf '%s' {structural} | {bin} --config {config} --json --session audit-two propose --manual-review - >/dev/null
printf '%s\n' {terminal}
exit 0"##,
        terminal = shell_quote_str(terminal),
        prompt = shell_quote(&prompt),
        factual = shell_quote_str(&factual),
        structural = shell_quote_str(&structural),
        bin = shell_quote(&sb.bin),
        config = shell_quote(&sb.config()),
    );
    write_shell_stub(sb, "two-proposal-audit.sh", &body)
}

#[test]
fn audit_records_separate_factual_and_structural_proposals_and_candidate_fingerprint() {
    let sb = Sandbox::new();
    sb.init();
    seed_structural_vault(&sb);
    let stub = write_two_proposal_stub(&sb, TWO_PROPOSALS);
    configure_audit_command(&sb, &stub, "");

    let out = ok(&sb.run(&["audit", "run"]));
    assert_eq!(out["status"], "proposed");
    assert_eq!(out["run"]["organize"], true);
    assert!(out["run"]["split_candidates"].as_u64().unwrap() >= 1);
    assert!(out["run"]["group_candidates"].as_u64().unwrap() >= 1);
    let mut created: Vec<_> = out["run"]["proposals_created"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap().to_owned())
        .collect();
    created.sort();
    assert_eq!(created, ["audit-factual-fix", "audit-structural-fix"]);
    let run_id = out["run"]["id"].as_str().unwrap();
    for id in ["audit-factual-fix", "audit-structural-fix"] {
        let shown = ok(&sb.run(&["proposals", "show", id]));
        assert_eq!(shown["manifest"]["manual_review"], true);
        assert_eq!(shown["manifest"]["audit_run_id"], run_id);
    }
    let prompt = fs::read_to_string(sb.root().join("two-proposal-prompt.txt")).unwrap();
    assert!(prompt.contains("## Structural organization candidates"));
    assert!(prompt.contains("zero information loss"));
    assert!(prompt.contains("up to 2 requests total"));

    let dry = |flag| ok(&sb.run(&["audit", "--dry-run", "--force", flag]));
    let before = dry("--organize");
    let off_before = dry("--no-organize");
    let db = rusqlite::Connection::open(sb.state().join("search.sqlite")).unwrap();
    assert_eq!(db.execute(
        "UPDATE edges SET anchor = 'Launch' WHERE source = 'Notes/flight-log.md' AND anchor = 'Recovery'",
        [],
    ).unwrap(), 1);
    let after = dry("--organize");
    let off_after = dry("--no-organize");
    assert_eq!(before["run"]["vault_head"], after["run"]["vault_head"]);
    assert_eq!(
        off_before["run"]["fingerprint"],
        off_after["run"]["fingerprint"]
    );
    assert_ne!(before["run"]["fingerprint"], after["run"]["fingerprint"]);
    assert!(
        before["prompt"]
            .as_str()
            .unwrap()
            .contains("Notes/flight-log.md:5 occurrence 2 #Recovery")
    );
    assert!(
        after["prompt"]
            .as_str()
            .unwrap()
            .contains("Notes/flight-log.md:5 occurrence 2 #Launch")
    );
}

#[test]
fn audit_configure_persists_and_merges_the_organize_override() {
    let sb = audit_sandbox();
    let out = ok(&sb.run(&[
        "audit",
        "configure",
        "--scope",
        "full",
        "--organize",
        "false",
    ]));
    assert_eq!(out["status"], "configured");
    assert_eq!(out["settings"]["organize"], false);
    assert_eq!(out["effective"]["organize"], false);
    let saved: Value =
        serde_json::from_slice(&fs::read(sb.state().join("audit/settings.json")).unwrap()).unwrap();
    assert_eq!(saved["organize"], false);
    assert_eq!(saved["scope"], "full");

    let out = ok(&sb.run(&[
        "audit",
        "configure",
        "--model",
        "model-1",
        "--organize",
        "true",
    ]));
    assert_eq!(out["settings"]["organize"], true);
    assert_eq!(out["settings"]["scope"], "full");
    assert_eq!(out["settings"]["model"], "model-1");
    assert_eq!(out["effective"]["organize"], true);
}

#[test]
fn audit_requires_a_final_proposed_marker_naming_every_attributed_proposal() {
    for terminal in [
        r#"SECOND_BRAIN_AUDIT_RESULT: {"outcome":"proposed","proposals":["audit-factual-fix"]}"#,
        r#"SECOND_BRAIN_AUDIT_RESULT: {"outcome":"proposed","proposals":["audit-factual-fix","audit-structural-fix","audit-factual-fix"]}"#,
        "Submitted the proposals.",
        r#"SECOND_BRAIN_AUDIT_RESULT: {"outcome":"clean","proposals":["audit-factual-fix","audit-structural-fix"],"summary":"Clean."}"#,
        &format!("{TWO_PROPOSALS}\n{TWO_PROPOSALS}"),
        &format!("{TWO_PROPOSALS}\nUnverified follow-up."),
    ] {
        let sb = Sandbox::new();
        sb.init();
        seed_structural_vault(&sb);
        let stub = write_two_proposal_stub(&sb, terminal);
        configure_audit_command(&sb, &stub, "");
        let out = refused(&sb.run(&["audit", "run"]));
        assert_eq!(out["run"]["status"], "failed", "{terminal}");
        assert_eq!(
            out["run"]["proposals_created"],
            json!(["audit-factual-fix", "audit-structural-fix"])
        );
        assert!(!sb.state().join("audit/state.json").exists());
    }
}

#[test]
fn omitted_structural_candidates_leave_the_next_incremental_audit_eligible() {
    let sb = Sandbox::new();
    sb.init();
    seed_structural_vault(&sb);
    for i in 0..7 {
        fs::write(
            sb.vault().join(format!("Notes/guide-{i}.md")),
            oversized_note(700).replace("Field Guide", &format!("Guide {i}")),
        )
        .unwrap();
    }
    sb.commit_vault("add seven structural candidates");
    let stub = write_shell_stub(
        &sb,
        "clean.sh",
        r#"cat >/dev/null
printf '%s\n' 'SECOND_BRAIN_AUDIT_RESULT: {"outcome":"clean","summary":"Reviewed the excerpt."}'"#,
    );
    configure_audit_command(&sb, &stub, "");
    let run = ok(&sb.run(&["audit", "run"]));
    assert_eq!(run["status"], "clean");
    let mut watermark = audit::load_watermark(&sb.state()).unwrap();
    assert!(watermark.last_fingerprint.is_none());
    watermark.last_fingerprint = Some(run["run"]["fingerprint"].as_str().unwrap().to_owned());
    fs::write(
        sb.state().join("audit/state.json"),
        serde_json::to_vec(&watermark).unwrap(),
    )
    .unwrap();
    let next = ok(&sb.run(&["audit", "--dry-run"]));
    assert_eq!(next["would_skip"], false);
    let omitted = next["run"]["split_candidates"].as_u64().unwrap() - 6;
    assert!(omitted >= 2);
    assert!(
        next["prompt"]
            .as_str()
            .unwrap()
            .contains(&format!("{omitted} further split reviews"))
    );
}

#[test]
fn verified_timers_alone_rotate_the_bounded_prompt_even_after_history_is_pruned() {
    let sb = Sandbox::new();
    sb.init();
    seed_structural_vault(&sb);
    for i in 0..8 {
        fs::write(
            sb.vault().join(format!("Notes/volume-{i}.md")),
            oversized_note(850 + i * 80).replace("Field Guide", &format!("Volume {i}")),
        )
        .unwrap();
    }
    sb.commit_vault("Add a backlog of independent handbooks");
    let file = sb.root().join("seen");
    let command = |success: bool| {
        let result = if success {
            r#"printf '%s\n' 'SECOND_BRAIN_AUDIT_RESULT: {"outcome":"clean","summary":"No safe edits."}'"#
        } else {
            "exit 1"
        };
        write_shell_stub(
            &sb,
            "pages.sh",
            &format!("cat > {}\n{result}", shell_quote(&file)),
        )
    };
    configure_audit_command(&sb, &command(true), "max_history = 1");
    let timer = || sb.run(&["audit", "--trigger", "timer"]);
    let page = || {
        fs::read_to_string(&file)
            .unwrap()
            .split_once("## Structural organization candidates")
            .unwrap()
            .1
            .to_owned()
    };
    assert_eq!(ok(&timer())["maintenance"]["page"], 0);
    let first = page();
    assert!(first.contains("- Notes/volume-7.md:") && !first.contains("- Notes/volume-0.md:"));
    ok(&sb.run(&["audit", "--force"]));
    ok(&sb.run(&["audit", "--trigger", "timer", "--dry-run"]));
    command(false);
    assert_eq!(refused(&timer())["maintenance"]["page"], 1);
    let second = page();
    assert!(second.contains("- Notes/volume-0.md:") && !second.contains("- Notes/near-limit.md:"));
    command(true);
    let retry = ok(&timer());
    assert_eq!(retry["maintenance"]["page"], 1);
    assert_eq!(page(), second);
    let status = ok(&sb.run(&["audit", "status"]));
    assert_eq!(status["runs"].as_array().unwrap().len(), 1);
    assert_eq!(
        audit::load_watermark(&sb.state()).unwrap().next_timer_page,
        2
    );
}

#[test]
fn audit_configure_manages_provider_settings_and_enabled_pool() {
    let sb = audit_sandbox();
    let out = ok(&sb.run(&[
        "audit",
        "configure",
        "--for-provider",
        "custom",
        "--model",
        "saved-custom",
        "--effort",
        "ultra",
        "--fast",
        "true",
        "--ultracode",
        "false",
        "--enable-provider",
        "custom",
    ]));
    assert_eq!(out["status"], "configured");
    let custom = &out["settings"]["provider_settings"]["custom"];
    assert_eq!(custom["model"], "saved-custom");
    assert_eq!(custom["effort"], "ultra");
    assert_eq!(custom["fast"], true);
    assert_eq!(custom["ultracode"], false);
    let enabled = out["settings"]["enabled_providers"].as_array().unwrap();
    assert_eq!(
        enabled
            .iter()
            .filter(|provider| provider.as_str() == Some("custom"))
            .count(),
        1
    );

    let out = ok(&sb.run(&[
        "audit",
        "configure",
        "--provider",
        "custom",
        "--disable-provider",
        "custom",
    ]));
    assert_eq!(out["settings"]["provider"], "auto");
    assert!(
        !out["settings"]["enabled_providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|provider| provider == "custom")
    );
    let out = ok(&sb.run(&["audit", "configure", "--reset-providers"]));
    assert_eq!(out["settings"]["enabled_providers"], Value::Null);

    let out = ok(&sb.run(&[
        "audit",
        "configure",
        "--for-provider",
        "custom",
        "--clear-model",
        "--clear-effort",
        "--clear-fast",
        "--clear-ultracode",
    ]));
    assert!(
        out["settings"]["provider_settings"]
            .as_object()
            .map(|settings| !settings.contains_key("custom"))
            .unwrap_or(true)
    );

    for args in [
        vec![
            "audit",
            "configure",
            "--for-provider",
            "devin",
            "--effort",
            "low",
        ],
        vec![
            "audit",
            "configure",
            "--for-provider",
            "claude-code",
            "--effort",
            "ultra",
        ],
        vec!["audit", "configure", "--for-provider", "auto"],
    ] {
        let out = sb.run(&args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert_eq!(stderr_json(&out)["code"], "invalid_request", "{args:?}");
    }
}

#[test]
fn audit_run_one_shot_options_override_saved_provider_settings() {
    let sb = audit_sandbox();
    ok(&sb.run(&[
        "audit",
        "configure",
        "--for-provider",
        "custom",
        "--model",
        "saved-custom",
        "--fast",
        "false",
        "--ultracode",
        "true",
    ]));

    let saved = ok(&sb.run(&["audit", "--dry-run", "--force", "--provider", "custom"]));
    assert_eq!(saved["run"]["model"], "saved-custom");
    assert_eq!(saved["run"]["fast"], false);
    assert_eq!(saved["run"]["ultracode"], true);
    assert_eq!(saved["effective"]["model"], "saved-custom");
    assert_eq!(saved["effective"]["fast"], false);
    assert_eq!(saved["effective"]["ultracode"], true);

    let one_shot = ok(&sb.run(&[
        "audit",
        "--dry-run",
        "--force",
        "--provider",
        "custom",
        "--model",
        "one-shot-model",
        "--fast",
        "--no-ultracode",
    ]));
    assert_eq!(one_shot["run"]["model"], "one-shot-model");
    assert_eq!(one_shot["run"]["fast"], true);
    assert_eq!(one_shot["run"]["ultracode"], false);
    assert_eq!(one_shot["effective"]["model"], "one-shot-model");
    assert_eq!(one_shot["effective"]["fast"], true);
    assert_eq!(one_shot["effective"]["ultracode"], false);
}

#[test]
fn audit_providers_reports_active_pool_and_catalogs() {
    let sb = audit_sandbox();
    let out = ok(&sb.run(&["audit", "providers"]));
    assert!(
        out["active_providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|provider| provider == "custom"),
        "{out}"
    );
    assert!(out["catalogs"].as_object().unwrap().contains_key("custom"));
    assert_eq!(out["models_refreshed_at"], Value::Null);
    assert!(
        out["catalogs"]["custom"]["capabilities"]["supports_fast"]
            .as_bool()
            .unwrap()
    );
}

#[test]
fn audit_providers_refresh_caches_discovered_models_privately() {
    let sb = audit_sandbox();
    let bin_dir = sb.root().join("provider-bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let write_script = |name: &str, body: &str| {
        let path = bin_dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    };
    write_script(
        "devin",
        r#"printf '%s\n' '{"families":[{"variants":[{"model_uid":"model-alpha","label":"Model Alpha","cost_tier":"Free"},{"model_uid":"--inject","label":"Bad"}]}]}'"#,
    );
    write_script(
        "opencode",
        "printf '%s\\n' 'model-one' '--inject' 'model-four'",
    );
    write_script("agy", "echo 'sign in required' >&2\nexit 1");
    let mut command = sb.cmd();
    let inherited_path = std::env::var_os("PATH").unwrap_or_default();
    command.env(
        "PATH",
        format!(
            "{}:{}",
            bin_dir.display(),
            std::path::Path::new(&inherited_path).display()
        ),
    );
    let out = command
        .args(["audit", "providers", "--refresh"])
        .output()
        .unwrap();
    let out = ok(&out);
    assert!(out["models_refreshed_at"].is_string(), "{out}");
    let devin_models = out["catalogs"]["devin"]["models"].as_array().unwrap();
    assert!(
        devin_models
            .iter()
            .any(|model| model["id"] == "model-alpha" && model["label"] == "Model Alpha (Free)"),
        "{devin_models:?}"
    );
    assert!(!devin_models.iter().any(|model| model["id"] == "--inject"));
    let opencode_models = out["catalogs"]["opencode"]["models"].as_array().unwrap();
    assert!(
        opencode_models
            .iter()
            .any(|model| model["id"] == "model-one"),
        "{opencode_models:?}"
    );
    assert!(
        !opencode_models
            .iter()
            .any(|model| model["id"] == "--inject")
    );
    assert_eq!(
        out["catalogs"]["antigravity"]["note"],
        "provider sign-in required to list models"
    );
    let cache = sb.state().join("audit/models-cache.json");
    assert_eq!(
        fs::metadata(&cache).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(sb.state().join("audit/models.lock").is_file());
}

#[test]
fn audit_opencode_cross_field_options_validate_after_resolution_and_one_shot_overrides() {
    let sb = audit_sandbox();
    let bin_dir = sb.root().join("opencode-bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let opencode = bin_dir.join("opencode");
    fs::write(&opencode, "#!/bin/sh\ncat >/dev/null\n").unwrap();
    fs::set_permissions(&opencode, fs::Permissions::from_mode(0o755)).unwrap();
    let mut config_text = fs::read_to_string(sb.config()).unwrap();
    config_text = config_text.replace(
        "provider = \"custom\"",
        "provider = \"custom\"\nmodel = \"vendor/model\"",
    );
    config_text.push_str("\n[audit.providers.opencode]\neffort = \"high\"\n");
    fs::write(sb.config(), config_text).unwrap();
    let inherited_path = std::env::var_os("PATH").unwrap_or_default();
    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::path::Path::new(&inherited_path).display()
    );
    let mut command = sb.cmd();
    command.env("PATH", &path);
    let resolved = command
        .args(["audit", "run", "--dry-run", "--provider", "opencode"])
        .output()
        .unwrap();
    let resolved = ok(&resolved);
    assert_eq!(resolved["effective"]["model"], "vendor/model");
    assert_eq!(resolved["effective"]["effort"], "high");

    ok(&sb.run(&[
        "audit",
        "configure",
        "--for-provider",
        "opencode",
        "--model",
        "vendor/model#low",
    ]));
    let mut command = sb.cmd();
    command.env("PATH", &path);
    let overridden = command
        .args([
            "audit",
            "run",
            "--dry-run",
            "--provider",
            "opencode",
            "--model",
            "vendor/model",
            "--effort",
            "high",
        ])
        .output()
        .unwrap();
    let overridden = ok(&overridden);
    assert_eq!(overridden["effective"]["model"], "vendor/model");
    assert_eq!(overridden["effective"]["effort"], "high");
}

#[test]
fn audit_cli_status_providers_and_configure_project_the_same_effective_options() {
    let sb = audit_sandbox();
    let mut config_text = fs::read_to_string(sb.config()).unwrap();
    config_text = config_text.replace("provider = \"custom\"", "provider = \"codex\"");
    config_text = config_text.replace("command = [", "model = \"global\"\ncommand = [");
    config_text.push_str("\n[audit.providers.codex]\nmodel = \"specific\"\nfast = true\n");
    fs::write(sb.config(), config_text).unwrap();
    for args in [
        vec!["audit", "providers", "--json"],
        vec!["audit", "status", "--json"],
        vec!["audit", "configure", "--json"],
    ] {
        let out = ok(&sb.run(&args));
        assert_eq!(out["effective"]["model"], "specific", "{args:?}: {out}");
        assert_eq!(out["effective"]["fast"], true, "{args:?}: {out}");
    }
}
