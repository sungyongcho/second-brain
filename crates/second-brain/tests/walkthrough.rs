//! The clean-room walkthrough: a copy of the compiled binary, outside the checkout, under an
//! isolated `HOME`, through every onboarding, governance and operations step in order:
//!
//! `init-vault --write-config` -> `index` -> `project add` (scratch repo) -> `write` -> `pull`
//! (`RULES.md` revision) -> `propose` #1 -> terminal `approve` (on a pseudo-terminal, after the
//! non-terminal refusal) -> `propose` #2 -> native `ui` bootstrap, cookie and approve -> `search`
//! / `pull` -> `hook session-start` -> `status` -> `doctor --t3` -> `backup --verify-restore`
//! (clean, then dirty) -> `recover` -> `health` clean.
//!
//! Run it with `cargo test --release` to walk the release binary.

mod support;

use std::fs;
use std::time::Duration;

use serde_json::{Value, json};
#[cfg(feature = "ui")]
use support::http_at;
use support::{Sandbox, ok, refused, spawn_pty, text};

fn pull_revision(sb: &Sandbox, path: &str) -> String {
    let pulled = ok(&sb.run(&["pull", path]));
    assert_eq!(pulled["committed"], true, "{pulled}");
    pulled["revision"].as_str().unwrap().to_owned()
}

fn propose_rule(sb: &Sandbox, id: &str, rule: &str) -> Value {
    let rules = "Projects/walk/RULES.md";
    let revision = pull_revision(sb, rules);
    let current = sb.read(rules);
    let request = json!({
        "request_id": id,
        "reason": format!("Record the rule: {rule}"),
        "changes": [{"kind": "put", "path": rules, "revision": revision,
                     "text": format!("{current}\n{rule}\n")}],
    });
    let proposed = ok(&sb.run(&["propose", &request.to_string()]));
    assert_eq!(proposed["status"], "proposed", "{proposed}");
    assert_eq!(proposed["approvals"][rules], json!(["rule_change"]));
    proposed
}

/// Approve proposal #2 in the native viewer: one-time bootstrap, cookie, CSRF-checked approve.
#[cfg(feature = "ui")]
fn approve_second(sb: &Sandbox, id2: &str, _proposal: &Value) {
    let mut cmd = sb.raw();
    cmd.arg("--config")
        .arg(sb.config())
        .args(["ui", "--port", "0"]);
    let mut ui = spawn_pty(cmd);
    let banner = ui.read_until("Press Ctrl-C", Duration::from_secs(60));
    let url = banner
        .split_whitespace()
        .find(|w| w.contains("/auth?bootstrap="))
        .unwrap_or_else(|| panic!("no bootstrap link: {banner}"))
        .to_owned();
    // The per-launch loopback address (a random 127.x.y.z on Linux).
    let rest = url.strip_prefix("http://").unwrap();
    let (authority, path) = rest.split_once('/').unwrap();
    let (host, port) = authority.rsplit_once(':').unwrap();
    let host = host.to_owned();
    assert!(
        host.parse::<std::net::Ipv4Addr>().unwrap().is_loopback(),
        "{host}"
    );
    if cfg!(target_os = "linux") {
        assert_ne!(
            host, "127.0.0.1",
            "a per-launch address isolates the session cookie"
        );
    }
    let port: u16 = port.parse().unwrap();
    let http = |port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: &str| {
        http_at(&host, port, method, path, headers, body)
    };
    let auth = http(port, "GET", &format!("/{path}"), &[], "");
    assert_eq!(auth.status, 303);
    assert_eq!(auth.header("referrer-policy"), Some("same-origin"));
    let cookie = auth
        .header("set-cookie")
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let reused = http(port, "GET", &format!("/{path}"), &[], "");
    assert_eq!(reused.status, 403, "the bootstrap link works once");
    let page = http(port, "GET", "/proposals", &[("Cookie", &cookie)], "");
    assert_eq!(page.status, 200);
    assert!(page.body.contains(id2));
    let page = http(
        port,
        "GET",
        &format!("/proposals/{id2}"),
        &[("Cookie", &cookie)],
        "",
    );
    let csrf = page
        .body
        .split("name=\"csrf\" value=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .unwrap()
        .to_owned();
    let origin = format!("http://{host}:{port}");
    let forged = http(
        port,
        "POST",
        &format!("/proposals/{id2}/approve"),
        &[
            ("Cookie", &cookie),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        &format!("csrf={csrf}"),
    );
    assert_eq!(forged.status, 403, "a POST without Origin is refused");
    let approved = http(
        port,
        "POST",
        &format!("/proposals/{id2}/approve"),
        &[
            ("Cookie", &cookie),
            ("Origin", &origin),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        &format!("csrf={csrf}"),
    );
    assert_eq!(approved.status, 303);
    let approved = http(
        port,
        "GET",
        approved.header("location").unwrap(),
        &[("Cookie", &cookie)],
        "",
    );
    assert_eq!(approved.status, 200);
    assert!(approved.body.contains("Approved"));
    // SAFETY: signalling the child we spawned.
    unsafe {
        libc::kill(ui.child.id() as libc::pid_t, libc::SIGINT);
    }
    assert!(ui.child.wait().unwrap().success());
}

/// Without the `ui` feature (the container build) the viewer is absent: `ui` is an unknown
/// command, and proposal #2 is approved on a terminal instead.
#[cfg(not(feature = "ui"))]
fn approve_second(sb: &Sandbox, id2: &str, proposal: &Value) {
    let out = sb.run(&["ui"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("unrecognized subcommand 'ui'"), "{stderr}");
    let short = proposal["short_id"].as_str().unwrap();
    let mut cmd = sb.raw();
    cmd.arg("--config").arg(sb.config()).args(["approve", id2]);
    let mut tty = spawn_pty(cmd);
    tty.read_until("to approve it: ", Duration::from_secs(60));
    tty.send(&format!("{short}\n"));
    let answer = tty.read_until("\"committed\"", Duration::from_secs(60));
    assert!(tty.child.wait().unwrap().success(), "{answer}");
}

#[test]
fn the_release_walkthrough_runs_outside_the_checkout() {
    let sb = Sandbox::with_copied_binary();
    let checkout = sb_testkit::workspace_root();
    assert!(!sb.bin.starts_with(&checkout));
    assert!(!sb.root().starts_with(&checkout));

    // init-vault -> index
    let init = sb.init();
    assert_eq!(init["status"], "initialized");
    let index = ok(&sb.run(&["index"]));
    assert_eq!(index["clean"], true);

    // project add with a scratch repository
    let repo = sb.scratch_repo("walk-repo");
    let added = ok(&sb.run(&["project", "add", "walk", "--repo", repo.to_str().unwrap()]));
    assert_eq!(added["status"], "committed");

    // write
    let note = json!({
        "request_id": "walk-note",
        "reason": "Describe the walkthrough service",
        "changes": [{"kind": "put", "path": "Projects/walk/architecture.md", "revision": null,
                     "text": "# Architecture\n\nThe walkthrough service is a single process \
                              owned by [[Projects/walk/walk|the walk hub]].\n\n## Storage\n\n\
                              Everything lives in one SQLite file next to the binary.\n"}],
    });
    assert_eq!(
        ok(&sb.run(&["write", &note.to_string()]))["status"],
        "committed"
    );

    // propose #1 -> refusal without a terminal -> approve on a terminal
    let first = propose_rule(&sb, "walk-rule-1", "Every release is tagged from main.");
    let id = first["request_id"].as_str().unwrap().to_owned();
    let short = first["short_id"].as_str().unwrap().to_owned();
    let denied = refused(&sb.run(&["approve", &id]));
    assert_eq!(denied["code"], "human_presence_required");
    let mut cmd = sb.raw();
    cmd.arg("--config").arg(sb.config()).args(["approve", &id]);
    let mut tty = spawn_pty(cmd);
    let prompt = tty.read_until("to approve it: ", Duration::from_secs(60));
    assert!(
        prompt.contains("Every release is tagged from main."),
        "{prompt}"
    );
    tty.send(&format!("{short}\n"));
    let answer = tty.read_until("\"committed\"", Duration::from_secs(60));
    let status = tty.child.wait().unwrap();
    assert!(status.success(), "{answer}");
    assert!(answer.contains("\"status\": \"committed\""), "{answer}");
    assert!(
        sb.read("Projects/walk/RULES.md")
            .contains("Every release is tagged from main.")
    );

    // propose #2 -> native ui: one-time bootstrap, cookie, CSRF-checked approve
    let second = propose_rule(&sb, "walk-rule-2", "Hotfixes need a log entry.");
    let id2 = second["request_id"].as_str().unwrap().to_owned();
    approve_second(&sb, &id2, &second);
    assert!(
        sb.read("Projects/walk/RULES.md")
            .contains("Hotfixes need a log entry.")
    );

    // search / pull
    let found = ok(&sb.run(&["search", "SQLite", "file", "next", "to", "the", "binary"]));
    let hits: Vec<&str> = found["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["path"].as_str().unwrap())
        .collect();
    assert!(hits.contains(&"Projects/walk/architecture.md"), "{found}");
    let section = ok(&sb.run(&[
        "pull",
        "Projects/walk/architecture.md",
        "--section",
        "Storage",
    ]));
    assert!(
        section["text"]
            .as_str()
            .unwrap()
            .contains("one SQLite file")
    );

    // hook session-start in the scratch repository
    let hook = sb
        .raw()
        .current_dir(&repo)
        .arg("--config")
        .arg(sb.config())
        .args(["hook", "session-start", "--format", "text"])
        .output()
        .unwrap();
    assert_eq!(hook.status.code(), Some(0));
    assert!(text(&hook).contains("Projects/walk"));

    // status
    let status = sb
        .raw()
        .arg("--config")
        .arg(sb.config())
        .arg("status")
        .output()
        .unwrap();
    assert_eq!(status.status.code(), Some(0));
    let status = ok(&sb.run(&["status"]));
    assert_eq!(status["pending_proposals"], json!([]), "{status}");
    assert_eq!(status["graph"]["orphan_notes"], 0, "{status}");

    // doctor --t3 against a synthetic profile
    let profile = sb.env.home().join(".t3/userdata/providers/codex/synthetic");
    fs::create_dir_all(&profile).unwrap();
    fs::write(
        profile.join("config.toml"),
        "[mcp_servers.second-brain]\ncommand = \"second-brain\"\nargs = [\"mcp\"]\n",
    )
    .unwrap();
    let doctor = ok(&sb.run(&["doctor", "--t3"]));
    assert_eq!(doctor["status"], "ok", "{doctor}");
    assert_eq!(doctor["t3"]["profiles"][0]["mcp"], "configured");

    // backup --verify-restore: clean, then dirty
    let dest = sb.root().join("backups");
    let clean = ok(&sb.run(&[
        "backup",
        "--dest",
        dest.to_str().unwrap(),
        "--verify-restore",
    ]));
    assert_eq!(clean["restore_verified"], true, "{clean}");
    std::thread::sleep(Duration::from_millis(1_100));
    let edited = sb.vault().join("Projects/walk/architecture.md");
    let original = fs::read_to_string(&edited).unwrap();
    fs::write(&edited, format!("{original}\nAn uncommitted thought.\n")).unwrap();
    let dirty = refused(&sb.run(&[
        "backup",
        "--dest",
        dest.to_str().unwrap(),
        "--verify-restore",
    ]));
    assert_eq!(dirty["restore_verified"], false);
    assert_eq!(dirty["dirty_worktree_unverified"], true);
    assert_eq!(
        dirty["unverified_paths"],
        json!(["Projects/walk/architecture.md"])
    );
    fs::write(&edited, original).unwrap();

    // recover -> health clean
    let recovered = ok(&sb.run(&["recover"]));
    assert_eq!(recovered["status"], "recovered");
    let health = ok(&sb.run(&["health"]));
    assert_eq!(health["errors"], json!([]), "{health}");
    assert_eq!(health["advisories"], json!([]), "{health}");
}
