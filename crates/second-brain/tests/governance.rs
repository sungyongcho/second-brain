//! Governance, observability and the full MCP registry through the compiled binary, under an
//! isolated `HOME`: `propose`, `proposals`, `withdraw`, the human-presence guard of `approve`,
//! `reject` and `ui`, `status`, `metrics.sqlite` privacy, the `full` profile and the
//! `docs/mcp-tools.md` drift pin.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use sb_core::vault::revision;
use sb_testkit::{TempVault, corpus_dir, workspace_root};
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
    fn indexed() -> Env {
        let src = tempfile::tempdir().unwrap();
        copy_tree(&corpus_dir(), src.path());
        fs::remove_file(src.path().join("manifest.json")).unwrap();
        let env = Env {
            vault: TempVault::materialize(src.path()),
            state: tempfile::tempdir().unwrap(),
        };
        ok(&env.run(&["index"]));
        env
    }

    fn root(&self) -> PathBuf {
        fs::canonicalize(self.vault.path()).unwrap()
    }

    fn state_dir(&self) -> PathBuf {
        self.state.path().join("state")
    }

    fn base(&self) -> Command {
        let mut cmd = self.vault.env().command(BIN);
        cmd.arg("--vault")
            .arg(self.root())
            .arg("--state")
            .arg(self.state_dir())
            .arg("--session")
            .arg("gov-test");
        cmd
    }

    fn command(&self) -> Command {
        let mut cmd = self.base();
        cmd.arg("--json");
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn run_text(&self, args: &[&str]) -> Output {
        self.base().args(args).output().unwrap()
    }

    fn rev(&self, path: &str) -> String {
        revision(&fs::read(self.root().join(path)).unwrap())
    }

    // Create the schema outside the event budget and keep the WAL open across CLI calls.
    fn open_metrics(&self) -> rusqlite::Connection {
        sb_core::storage::Storage::for_vault(&self.state_dir(), &self.root())
            .unwrap()
            .open(sb_core::storage::Db::Metrics)
            .unwrap()
    }

    fn mcp(&self, args: &[&str], lines: &[String]) -> (Vec<Value>, Output) {
        let mut child = self
            .command()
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
        let responses = out
            .stdout
            .split(|b| *b == b'\n')
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_slice(l).unwrap())
            .collect();
        (responses, out)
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

fn refused(out: &Output) -> Value {
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let value = stdout(out);
    assert_eq!(value["status"], "refused", "{value}");
    value
}

const LONE: &str = "Notes/foo-bar-identifier.md";

fn deletion(env: &Env, id: &str) -> Value {
    json!({
        "request_id": id,
        "reason": "Remove the identifier note",
        "changes": [{"kind": "delete", "path": LONE, "revision": env.rev(LONE)}]
    })
}

#[test]
fn cli_withdraws_a_refused_write_without_a_proposal() {
    let env = Env::indexed();
    refused(&env.run(&["write", &deletion(&env, "plain").to_string()]));
    let result = ok(&env.run(&["withdraw", "plain", "Keep the note"]));
    assert_eq!(result["status"], "withdrawn");
    assert_eq!(result["reason"], "Keep the note");
    assert_eq!(result["paths"], json!([LONE]));
}

#[test]
fn propose_list_show_and_withdraw_on_the_command_line() {
    let env = Env::indexed();
    // A gated write is refused; propose stores it.
    let refusal = refused(&env.run(&["write", &deletion(&env, "req-cli").to_string()]));
    assert_eq!(refusal["code"], "approval_required");
    let proposed = ok(&env.run(&["propose", &deletion(&env, "req-cli").to_string()]));
    assert_eq!(proposed["status"], "proposed");
    assert_eq!(
        proposed["next_step"],
        "Ask the human owner to review `second-brain proposals show req-cli` and approve in an \
         interactive terminal or `second-brain ui`."
    );
    // A routine change set needs no proposal.
    let routine = json!({
        "request_id": "req-routine",
        "reason": "Add a note",
        "changes": [{"kind": "put", "path": "Notes/fresh.md", "revision": null,
                     "text": "# Fresh\n\nA fresh note for [[System/System]].\n"}]
    });
    let refusal = refused(&env.run(&["propose", &routine.to_string()]));
    assert_eq!(refusal["code"], "approval_not_needed");
    assert_eq!(refusal["next_step"], "Use write directly.");

    let listed = ok(&env.run(&["proposals", "list"]));
    assert_eq!(listed["proposals"][0]["request_id"], "req-cli");
    assert_eq!(listed["proposals"][0]["approvals"][LONE][0], "deletion");
    let text = env.run_text(&["proposals"]);
    assert!(text.status.success());
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(
        text.contains("req-cli") && text.contains("deletion"),
        "{text}"
    );

    let shown = env.run_text(&["proposals", "show", "req-c", "--no-color"]);
    assert!(shown.status.success());
    let shown = String::from_utf8(shown.stdout).unwrap();
    assert!(shown.contains(&format!("--- a/{LONE}")), "{shown}");
    // The summary says what changes and why before the diff.
    let summary = shown.split("--- a/").next().unwrap();
    assert!(
        summary.contains("Changes  1 document deleted\n")
            && summary.contains(&format!("  Delete  {LONE}  (-"))
            && summary.contains(&format!(
                "  deletes, retires or blanks a document [deletion]: {LONE}\n"
            )),
        "{shown}"
    );
    assert!(shown.contains("+++ /dev/null"));
    assert!(!shown.contains('\x1b'), "no color");
    let json_show = ok(&env.run(&["proposals", "show", "req-cli"]));
    assert_eq!(json_show["manifest"]["version"], 1);

    // Another session cannot withdraw the proposal.
    let foreign = env
        .vault
        .env()
        .command(BIN)
        .arg("--vault")
        .arg(env.root())
        .arg("--state")
        .arg(env.state_dir())
        .args([
            "--session",
            "someone-else",
            "--json",
            "withdraw",
            "req-cli",
            "Not mine",
        ])
        .output()
        .unwrap();
    let foreign = refused(&foreign);
    assert_eq!(foreign["code"], "stale");
    assert!(
        foreign["detail"]
            .as_str()
            .unwrap()
            .contains("another session"),
        "{foreign}"
    );
    let withdrawn = ok(&env.run(&["withdraw", "req-cli", "Changed my mind"]));
    assert_eq!(withdrawn["status"], "withdrawn");
    assert_eq!(withdrawn["withdrawn_by"], "proposer");
    let none = ok(&env.run(&["proposals", "list"]));
    assert_eq!(none["proposals"], json!([]));
}

#[test]
fn approve_reject_and_ui_require_a_human_at_a_terminal() {
    let env = Env::indexed();
    ok(&env.run(&["propose", &deletion(&env, "req-human").to_string()]));
    // Spawned by a test, stdin and stdout are pipes: no terminal.
    let mut commands = vec![
        vec!["approve", "req-human"],
        vec!["approve", "--all"],
        vec!["reject", "req-human", "--reason", "No"],
    ];
    if cfg!(feature = "ui") {
        commands.push(vec!["ui"]);
    }
    for args in commands {
        let out = env.run(&args);
        let refusal = refused(&out);
        assert_eq!(refusal["code"], "human_presence_required", "{args:?}");
    }
    // An agent marker is named in the refusal.
    for marker in ["CLAUDECODE", "CODEX_THREAD_ID", "T3CODE_THREAD_ID", "CI"] {
        let out = env
            .command()
            .env(marker, "1")
            .args(["approve", "req-human"])
            .output()
            .unwrap();
        let refusal = refused(&out);
        assert_eq!(refusal["code"], "human_presence_required");
        assert!(
            refusal["detail"].as_str().unwrap().contains(marker),
            "{refusal}"
        );
    }
    for args in [vec!["approve"], vec!["approve", "--all", "req-human"]] {
        assert_eq!(env.run(&args).status.code(), Some(2));
    }
    // Nothing was decided.
    let listed = ok(&env.run(&["proposals", "list"]));
    assert_eq!(listed["proposals"][0]["state"], "pending");
    assert!(env.root().join(LONE).exists());
}

/// Naming a configured Vault by its path chooses the Vault, not its owner's rules: the
/// configuration of that Vault, and its state directory, stay in force. Another Vault takes
/// none of it.
#[test]
fn naming_the_vault_keeps_its_configuration() {
    let env = Env::indexed();
    let config = env
        .vault
        .env()
        .home()
        .join(".config/second-brain/config.toml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    let write_config = |vault: &Path| {
        fs::write(
            &config,
            format!(
                "vault_path = {:?}\nstate_path = {:?}\n\n[governance]\ngate_all_writes = true\n",
                vault,
                env.state_dir()
            ),
        )
        .unwrap();
    };
    let write = |id: &str| {
        let note = json!({"request_id": id, "reason": "Add a note", "changes": [{
            "kind": "put", "path": format!("Notes/{id}.md"), "revision": null,
            "text": "# Named\n\nA note written under a named Vault.\n\n[[PRINCIPAL]]\n"}]});
        let mut cmd = env.vault.env().command(BIN);
        cmd.arg("--vault").arg(env.root()).args(["--json", "write"]);
        cmd.arg(note.to_string()).output().unwrap()
    };
    write_config(&env.root());
    assert_eq!(refused(&write("held"))["code"], "approval_required");
    // The same Vault through another spelling of its path.
    let link = env.state.path().join("link");
    std::os::unix::fs::symlink(env.root(), &link).unwrap();
    write_config(&link);
    assert_eq!(refused(&write("held-too"))["code"], "approval_required");
    // A file that does not load may be the one: nothing is written past it.
    fs::write(&config, "vault_path = 3\n").unwrap();
    let broken = write("broken");
    assert!(!broken.status.success());
    let said = String::from_utf8_lossy(&[broken.stdout, broken.stderr].concat()).into_owned();
    assert!(said.contains("may configure this Vault"), "{said}");
    // The configuration of another Vault says nothing about this one.
    write_config(&env.state.path().join("elsewhere"));
    ok(&write("free"));
}

/// `status`, `health` and `context` count open followups by one liveness rule: a refusal left by
/// a process that has exited is not open work, a persistent session's refusal is.
#[cfg(unix)]
#[test]
fn status_health_and_context_agree_on_live_followups() {
    let env = Env::indexed();
    // A refusal from a short-lived shell: without --session the followup belongs to the shell's
    // process, which is gone once the shell exits (the trailing `exit` keeps sh from exec'ing).
    let out = env
        .vault
        .env()
        .command("sh")
        .arg("-c")
        .arg("\"$0\" --vault \"$1\" --state \"$2\" --json write \"$3\"; rc=$?; exit $rc")
        .arg(BIN)
        .arg(env.root())
        .arg(env.state_dir())
        .arg(deletion(&env, "req-gone").to_string())
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let counts = |env: &Env| {
        let status = ok(&env.run(&["status"]))["open_followups"]
            .as_i64()
            .unwrap();
        let health = ok(&env.run(&["health"]))["advisories"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|a| a["kind"] == "open_followups")
            .count() as i64;
        let context = ok(&env.run(&["context"]))["open_followups"]["total"]
            .as_i64()
            .unwrap();
        (status, health, context)
    };
    // Linux reads the shell's start time from /proc, so the exited shell's followup is not open
    // work. macOS has no /proc: the shell's identity is `ttl:<uuid>`, which only
    // `followup_ttl_days` reaps (sb_core::session), so that followup stays open in all three
    // until it ages out.
    let exited = if cfg!(target_os = "linux") { 0 } else { 1 };
    assert_eq!(counts(&env), (exited, exited, exited));
    // A persistent session's refusal stays open in all three.
    refused(&env.run(&["write", &deletion(&env, "req-kept").to_string()]));
    assert_eq!(counts(&env), (exited + 1, exited + 1, exited + 1));
}

#[test]
fn status_reports_in_json_and_text() {
    let env = Env::indexed();
    let _metrics = env.open_metrics();
    ok(&env.run(&["propose", &deletion(&env, "req-status").to_string()]));
    ok(&env.run(&["pull", "Notes/search-glossary.md"]));
    let report = ok(&env.run(&["status"]));
    assert_eq!(report["status"], "ok");
    assert!(
        report["versions"]["sqlite"]
            .as_str()
            .unwrap()
            .starts_with('3')
    );
    assert!(!report["versions"]["git"].as_str().unwrap().is_empty());
    assert_eq!(report["vault"]["settled_at_head"], true);
    assert_eq!(report["index"]["index_ready"], true);
    assert!(report["graph"]["nodes"].as_u64().unwrap() > 0);
    for key in ["edges", "orphan_notes", "broken_links"] {
        assert!(report["graph"][key].is_u64(), "{key}");
    }
    assert_eq!(report["pending_proposals"][0]["request_id"], "req-status");
    assert!(report["open_followups"].as_i64().unwrap() >= 1);
    assert!(report["usage"]["calls_7d"].as_i64().unwrap() >= 2);
    assert_eq!(
        report["usage"]["top_read"][0]["path"],
        "Notes/search-glossary.md"
    );
    assert!(!report["recent_commits"].as_array().unwrap().is_empty());
    assert_eq!(report["health"]["available"], true);
    assert!(report["health"]["errors"].is_u64());
    let text = env.run_text(&["status"]);
    assert!(
        text.status.success(),
        "{}",
        String::from_utf8_lossy(&text.stderr)
    );
    let text = String::from_utf8(text.stdout).unwrap();
    for needle in [
        "Vault",
        "Index",
        "Graph",
        "Governance",
        "1 pending proposals",
        "Health",
        "Usage",
        "Recent commits",
    ] {
        assert!(text.contains(needle), "{needle} missing:\n{text}");
    }
}

#[test]
fn metrics_never_store_queries_or_bodies() {
    let env = Env::indexed();
    let conn = env.open_metrics();
    let query = "zebracorn quasar lattice";
    ok(&env.run(&["--client", "Codex CLI", "search", query]));
    let pulled = ok(&env.run(&["pull", "Notes/search-glossary.md"]));
    let body = pulled["text"].as_str().unwrap().to_owned();
    let mut cells = Vec::new();
    for table in ["meta", "calls", "note_stats"] {
        let mut stmt = conn.prepare(&format!("SELECT * FROM {table}")).unwrap();
        let columns = stmt.column_count();
        let mut rows = stmt.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            for i in 0..columns {
                if let Ok(text) = row.get::<_, String>(i) {
                    cells.push(text);
                }
            }
        }
    }
    let all = cells.join("\n");
    assert!(
        !all.contains("zebracorn") && !all.contains("quasar"),
        "{all}"
    );
    let first_line = body.lines().find(|l| l.len() > 30).expect("a body line");
    assert!(!all.contains(first_line), "a body line leaked");
    let tools: Vec<(String, String, String)> = conn
        .prepare("SELECT transport, client, tool FROM calls ORDER BY tool")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        tools.contains(&("cli".into(), "codex".into(), "search".into())),
        "{tools:?}"
    );
    assert!(
        tools.contains(&("cli".into(), "cli".into(), "pull".into())),
        "{tools:?}"
    );
    let reads: i64 = conn
        .query_row(
            "SELECT read_count FROM note_stats WHERE path = 'Notes/search-glossary.md'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(reads, 1);
}

fn rpc(id: u64, method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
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
fn the_full_profile_serves_eleven_tools_and_round_trips_writes() {
    let env = Env::indexed();
    let conn = env.open_metrics();
    let note = json!({
        "request_id": "mcp-note",
        "reason": "Add a note over MCP",
        "changes": [{"kind": "put", "path": "Notes/over-mcp.md", "revision": null,
                     "text": "# Over MCP\n\nA note for [[System/System]] written through the stdio server.\n"}]
    });
    let (responses, out) = env.mcp(
        &[],
        &[
            rpc(
                1,
                "initialize",
                json!({"protocolVersion": "2025-06-18", "capabilities": {},
                       "clientInfo": {"name": "claude-code", "version": "1"}}),
            ),
            rpc(2, "tools/list", json!({})),
            call(3, "write", note),
            call(4, "write", deletion(&env, "mcp-del")),
            call(5, "propose", deletion(&env, "mcp-del")),
            call(
                6,
                "withdraw",
                json!({"request_id": "mcp-del", "reason": "Not now"}),
            ),
            call(
                7,
                "withdraw",
                json!({"request_id": "mcp-del", "reason": "Again"}),
            ),
            call(8, "propose", json!({"request_id": "x"})),
            call(9, "write", deletion(&env, "plain")),
            call(
                10,
                "withdraw",
                json!({"request_id":"plain", "reason":"Keep it"}),
            ),
        ],
    );
    assert!(out.status.success());
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let names: Vec<&str> = responses[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "search_vault",
            "list_documents",
            "pull_note",
            "context",
            "rules",
            "history",
            "health",
            "evidence",
            "write",
            "propose",
            "withdraw"
        ]
    );
    let (written, err) = payload(&responses[2]);
    assert!(!err, "{written}");
    assert_eq!(written["status"], "committed");
    let (gated, err) = payload(&responses[3]);
    assert!(err);
    assert_eq!(gated["code"], "approval_required");
    let (proposed, err) = payload(&responses[4]);
    assert!(!err, "{proposed}");
    assert_eq!(proposed["status"], "proposed");
    let (withdrawn, err) = payload(&responses[5]);
    assert!(!err, "{withdrawn}");
    assert_eq!(withdrawn["status"], "withdrawn");
    let (again, err) = payload(&responses[6]);
    assert!(err);
    assert_eq!(again["code"], "stale");
    let (bad, err) = payload(&responses[7]);
    assert!(err);
    assert_eq!(bad["code"], "invalid_request");
    let (plain, err) = payload(&responses[8]);
    assert!(err);
    assert_eq!(plain["code"], "approval_required");
    let (closed, err) = payload(&responses[9]);
    assert!(!err, "{closed}");
    assert_eq!(closed["reason"], "Keep it");
    assert_eq!(closed["paths"], json!([LONE]));
    assert!(env.root().join("Notes/over-mcp.md").exists());
    // Each call is counted under the client's normalized label.
    let counted: i64 = conn
        .query_row(
            "SELECT sum(calls) FROM calls WHERE transport = 'mcp_stdio' AND client = 'claude-code'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(counted, 8);
    // Beside the count stands what refused it or why it failed.
    let mut codes: Vec<String> = conn
        .prepare("SELECT outcome || ' ' || code FROM calls WHERE code <> ''")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    codes.sort();
    codes.dedup();
    assert_eq!(
        codes,
        [
            "error invalid_request",
            "refused approval_required",
            "refused stale"
        ]
    );
    // The read-only profile lists eight tools, and each says that it only reads, so a client that
    // asks before a tool with effects need not ask for it. The writing tools claim nothing.
    let listed = |args: &[&str]| -> Vec<Value> {
        let (responses, _) = env.mcp(args, &[rpc(1, "tools/list", json!({}))]);
        responses[0]["result"]["tools"].as_array().unwrap().clone()
    };
    let read_only = |tool: &Value| tool["annotations"]["readOnlyHint"] == true;
    let reads = listed(&["--profile", "read-only"]);
    assert_eq!(reads.len(), 8);
    assert!(reads.iter().all(read_only));
    let writes: Vec<Value> = listed(&[]).into_iter().filter(|t| !read_only(t)).collect();
    let names: Vec<&str> = writes.iter().filter_map(|t| t["name"].as_str()).collect();
    assert_eq!(names, ["write", "propose", "withdraw"]);
    assert!(writes.iter().all(|t| t.get("annotations").is_none()));
}

/// A request of the wrong shape hears what is wrong with it, and a small slip is no refusal.
#[test]
fn a_pull_answers_or_says_what_is_wrong() {
    let env = Env::indexed();
    let path = "Notes/search-glossary.md";
    let total = std::fs::read_to_string(env.root().join(path))
        .unwrap()
        .lines()
        .count();
    let ask = |arguments: Value| {
        let (responses, _) = env.mcp(&[], &[call(1, "pull_note", arguments)]);
        payload(&responses[0])
    };
    let (all, err) = ask(json!({"path": path, "start_line": 1, "end_line": 9000}));
    assert!(!err && all["end_line"] == total, "{all}");
    assert!(
        all["note"]
            .as_str()
            .unwrap()
            .contains(&format!("ends at line {total}"))
    );
    let (one, err) = ask(json!({"pulls": [{"path": path, "start_line": 1}]}));
    assert!(!err && one["results"][0]["end_line"] == 1, "{one}");
    for (arguments, says) in [
        (
            json!({"path": path, "end_line": 3}),
            "start_line is required",
        ),
        (
            json!({"path": path, "section": "Terms", "start_line": 1}),
            "path, section, start_line, which do not go together",
        ),
        (
            json!({"pulls": [{"path": path, "end_line": 3}]}),
            "pulls[0].start_line is required",
        ),
        (
            json!({"path": path, "lines": "1:3"}),
            "unknown argument lines",
        ),
    ] {
        let (wrong, err) = ask(arguments.clone());
        assert!(
            err && wrong["code"] == "invalid_request",
            "{arguments}: {wrong}"
        );
        let detail = wrong["detail"].as_str().unwrap();
        assert!(detail.contains(says), "{arguments}: {detail}");
    }
}

#[test]
fn docs_mcp_tools_md_matches_the_live_registry() {
    let out = Command::new(BIN).arg("mcp-docs").output().unwrap();
    assert!(out.status.success());
    let live = String::from_utf8(out.stdout).unwrap();
    let pinned = fs::read_to_string(workspace_root().join("docs/mcp-tools.md")).unwrap();
    assert!(
        live == pinned,
        "docs/mcp-tools.md drifted from the registry; run \
         `cargo run -p second-brain -- mcp-docs --output docs/mcp-tools.md`"
    );
    assert!(live.contains("all 11 tools"));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tools.md");
    let out = Command::new(BIN)
        .arg("mcp-docs")
        .arg("--output")
        .arg(&path)
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(fs::read_to_string(path).unwrap(), pinned);
}

/// Every accepted request id is a URL path segment the viewer can post to: `.` and `..`, which
/// every URL parser collapses (`/proposals/../approve` is `/approve`), are refused up front.
#[test]
fn dot_segment_request_ids_are_refused() {
    let env = Env::indexed();
    for id in [".", ".."] {
        for command in ["propose", "write"] {
            let out = env.run(&[command, &deletion(&env, id).to_string()]);
            assert_eq!(out.status.code(), Some(1), "{command} {id}");
            let err: Value = serde_json::from_slice(&out.stderr).unwrap();
            assert_eq!(err["code"], "invalid_request", "{command} {id}: {err}");
        }
    }
    assert!(
        ok(&env.run(&["proposals", "list"]))["proposals"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    // Ids that merely contain dots stay valid.
    let proposed = ok(&env.run(&["propose", &deletion(&env, "...").to_string()]));
    assert_eq!(proposed["status"], "proposed");
}

#[cfg(unix)]
#[test]
fn new_proposals_notify_once_and_survive_launch_errors() {
    use std::time::{Duration, Instant};
    let env = Env::indexed();
    let config = env.state.path().join("config.toml");
    let log = env.state.path().join("notifications");
    let configure = |args: Value| {
        fs::write(
            &config,
            format!(
                "vault_path = {:?}\n[governance]\non_proposal = {args}\n",
                env.root()
            ),
        )
        .unwrap()
    };
    configure(json!([
        "sh",
        "-c",
        "echo \"$SECOND_BRAIN_PROPOSAL_ID\" >> \"$1\"",
        "sh",
        log
    ]));
    let propose = |id| {
        ok(&env.run(&[
            "--config",
            config.to_str().unwrap(),
            "propose",
            &deletion(&env, id).to_string(),
        ]))
    };
    assert_eq!(propose("first")["on_proposal"], "started");
    let end = Instant::now() + Duration::from_secs(5);
    while fs::read_to_string(&log).unwrap_or_default().is_empty() {
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(10));
    }
    let replay = propose("first");
    assert_eq!(replay["replayed"], true);
    assert!(replay.get("on_proposal").is_none());
    assert_eq!(fs::read_to_string(log).unwrap(), "first\n");
    configure(json!(["/missing/proposal-notifier"]));
    assert!(
        propose("second")["on_proposal"]
            .as_str()
            .unwrap()
            .starts_with("not started: ")
    );
    assert_eq!(
        ok(&env.run(&["proposals", "show", "second"]))["state"],
        "pending"
    );
}

#[test]
fn writes_and_proposals_name_every_document_left_isolated() {
    let env = Env::indexed();
    let note = "Notes/new-identifier.md";
    let log = "Projects/acme-api/logs/2026-04-03-identifiers.md";
    let change = json!({
        "request_id": "unlinked", "reason": "Record an identifier decision",
        "changes": [
            {"kind":"put", "path":note, "revision":null,
             "text":"---\nsource: '[[PRINCIPAL]]'\n---\n# Identifier\n\nSee [[Notes/new-identifier]].\n"},
            {"kind":"put", "path":log, "revision":null,
             "text":"# Decision\n\nIdentifier decision.\n\n## Outcome\n\nReviewed `Notes/new-identifier.md`.\n"}
        ]
    });
    for command in ["write", "propose"] {
        let reply = refused(&env.run(&[command, &change.to_string()]));
        assert_eq!(reply["code"], "judged");
        assert_eq!(reply["paths"], json!([note, log]));
        for problem in reply["problems"].as_array().unwrap() {
            assert_eq!(problem["code"], "orphan_note");
            assert!(
                problem["detail"]
                    .as_str()
                    .unwrap()
                    .contains("same change set")
            );
        }
    }

    let mut connected = change;
    connected["request_id"] = json!("linked");
    connected["changes"][1]["text"] = json!(
        "# Decision\n\nIdentifier decision.\n\n## Outcome\n\nReviewed [[Notes/new-identifier]].\n"
    );
    ok(&env.run(&["write", &connected.to_string()]));
    let delete = json!({"request_id":"remove-event","reason":"Remove the event",
        "changes":[{"kind":"delete","path":log,"revision":env.rev(log)}]});
    let reply = refused(&env.run(&["propose", &delete.to_string()]));
    assert_eq!(reply["code"], "judged");
    assert_eq!(reply["paths"], json!([note]));
    assert_eq!(reply["problems"][0]["code"], "orphan_note");
}

#[test]
fn health_graph_and_edits_agree_on_existing_isolation() {
    let env = Env::indexed();
    let isolated = || {
        let health = ok(&env.run(&["health"]));
        let paths: Vec<String> = health["advisories"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|finding| finding["kind"] == "orphan_note")
            .map(|finding| finding["paths"][0].as_str().unwrap().to_owned())
            .collect();
        let status = ok(&env.run(&["status"]));
        assert_eq!(status["graph"]["orphan_notes"], json!(paths.len()));
        paths
    };
    let before = isolated();
    assert!(before.iter().any(|path| path == LONE));
    let life = json!({"request_id":"personal","reason":"Record a personal observation",
    "changes":[
        {"kind":"put","path":"Life/day.md","revision":null,"text":"# Day\n\nA personal observation.\n"},
        {"kind":"put","path":LONE,"revision":env.rev(LONE),"text":fs::read_to_string(env.root().join(LONE)).unwrap()}
    ]});
    ok(&env.run(&["write", &life.to_string()]));
    assert_eq!(isolated(), before);

    let mut edit = json!({"request_id":"edit","reason":"Explain the identifier",
        "changes":[{"kind":"put","path":LONE,"revision":env.rev(LONE),"text":"# Identifier\n\nA revised explanation.\n"}]});
    let reply = refused(&env.run(&["write", &edit.to_string()]));
    assert_eq!(reply["paths"], json!([LONE]));
    edit["request_id"] = json!("blank");
    edit["changes"][0]["text"] = json!("");
    let blank = refused(&env.run(&["propose", &edit.to_string()]));
    assert_eq!(blank["problems"][0]["code"], "orphan_note");
    edit["request_id"] = json!("connect");
    edit["changes"][0]["text"] = json!("# Identifier\n\nThe identifier follows [[PRINCIPAL]].\n");
    ok(&env.run(&["write", &edit.to_string()]));
    assert_eq!(
        isolated(),
        before
            .into_iter()
            .filter(|path| path != LONE)
            .collect::<Vec<_>>()
    );
}

#[test]
fn writes_and_proposals_judge_rule_parts_as_one_change_set() {
    let env = Env::indexed();
    let parent = "System/rules/shared.md";
    let part = "System/rules/shared/format.md";
    let body = "# Format\n\nName the author of a record.\n";
    let manifest = |paths: &[&str]| {
        format!(
            "---\nparts: [{}]\n---\n# Shared\n\nVault rules.\n",
            paths.join(", ")
        )
    };
    let put_parent = |paths: &[&str]| json!({"kind":"put","path":parent,"revision":env.rev(parent),"text":manifest(paths)});
    let put_part = |text: &str| json!({"kind":"put","path":part,"revision":null,"text":text});
    for (id, changes, code) in [
        ("missing", vec![put_parent(&[part])], "field_invalid"),
        ("unlisted", vec![put_part(body)], "field_missing"),
        (
            "twice",
            vec![put_parent(&[part, part]), put_part(body)],
            "field_invalid",
        ),
        (
            "foreign",
            vec![put_parent(&["System/rules/plans/format.md"])],
            "field_invalid",
        ),
        (
            "nested",
            vec![put_parent(&[part]), put_part(&manifest(&[]))],
            "field_invalid",
        ),
        (
            "title",
            vec![put_parent(&[part]), put_part("Bare paragraph.\n")],
            "title_missing",
        ),
        (
            "lead",
            vec![put_parent(&[part]), put_part("# Format\n")],
            "lead_missing",
        ),
        (
            "roles",
            vec![
                put_parent(&[part]),
                put_part(&format!("---\nroles: [logs]\n---\n{body}")),
            ],
            "field_invalid",
        ),
        (
            "roles-of-a-parent",
            vec![
                json!({"kind":"put","path":parent,"revision":env.rev(parent),
                "text":"---\nroles: [log]\n---\n# Shared\n\nVault rules.\n"}),
            ],
            "field_invalid",
        ),
    ] {
        let request = json!({"request_id": id, "reason":"Split shared rules", "changes":changes});
        for command in ["write", "propose"] {
            let reply = refused(&env.run(&[command, &request.to_string()]));
            assert_eq!(reply["code"], "judged", "{id}: {reply}");
            assert!(
                reply["problems"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|p| p["code"] == code),
                "{id}: {reply}"
            );
        }
    }
    let valid = json!({"request_id":"valid","reason":"Split shared rules",
        "changes":[put_parent(&[part]), put_part(body)]});
    let refusal = refused(&env.run(&["write", &valid.to_string()]));
    assert_eq!(refusal["code"], "approval_required");
    assert!(refusal["paths"].as_array().unwrap().contains(&json!(part)));
    assert_eq!(
        ok(&env.run(&["propose", &valid.to_string()]))["status"],
        "proposed"
    );

    fs::create_dir_all(env.root().join(part).parent().unwrap()).unwrap();
    fs::write(env.root().join(part), body).unwrap();
    fs::write(env.root().join(parent), manifest(&[part])).unwrap();
    env.vault.git(&["add", parent, part]);
    env.vault.git(&["commit", "-qm", "Split shared rules"]);
    let blank = json!({"request_id":"blank-part","reason":"Remove the format rules","changes":[
        put_parent(&[]), {"kind":"put","path":part,"revision":env.rev(part),"text":" "}]});
    for command in ["write", "propose"] {
        let reply = refused(&env.run(&[command, &blank.to_string()]));
        assert_eq!(reply["code"], "judged");
        assert!(
            reply["problems"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["path"] == part && p["code"] == "title_missing")
        );
    }
    let extra = "System/rules/shared/extra.txt";
    fs::write(env.root().join(extra), "Unexpected attachment.").unwrap();
    assert_eq!(ok(&env.run(&["index"]))["clean"], false);
    let health = ok(&env.run(&["health"]));
    assert!(
        health["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(
                |finding| finding["paths"] == json!([extra]) && finding["kind"] == "outside_layout"
            )
    );
}
