//! `doctor [--t3]`, `check-config` and `backup [--verify-restore] [--retain N]`.

mod support;

use std::fs;
use std::path::Path;

use serde_json::{Value, json};
use support::{Sandbox, ok, refused, revision_of, stdout, text};

/// Synthetic T3 Code provider profiles: configured, disabled, malformed and missing, each with
/// a secret-looking value that must never be printed.
fn t3_profiles(root: &Path) {
    let providers = root.join("userdata/providers");
    let profile = |provider: &str, id: &str| {
        let dir = providers.join(provider).join(id);
        fs::create_dir_all(&dir).unwrap();
        dir
    };
    fs::write(
        profile("codex", "profile-configured").join("config.toml"),
        "[mcp_servers.second-brain]\ncommand = \"/opt/sb/bin/second-brain\"\nargs = [\"mcp\"]\n\
         env = { SB_TOKEN = \"synthetic-secret-token\" }\n",
    )
    .unwrap();
    fs::write(
        profile("claude", "profile-disabled").join("settings.json"),
        r#"{"mcpServers": {"second-brain": {"command": "second-brain", "args": ["mcp"], "disabled": true, "env": {"SB_TOKEN": "synthetic-secret-token"}}}}"#,
    )
    .unwrap();
    fs::write(
        profile("antigravity", "profile-malformed").join("mcp_config.json"),
        "{\"mcpServers\": {\"second-brain\": synthetic-secret-token",
    )
    .unwrap();
    profile("cursor", "profile-missing");
}

#[test]
fn doctor_reports_checks_and_redacted_t3_profiles() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let home = sb.env.home().to_owned();
    t3_profiles(&home.join(".t3"));
    // A configured Claude Code client with a session-start hook.
    fs::write(
        home.join(".claude.json"),
        r#"{"mcpServers": {"second-brain": {"command": "second-brain", "args": ["mcp"]}}}"#,
    )
    .unwrap();
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::write(
        home.join(".claude/settings.json"),
        r#"{"hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": "second-brain hook session-start --format json"}]}]}}"#,
    )
    .unwrap();
    fs::create_dir_all(home.join(".cursor")).unwrap();
    fs::write(home.join(".cursor/mcp.json"), "not json").unwrap();

    let out = sb.run(&["doctor", "--t3"]);
    let raw = text(&out);
    let report: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(out.status.code(), Some(0), "{raw}");
    assert_eq!(report["status"], "ok", "{raw}");
    let level = |name: &str| {
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .map(|c| c["level"].as_str().unwrap().to_owned())
            .unwrap_or_else(|| panic!("no check {name}: {raw}"))
    };
    for name in [
        "config",
        "git_version",
        "sqlite_version",
        "vault_git",
        "vault_worktree",
        "writer_lock",
        "atomic_exchange",
        "vault_id",
        "db_state",
        "db_search",
    ] {
        assert_eq!(level(name), "ok", "{name}: {raw}");
    }
    let client = |file: &str| {
        report["clients"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["file"] == file)
            .cloned()
            .unwrap()
    };
    assert_eq!(client("~/.claude.json")["mcp"], "configured");
    assert_eq!(
        client("~/.claude/settings.json")["session_start_hook"],
        "configured"
    );
    assert_eq!(client("~/.codex/config.toml")["mcp"], "missing");
    assert_eq!(client("~/.cursor/mcp.json")["mcp"], "malformed");

    let profiles = report["t3"]["profiles"].as_array().unwrap();
    let state = |provider: &str| {
        profiles
            .iter()
            .find(|p| p["provider"] == provider)
            .map(|p| p["mcp"].as_str().unwrap().to_owned())
            .unwrap()
    };
    assert_eq!(state("codex"), "configured");
    assert_eq!(state("claude"), "disabled");
    assert_eq!(state("antigravity"), "malformed");
    assert_eq!(state("cursor"), "missing");

    // Redaction: no secret, no profile directory name, no command path, no home path.
    let human = text(
        &sb.raw()
            .arg("--config")
            .arg(sb.config())
            .args(["doctor", "--t3"])
            .output()
            .unwrap(),
    );
    assert!(human.contains("T3 Code provider profiles:"));
    for printed in [&raw, &human] {
        assert!(!printed.contains("synthetic-secret-token"));
        assert!(!printed.contains("profile-configured"));
        assert!(!printed.contains("/opt/sb/bin"));
        assert!(!printed.contains(home.to_str().unwrap()), "{printed}");
    }

    // An explicit root, and a root with no profiles.
    let empty = sb.root().join("no-t3");
    let other = ok(&sb.run(&["doctor", "--t3", "--t3-root", empty.to_str().unwrap()]));
    assert_eq!(other["t3"]["profiles"], json!([]));
    assert_eq!(other["t3"]["root_found"], false);
    // `--t3-root` alone asks for the same audit; it is never silently ignored.
    let implied = ok(&sb.run(&["doctor", "--t3-root", empty.to_str().unwrap()]));
    assert_eq!(implied["t3"], other["t3"]);
    // Without either flag there is no T3 Code audit.
    let none = sb.run(&["doctor"]);
    let none: Value = serde_json::from_slice(&none.stdout).unwrap();
    assert!(none.get("t3").is_none_or(Value::is_null), "{none}");

    // Without a configuration, doctor still runs and fails on config only.
    let bare = sb.raw().args(["--json", "doctor"]).output().unwrap();
    assert_eq!(bare.status.code(), Some(1));
    let bare: Value = serde_json::from_slice(&bare.stdout).unwrap();
    assert_eq!(bare["status"], "fail");
    assert_eq!(bare["checks"][0]["name"], "config");
    assert_eq!(bare["checks"][0]["level"], "fail");
}

#[test]
fn doctor_checks_what_an_entry_runs_not_its_spelling() {
    let sb = Sandbox::new();
    sb.init();
    let home = sb.env.home().to_owned();
    let write = |rel: &str, body: &str| {
        let path = home.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    };
    // Named for Second Brain, but running another program or another subcommand.
    write(
        ".claude.json",
        r#"{"mcpServers": {"second-brain": {"command": "node", "args": ["server.js"]}}}"#,
    );
    write(
        ".cursor/mcp.json",
        r#"{"mcpServers": {"second-brain": {"command": "second-brain", "args": ["ui"]}}}"#,
    );
    // Another name, global options before the subcommand, a whole command line: configured.
    write(
        ".config/devin/mcp_config.json",
        r#"{"mcpServers": {"memory": {"command": "/usr/local/bin/second-brain", "args": ["--config", "mcp", "mcp"]}}}"#,
    );
    // Antigravity's earlier location, read while the current one does not exist.
    write(
        ".gemini/antigravity/mcp_config.json",
        r#"{"mcpServers": {"memory": {"command": "second-brain --json mcp"}}}"#,
    );
    // A hook that only mentions the words, and one under the wrong event.
    write(
        ".claude/settings.json",
        r#"{"hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": "echo second-brain hook session-start"}]}],
                      "PreToolUse": [{"hooks": [{"type": "command", "command": "second-brain hook session-start"}]}]}}"#,
    );
    let report = ok(&sb.run(&["doctor"]));
    let client = |file: &str| {
        report["clients"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["file"] == file)
            .cloned()
            .unwrap_or_else(|| panic!("no client {file}: {report}"))
    };
    assert_eq!(client("~/.claude.json")["mcp"], "misconfigured");
    assert_eq!(client("~/.cursor/mcp.json")["mcp"], "misconfigured");
    assert_eq!(
        client("~/.config/devin/mcp_config.json")["mcp"],
        "configured"
    );
    assert_eq!(
        client("~/.gemini/antigravity/mcp_config.json")["mcp"],
        "configured"
    );
    assert_eq!(
        client("~/.claude/settings.json")["session_start_hook"],
        "not_configured"
    );
    // The documented hook shape, with a global option, is recognized.
    write(
        ".claude/settings.json",
        r#"{"hooks": {"SessionStart": [{"matcher": "startup", "hooks": [{"type": "command", "command": "second-brain --config /c.toml hook session-start --format json"}]}]}}"#,
    );
    let report = ok(&sb.run(&["doctor"]));
    let hook = report["clients"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["file"] == "~/.claude/settings.json")
        .unwrap()["session_start_hook"]
        .clone();
    assert_eq!(hook, "configured");
    // The file `agy mcp add` writes wins over the earlier location once it exists.
    write(
        ".gemini/config/mcp_config.json",
        r#"{"mcpServers": {"second-brain": {"command": "second-brain", "args": ["ui"]}}}"#,
    );
    let report = ok(&sb.run(&["doctor"]));
    let antigravity: Vec<_> = report["clients"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["client"] == "antigravity" && c.get("mcp").is_some())
        .collect();
    assert_eq!(antigravity.len(), 1, "{report}");
    assert_eq!(antigravity[0]["file"], "~/.gemini/config/mcp_config.json");
    assert_eq!(antigravity[0]["mcp"], "misconfigured");
}

/// `doctor` reads the hooks of Claude Code, Codex, Antigravity (named hooks, a disabled one
/// running nothing) and Devin (both files), OpenCode's JSONC `mcp` table, and the MCP profile
/// each configured entry serves, in the client list and in T3 Code provider profiles.
#[test]
fn doctor_reads_every_clients_hooks_and_mcp_profile() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let home = sb.env.home().to_owned();
    let write = |rel: &str, body: &str| {
        let path = home.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    };
    write(
        ".claude.json",
        r#"{"mcpServers": {"second-brain": {"command": "second-brain", "args": ["mcp", "--profile", "read-only"]}}}"#,
    );
    write(
        ".codex/config.toml",
        "[mcp_servers.second-brain]\ncommand = \"second-brain\"\nargs = [\"mcp\"]\n",
    );
    write(
        ".codex/hooks.json",
        r#"{"hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": "second-brain hook session-start"}]}],
                      "Stop": [{"hooks": [{"type": "command", "command": "second-brain hook stop"}]}]}}"#,
    );
    // Antigravity: a disabled named hook runs nothing; an enabled one runs session-start.
    write(
        ".gemini/config/hooks.json",
        r#"{"memory-off": {"enabled": false, "Stop": [{"command": "second-brain hook stop --format antigravity"}]},
            "memory": {"SessionStart": [{"type": "command", "command": "second-brain", "args": ["hook", "session-start", "--format", "antigravity"]}]}}"#,
    );
    write(
        ".gemini/config/mcp_config.json",
        r#"{"mcpServers": {"second-brain": {"command": "second-brain mcp --profile=read-only"}}}"#,
    );
    write(
        ".config/devin/config.json",
        r#"{"hooks": {"Stop": [{"command": "second-brain hook stop"}]}}"#,
    );
    write(
        ".config/devin/hooks.v1.json",
        r#"{"SessionStart": [{"hooks": [{"type": "command", "command": "second-brain hook session-start --format text"}]}]}"#,
    );
    // OpenCode: JSONC with comments, a trailing comma and a command list.
    write(
        ".config/opencode/opencode.jsonc",
        "{\n  // Second Brain, read-only\n  \"mcp\": {\n    \"second-brain\": {\"type\": \"local\", /* list */ \"command\": [\"second-brain\", \"mcp\", \"--profile\", \"read-only\"], \"enabled\": true,},\n  },\n  \"theme\": \"a // b\"\n}\n",
    );
    let report = ok(&sb.run(&["doctor"]));
    let client = |file: &str| {
        report["clients"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["file"] == file)
            .cloned()
            .unwrap_or_else(|| panic!("no client {file}: {report}"))
    };
    let hooks = |file: &str| {
        let c = client(file);
        (
            c["session_start_hook"].as_str().unwrap().to_owned(),
            c["stop_hook"].as_str().unwrap().to_owned(),
        )
    };
    let configured = || ("configured".to_owned(), "configured".to_owned());
    assert_eq!(hooks("~/.codex/hooks.json"), configured());
    assert_eq!(
        hooks("~/.gemini/config/hooks.json"),
        ("configured".into(), "not_configured".into())
    );
    assert_eq!(
        hooks("~/.config/devin/config.json"),
        ("not_configured".into(), "configured".into())
    );
    assert_eq!(
        hooks("~/.config/devin/hooks.v1.json"),
        ("configured".into(), "not_configured".into())
    );
    assert_eq!(
        hooks("~/.claude/settings.json"),
        ("missing".into(), "missing".into())
    );
    for (file, profile) in [
        ("~/.claude.json", "read-only"),
        ("~/.codex/config.toml", "full"),
        ("~/.gemini/config/mcp_config.json", "read-only"),
        ("~/.config/opencode/opencode.jsonc", "read-only"),
    ] {
        assert_eq!(client(file)["mcp"], "configured", "{file}: {report}");
        assert_eq!(client(file)["profile"], profile, "{file}");
    }
    assert_eq!(client("~/.config/devin/mcp_config.json")["mcp"], "missing");
    assert!(
        client("~/.config/devin/mcp_config.json")
            .get("profile")
            .is_none()
    );
    assert_eq!(client("~/.config/devin/mcp_config.json")["client"], "devin");
    assert_eq!(
        client("~/.config/opencode/opencode.jsonc")["client"],
        "opencode"
    );
    // The stop hook of every client is read.
    let record = &report["record_check"];
    assert_eq!(
        record["stop_hook_read_for"],
        json!(["claude-code", "codex", "antigravity", "devin"])
    );
    assert_eq!(
        record["stop_hooks"],
        json!({"claude-code": "not_configured", "codex": "configured",
               "antigravity": "not_configured", "devin": "configured"})
    );
    // `opencode.json` takes comments too, and its servers may stand under `mcp.servers`.
    fs::remove_file(home.join(".config/opencode/opencode.jsonc")).unwrap();
    write(
        ".config/opencode/opencode.json",
        "{\"mcp\": {\"servers\": {\"second-brain\": {\"type\": \"local\", // local\n\"command\": [\"second-brain\", \"mcp\", \"--client\", \"opencode\"]}}}}\n",
    );
    let report = ok(&sb.run(&["doctor"]));
    let opencode = report["clients"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["client"] == "opencode")
        .cloned()
        .unwrap();
    assert_eq!(opencode["file"], "~/.config/opencode/opencode.json");
    assert_eq!(opencode["mcp"], "configured", "{opencode}");
    assert_eq!(opencode["profile"], "full", "{opencode}");
    fs::remove_file(home.join(".config/opencode/opencode.json")).unwrap();
    // An OpenCode entry that is turned off, and a malformed JSONC file.
    write(
        ".config/opencode/opencode.jsonc",
        r#"{"mcp": {"memory": {"command": ["second-brain", "mcp"], "enabled": false}}}"#,
    );
    assert_eq!(
        ok(&sb.run(&["doctor"]))["clients"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["client"] == "opencode")
            .unwrap()["mcp"],
        "disabled"
    );
    write(".config/opencode/opencode.jsonc", "{\"mcp\": /* open");
    assert_eq!(
        ok(&sb.run(&["doctor"]))["clients"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["client"] == "opencode")
            .unwrap()["mcp"],
        "malformed"
    );

    // T3 Code provider profiles: hooks.json and the profile an MCP entry serves.
    let profile_dir = home.join(".t3/userdata/providers/antigravity/profile-one");
    fs::create_dir_all(profile_dir.join(".gemini/config")).unwrap();
    fs::write(
        profile_dir.join(".gemini/config/hooks.json"),
        r#"{"memory": {"SessionStart": [{"command": "second-brain hook session-start --format antigravity"}],
                      "Stop": [{"command": "second-brain hook stop --format antigravity"}]}}"#,
    )
    .unwrap();
    fs::write(
        profile_dir.join(".gemini/config/mcp_config.json"),
        r#"{"mcpServers": {"second-brain": {"command": "second-brain", "args": ["mcp", "--profile", "read-only"]}}}"#,
    )
    .unwrap();
    let codex_dir = home.join(".t3/userdata/providers/codex/profile-two");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(
        codex_dir.join("config.toml"),
        "[mcp_servers.second-brain]\ncommand = \"second-brain\"\nargs = [\"mcp\"]\n",
    )
    .unwrap();
    let report = ok(&sb.run(&["doctor", "--t3"]));
    let profiles = report["t3"]["profiles"].as_array().unwrap();
    let of = |provider: &str| {
        profiles
            .iter()
            .find(|p| p["provider"] == provider)
            .cloned()
            .unwrap_or_else(|| panic!("{report}"))
    };
    let ag = of("antigravity");
    assert_eq!(ag["mcp"], "configured", "{ag}");
    assert_eq!(ag["mcp_profile"], "read-only", "{ag}");
    assert_eq!(ag["session_start_hook"], "configured", "{ag}");
    assert_eq!(ag["stop_hook"], "configured", "{ag}");
    let files = ag["files"].as_array().unwrap();
    assert!(
        files.contains(&json!({"file": ".gemini/config/hooks.json",
                               "session_start_hook": "configured", "stop_hook": "configured"})),
        "{ag}"
    );
    assert!(
        files.contains(&json!({"file": ".gemini/config/mcp_config.json",
                               "mcp": "configured", "profile": "read-only"})),
        "{ag}"
    );
    let codex = of("codex");
    assert_eq!(codex["mcp_profile"], "full", "{codex}");
    assert!(codex.get("session_start_hook").is_none(), "{codex}");
    let human = text(
        &sb.raw()
            .arg("--config")
            .arg(sb.config())
            .args(["doctor", "--t3"])
            .output()
            .unwrap(),
    );
    assert!(
        human.contains(
            "mcp configured (read-only), session-start hook configured, stop hook configured"
        ),
        "{human}"
    );
    assert!(human.contains("mcp configured (read-only)"), "{human}");
}

#[cfg(unix)]
#[test]
fn doctor_t3_reads_symlinked_leaf_configs_and_never_follows_symlinked_directories() {
    use std::os::unix::fs::symlink;

    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let home = sb.env.home().to_owned();
    let targets = home.join("t3-config-targets");
    fs::create_dir_all(&targets).unwrap();
    fs::write(
        targets.join("config.toml"),
        "[mcp_servers.second-brain]\ncommand = \"second-brain\"\nargs = [\"mcp\"]\n",
    )
    .unwrap();
    fs::write(
        targets.join("hooks.json"),
        r#"{"hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": "second-brain hook session-start"}]}],
                      "Stop": [{"hooks": [{"type": "command", "command": "second-brain hook stop"}]}]}}"#,
    )
    .unwrap();
    let shadow = home.join(".t3/userdata/providers/codex/profile-symlinks/shadow");
    fs::create_dir_all(&shadow).unwrap();
    symlink(targets.join("config.toml"), shadow.join("config.toml")).unwrap();
    symlink(targets.join("hooks.json"), shadow.join("hooks.json")).unwrap();
    symlink("..", shadow.join("loop")).unwrap();

    let report = ok(&sb.run(&["doctor", "--t3"]));
    let profiles = report["t3"]["profiles"].as_array().unwrap();
    let codex = profiles
        .iter()
        .find(|p| p["provider"] == "codex")
        .cloned()
        .unwrap_or_else(|| panic!("{report}"));
    assert_eq!(codex["mcp"], "configured", "{codex}");
    assert_eq!(codex["mcp_profile"], "full", "{codex}");
    assert_eq!(codex["session_start_hook"], "configured", "{codex}");
    assert_eq!(codex["stop_hook"], "configured", "{codex}");
    let files = codex["files"].as_array().unwrap();
    assert_eq!(files.len(), 2, "{codex}");
    assert!(
        files.contains(&json!({"file": "shadow/config.toml",
                               "mcp": "configured", "profile": "full"})),
        "{codex}"
    );
    assert!(
        files.contains(&json!({"file": "shadow/hooks.json",
                               "session_start_hook": "configured", "stop_hook": "configured"})),
        "{codex}"
    );
    assert!(
        files
            .iter()
            .all(|f| !f["file"].as_str().unwrap().starts_with("shadow/loop")),
        "{codex}"
    );
}

#[test]
fn check_config_validates_without_mutating() {
    let sb = Sandbox::new();
    sb.init();
    let checked = ok(&sb.run(&["check-config"]));
    assert_eq!(checked["status"], "ok", "{checked}");
    assert!(
        !sb.state().exists(),
        "check-config created the state directory"
    );

    let bad = sb.root().join("bad.toml");
    fs::write(&bad, "vault_path = \"relative\"\n").unwrap();
    let out = sb
        .raw()
        .arg("--config")
        .arg(&bad)
        .args(["--json", "check-config"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));

    let not_git = sb.root().join("plain");
    fs::create_dir_all(&not_git).unwrap();
    let cfg = sb.root().join("plain.toml");
    fs::write(
        &cfg,
        format!(
            "vault_path = \"{}\"\nstate_path = \"{}\"\n",
            not_git.display(),
            sb.root().join("plain-state").display()
        ),
    )
    .unwrap();
    let out = sb
        .raw()
        .arg("--config")
        .arg(&cfg)
        .args(["--json", "check-config"])
        .output()
        .unwrap();
    let report = refused(&out);
    assert_eq!(report["status"], "invalid");
}

#[test]
fn backup_verifies_a_clean_snapshot_and_refuses_to_vouch_for_dirty_edits() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    // Real state: a committed write and a pending proposal.
    let write = json!({
        "request_id": "backup-note",
        "reason": "A note to back up",
        "changes": [{"kind": "put", "path": "Notes/backup-target.md", "revision": null,
                     "text": "# Backup Target\n\nA note that lives in the backup; see [[System/System]].\n"}],
    });
    ok(&sb.run(&["write", &write.to_string()]));
    let rules = "Projects/acme-api/RULES.md";
    let propose = json!({
        "request_id": "backup-proposal",
        "reason": "A pending rule change",
        "changes": [{"kind": "put", "path": rules,
                     "revision": revision_of(&sb.vault().join(rules)),
                     "text": format!("{}\nShip on Tuesdays.\n", sb_core::scaffold::OWNER_RULES_TEMPLATE)}],
    });
    ok(&sb.run(&["propose", &propose.to_string()]));

    let dest = sb.root().join("backups");
    fs::create_dir_all(&dest).unwrap();
    fs::write(dest.join("someone-else.tar"), "unmanaged").unwrap();
    let clean = ok(&sb.run(&[
        "backup",
        "--dest",
        dest.to_str().unwrap(),
        "--verify-restore",
        "--retain",
        "2",
    ]));
    assert_eq!(clean["status"], "verified", "{clean}");
    assert_eq!(clean["restore_verified"], true);
    assert_eq!(clean["dirty_worktree_unverified"], false);
    assert_eq!(clean["dirty_worktree_files"], json!([]));
    assert_eq!(clean["held_save_files"], json!([]));
    assert_eq!(clean["unmanaged_entries"], json!(["someone-else.tar"]));
    let head = sb.git(&sb.vault(), &["rev-parse", "HEAD"]);
    assert_eq!(clean["head"]["oid"], head.trim());
    assert_eq!(
        clean["recovery_refs"]["refs/second-brain/settled"],
        head.trim()
    );
    for check in clean["verification"]["checks"]
        .as_object()
        .unwrap()
        .values()
    {
        assert_eq!(check["ok"], true, "{clean}");
    }
    let snapshot = Path::new(clean["snapshot"].as_str().unwrap()).to_owned();
    let manifest: Value =
        serde_json::from_str(&fs::read_to_string(snapshot.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["restore_verified"], true);
    assert_eq!(manifest["vault_id"], clean["vault_id"]);
    assert_eq!(
        manifest["artifacts"]["vault.bundle"]["sha256"]
            .as_str()
            .unwrap()
            .len(),
        64
    );
    assert!(snapshot.join("state.sqlite.bak").is_file());
    assert!(snapshot.join("vault.bundle").is_file());

    // A dirty work tree and a staged change: backed up, but never "verified".
    std::thread::sleep(std::time::Duration::from_millis(1_100));
    let note = sb.vault().join("Notes/backup-target.md");
    fs::write(
        &note,
        "# Backup Target\n\nEdited by hand and not committed.\n",
    )
    .unwrap();
    fs::write(
        sb.vault().join("Notes/staged.md"),
        "# Staged\n\nStaged only.\n",
    )
    .unwrap();
    sb.git(&sb.vault(), &["add", "Notes/staged.md"]);
    // A save Core held instead of overwriting (as a concurrent editor save leaves it).
    let held = sb.vault().join(".git/second-brain-held");
    fs::create_dir_all(&held).unwrap();
    fs::write(
        held.join("0001.json"),
        json!({"path": "Notes/held-elsewhere.md", "commit": head.trim(), "detail": "synthetic"})
            .to_string(),
    )
    .unwrap();
    let out = sb.run(&[
        "backup",
        "--dest",
        dest.to_str().unwrap(),
        "--verify-restore",
        "--retain",
        "2",
    ]);
    let dirty = refused(&out);
    assert_eq!(dirty["status"], "unverified");
    assert_eq!(dirty["restore_verified"], false);
    assert_eq!(dirty["dirty_worktree_unverified"], true);
    assert_eq!(dirty["held_save_files"], json!(["Notes/held-elsewhere.md"]));
    assert_eq!(
        dirty["unverified_paths"],
        json!([
            "Notes/backup-target.md",
            "Notes/staged.md",
            "Notes/held-elsewhere.md"
        ])
    );
    assert_eq!(
        dirty["verification"]["ok"], true,
        "the artifacts themselves restore"
    );

    // Retention keeps the newest two managed snapshots, always including the newest verified
    // one, and never touches unmanaged entries: the unverified dirty snapshot goes first.
    std::thread::sleep(std::time::Duration::from_millis(1_100));
    let third = sb.run(&["backup", "--dest", dest.to_str().unwrap(), "--retain", "2"]);
    let third = ok(&third);
    assert_eq!(third["status"], "backed_up");
    assert_eq!(third["pruned"].as_array().unwrap().len(), 1);
    assert!(snapshot.exists(), "the newest verified snapshot is kept");
    assert!(!Path::new(dirty["snapshot"].as_str().unwrap()).exists());
    assert!(dest.join("someone-else.tar").is_file());
    let retained: Value =
        serde_json::from_str(&fs::read_to_string(dest.join("second-brain-backups.json")).unwrap())
            .unwrap();
    assert_eq!(retained["snapshots"].as_array().unwrap().len(), 2);
}

#[test]
fn a_failed_backup_never_prunes_the_last_verified_snapshot() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let dest = sb.root().join("backups");
    let first = ok(&sb.run(&[
        "backup",
        "--dest",
        dest.to_str().unwrap(),
        "--verify-restore",
        "--retain",
        "1",
    ]));
    assert_eq!(first["restore_verified"], true, "{first}");
    let verified = Path::new(first["snapshot"].as_str().unwrap()).to_owned();

    // Malicious retention entries: a traversal, a multi-component name and a symlinked
    // snapshot pointing outside the destination. None of them may be removed.
    let victim = sb.root().join("victim");
    fs::create_dir_all(victim.join("inner")).unwrap();
    fs::write(victim.join("manifest.json"), "{}").unwrap();
    fs::write(victim.join("inner/manifest.json"), "{}").unwrap();
    std::os::unix::fs::symlink(&victim, dest.join("second-brain-backup-00000000T000000Z")).unwrap();
    let retention = dest.join("second-brain-backups.json");
    let mut listed: Value = serde_json::from_str(&fs::read_to_string(&retention).unwrap()).unwrap();
    let names = listed["snapshots"].as_array_mut().unwrap();
    names.insert(0, json!("second-brain-backup-00000000T000000Z"));
    names.insert(0, json!("second-brain-backup-x/../../victim"));
    names.insert(0, json!("second-brain-backup-../victim/inner"));
    fs::write(&retention, listed.to_string()).unwrap();

    // A dirty second backup fails verification; with --retain 1 the verified one stays.
    std::thread::sleep(std::time::Duration::from_millis(1_100));
    fs::write(
        sb.vault().join("dirty-note.md"),
        "# Dirty\n\nNot committed.\n",
    )
    .unwrap();
    let out = sb.run(&[
        "backup",
        "--dest",
        dest.to_str().unwrap(),
        "--verify-restore",
        "--retain",
        "1",
    ]);
    let second = refused(&out);
    assert_eq!(second["restore_verified"], false);
    assert_eq!(second["pruned"], json!([]), "{second}");
    assert!(verified.join("manifest.json").is_file());
    assert!(victim.join("manifest.json").is_file());
    assert!(victim.join("inner/manifest.json").is_file());
    assert!(fs::symlink_metadata(dest.join("second-brain-backup-00000000T000000Z")).is_ok());
    let kept: Value = serde_json::from_str(&fs::read_to_string(&retention).unwrap()).unwrap();
    let kept: Vec<&str> = kept["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        kept.iter().all(|n| !n.contains('/') && !n.contains("..")),
        "{kept:?}"
    );
    assert!(!kept.contains(&"second-brain-backup-00000000T000000Z"));
}

#[test]
fn a_sha256_vault_backs_up_and_restores() {
    let sb = Sandbox::new();
    let out = sb
        .raw()
        .env("GIT_DEFAULT_HASH", "sha256")
        .args(["--json", "--state"])
        .arg(sb.state())
        .arg("init-vault")
        .arg("vault")
        .arg("--write-config")
        .arg("cfg/config.toml")
        .output()
        .unwrap();
    ok(&out);
    assert_eq!(
        sb.git(&sb.vault(), &["rev-parse", "--show-object-format"])
            .trim(),
        "sha256"
    );
    ok(&sb.run(&["index"]));
    let write = json!({
        "request_id": "sha256-note",
        "reason": "A note in a SHA-256 Vault",
        "changes": [{"kind": "put", "path": "Notes/sha256-note.md", "revision": null,
                     "text": "# SHA-256 Note\n\nStored in a SHA-256 repository; see [[System/System]].\n"}],
    });
    ok(&sb.run(&["write", &write.to_string()]));
    let dest = sb.root().join("backups");
    let report = ok(&sb.run(&[
        "backup",
        "--dest",
        dest.to_str().unwrap(),
        "--verify-restore",
    ]));
    assert_eq!(report["restore_verified"], true, "{report}");
    assert_eq!(report["object_format"], "sha256");
}

#[test]
fn a_vault_without_state_backs_up_a_valid_empty_state() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let state = sb.state().join("state.sqlite");
    for suffix in ["", "-wal", "-shm"] {
        let _ = fs::remove_file(format!("{}{suffix}", state.display()));
    }
    assert!(!state.exists());
    let dest = sb.root().join("backups");
    let report = ok(&sb.run(&[
        "backup",
        "--dest",
        dest.to_str().unwrap(),
        "--verify-restore",
    ]));
    assert_eq!(report["restore_verified"], true, "{report}");
    assert!(
        report["artifacts"]["state.sqlite.bak"]["sha256"].is_string(),
        "{report}"
    );
    assert!(report.get("state_backup_missing").is_none());
    assert_eq!(report["verification"]["checks"]["state_backup"]["ok"], true);
    assert_eq!(
        report["verification"]["checks"]["state_integrity"]["ok"],
        true
    );
    assert!(state.exists(), "the empty state was created under the lock");
}

#[test]
fn backup_verify_restore_succeeds_when_tmpdir_has_a_symlink_ancestor() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let real_tmp = sb.root().join("real-tmp");
    fs::create_dir_all(&real_tmp).unwrap();
    let link_tmp = sb.root().join("link-tmp");
    std::os::unix::fs::symlink(&real_tmp, &link_tmp).unwrap();
    let dest = sb.root().join("backups");
    let out = sb
        .cmd()
        .env("TMPDIR", &link_tmp)
        .args([
            "backup",
            "--dest",
            dest.to_str().unwrap(),
            "--verify-restore",
        ])
        .output()
        .unwrap();
    let report = ok(&out);
    assert_eq!(report["status"], "verified", "{report}");
    assert_eq!(report["restore_verified"], true, "{report}");
    assert_eq!(
        report["verification"]["checks"]["search_rebuild"]["ok"], true,
        "{report}"
    );
}

#[test]
fn doctor_accepts_client_option_before_subcommand_and_redacts_missing_config_home() {
    let sb = Sandbox::new();
    let home = sb.env.home().to_owned();
    fs::write(
        home.join(".claude.json"),
        r#"{"mcpServers": {"second-brain": {"command": "second-brain", "args": ["--client", "claude-code", "mcp"]}}}"#,
    )
    .unwrap();
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::write(
        home.join(".claude/settings.json"),
        r#"{"hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": "second-brain --client claude-code hook session-start --format json"}]}]}}"#,
    )
    .unwrap();
    // Run without --config/--vault/--state so default config loading fails against $HOME.
    let out = sb.raw().args(["--json", "doctor"]).output().unwrap();
    let raw = text(&out);
    let report: Value = serde_json::from_str(&raw).unwrap();
    let client = |file: &str| {
        report["clients"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["file"] == file)
            .cloned()
            .unwrap()
    };
    assert_eq!(client("~/.claude.json")["mcp"], "configured", "{raw}");
    assert_eq!(
        client("~/.claude/settings.json")["session_start_hook"],
        "configured",
        "{raw}"
    );
    let config_check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "config")
        .unwrap();
    assert_eq!(config_check["level"], "fail", "{raw}");
    let detail = config_check["detail"].as_str().unwrap();
    assert!(detail.contains("~/"), "home should be redacted: {detail}");
    assert!(
        !raw.contains(home.to_string_lossy().as_ref()),
        "raw $HOME leaked in doctor output: {raw}"
    );
}

#[test]
fn backup_leaves_no_partial_directory_when_writer_lock_is_busy() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let dest = sb.root().join("backups");
    let _lock = sb_core::lock::WriterLock::acquire(
        &sb.vault().join(".git"),
        std::time::Duration::from_secs(5),
    )
    .unwrap();
    let out = sb.run(&["backup", "--dest", dest.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1));
    let entries: Vec<String> = fs::read_dir(&dest)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        entries.is_empty(),
        "failed backup must leave no .partial directory: {entries:?}"
    );
}

fn note_request(id: &str, slug: &str) -> String {
    json!({
        "request_id": id,
        "reason": format!("Add {slug}"),
        "changes": [{
            "kind": "put",
            "path": format!("Notes/{slug}.md"),
            "revision": null,
            "text": format!("# {slug}\n\nA short lead for {slug} under [[System/System]].\n"),
        }],
    })
    .to_string()
}

fn check_level(report: &Value, name: &str) -> String {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .map(|c| c["level"].as_str().unwrap().to_owned())
        .unwrap_or_else(|| panic!("no check {name}: {report}"))
}

/// A person discards a Core commit with `git reset --hard`, and the agent resends the request:
/// the resend is a new write (never a replayed receipt of the discarded commit), the note is in
/// the Vault, and verified backups and `doctor` pass.
#[test]
fn a_resend_after_a_reset_lands_again_and_backups_verify() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let req = note_request("req-gamma", "gamma");
    ok(&sb.run_stdin(&["write", "-"], &req));
    sb.git(&sb.vault(), &["reset", "-q", "--hard", "HEAD~1"]);

    let again = ok(&sb.run_stdin(&["write", "-"], &req));
    assert_eq!(again["replayed"], false);
    let head = sb.git(&sb.vault(), &["rev-parse", "HEAD"]);
    assert_eq!(again["commit_sha"], head.trim());
    assert_eq!(ok(&sb.run(&["pull", "Notes/gamma.md"]))["status"], "ok");
    let dest = sb.root().join("backups-first");
    let backup = ok(&sb.run(&[
        "backup",
        "--verify-restore",
        "--dest",
        dest.to_str().unwrap(),
    ]));
    assert_eq!(backup["restore_verified"], true, "{backup}");
    ok(&sb.run_stdin(&["write", "-"], &note_request("req-delta", "delta")));
    let dest = sb.root().join("backups-later");
    let backup = ok(&sb.run(&[
        "backup",
        "--verify-restore",
        "--dest",
        dest.to_str().unwrap(),
    ]));
    assert_eq!(backup["restore_verified"], true, "{backup}");
    let out = sb.run(&["doctor"]);
    let report: Value = serde_json::from_str(&text(&out)).unwrap();
    assert_eq!(out.status.code(), Some(0), "{report}");
    assert_eq!(check_level(&report, "request_ledger"), "ok");
}

/// A Core commit settled on a branch the person later deletes leaves a ledger row no ref
/// reaches: `doctor` fails exactly where `backup --verify-restore` does, until `recover` drops
/// the row.
#[test]
fn a_ledger_row_a_deleted_branch_left_fails_doctor_until_recover() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let vault = sb.vault();
    sb.git(&vault, &["checkout", "-q", "-b", "draft"]);
    ok(&sb.run_stdin(&["write", "-"], &note_request("req-draft", "draft")));
    sb.git(&vault, &["checkout", "-q", "main"]);
    let recovered = ok(&sb.run(&["recover"]));
    assert!(
        recovered["ledger_dropped"].as_array().unwrap().is_empty(),
        "{recovered}"
    );
    sb.git(&vault, &["branch", "-q", "-D", "draft"]);

    let out = sb.run(&["doctor"]);
    let report: Value = serde_json::from_str(&text(&out)).unwrap();
    assert_eq!(out.status.code(), Some(1), "{report}");
    assert_eq!(check_level(&report, "request_ledger"), "fail", "{report}");
    let dest = sb.root().join("backups-first");
    let backup = sb.run(&[
        "backup",
        "--verify-restore",
        "--dest",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(backup.status.code(), Some(1));

    let recovered = ok(&sb.run(&["recover"]));
    assert_eq!(
        recovered["ledger_dropped"],
        json!(["req-draft"]),
        "{recovered}"
    );
    let out = sb.run(&["doctor"]);
    let report: Value = serde_json::from_str(&text(&out)).unwrap();
    assert_eq!(out.status.code(), Some(0), "{report}");
    let dest = sb.root().join("backups-later");
    let backup = ok(&sb.run(&[
        "backup",
        "--verify-restore",
        "--dest",
        dest.to_str().unwrap(),
    ]));
    assert_eq!(backup["restore_verified"], true, "{backup}");
}

/// A Core commit the work tree never received, as a crash right after step 8 leaves it.
fn unpublished_core_commit(sb: &Sandbox, path: &str, body: &str, request_id: &str) {
    use std::io::Write as _;
    use std::process::Stdio;
    let vault = sb.vault();
    let git = |args: &[&str], input: Option<&str>, extra: &[(&str, &str)]| -> String {
        let mut cmd = sb.env.command("git");
        cmd.arg("-C")
            .arg(&vault)
            .args(args)
            .envs(extra.iter().copied());
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.unwrap_or("").as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let blob = git(&["hash-object", "-w", "--stdin"], Some(body), &[]);
    let index = sb.root().join("crash.index");
    let index = index.to_str().unwrap();
    git(&["read-tree", "HEAD"], None, &[("GIT_INDEX_FILE", index)]);
    git(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{blob},{path}"),
        ],
        None,
        &[("GIT_INDEX_FILE", index)],
    );
    let tree = git(&["write-tree"], None, &[("GIT_INDEX_FILE", index)]);
    let message = format!(
        "Add a note\n\nRequest-Id: {request_id}\nInput-Digest: sha256:{}\nSession: test-session\n\
         Reason: Add a note\n",
        "0".repeat(64)
    );
    let core = [
        ("GIT_AUTHOR_NAME", "Second Brain Core"),
        ("GIT_AUTHOR_EMAIL", sb_core::git::CORE_EMAIL),
        ("GIT_COMMITTER_NAME", "Second Brain Core"),
        ("GIT_COMMITTER_EMAIL", sb_core::git::CORE_EMAIL),
    ];
    let commit = git(&["commit-tree", &tree, "-p", "HEAD"], Some(&message), &core);
    git(&["update-ref", "HEAD", &commit], None, &[]);
}

/// `recover` that leaves work in `unfinished` (writes keep refusing `busy`) exits non-zero with
/// a non-success status; once the cause is gone it finishes and exits 0.
#[test]
fn recover_that_cannot_finish_exits_non_zero() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let body = "# Crash Note\n\nA short lead for the crash note.\n";
    unpublished_core_commit(&sb, "Devices/workstation/crash-note.md", body, "req-crash");
    // A Git process killed in the Vault left its lock on the index.
    let lock = sb.vault().join(".git/index.lock");
    fs::write(&lock, "").unwrap();
    let out = sb.run(&["recover"]);
    let write = sb.run_stdin(&["write", "-"], &note_request("req-after", "after"));
    let index = sb.run(&["index"]);
    fs::remove_file(&lock).unwrap();
    let report = refused(&out);
    assert_eq!(report["status"], "incomplete", "{report}");
    let unfinished = report["unfinished"].to_string();
    assert!(unfinished.contains("index.lock"), "{unfinished}");
    // A write and an index both name the cause and the way out, and neither calls the Vault
    // clean.
    for answer in [refused(&write), refused(&index)] {
        assert_eq!(answer["code"], "busy", "{answer}");
        assert!(answer["detail"].to_string().contains("index.lock"));
        assert!(answer["next_step"].to_string().contains("recover"));
        assert!(answer.get("clean").is_none(), "{answer}");
    }

    let report = ok(&sb.run(&["recover"]));
    assert_eq!(report["status"], "recovered", "{report}");
    assert_eq!(sb.read("Devices/workstation/crash-note.md"), body);
    ok(&sb.run_stdin(&["write", "-"], &note_request("req-after", "after")));
}

/// Nothing a symlinked ancestor or a `..` segment spells can put state databases or backup
/// snapshots inside the Vault: `state_path`, `--state` and `backup --dest` are compared as the
/// filesystem resolves them.
#[test]
fn state_and_backups_never_resolve_inside_the_vault() {
    use std::os::unix::fs::symlink;
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let root = sb.root();
    let vault = sb.vault();
    let link = root.join("vault-link");
    symlink(&vault, &link).unwrap();
    let files = || {
        sb.git(
            &vault,
            &[
                "status",
                "--porcelain",
                "--ignored",
                "--untracked-files=all",
            ],
        )
    };
    let before = files();

    // state_path in a configuration file, through the symlink.
    let cfg = root.join("linked.toml");
    fs::write(
        &cfg,
        format!(
            "vault_path = \"{}\"\nstate_path = \"{}/evil-state\"\n",
            vault.display(),
            link.display()
        ),
    )
    .unwrap();
    let out = sb
        .raw()
        .arg("--json")
        .arg("--config")
        .arg(&cfg)
        .arg("check-config")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let out = sb
        .raw()
        .arg("--json")
        .arg("--config")
        .arg(&cfg)
        .arg("index")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));

    // --state with missing segments under the symlink, and through `..`.
    for state in [
        link.join("deep/evil-state"),
        root.join("missing/../vault/evil-state"),
    ] {
        let out = sb
            .raw()
            .arg("--json")
            .arg("--vault")
            .arg(&vault)
            .arg("--state")
            .arg(&state)
            .arg("index")
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(1),
            "{}: {}",
            state.display(),
            text(&out)
        );
    }

    // backup --dest the same ways.
    for dest in [
        link.join("deep/backups"),
        root.join("outside/../vault/nested/backups"),
    ] {
        let out = sb.run(&["backup", "--dest", dest.to_str().unwrap()]);
        assert_eq!(out.status.code(), Some(1), "{}", dest.display());
    }
    assert_eq!(files(), before, "nothing was created inside the Vault");
    for name in ["evil-state", "deep", "nested"] {
        assert!(!vault.join(name).exists(), "{name}");
    }
}

/// `doctor` and `check-config` redact the home directory once, over the whole report: Git and
/// database error texts that embed a path under `HOME` print it as `~`, also when `HOME` names a
/// symlink and the paths are resolved.
#[cfg(unix)]
#[test]
fn doctor_redacts_home_in_every_check_detail() {
    let sb = Sandbox::new();
    let home = fs::canonicalize(sb.env.home()).unwrap();
    let link = sb.root().join("home-link");
    std::os::unix::fs::symlink(&home, &link).unwrap();
    // A Vault nested inside another repository fails vault_git with Git's text.
    let parent = home.join("parent-repo");
    fs::create_dir_all(parent.join("nested-vault")).unwrap();
    sb.git(&parent, &["init", "-q", "-b", "main"]);
    // A state directory bound to another Vault fails db_state with the database path.
    for name in ["vault-a", "vault-b"] {
        let out = sb
            .raw()
            .arg("init-vault")
            .arg(home.join(name))
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    }
    let shared = home.join("shared-state");
    let out = sb
        .raw()
        .arg("--vault")
        .arg(home.join("vault-a"))
        .arg("--state")
        .arg(&shared)
        .args(["--json", "index"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let cases = [
        (
            parent.join("nested-vault"),
            home.join("nested-state"),
            "vault_git",
        ),
        (home.join("vault-b"), shared.clone(), "db_state"),
    ];
    for shown_home in [home.clone(), link.clone()] {
        for (vault, state, failing) in &cases {
            for command in ["doctor", "check-config"] {
                let out = sb
                    .raw()
                    .env("HOME", &shown_home)
                    .arg("--vault")
                    .arg(vault)
                    .arg("--state")
                    .arg(state)
                    .args(["--json", command])
                    .output()
                    .unwrap();
                assert_eq!(out.status.code(), Some(1), "{command}: {}", text(&out));
                let raw = text(&out);
                let report: Value = serde_json::from_str(&raw).unwrap();
                let check = report["checks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|c| c["name"] == *failing)
                    .cloned()
                    .unwrap_or_else(|| panic!("{command} has no {failing}: {raw}"));
                assert_eq!(check["level"], "fail", "{raw}");
                assert!(check["detail"].as_str().unwrap().contains("~/"), "{check}");
                for form in [&home, &link] {
                    assert!(
                        !raw.contains(form.to_string_lossy().as_ref()),
                        "{command} leaked {}: {raw}",
                        form.display()
                    );
                }
            }
        }
    }
}

/// A person who renames a committed note by case only, outside Core: `health` reports the two
/// spellings as uncommitted, a write under the new spelling of a renamed folder is refused, and
/// `doctor` says so too, also where `git status` shows nothing because the file system ignores
/// case.
#[test]
fn a_rename_by_case_outside_core_is_reported_and_blocks_a_twin() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    ok(&sb.run(&["project", "add", "acme", "--title", "Acme"]));
    let vault = sb.vault();
    fs::rename(vault.join("Projects/acme"), vault.join("Projects/Acme")).unwrap();

    // doctor: the work tree is not clean, whatever `git status` can see here.
    let out = sb.run(&["doctor"]);
    let raw = text(&out);
    let report: Value = serde_json::from_str(&raw).unwrap();
    let worktree = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "vault_worktree")
        .unwrap_or_else(|| panic!("no check vault_worktree: {raw}"));
    assert_eq!(worktree["level"], "warn", "{raw}");
    let detail = worktree["detail"].as_str().unwrap();
    assert!(
        detail.contains("3 names Git holds are on disk under another spelling"),
        "{detail}"
    );

    // health: the collision says where the two spellings are, and what heals a rename that is
    // not recorded.
    let health = stdout(&sb.run(&["health"]));
    let collision = health["errors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["code"] == "path_case_collision")
        .unwrap_or_else(|| panic!("no collision: {health}"));
    let detail = collision["detail"].as_str().unwrap();
    assert!(
        detail.ends_with("the work tree lists the first and Git holds the second"),
        "{detail}"
    );
    let next = collision["next_step"].as_str().unwrap();
    assert!(next.contains("rename it back"), "{next}");
    assert!(next.contains("`git mv <old> <new>`"), "{next}");

    // A new note under the spelling the disk shows: Git still holds the other one.
    let request = json!({
        "request_id": "req-respelled-folder",
        "reason": "Add a note to the renamed folder",
        "changes": [{"kind": "put", "path": "Projects/Acme/note.md", "revision": null,
                     "text": "# Acme Note\n\nA new note under the spelling the disk shows.\n"}],
    });
    let refusal = refused(&sb.run_stdin(&["write", "-"], &request.to_string()));
    assert_eq!(refusal["code"], "judged", "{refusal}");
    let problem = refusal["problems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["code"] == "path_case_collision" && p["path"] == "Projects/Acme/note.md")
        .unwrap_or_else(|| panic!("no collision: {refusal}"));
    assert_eq!(
        problem["detail"],
        "\"Projects/Acme\" and \"Projects/acme\" are one name where a file system ignores case; \
         the work tree lists the first and Git holds the second"
    );
    let tracked = sb.git(
        &vault,
        &["ls-tree", "-r", "--name-only", "HEAD", "Projects"],
    );
    assert!(!tracked.contains("Projects/Acme/"), "{tracked}");
    assert!(tracked.contains("Projects/acme/acme.md"), "{tracked}");

    // Renamed back, everything is as it was.
    fs::rename(vault.join("Projects/Acme"), vault.join("Projects/acme")).unwrap();
    let out = sb.run(&["doctor"]);
    let report: Value = serde_json::from_str(&text(&out)).unwrap();
    let worktree = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "vault_worktree")
        .unwrap();
    assert_eq!(worktree["level"], "ok", "{report}");
    let health = ok(&sb.run(&["health"]));
    assert_eq!(health["errors"], json!([]), "{health}");
}
