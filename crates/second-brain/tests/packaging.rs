//! The packaging files stay what the docs promise: a parsing `config.example.toml`, a CLI/MCP-only
//! container with no exposed port and an unprivileged user, and systemd user units.

use std::fs;

use sb_core::config::{Config, Environment};
use sb_testkit::workspace_root;

fn read(rel: &str) -> String {
    fs::read_to_string(workspace_root().join(rel)).unwrap()
}

#[test]
fn the_example_configuration_parses_with_every_default() {
    let config = Config::parse(&read("config.example.toml"), &Environment::default()).unwrap();
    assert_eq!(config.soft_doc_chars, 8_000);
    assert_eq!(config.max_doc_chars, 16_000);
    assert_eq!(config.verified_days, 90);
    assert_eq!(config.context_max_logs, 10);
    assert!(!config.governance.gate_all_writes);
}

#[test]
fn the_container_is_cli_and_mcp_only() {
    let docker = read("Dockerfile");
    let lines: Vec<&str> = docker
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .collect();
    assert!(!lines.iter().any(|l| l.starts_with("EXPOSE")));
    assert!(lines.iter().any(|l| l.starts_with("FROM rust:")));
    assert!(lines.contains(&"FROM debian:bookworm-slim"));
    assert!(lines.contains(&"USER second-brain"));
    assert!(docker.contains("chmod 0700 /data /data/vault /data/state"));
    assert!(docker.contains("install -y --no-install-recommends git \\"));
    assert!(docker.contains("CMD [\"mcp\"]"));
    assert!(
        !lines
            .iter()
            .any(|l| l.contains(" ui") || l.contains("\"ui\"")),
        "the viewer stays native-only"
    );
}

#[test]
fn the_backup_units_are_user_units_that_verify_the_backup() {
    for unit in [
        "deploy/second-brain-backup.service",
        "deploy/second-brain-backup.timer",
    ] {
        // A user unit runs as the account that installs it: it pins no user or group.
        let text = read(unit).to_lowercase();
        for pinned in ["user=", "group="] {
            assert!(!text.contains(pinned), "{unit} pins {pinned}");
        }
    }
    assert!(read("deploy/second-brain-backup.service").contains("backup --verify-restore"));
    assert!(read("deploy/second-brain-backup.timer").contains("OnCalendar=daily"));
}

#[test]
fn the_audit_units_are_unprivileged_user_units() {
    for unit in [
        "deploy/second-brain-audit.service",
        "deploy/second-brain-audit.timer",
    ] {
        // A user unit runs as the account that installs it: it pins no user or group.
        let text = read(unit).to_lowercase();
        for pinned in ["user=", "group="] {
            assert!(!text.contains(pinned), "{unit} pins {pinned}");
        }
    }
    let service = read("deploy/second-brain-audit.service");
    for needle in [
        "Type=oneshot",
        "Environment=PATH=%h/.local/bin:%h/.cargo/bin:%h/.opencode/bin:/usr/local/bin:/usr/bin:/bin",
        "ExecStart=/usr/bin/env second-brain audit run --trigger timer",
        "Nice=10",
        "IOSchedulingClass=idle",
        "NoNewPrivileges=true",
    ] {
        assert!(service.contains(needle), "audit service misses {needle}");
    }
    let timer = read("deploy/second-brain-audit.timer");
    for needle in [
        "OnCalendar=daily",
        "RandomizedDelaySec=15min",
        "Persistent=true",
        "WantedBy=timers.target",
    ] {
        assert!(timer.contains(needle), "audit timer misses {needle}");
    }
}
