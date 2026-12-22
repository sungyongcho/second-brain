//! The approval guard against the environments coding agents really run in.
//!
//! Each row of [`CLIENTS`] holds what one client sets in the shell of its command tool and an
//! ordinary terminal does not, read by listing the variable names (never the values) through that
//! tool on 2026-12-22. A name nobody sets protects nothing: when a client changes, read its shell
//! again and correct the row, then `AGENT_MARKERS`.

#![cfg(unix)]

mod support;

use std::time::Duration;

use sb_core::proposals::AGENT_MARKERS;
use serde_json::json;
use support::{Sandbox, ok, revision_of, spawn_pty};

struct Client {
    name: &'static str,
    /// Whether the command tool gives its commands a terminal: then only a marker tells the
    /// agent from the owner.
    terminal: bool,
    sets: &'static [&'static str],
}

const CLIENTS: &[Client] = &[
    Client {
        name: "Claude Code 2.1.354",
        terminal: false,
        sets: &[
            "AI_AGENT",
            "CLAUDECODE",
            "CLAUDE_CODE_CHILD_SESSION",
            "CLAUDE_CODE_ENTRYPOINT",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_PID",
        ],
    },
    Client {
        name: "Claude Code 2.1.354 under T3 Code",
        terminal: false,
        sets: &[
            "AI_AGENT",
            "CLAUDECODE",
            "CLAUDE_AGENT_SDK_VERSION",
            "CLAUDE_CODE_SESSION_ID",
            "T3CODE_THREAD_ID",
        ],
    },
    Client {
        name: "Codex 0.179.0",
        terminal: false,
        sets: &[
            "CODEX_CI",
            "CODEX_SANDBOX_NETWORK_DISABLED",
            "CODEX_SESSION_ID",
            "CODEX_THREAD_ID",
            "CODEX_TOOL_CALL_ID",
            "CODEX_VERSION",
        ],
    },
    Client {
        name: "Codex 0.179.0 under T3 Code",
        terminal: false,
        sets: &[
            "CODEX_CI",
            "CODEX_HOME",
            "CODEX_SESSION_ID",
            "CODEX_THREAD_ID",
            "CODEX_VERSION",
            "T3CODE_THREAD_ID",
        ],
    },
    Client {
        name: "Antigravity 1.6.1",
        terminal: true,
        sets: &[
            "ANTIGRAVITY_AGENT",
            "ANTIGRAVITY_CONVERSATION_ID",
            "ANTIGRAVITY_PROJECT_ID",
            "ANTIGRAVITY_TRAJECTORY_ID",
        ],
    },
    Client {
        name: "Antigravity 1.6.1 under T3 Code",
        terminal: true,
        sets: &[
            "ANTIGRAVITY_AGENT",
            "ANTIGRAVITY_CONVERSATION_ID",
            "GEMINI_HOME",
            "T3CODE_THREAD_ID",
            "T3_ACP_MCP_ENDPOINT",
        ],
    },
    Client {
        name: "Devin 3000.17.27",
        terminal: false,
        sets: &["AI_AGENT"],
    },
    Client {
        name: "Devin 3000.17.27 under T3 Code",
        terminal: false,
        sets: &["AI_AGENT", "T3CODE_THREAD_ID", "T3_ACP_MCP_ENDPOINT"],
    },
];

/// A terminal the owner opens in a thread of T3 Code (0.1.18-nightly.20261222), read there on
/// 2026-12-22: it carries the thread's variable like the agent, and names T3 Code as the terminal,
/// which no shell of an agent does.
const T3_TERMINAL: &[(&str, &str)] = &[
    ("CLAUDE_AGENT_SDK_VERSION", "0.3.1"),
    ("T3CODE_THREAD_ID", "4127a5c3"),
    ("TERM_PROGRAM", "t3code"),
];

/// What the owner's own terminal and desktop session carry, though a name here looks alike.
const OWNER: &[&str] = &[
    "GPG_AGENT_INFO",
    "SSH_AUTH_SOCK",
    "T3CODE_CLI_PATH",
    "T3CODE_OTEL_SDK_DISABLED",
    "T3CODE_TELEMETRY_ENABLED",
];

const NOTE: &str = "Notes/agent-marker.md";

/// A Vault with the pending proposal `req-guard`, whose viewer may start without a terminal.
fn pending() -> Sandbox {
    let sb = Sandbox::new();
    sb.init();
    let config = sb.config();
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, format!("{text}\n[ui]\nwithout_terminal = true\n")).unwrap();
    let body = "# Agent Marker\n\nA note whose deletion waits for the owner.\n\n[[PRINCIPAL]]\n";
    let put = json!({"request_id": "req-note", "reason": "Add a note",
        "changes": [{"kind": "put", "path": NOTE, "revision": null, "text": body}]});
    ok(&sb.run_stdin(&["write", "-"], &put.to_string()));
    let delete = json!({"request_id": "req-guard", "reason": "Delete the note",
        "changes": [{"kind": "delete", "path": NOTE, "successor": null,
            "revision": revision_of(&sb.vault().join(NOTE))}]});
    ok(&sb.run_stdin(&["propose", "-"], &delete.to_string()));
    sb
}

/// Every client in use is refused at a terminal, where nothing but its marker shows: `approve`,
/// `reject` and the viewer, also one that may start without a terminal.
#[test]
fn every_client_is_recognised_at_a_terminal() {
    let sb = pending();
    let mut commands = vec![
        vec!["approve", "req-guard"],
        vec!["approve", "--all"],
        vec!["reject", "req-guard", "--reason", "No"],
    ];
    if cfg!(feature = "ui") {
        commands.push(vec!["ui"]);
    }
    for client in CLIENTS {
        assert!(
            client.sets.iter().any(|name| AGENT_MARKERS.contains(name)),
            "{} sets no marker",
            client.name
        );
        for args in &commands {
            let mut cmd = sb.cmd();
            cmd.args(args).envs(client.sets.iter().map(|n| (*n, "x")));
            let mut tty = spawn_pty(cmd);
            let seen = tty.read_until("human_presence_required", Duration::from_secs(20));
            let status = tty.child.wait().unwrap();
            assert!(!status.success(), "{}: {args:?}", client.name);
            assert!(
                seen.contains("human_presence_required") && seen.contains("marker"),
                "{} (a terminal of its own: {}), {args:?}: {seen}",
                client.name,
                client.terminal
            );
        }
    }
    let listed = ok(&sb.run(&["proposals", "list"]));
    assert_eq!(listed["proposals"][0]["state"], "pending");
}

/// An agent the owner starts in a terminal of T3 Code is recognised by its own marker.
#[test]
fn an_agent_in_a_t3_terminal_is_recognised() {
    let sb = pending();
    let mut cmd = sb.cmd();
    cmd.args(["approve", "req-guard"])
        .envs(T3_TERMINAL.iter().copied())
        .env("CODEX_THREAD_ID", "x");
    let mut tty = spawn_pty(cmd);
    let seen = tty.read_until("human_presence_required", Duration::from_secs(20));
    assert!(!tty.child.wait().unwrap().success());
    assert!(seen.contains("CODEX_THREAD_ID"), "{seen}");
}

/// The owner's terminal is not one of them: it is asked for the proposal id, and approves.
#[test]
fn the_owner_still_approves_at_a_terminal() {
    let desktop: Vec<_> = OWNER.iter().map(|name| (*name, "x")).collect();
    approves_at_a_terminal(&desktop);
}

#[test]
fn the_owner_approves_in_a_terminal_of_t3_code() {
    approves_at_a_terminal(T3_TERMINAL);
}

fn approves_at_a_terminal(env: &[(&str, &str)]) {
    let sb = pending();
    let mut cmd = sb.cmd();
    cmd.args(["approve", "req-guard"]).envs(env.iter().copied());
    let mut tty = spawn_pty(cmd);
    let asked = tty.read_until("to approve it: ", Duration::from_secs(20));
    assert!(asked.contains("Type the proposal id"), "{asked}");
    tty.send("req-guard\n");
    let done = tty.read_until("changed_paths", Duration::from_secs(20));
    assert!(tty.child.wait().unwrap().success(), "{done}");
    assert!(!sb.vault().join(NOTE).exists());
}
