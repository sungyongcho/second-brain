//! Documentation checks: the published docs stay true to the binary and the repository.
//!
//! - `docs/mcp-tools.md` matches what the compiled binary renders and serves (ten tools).
//! - `init-vault` writes exactly `examples/starter-vault/`, byte for byte.
//! - Every picture `README.md` shows, in Markdown or in HTML, exists under `assets/`, is a real
//!   PNG, GIF or self-contained SVG and stays under 3 MiB; every file under `assets/` is shown.
//! - Every relative link in `README.md` resolves.
//! - `THIRD_PARTY_NOTICES.md` lists every package pinned in `Cargo.lock`.
//! - `SECURITY.md` covers the points the release promises.
//! - The `deploy/` templates hard-code no home directory and pin no user or group.

use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

use regex::Regex;
use sb_testkit::{IsolatedEnv, list_files, workspace_root};
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_second-brain");

fn read(rel: &str) -> String {
    fs::read_to_string(workspace_root().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

/// A fresh starter Vault from the compiled binary, with its configuration.
struct Starter {
    env: IsolatedEnv,
    config: std::path::PathBuf,
    vault: std::path::PathBuf,
}

impl Starter {
    fn new() -> Starter {
        let env = IsolatedEnv::new();
        let vault = env.home().join("vault");
        let config = env.home().join("config.toml");
        let out = env
            .command(BIN)
            .arg("init-vault")
            .arg(&vault)
            .arg("--write-config")
            .arg(&config)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Starter { env, config, vault }
    }

    fn command(&self) -> Command {
        let mut cmd = self.env.command(BIN);
        cmd.arg("--config").arg(&self.config);
        cmd
    }
}

#[test]
fn agent_instructions_match_the_setup_guide() {
    let guide = read("docs/setup-agents.md");
    let (_, section) = guide.split_once("## Agent instructions\n").unwrap();
    let (_, fenced) = section.split_once("```markdown\n").unwrap();
    let (block, _) = fenced.split_once("```").unwrap();
    let out = IsolatedEnv::new()
        .command(BIN)
        .arg("agent-instructions")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, block.as_bytes());
}

#[test]
fn the_mcp_reference_matches_the_live_binary() {
    let pinned = read("docs/mcp-tools.md");
    let rendered = Command::new(BIN).arg("mcp-docs").output().unwrap();
    assert!(rendered.status.success());
    assert_eq!(
        String::from_utf8(rendered.stdout).unwrap(),
        pinned,
        "docs/mcp-tools.md drifted; run `cargo run -p second-brain -- mcp-docs --output docs/mcp-tools.md`"
    );

    let starter = Starter::new();
    assert!(
        starter
            .command()
            .arg("index")
            .output()
            .unwrap()
            .status
            .success()
    );
    let mut child = starter
        .command()
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let messages = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "docs-test", "version": "0"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
    ];
    {
        let stdin = child.stdin.as_mut().unwrap();
        for m in &messages {
            writeln!(stdin, "{m}").unwrap();
        }
    }
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    let list = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|v| v["id"] == 2)
        .expect("tools/list response");
    let served: Vec<String> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(served.len(), 10, "{served:?}");

    // The table and the per-tool sections list exactly the served tools, in order.
    let row = Regex::new(r"(?m)^\| (\d+) \| `([a-z_]+)` \|").unwrap();
    let table: Vec<String> = row
        .captures_iter(&pinned)
        .map(|c| c[2].to_owned())
        .collect();
    assert_eq!(table, served);
    let section = Regex::new(r"(?m)^## `([a-z_]+)`$").unwrap();
    let sections: Vec<String> = section
        .captures_iter(&pinned)
        .map(|c| c[1].to_owned())
        .collect();
    assert_eq!(sections, served);
}

#[test]
fn init_vault_writes_exactly_the_checked_in_starter_vault() {
    let starter = Starter::new();
    let example = workspace_root().join("examples/starter-vault");
    let expected = list_files(&example);
    let written: Vec<String> = list_files(&starter.vault)
        .into_iter()
        .filter(|p| !p.starts_with(".git/"))
        .collect();
    assert_eq!(written, expected);
    for rel in &expected {
        assert_eq!(
            fs::read(starter.vault.join(rel)).unwrap(),
            fs::read(example.join(rel)).unwrap(),
            "{rel}"
        );
    }
}

/// Relative link targets in Markdown: `[text](target)` and `![alt](target)`.
fn markdown_links(text: &str) -> Vec<(bool, String)> {
    let link = Regex::new(r"(!?)\[[^\]]*\]\(([^)\s]+)\)").unwrap();
    link.captures_iter(text)
        .map(|c| (&c[1] == "!", c[2].to_owned()))
        .filter(|(_, t)| {
            !t.starts_with("http://") && !t.starts_with("https://") && !t.starts_with('#')
        })
        .collect()
}

/// The relative pictures a page shows: Markdown images, and the `src` and `srcset` of HTML
/// `img` and `source` elements.
fn shown_pictures(text: &str) -> Vec<String> {
    let mut shown: Vec<String> = markdown_links(text)
        .into_iter()
        .filter(|(image, _)| *image)
        .map(|(_, t)| t)
        .collect();
    let html = Regex::new(r#"<(?:img|source)\b[^>]*?\bsrc(?:set)?="([^"\s]+)""#).unwrap();
    shown.extend(
        html.captures_iter(text)
            .map(|c| c[1].to_owned())
            .filter(|t| !t.starts_with("http://") && !t.starts_with("https://")),
    );
    shown
}

#[test]
fn readme_images_exist_and_are_shown() {
    let readme = read("README.md");
    let images = shown_pictures(&readme);
    for required in [
        "assets/logo.svg",
        "assets/demo.gif",
        "assets/architecture-light.svg",
        "assets/architecture-dark.svg",
        "assets/ui-proposals-light.png",
        "assets/ui-proposal-light.png",
        "assets/ui-proposal-dark.png",
        "assets/ui-status-dark.png",
    ] {
        assert!(
            images.iter().any(|i| i == required),
            "README.md shows {required}"
        );
    }
    for rel in &images {
        assert!(rel.starts_with("assets/"), "{rel} lives under assets/");
        let bytes = fs::read(workspace_root().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"));
        let png = bytes.starts_with(b"\x89PNG\r\n\x1a\n");
        let gif = bytes.starts_with(b"GIF89a") || bytes.starts_with(b"GIF87a");
        let svg = bytes.starts_with(b"<svg xmlns=\"http://www.w3.org/2000/svg\"");
        assert!(png || gif || svg, "{rel} is a PNG, a GIF or an SVG");
        assert_eq!(
            rel.ends_with(".png"),
            png,
            "{rel} extension matches its format"
        );
        assert_eq!(
            rel.ends_with(".svg"),
            svg,
            "{rel} extension matches its format"
        );
        if svg {
            // A picture that stands alone: no script, and nothing fetched from elsewhere.
            let text = String::from_utf8(bytes.clone()).unwrap_or_else(|e| panic!("{rel}: {e}"));
            for forbidden in [
                "<script",
                "<foreignObject",
                "<image",
                "href=",
                "url(http",
                "@import",
            ] {
                assert!(!text.contains(forbidden), "{rel} holds {forbidden}");
            }
        }
        assert!(bytes.len() < 3 * 1024 * 1024, "{rel} stays under 3 MiB");
    }
    // Every committed picture is shown somewhere.
    for rel in list_files(&workspace_root().join("assets")) {
        let path = format!("assets/{rel}");
        assert!(images.contains(&path), "{path} is unused");
    }
}

#[test]
fn readme_relative_links_resolve() {
    let readme = read("README.md");
    for (_, target) in markdown_links(&readme) {
        let path = target.split('#').next().unwrap();
        assert!(
            workspace_root().join(path).exists(),
            "README.md links to missing {target}"
        );
    }
    for doc in [
        "docs/install.md",
        "docs/mcp-tools.md",
        "docs/hooks.md",
        "docs/setup-agents.md",
        "docs/filesystem-support.md",
        "docs/cli.md",
        "docs/architecture.md",
        "docs/governance.md",
        "SECURITY.md",
        "CONTRIBUTING.md",
        "LICENSE",
        "THIRD_PARTY_NOTICES.md",
    ] {
        assert!(
            readme.contains(&format!("]({doc}")),
            "README.md links {doc}"
        );
    }
}

/// Markdown under `docs/`, plus the two root policies, and every relative link in them.
fn linked_documents() -> Vec<String> {
    let mut files: Vec<String> = list_files(&workspace_root().join("docs"))
        .into_iter()
        .filter(|rel| rel.ends_with(".md"))
        .map(|rel| format!("docs/{rel}"))
        .collect();
    files.extend(["CONTRIBUTING.md".to_owned(), "SECURITY.md".to_owned()]);
    files.sort();
    files
}

#[test]
fn doc_relative_links_resolve() {
    for rel in linked_documents() {
        let text = read(&rel);
        let base = workspace_root()
            .join(&rel)
            .parent()
            .expect("document directory")
            .to_path_buf();
        for (_, target) in markdown_links(&text) {
            let path = target.split('#').next().unwrap();
            if path.is_empty() {
                continue;
            }
            let resolved = base.join(path);
            assert!(resolved.exists(), "{rel} links to missing {target}");
        }
    }
}

#[test]
fn third_party_notices_cover_every_locked_package() {
    let lock: toml::Table = toml::from_str(&read("Cargo.lock")).unwrap();
    let notices = read("THIRD_PARTY_NOTICES.md");
    let mut third_party = 0;
    for package in lock["package"].as_array().unwrap() {
        if package.get("source").is_none() {
            continue; // a workspace crate
        }
        third_party += 1;
        let name = package["name"].as_str().unwrap();
        let version = package["version"].as_str().unwrap();
        assert!(
            notices.contains(&format!("| `{name}` | {version} |")),
            "THIRD_PARTY_NOTICES.md lists {name} {version}"
        );
    }
    assert!(notices.contains(&format!("pins {third_party} third-party crates")));
    assert!(notices.contains("SIL Open Font License, Version 1.1"));
    assert!(read("LICENSE").starts_with("MIT License\n\nCopyright (c) 2026 Sungyong Cho\n"));
}

#[test]
fn security_policy_covers_the_promised_points() {
    // Compare with line wrapping collapsed.
    let security = read("SECURITY.md")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for needle in [
        "same OS user",
        "same UID",
        "human_presence_required",
        "127.0.0.1",
        "127.0.0.0/8",
        "RFC 6265",
        "--bind <addr>",
        "multi-user host",
        "bootstrap token",
        "SameSite=Strict",
        "Host:",
        "Origin",
        "CSRF",
        "ort-sys",
        "Hugging Face",
        "--features embed",
        "2.38",
        "3.51.3",
        "no in-place schema upgrade",
        "dev@sungyongcho.com",
    ] {
        assert!(security.contains(needle), "SECURITY.md mentions {needle}");
    }
}

#[test]
fn deploy_templates_pin_no_home_user_or_group() {
    let root = workspace_root().join("deploy");
    let files = list_files(&root);
    assert!(!files.is_empty());
    for rel in files {
        let text = fs::read_to_string(root.join(&rel)).unwrap();
        for line in text.lines().filter(|l| !l.trim_start().starts_with('#')) {
            assert!(
                !line.contains("/home/") && !line.contains("/Users/"),
                "deploy/{rel} hard-codes a home directory"
            );
            for key in ["User=", "Group=", "WorkingDirectory=/"] {
                assert!(!line.starts_with(key), "deploy/{rel} pins {key}");
            }
        }
    }
}
