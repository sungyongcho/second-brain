//! Semantic drift audits, forced manual review, and the audit subprocess guardrails.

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
    let tools = responses[1]["result"]["tools"].as_array().unwrap();
    let mut names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        vec![
            "context",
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
    assert!(prompt.contains("up to 2 proposals total"));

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
        "Submitted the proposals.",
        r#"SECOND_BRAIN_AUDIT_RESULT: {"outcome":"clean","proposals":["audit-factual-fix","audit-structural-fix"],"summary":"Clean."}"#,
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
