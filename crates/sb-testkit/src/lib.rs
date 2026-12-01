//! Test support shared by the workspace's integration tests.
//!
//! - [`workspace_root`] and fixture paths (`tests/golden`, `tests/corpus`, `tests/fixtures`).
//! - [`TempVault`]: materializes a directory tree into a fresh Git repository under an isolated
//!   temporary `HOME`, with explicit `GIT_AUTHOR_*` / `GIT_COMMITTER_*` identities, so no test
//!   ever reads the developer's Git configuration or a real Vault.
//! - [`role_of`]: the path-only role classifier of the Vault schema, for corpus checks.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

/// Root of the Cargo workspace.
pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("crate lives two levels below the workspace root")
        .to_path_buf()
}

/// `tests/golden` in the workspace.
pub fn golden_dir() -> PathBuf {
    workspace_root().join("tests/golden")
}

/// `tests/corpus` in the workspace.
pub fn corpus_dir() -> PathBuf {
    workspace_root().join("tests/corpus")
}

/// `tests/fixtures` in the workspace.
pub fn fixtures_dir() -> PathBuf {
    workspace_root().join("tests/fixtures")
}

/// Reads and parses a JSON file.
pub fn read_json(path: &Path) -> serde_json::Value {
    let text = fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Fixed identity and clock for fixture commits.
pub const FIXTURE_NAME: &str = "Fixture Author";
/// Fixed fixture e-mail on a reserved domain.
pub const FIXTURE_EMAIL: &str = "fixture@example.invalid";
/// Fixed fixture commit date (RFC 2822).
pub const FIXTURE_DATE: &str = "Thu, 01 Jan 2026 00:00:00 +0000";

/// Variables kept from the parent environment so toolchains keep working.
const PRESERVED: &[&str] = &["PATH", "CARGO_HOME", "RUSTUP_HOME", "LANG", "TZ"];

/// An isolated environment: a temporary `HOME`, no inherited Git configuration, fixed identity.
pub struct IsolatedEnv {
    home: TempDir,
    vars: BTreeMap<String, OsString>,
}

impl IsolatedEnv {
    /// Builds the environment. `CARGO_HOME` and `RUSTUP_HOME` are preserved, resolved against the
    /// parent `HOME` when unset so swapping `HOME` never loses the toolchain.
    pub fn new() -> Self {
        let home = tempfile::Builder::new()
            .prefix("sb-home-")
            .tempdir()
            .expect("temp HOME");
        let mut vars = BTreeMap::new();
        for key in PRESERVED {
            if let Some(value) = std::env::var_os(key) {
                vars.insert((*key).to_owned(), value);
            }
        }
        if let Some(parent_home) = std::env::var_os("HOME") {
            for (key, sub) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
                vars.entry(key.to_owned())
                    .or_insert_with(|| Path::new(&parent_home).join(sub).into_os_string());
            }
        }
        let home_path = home.path().as_os_str().to_owned();
        let set = |vars: &mut BTreeMap<String, OsString>, k: &str, v: OsString| {
            vars.insert(k.to_owned(), v);
        };
        set(&mut vars, "HOME", home_path.clone());
        set(
            &mut vars,
            "XDG_CONFIG_HOME",
            home.path().join(".config").into_os_string(),
        );
        set(&mut vars, "GIT_CONFIG_NOSYSTEM", "1".into());
        set(
            &mut vars,
            "GIT_CONFIG_GLOBAL",
            home.path().join(".gitconfig").into_os_string(),
        );
        set(&mut vars, "GIT_TERMINAL_PROMPT", "0".into());
        for (k, v) in [
            ("GIT_AUTHOR_NAME", FIXTURE_NAME),
            ("GIT_AUTHOR_EMAIL", FIXTURE_EMAIL),
            ("GIT_AUTHOR_DATE", FIXTURE_DATE),
            ("GIT_COMMITTER_NAME", FIXTURE_NAME),
            ("GIT_COMMITTER_EMAIL", FIXTURE_EMAIL),
            ("GIT_COMMITTER_DATE", FIXTURE_DATE),
        ] {
            set(&mut vars, k, v.into());
        }
        Self { home, vars }
    }

    /// The temporary `HOME`.
    pub fn home(&self) -> &Path {
        self.home.path()
    }

    /// The full variable set applied to child processes (nothing else is inherited).
    pub fn vars(&self) -> &BTreeMap<String, OsString> {
        &self.vars
    }

    /// A command with a cleared environment plus [`IsolatedEnv::vars`].
    pub fn command(&self, program: &str) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear().envs(&self.vars);
        cmd
    }
}

impl Default for IsolatedEnv {
    fn default() -> Self {
        Self::new()
    }
}

/// A temporary Git-backed Vault materialized from a source tree.
pub struct TempVault {
    env: IsolatedEnv,
    dir: Root,
}

/// Where a [`TempVault`] lives: a fresh temporary directory, or a named directory it created
/// and removes when dropped.
enum Root {
    Temp(TempDir),
    Named(PathBuf),
}

impl Drop for Root {
    fn drop(&mut self) {
        if let Root::Named(path) = self {
            let _ = fs::remove_dir_all(path);
        }
    }
}

impl TempVault {
    /// Copies every regular file under `source` into a new repository on `main` and commits it.
    pub fn materialize(source: &Path) -> Self {
        Self::materialize_as(source, None, "Materialize fixture")
            .expect("a temporary directory needs no name")
    }

    /// [`TempVault::materialize`] committed with `message`, at `at` when given: a directory that
    /// must not exist yet (its parent is created), removed again when the Vault is dropped.
    pub fn materialize_as(
        source: &Path,
        at: Option<&Path>,
        message: &str,
    ) -> std::io::Result<Self> {
        let env = IsolatedEnv::new();
        let dir = match at {
            Some(path) => {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::create_dir(path)?;
                Root::Named(path.to_owned())
            }
            None => Root::Temp(tempfile::Builder::new().prefix("sb-vault-").tempdir()?),
        };
        let vault = Self { env, dir };
        copy_tree(source, vault.path());
        vault.git(&["init", "-q", "-b", "main"]);
        vault.git(&["add", "-A"]);
        vault.git(&["commit", "-q", "--no-gpg-sign", "-m", message]);
        Ok(vault)
    }

    /// The Vault root.
    pub fn path(&self) -> &Path {
        match &self.dir {
            Root::Temp(dir) => dir.path(),
            Root::Named(path) => path,
        }
    }

    /// The isolated environment Git runs in.
    pub fn env(&self) -> &IsolatedEnv {
        &self.env
    }

    /// Runs `git` in the Vault and returns stdout; panics with stderr on failure.
    pub fn git(&self, args: &[&str]) -> String {
        let out = self.git_output(args);
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).expect("git output is UTF-8")
    }

    /// Runs `git` in the Vault and returns the raw output.
    pub fn git_output(&self, args: &[&str]) -> Output {
        self.env
            .command("git")
            .arg("-C")
            .arg(self.path())
            .args(args)
            .output()
            .expect("git runs")
    }
}

fn copy_tree(from: &Path, to: &Path) {
    for entry in fs::read_dir(from).unwrap_or_else(|e| panic!("{}: {e}", from.display())) {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        let dest = to.join(entry.file_name());
        if kind.is_dir() {
            fs::create_dir_all(&dest).unwrap();
            copy_tree(&entry.path(), &dest);
        } else if kind.is_file() {
            fs::copy(entry.path(), &dest).unwrap();
        }
    }
}

/// Every file under `root`, as sorted `/`-separated relative paths.
pub fn list_files(root: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                walk(root, &path, out);
            } else {
                let rel = path.strip_prefix(root).unwrap();
                out.push(
                    rel.components()
                        .map(|c| c.as_os_str().to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join("/"),
                );
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

/// The seven fixed top-level areas.
pub const AREAS: [&str; 7] = [
    "Projects",
    "Accounts",
    "Deployments",
    "Devices",
    "Life",
    "Notes",
    "System",
];

/// The eight document roles.
pub const ROLES: [&str; 8] = [
    "hub", "rules", "todo", "plan", "slice", "log", "account", "note",
];

const RULE_FILES: [&str; 9] = [
    "shared",
    "plans",
    "Projects",
    "Accounts",
    "Deployments",
    "Devices",
    "Life",
    "Notes",
    "System",
];

fn is_log_name(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() > 14
        && name.ends_with(".md")
        && b[..10].iter().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 {
                *c == b'-'
            } else {
                c.is_ascii_digit()
            }
        })
        && b[10] == b'-'
        && !name[11..name.len() - 3].is_empty()
}

/// The role of a canonical Vault document path, from the path alone (`None` outside the layout).
pub fn role_of(path: &str) -> Option<&'static str> {
    if path == "PRINCIPAL.md" {
        return Some("rules");
    }
    let parts: Vec<&str> = path.split('/').collect();
    if !path.ends_with(".md") || parts.len() < 2 || !AREAS.contains(&parts[0]) {
        return None;
    }
    let owned: Option<(&str, &[&str])> = match parts[0] {
        "Projects" if parts.len() > 2 => Some((parts[1], &parts[2..])),
        "System" => Some(("System", &parts[1..])),
        _ => None,
    };
    if let Some((name, rest)) = owned {
        let role = match rest {
            [file] if *file == format!("{name}.md") => Some("hub"),
            ["RULES.md"] => Some("rules"),
            ["TODO.md"] => Some("todo"),
            ["plans", plan, file] if *file == format!("{plan}.md") => Some("plan"),
            ["plans", _, "slices", _] => Some("slice"),
            ["logs", file] if is_log_name(file) => Some("log"),
            ["rules", file]
                if name == "System"
                    && RULE_FILES.contains(&file.strip_suffix(".md").unwrap_or("")) =>
            {
                Some("rules")
            }
            _ => None,
        };
        if role.is_some() {
            return role;
        }
    }
    if parts[0] == "Accounts" && parts.len() == 5 && parts[4] == "account.md" {
        return Some("account");
    }
    Some("note")
}

/// Full-path wikilink targets (`[[target#anchor|alias]]` -> `target`) written in `text`,
/// skipping inline code spans and self-anchors.
pub fn wikilink_targets(text: &str) -> Vec<String> {
    let re = regex::Regex::new(r"!?\[\[([^\[\]|#]*)(#[^\[\]|]*)?(\|[^\[\]]*)?\]\]").unwrap();
    let mut out = Vec::new();
    for line in text.lines() {
        let mut visible = String::new();
        for (i, part) in line.split('`').enumerate() {
            if i % 2 == 0 {
                visible.push_str(part);
            }
        }
        for cap in re.captures_iter(&visible) {
            let target = cap[1].trim();
            if !target.is_empty() {
                out.push(target.to_owned());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_from_paths() {
        let cases = [
            ("PRINCIPAL.md", Some("rules")),
            ("System/System.md", Some("hub")),
            ("System/rules/shared.md", Some("rules")),
            ("System/rules/other.md", Some("note")),
            ("Projects/acme/acme.md", Some("hub")),
            ("Projects/acme/RULES.md", Some("rules")),
            ("Projects/acme/TODO.md", Some("todo")),
            ("Projects/acme/plans/p/p.md", Some("plan")),
            ("Projects/acme/plans/p/slices/s.md", Some("slice")),
            ("Projects/acme/logs/2026-01-02-x.md", Some("log")),
            ("Projects/acme/logs/x.md", Some("note")),
            ("Accounts/a/b/c/account.md", Some("account")),
            ("Accounts/a/b/account.md", Some("note")),
            ("Elsewhere/x.md", None),
            ("README.md", None),
        ];
        for (path, role) in cases {
            assert_eq!(role_of(path), role, "{path}");
        }
    }

    #[test]
    fn wikilinks_skip_code_and_self_anchors() {
        let text = "See [[Notes/a|A]] and [[Notes/b#H]] but `[[Notes/c]]` and [[#Self]].";
        assert_eq!(wikilink_targets(text), vec!["Notes/a", "Notes/b"]);
    }
}
