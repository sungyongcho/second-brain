//! The stdio MCP server and the read CLI commands of the compiled binary, under an isolated
//! `HOME`.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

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
    /// The corpus, committed and indexed.
    fn indexed() -> Env {
        let src = tempfile::tempdir().unwrap();
        copy_tree(&corpus_dir(), src.path());
        fs::remove_file(src.path().join("manifest.json")).unwrap();
        let env = Env {
            vault: TempVault::materialize(src.path()),
            state: tempfile::tempdir().unwrap(),
        };
        let out = env.run(&["index"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        env
    }

    fn root(&self) -> PathBuf {
        fs::canonicalize(self.vault.path()).unwrap()
    }

    fn command(&self) -> Command {
        let mut cmd = self.vault.env().command(BIN);
        cmd.arg("--vault")
            .arg(self.root())
            .arg("--state")
            .arg(self.state.path().join("state"))
            .arg("--json")
            .arg("--session")
            .arg("mcp-test");
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn spawn_mcp(&self, args: &[&str]) -> Child {
        self.command()
            .arg("mcp")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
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

fn request(id: u64, method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
}

fn call(id: u64, tool: &str, arguments: Value) -> String {
    request(
        id,
        "tools/call",
        json!({"name": tool, "arguments": arguments}),
    )
}

/// Sends every line, closes stdin, and returns the responses and the finished process.
fn converse(env: &Env, args: &[&str], lines: &[String]) -> (Vec<Value>, Output) {
    let mut child = env.spawn_mcp(args);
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

fn tool_payload(response: &Value) -> (Value, bool) {
    let result = &response["result"];
    let text = result["content"][0]["text"].as_str().unwrap();
    (
        serde_json::from_str(text).unwrap(),
        result["isError"].as_bool().unwrap(),
    )
}

#[test]
fn dated_evidence_and_its_source_round_trip_in_every_profile() {
    let env = Env::indexed();
    let path = "Notes/circuit.md";
    let record = json!({"key":"circuit.owner", "question":"Who signs?",
        "source":"Meeting p. 4","valid_from":"2024-07-01"});
    let text = format!(
        "# Circuit\n\nCircuit signoff.\n\n[[Notes/search-glossary]]\n\n```sb-evidence\n{record}\n```\n"
    );
    let written = call(
        1,
        "write",
        json!({
            "request_id":"circuit-signoff", "reason":"Record an open question",
            "changes":[{"kind":"put", "path":path, "revision":null, "text":text}]
        }),
    );
    let (messages, _) = converse(&env, &["--profile", "full"], &[written]);
    let (receipt, error) = tool_payload(&messages[0]);
    assert!(!error, "{receipt}");
    for profile in ["full", "read-only", "audit"] {
        let args = ["--profile", profile];
        let (messages, _) = converse(
            &env,
            &args,
            &[
                call(
                    1,
                    "evidence",
                    json!({"view":"queue","key":"circuit.owner","as_of":"2024-07-01"}),
                ),
                call(
                    2,
                    "pull_note",
                    json!({"path":path,"map":true,"as_of":"2024-07-01"}),
                ),
                call(
                    9,
                    "search_vault",
                    json!({"query":"circuit owner","as_of":"2024-06-30","scope":path}),
                ),
                call(3, "evidence", json!({"as_of":"2024-02-30"})),
                call(4, "evidence", json!({"view":"guesses"})),
                call(5, "evidence", json!({"scope":"../"})),
                call(6, "search_vault", json!({"query":"circuit","scope":"/"})),
                call(
                    7,
                    "search_vault",
                    json!({"query":"circuit","as_of":"2023-02-29"}),
                ),
                call(
                    8,
                    "pull_note",
                    json!({"path":path,"map":true,"as_of":"2023-02-29"}),
                ),
            ],
        );
        let (queue, error) = tool_payload(&messages[0]);
        assert!(!error, "{queue}");
        assert_eq!(queue["total"], 1);
        let entry = &queue["results"][0];
        assert_eq!(entry["state"], "open");
        let (map, error) = tool_payload(&messages[1]);
        assert!(!error, "{map}");
        let picture = &map["map"]["within_note"];
        assert_eq!(picture["as_of"], queue["as_of"]);
        assert_eq!(picture["pending"], 1);
        assert_eq!(map["revision"], entry["revision"]);
        let (search, error) = tool_payload(&messages[2]);
        assert!(!error, "{search}");
        assert_eq!(search["as_of"], "2024-06-30");
        let hit = &search["results"][0];
        assert_eq!(hit["revision"], entry["revision"]);
        assert_eq!(hit["evidence"]["as_of"], search["as_of"]);
        assert_eq!(hit["evidence"]["records"][0]["state"], "future");
        for message in &messages[3..] {
            let (body, error) = tool_payload(message);
            assert!(error && body["code"] == "invalid_request", "{body}");
        }
        let (lines, _) = converse(
            &env,
            &args,
            &[call(
                1,
                "pull_note",
                json!({
                    "path":entry["path"],"revision":entry["revision"],
                    "start_line":entry["line"],"end_line":entry["line"]
                }),
            )],
        );
        let (source, error) = tool_payload(&lines[0]);
        assert!(!error, "{source}");
        assert_eq!(
            serde_json::from_str::<Value>(source["text"].as_str().unwrap()).unwrap(),
            record
        );
    }
}

#[test]
fn a_read_only_stdio_round_trip() {
    let env = Env::indexed();
    let (responses, out) = converse(
        &env,
        &["--profile", "read-only"],
        &[
            request(
                1,
                "initialize",
                json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}),
            ),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(),
            request(2, "tools/list", json!({})),
            call(3, "search_vault", json!({"query": "organ", "limit": 2})),
            call(
                4,
                "pull_note",
                json!({"path": "Notes/repeated-headings.md", "section": "Setup"}),
            ),
            call(
                5,
                "pull_note",
                json!({"path": "Notes/repeated-headings.md", "start_line": 7, "end_line": 9}),
            ),
            call(6, "context", json!({})),
            call(
                7,
                "rules",
                json!({"paths": ["Notes/x.md","Life/y.md"], "known":["stale"]}),
            ),
            call(
                8,
                "history",
                json!({"path": "Notes/search-glossary.md", "limit": 2}),
            ),
            call(9, "health", json!({"owner": "acme-api"})),
            call(10, "search_vault", json!({"query": 5})),
            call(11, "write", json!({})),
            request(12, "resources/list", json!({})),
            request(13, "ping", json!({})),
            "not json".to_owned(),
        ],
    );
    assert!(out.status.success());
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The notification got no response.
    let ids: Vec<Value> = responses.iter().map(|r| r["id"].clone()).collect();
    let mut expected: Vec<Value> = (1..=13).map(|i| json!(i)).collect();
    expected.push(Value::Null);
    assert_eq!(ids, expected);
    assert_eq!(responses[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(responses[0]["result"]["serverInfo"]["name"], "second-brain");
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
            "evidence"
        ]
    );
    for tool in responses[1]["result"]["tools"].as_array().unwrap() {
        assert_eq!(tool["inputSchema"]["type"], "object");
    }
    let (search, err) = tool_payload(&responses[2]);
    assert!(!err);
    assert_eq!(search["results"][0]["path"], "Life/organ-donor-card.md");
    assert_eq!(search["vectors_used"], false);
    let excerpt = search["results"][0]["excerpt"].as_str().unwrap();
    assert!(!excerpt.is_empty());
    assert!(excerpt.chars().count() <= 321);
    let (ambiguous, err) = tool_payload(&responses[3]);
    assert!(err);
    assert_eq!(ambiguous["code"], "ambiguous_section");
    assert_eq!(ambiguous["matches"].as_array().unwrap().len(), 2);
    let (lines, err) = tool_payload(&responses[4]);
    assert!(!err);
    assert_eq!(
        lines["text"],
        "### Setup\n\nInstall the server package and create its data directory."
    );
    for response in &responses[5..9] {
        let (payload, err) = tool_payload(response);
        assert!(!err, "{payload}");
        assert_eq!(payload["status"], "ok");
    }
    let (bad, err) = tool_payload(&responses[9]);
    assert!(err);
    assert_eq!(bad["code"], "invalid_request");
    // Write tools are not served by the read-only profile.
    assert_eq!(responses[10]["error"]["code"], -32602);
    assert_eq!(responses[11]["error"]["code"], -32601);
    assert_eq!(responses[12]["result"], json!({}));
    assert_eq!(responses[13]["error"]["code"], -32700);
}

#[test]
fn rules_batch_matches_the_cli_and_rejects_the_old_shape() {
    let env = Env::indexed();
    let first = stdout(&env.run(&["rules", "Notes/a.md"]));
    let known = first["files"]["PRINCIPAL.md"]["revision"].as_str().unwrap();
    let cli = stdout(&env.run(&["rules", "Notes/a.md", "Life/b.md", "--known", known]));
    let (responses, out) = converse(
        &env,
        &["--profile", "read-only"],
        &[
            call(
                1,
                "rules",
                json!({"paths":["Notes/a.md","Life/b.md"], "known":[known]}),
            ),
            call(2, "rules", json!({"path":"Notes/a.md"})),
        ],
    );
    assert!(out.status.success());
    assert_eq!(tool_payload(&responses[0]), (cli, false));
    let (old, error) = tool_payload(&responses[1]);
    assert!(error);
    assert_eq!(old["code"], "invalid_request");
}

#[test]
fn pull_note_batch_and_include_rules_round_trip() {
    let env = Env::indexed();
    let first = stdout(&env.run(&["rules", "Notes/a.md"]));
    let known = first["files"]["PRINCIPAL.md"]["revision"].as_str().unwrap();
    let (responses, out) = converse(
        &env,
        &["--profile", "read-only"],
        &[
            call(
                1,
                "pull_note",
                json!({
                    "pulls": [
                        {"path": "Notes/search-glossary"},
                        {"path": "Notes/repeated-headings.md", "section": "Client > Setup"}
                    ],
                    "include_rules": true,
                    "known_rules": [known]
                }),
            ),
            call(
                2,
                "pull_note",
                json!({"path": "Notes/search-glossary.md", "include_rules": true, "known_rules": [known]}),
            ),
            call(3, "pull_note", json!({"path": "Notes/search-glossary.md"})),
        ],
    );
    assert!(out.status.success());

    let (batch, error) = tool_payload(&responses[0]);
    assert!(!error, "{batch}");
    assert_eq!(batch["status"], "ok");
    assert_eq!(batch["results"].as_array().unwrap().len(), 2);
    assert_eq!(batch["results"][0]["status"], "ok");
    assert_eq!(batch["results"][0]["path"], "Notes/search-glossary.md");
    assert_eq!(batch["results"][0]["mode"], "full");
    assert_eq!(batch["results"][1]["status"], "ok");
    assert_eq!(batch["results"][1]["mode"], "section");
    assert!(batch.get("truncated").is_none());
    assert_eq!(
        batch["rules"]["paths"][0]["path"],
        "Notes/search-glossary.md"
    );
    assert_eq!(
        batch["rules"]["paths"][1]["path"],
        "Notes/repeated-headings.md"
    );
    assert_eq!(
        batch["rules"]["files"]["PRINCIPAL.md"],
        json!({"status":"omitted","revision":known})
    );
    assert_eq!(
        batch["rules"]["files"]["System/rules/shared.md"]["status"],
        "included"
    );

    let (single, error) = tool_payload(&responses[1]);
    assert!(!error, "{single}");
    assert_eq!(single["status"], "ok");
    assert_eq!(single["path"], "Notes/search-glossary.md");
    assert_eq!(
        single["rules"]["files"]["PRINCIPAL.md"],
        json!({"status":"omitted","revision":known})
    );

    let (plain, error) = tool_payload(&responses[2]);
    assert!(!error, "{plain}");
    assert_eq!(plain["status"], "ok");
    assert!(plain.get("rules").is_none(), "{plain}");
}

#[test]
fn pull_note_schema_and_handler_validate_the_same_shapes() {
    let env = Env::indexed();
    let schema = (second_brain::mcp::TOOLS
        .iter()
        .find(|tool| tool.name == "pull_note")
        .unwrap()
        .schema)();
    let config = sb_core::config::Config::from_paths(
        &env.root(),
        Some(&env.state.path().join("state")),
        &sb_core::config::Environment::default(),
    )
    .unwrap();
    let ctx = second_brain::tools::Ctx::new(config, None);
    let valid = [
        json!({"path": "Notes/search-glossary.md"}),
        json!({"path": "Notes/search-glossary.md", "start_line": 3}),
        json!({"path": "Notes/search-glossary.md", "start_line": 3.0}),
        json!({"path": "Notes/search-glossary.md", "start_line": 3, "end_line": 3}),
        json!({"path": "Notes/search-glossary.md", "section": "Terms"}),
        json!({"path": "Notes/search-glossary.md", "map": true}),
        json!({"path": "Notes/search-glossary.md", "map": true, "as_of": "2024-02-29"}),
        json!({"pulls": [{"path": "Notes/search-glossary.md", "map": true, "as_of":"2024-02-29"}]}),
        json!({"path": "Notes/search-glossary.md", "map": true, "start_line": 1, "end_line": 3}),
        json!({"pulls": [{"path": "Notes/search-glossary.md", "map": true}]}),
        json!({"pulls": [{"path": "Notes/search-glossary.md"}]}),
        json!({"pulls": [{"path": "Notes/repeated-headings.md", "section": "Client > Setup"}]}),
        json!({"pulls": [{"path": "Notes/repeated-headings.md", "start_line": 17, "end_line": 19}]}),
        json!({"pulls": [{"path": "Notes/repeated-headings.md", "start_line": 17}]}),
        json!({"path": "Notes/search-glossary.md", "include_rules": true, "known_rules": ["stale"]}),
        json!({"path": "Notes/search-glossary.md", "include_rules": false, "known_rules": []}),
    ];
    let invalid = [
        json!({}),
        json!({"path": "Notes/a.md", "pulls": [{"path": "Notes/b.md"}]}),
        json!({"pulls": [{"path": "Notes/a.md"}], "revision": "x"}),
        json!({"pulls": [{"path": "Notes/a.md"}], "section": "A"}),
        json!({"pulls": [{"path": "Notes/a.md"}], "start_line": 1}),
        json!({"pulls": [{"path": "Notes/a.md"}], "end_line": 1}),
        json!({"pulls": [{"path": "Notes/a.md", "end_line": 2}]}),
        json!({"pulls": [{"path": "Notes/a.md", "section": "A", "start_line": 1, "end_line": 1}]}),
        json!({"path": "Notes/a.md", "end_line": 2}),
        json!({"path": "Notes/a.md", "map": true, "section": "Terms"}),
        json!({"path": "Notes/a.md", "as_of": "2024-02-29"}),
        json!({"path": "Notes/a.md", "map": true, "as_of":"2024-02-29", "start_line": 1}),
        json!({"pulls": [{"path": "Notes/a.md", "map":false, "as_of":"2024-02-29"}]}),
        json!({"path": "Notes/a.md", "section": "\0map"}),
        json!({"pulls": [{"path": "Notes/a.md", "map": true, "section": "Terms"}]}),
        json!({"pulls": [{"path": "Notes/a.md"}], "map": true}),
        json!({"path": "Notes/a.md", "section": "A", "start_line": 1, "end_line": 1}),
        json!({"path": "Notes/a.md", "known_rules": ["stale"]}),
        json!({"path": "Notes/a.md", "include_rules": false, "known_rules": ["stale"]}),
        json!({"pulls": []}),
        json!({"path": "Notes/a.md", "start_line": 0}),
    ];
    for args in valid {
        assert_eq!(
            second_brain::schema::check(&schema, &args),
            Ok(()),
            "schema rejected valid shape {args}"
        );
        let outcome = second_brain::mcp::call_pull(&ctx, args.as_object().unwrap());
        assert!(outcome.is_ok(), "handler rejected valid shape {args}");
    }
    for args in invalid {
        assert!(
            second_brain::schema::check(&schema, &args).is_err(),
            "schema accepted invalid shape {args}"
        );
        let outcome = second_brain::mcp::call_pull(&ctx, args.as_object().unwrap());
        let Err(err) = outcome else {
            panic!("handler accepted invalid shape {args}")
        };
        assert_eq!(err.code, "invalid_request", "{args}: {}", err.detail);
    }
}

#[test]
fn an_unknown_protocol_version_gets_the_newest() {
    let env = Env::indexed();
    let (responses, out) = converse(
        &env,
        &["--profile", "read-only"],
        &[request(
            1,
            "initialize",
            json!({"protocolVersion": "1999-01-01"}),
        )],
    );
    assert!(out.status.success());
    assert_eq!(responses[0]["result"]["protocolVersion"], "2025-11-25");
    // The instructions follow `agent-instructions`: list_documents, every path to rules and the
    // body-link requirement.
    let instructions = responses[0]["result"]["instructions"].as_str().unwrap();
    for wanted in [
        "search_vault",
        "pull_note",
        "list_documents",
        "rules with every target path",
        "body wikilink",
        "approval_required",
    ] {
        assert!(instructions.contains(wanted), "{wanted}: {instructions}");
    }
}

#[test]
fn end_of_input_exits_zero_quietly() {
    let env = Env::indexed();
    let (responses, out) = converse(&env, &[], &[]);
    assert!(responses.is_empty());
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stderr.is_empty());
}

#[test]
fn a_broken_pipe_exits_zero_quietly() {
    let env = Env::indexed();
    let mut child = env.spawn_mcp(&[]);
    // The client goes away: its read end of stdout closes before any response.
    drop(child.stdout.take());
    let mut stdin = child.stdin.take().unwrap();
    for i in 0..50 {
        if writeln!(stdin, "{}", request(i, "ping", json!({}))).is_err() {
            break;
        }
    }
    drop(stdin);
    let status = child.wait().unwrap();
    let mut stderr = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut stderr).unwrap();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn responses_flow_one_line_at_a_time() {
    let env = Env::indexed();
    let mut child = env.spawn_mcp(&[]);
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    for id in 1..=3 {
        writeln!(
            stdin,
            "{}",
            call(id, "search_vault", json!({"query": "reverse proxy"}))
        )
        .unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["id"], id);
        let (payload, _) = tool_payload(&response);
        assert_eq!(
            payload["results"][0]["path"],
            "Deployments/acme-api-production.md"
        );
    }
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn search_and_pull_on_the_command_line() {
    let env = Env::indexed();
    let out = env.run(&["search", "foo-bar", "--limit", "2"]);
    assert!(out.status.success());
    let v = stdout(&out);
    assert_eq!(v["status"], "ok");
    assert_eq!(v["results"][0]["path"], "Notes/foo-bar-identifier.md");
    let out = env.run(&["search", "where", "is", "the", "organ", "donor", "card"]);
    assert_eq!(
        stdout(&out)["results"][0]["path"],
        "Life/organ-donor-card.md"
    );
    let out = env.run(&["search", "rule", "--scope", "System", "--limit", "12"]);
    let v = stdout(&out);
    assert!(
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["area"] == "System")
    );
    assert_eq!(v["unsearched"], json!({}));
    let out = env.run(&["search", "organ", "--limit", "13"]);
    assert!(!out.status.success());
    let err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(err["code"], "invalid_request");

    let out = env.run(&["pull", "Notes/search-glossary.md", "--lines", "3:3"]);
    assert!(out.status.success());
    assert_eq!(
        stdout(&out)["text"],
        "Short definitions of search terms used across the Vault."
    );
    // `read` is an alias of `pull`.
    let out = env.run(&[
        "read",
        "Notes/repeated-headings.md",
        "--section",
        "Client > Setup",
    ]);
    assert!(out.status.success());
    assert_eq!(stdout(&out)["start_line"], 17);
    let out = env.run(&["pull", "Notes/missing-note.md"]);
    assert_eq!(out.status.code(), Some(1));
    let v = stdout(&out);
    assert_eq!(
        (v["status"].as_str(), v["code"].as_str()),
        (Some("refused"), Some("source_not_found"))
    );
    assert!(v["candidates"].as_array().unwrap().len() <= 3);
}

#[cfg(not(feature = "embed"))]
#[test]
fn embed_pending_names_the_missing_feature() {
    let env = Env::indexed();
    let out = env.run(&["embed-pending"]);
    assert_eq!(out.status.code(), Some(1));
    let err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(err["code"], "feature_disabled");
}

#[cfg(feature = "embed")]
#[test]
fn embed_pending_offline_refuses_without_the_model() {
    let env = Env::indexed();
    let out = env.run(&["embed-pending", "--offline", "--batch-size", "4"]);
    assert_eq!(out.status.code(), Some(1));
    let err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(err["code"], "model_unavailable");
}

#[test]
fn unknown_tool_arguments_are_refused_on_every_tool() {
    let env = Env::indexed();
    let cases = [
        (
            "search_vault",
            json!({"query": "storage", "scopee": "Projects"}),
        ),
        ("pull_note", json!({"path": "Notes/x.md", "sectionn": "A"})),
        ("context", json!({"owner": "Projects/a", "extra": 1})),
        (
            "rules",
            json!({"paths": ["Projects/a/a.md"], "extra": true}),
        ),
        ("history", json!({"path": "Projects/a/a.md", "since": "x"})),
        ("health", json!({"verbose": true})),
        ("evidence", json!({"view": "queue", "owner": "acme"})),
        (
            "withdraw",
            json!({"request_id": "r", "reason": "x", "force": true}),
        ),
        (
            "write",
            json!({"request_id": "r", "reason": "x", "changes": [], "dry_run": true}),
        ),
        (
            "propose",
            json!({"request_id": "r", "reason": "x", "changes": [], "urgent": true}),
        ),
    ];
    let lines: Vec<String> = cases
        .iter()
        .enumerate()
        .map(|(i, (tool, args))| call(i as u64 + 1, tool, args.clone()))
        .collect();
    let (responses, out) = converse(&env, &["--profile", "full"], &lines);
    assert!(out.status.success());
    assert_eq!(responses.len(), cases.len());
    for (response, (tool, _)) in responses.iter().zip(cases) {
        let (payload, is_error) = tool_payload(response);
        assert!(is_error, "{tool}: {payload}");
        assert_eq!(payload["code"], "invalid_request", "{tool}: {payload}");
        assert!(
            payload["detail"]
                .as_str()
                .unwrap()
                .contains("unknown argument"),
            "{tool}: {payload}"
        );
    }
}

#[test]
fn an_oversized_frame_is_refused_and_the_stream_continues() {
    let env = Env::indexed();
    let huge = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"params\":{{\"pad\":\"{}\"}}}}",
        "a".repeat(second_brain_max_frame() + 16)
    );
    let (responses, out) = converse(&env, &[], &[huge, request(2, "ping", json!({}))]);
    assert!(out.status.success());
    assert_eq!(responses.len(), 2, "{responses:?}");
    assert_eq!(responses[0]["id"], Value::Null);
    assert_eq!(responses[0]["error"]["code"], -32600);
    assert!(
        responses[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("4 MiB")
    );
    assert_eq!(responses[1]["id"], 2);
    assert_eq!(responses[1]["result"], json!({}));
}

/// The frame cap of the stdio server (`mcp::MAX_FRAME`).
fn second_brain_max_frame() -> usize {
    4 * 1024 * 1024
}

/// Every constraint `tools/list` publishes is enforced at call time, and the same limits hold on
/// the command line: a put without its required `revision`, an `area` or `role` outside the
/// enum, a `limit` outside its range and a request id outside its pattern are input errors
/// before any tool runs, never a commit or an empty answer.
#[test]
fn published_schema_constraints_are_enforced() {
    let env = Env::indexed();
    let put = |rid: &str, change: Value| json!({"request_id": rid, "reason": "schema check", "changes": [change]});
    let cases = [
        (
            "write",
            put(
                "no-rev",
                json!({"kind": "put", "path": "Notes/schema-a.md", "text": "# A\n\nBody.\n"}),
            ),
            "revision is required",
        ),
        (
            "propose",
            put(
                "no-rev-p",
                json!({"kind": "put", "path": "Notes/schema-b.md", "text": "# B\n\nBody.\n"}),
            ),
            "revision is required",
        ),
        (
            "write",
            put(
                ".",
                json!({"kind": "put", "path": "Notes/schema-c.md", "revision": null, "text": "# C\n\nBody.\n"}),
            ),
            "request_id must match",
        ),
        (
            "search_vault",
            json!({"query": "storage", "area": "Bogus"}),
            "area must be one of",
        ),
        (
            "search_vault",
            json!({"query": "storage", "role": "bogus"}),
            "role must be one of",
        ),
        (
            "search_vault",
            json!({"query": "storage", "limit": 13}),
            "limit must be at most 12",
        ),
        (
            "history",
            json!({"path": "Projects/a/a.md", "limit": 0}),
            "limit must be at least 1",
        ),
        (
            "history",
            json!({"path": "Projects/a/a.md", "limit": 1001}),
            "limit must be at most 1000",
        ),
        (
            "pull_note",
            json!({"path": "Notes/x.md", "start_line": 0}),
            "start_line must be at least 1",
        ),
        ("rules", json!({}), "paths is required"),
        ("rules", json!({"paths":[]}), "at least 1"),
        ("context", json!({"owner": 7}), "owner must be string"),
    ];
    let lines: Vec<String> = cases
        .iter()
        .enumerate()
        .map(|(i, (tool, args, _))| call(i as u64 + 1, tool, args.clone()))
        .collect();
    let (responses, out) = converse(&env, &["--profile", "full"], &lines);
    assert!(out.status.success());
    assert_eq!(responses.len(), cases.len());
    for (response, (tool, args, says)) in responses.iter().zip(&cases) {
        let (payload, is_error) = tool_payload(response);
        assert!(is_error, "{tool} {args}: {payload}");
        assert_eq!(
            payload["code"], "invalid_request",
            "{tool} {args}: {payload}"
        );
        let detail = payload["detail"].as_str().unwrap();
        assert!(detail.contains(says), "{tool} {args}: {detail}");
    }
    // Nothing landed.
    for path in ["Notes/schema-a.md", "Notes/schema-c.md"] {
        assert!(!env.root().join(path).exists(), "{path}");
    }

    // The command line shares the limits.
    let missing_revision = put(
        "cli-no-rev",
        json!({"kind": "put", "path": "Notes/schema-d.md", "text": "# D\n\nBody.\n"}),
    );
    let mut child = env
        .command()
        .args(["write", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(missing_revision.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("missing field `revision`"), "{stderr}");
    assert!(!env.root().join("Notes/schema-d.md").exists());
    for (args, says) in [
        (
            &["search", "storage", "--area", "Bogus"][..],
            "area must be one of",
        ),
        (
            &["search", "storage", "--role", "bogus"][..],
            "role must be one of",
        ),
        (
            &["history", "Projects/a/a.md", "--limit", "0"][..],
            "limit must be between 1 and 1000",
        ),
    ] {
        let out = env.run(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(says), "{args:?}: {stderr}");
    }
    // A valid filter still answers.
    let ok = env.run(&["search", "storage", "--area", "Projects", "--role", "hub"]);
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
}

#[test]
fn list_an_area_folder_and_filtered_pages() {
    let env = Env::indexed();
    let folder = "Devices/workstation";
    fs::create_dir(env.root().join("Devices/workstation-old")).unwrap();
    fs::write(
        env.root().join("Devices/workstation-old/spare.md"),
        "# Spare\n",
    )
    .unwrap();
    fs::write(env.root().join(folder).join("inventory.base"), "views: []").unwrap();
    // Pull can read UTF-8 Markdown even when the index rejects its frontmatter.
    let rejected = "Devices/workstation-old/rejected.md";
    fs::write(env.root().join(rejected), "---\n[broken\n---\n# Rejected\n").unwrap();
    fs::write(
        env.root().join("Devices/workstation-old/unreadable.md"),
        [0xff],
    )
    .unwrap();
    assert!(env.run(&["pull", rejected]).status.success());
    let area = stdout(&env.run(&["list", "Devices"]));
    assert_eq!(area["total"], 4);
    assert_eq!(area["documents"][0]["path"], rejected);
    let list = stdout(&env.run(&["list", folder]));
    assert_eq!(
        list["documents"],
        json!([
            {"path":"Devices/workstation/workstation-change-history.md","role":"note","title":"Workstation Change History"},
            {"path":"Devices/workstation/workstation.md","role":"note","title":"Workstation"}
        ])
    );
    let calls = [0, 1, 2].map(|offset| {
        call(
            offset + 1,
            "list_documents",
            json!({
                "prefix":folder,"role":"note","limit":1,"offset":offset
            }),
        )
    });
    let (responses, _) = converse(&env, &["--profile", "read-only"], &calls);
    assert_eq!(responses.len(), 3);
    for (i, response) in responses.iter().enumerate() {
        let (page, error) = tool_payload(response);
        assert!(!error);
        assert_eq!(page["total"], 2);
        assert_eq!(
            page["documents"],
            json!(&list["documents"].as_array().unwrap()[i..(i + 1).min(2)])
        );
        assert_eq!(
            page["next_offset"],
            if i == 0 { json!(1) } else { Value::Null }
        );
    }
    let hubs = stdout(&env.run(&["list", "Projects", "--role", "hub"]));
    assert!(hubs["total"].as_u64().unwrap() > 0);
    assert!(
        hubs["documents"]
            .as_array()
            .unwrap()
            .iter()
            .all(|d| d["role"] == "hub")
    );
    let empty = stdout(&env.run(&["list", "Devices/absent"]));
    assert_eq!(empty["documents"], json!([]));
    assert_eq!(empty["total"], 0);
    for invalid in ["", "Elsewhere", "Devices/../Notes", ".obsidian"] {
        assert!(!env.run(&["list", invalid]).status.success());
    }
    let text = env
        .vault
        .env()
        .command(BIN)
        .arg("--vault")
        .arg(env.root())
        .arg("--state")
        .arg(env.state.path().join("state"))
        .args(["list", folder])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8(text.stdout).unwrap(),
        "Devices/workstation/workstation-change-history.md\tnote\tWorkstation Change History\nDevices/workstation/workstation.md\tnote\tWorkstation\nTotal: 2\n"
    );
}
