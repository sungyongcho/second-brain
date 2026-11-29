//! The English starter Vault embedded in the binary and `second-brain init-vault`.
//!
//! `init-vault <dest>` runs before any configuration is loaded. It extracts
//! `examples/starter-vault/` into an empty (or missing) directory, runs `git init -b main` and
//! one initial commit under a synthetic author, creates `<git-common-dir>/second-brain-vault-id`
//! and, with `--write-config`, writes a ready-to-use `config.toml`.
//!
//! Running it again on a Vault it initialized (a clean work tree with a commit and
//! `PRINCIPAL.md`) changes nothing and reports `already_initialized`. Any other non-empty
//! directory, a Git repository without a commit or with uncommitted changes included, is
//! refused untouched.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use include_dir::{Dir, include_dir};
use sb_core::config::{Config, Environment};
use sb_core::git::{LOCATING_VARIABLES, check_git_version};
use serde_json::json;

use crate::tools::{Failure, Output};

/// `examples/starter-vault/`, byte for byte.
pub static STARTER: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/../../examples/starter-vault");

/// The synthetic identity of the initial commit.
pub const STARTER_AUTHOR_NAME: &str = "Starter Owner";
pub const STARTER_AUTHOR_EMAIL: &str = "owner@example.invalid";

/// Every embedded file as a sorted `(relative path, bytes)` list.
pub fn files() -> Vec<(String, &'static [u8])> {
    fn walk(dir: &'static Dir<'static>, out: &mut Vec<(String, &'static [u8])>) {
        for file in dir.files() {
            out.push((
                file.path().to_string_lossy().replace('\\', "/"),
                file.contents(),
            ));
        }
        for sub in dir.dirs() {
            walk(sub, out);
        }
    }
    let mut out = Vec::new();
    walk(&STARTER, &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>, Failure> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(args);
    for name in LOCATING_VARIABLES {
        cmd.env_remove(name);
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", STARTER_AUTHOR_NAME)
        .env("GIT_AUTHOR_EMAIL", STARTER_AUTHOR_EMAIL)
        .env("GIT_COMMITTER_NAME", STARTER_AUTHOR_NAME)
        .env("GIT_COMMITTER_EMAIL", STARTER_AUTHOR_EMAIL);
    let out = cmd
        .output()
        .map_err(|e| Failure::new("git", format!("cannot run git: {e}")))?;
    if !out.status.success() {
        return Err(Failure::new(
            "git",
            format!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    Ok(out.stdout)
}

fn refused(code: &str, detail: String, next_step: &str) -> Output {
    Output::Refused(json!({
        "status": "refused",
        "code": code,
        "detail": detail,
        "next_step": next_step,
    }))
}

/// Whether `dest` is a Vault this command initialized and nobody left half-done: a top-level
/// work tree with a commit, `PRINCIPAL.md`, and nothing uncommitted.
fn initialized(dest: &Path) -> Result<Option<String>, Failure> {
    let top = git(dest, &["rev-parse", "--show-toplevel"])?;
    let top = PathBuf::from(String::from_utf8_lossy(&top).trim());
    if fs::canonicalize(&top).ok() != fs::canonicalize(dest).ok() {
        return Ok(None);
    }
    let Ok(head) = git(dest, &["rev-parse", "--verify", "-q", "HEAD^{commit}"]) else {
        return Ok(None);
    };
    if !dest.join("PRINCIPAL.md").is_file() {
        return Ok(None);
    }
    let dirty = git(dest, &["status", "--porcelain", "--untracked-files=all"])?;
    if !dirty.is_empty() {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&head).trim().to_owned()))
}

/// The `config.toml` text for a Vault and a state directory.
pub fn config_text(vault: &Path, state: &Path) -> Result<String, Failure> {
    let mut table = toml::Table::new();
    table.insert(
        "vault_path".into(),
        toml::Value::String(vault.to_string_lossy().into_owned()),
    );
    table.insert(
        "state_path".into(),
        toml::Value::String(state.to_string_lossy().into_owned()),
    );
    let body = toml::to_string(&table).map_err(|e| Failure::new("config", e))?;
    Ok(format!(
        "# Second Brain configuration, written by `second-brain init-vault`.\n\
         # Every other setting keeps its default; see config.example.toml for the full list.\n\
         {body}"
    ))
}

/// Refuses a configuration file that already holds other content.
fn config_target_free(path: &Path, text: &str) -> Result<bool, Failure> {
    match fs::read_to_string(path) {
        Ok(existing) if existing == text => Ok(false),
        Ok(_) => Err(Failure::new(
            "config_exists",
            format!(
                "{} already exists with other content; nothing was written",
                path.display()
            ),
        )),
        Err(_) => Ok(true),
    }
}

fn write_config(path: &Path, text: &str) -> Result<&'static str, Failure> {
    if !config_target_free(path, text)? {
        return Ok("unchanged");
    }
    if let Some(parent) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(|e| Failure::new("io", format!("{}: {e}", parent.display())))?;
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| Failure::new("io", format!("{}: {e}", path.display())))?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| Failure::new("io", format!("{}: {e}", path.display())))?;
    Ok("written")
}

/// `second-brain init-vault <dest> [--write-config <path>]`.
pub fn init_vault(
    dest: &Path,
    write_config_to: Option<&Path>,
    state: Option<&Path>,
) -> Result<Output, Failure> {
    check_git_version().map_err(|e| Failure::new("git", e))?;
    let state = match state {
        Some(s) => s.to_owned(),
        None => Environment::from_process()
            .default_state_path()
            .ok_or_else(|| {
                Failure::new(
                    "config",
                    "no state directory: pass --state <dir> (neither XDG_STATE_HOME nor HOME is set)",
                )
            })?,
    };
    // The configuration is validated before anything is written: a refused path or an occupied
    // configuration file never leaves a Vault behind.
    let config = match write_config_to {
        Some(path) => {
            let text = config_text(dest, &state)?;
            Config::parse(&text, &Environment::from_process())?;
            config_target_free(path, &text)?;
            Some((path, text))
        }
        None => None,
    };
    let mut created = false;
    let commit = match fs::symlink_metadata(dest) {
        Ok(meta) if !meta.is_dir() => {
            return Ok(refused(
                "not_a_directory",
                format!("{} exists and is not a directory", dest.display()),
                "Choose a new or empty directory for the Vault.",
            ));
        }
        Ok(_) => {
            let mut entries = fs::read_dir(dest)
                .map_err(|e| Failure::new("io", format!("{}: {e}", dest.display())))?;
            if entries.next().is_some() {
                match initialized(dest).unwrap_or(None) {
                    Some(head) => head,
                    None => {
                        return Ok(refused(
                            "directory_not_empty",
                            format!(
                                "{} is not empty and is not a cleanly initialized Vault; nothing \
                                 was changed",
                                dest.display()
                            ),
                            "Pass a new or empty directory, or finish or remove the partial \
                             Vault by hand first.",
                        ));
                    }
                }
            } else {
                created = true;
                extract(dest)?
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dest)
                .map_err(|e| Failure::new("io", format!("{}: {e}", dest.display())))?;
            created = true;
            extract(dest)?
        }
        Err(e) => return Err(Failure::new("io", format!("{}: {e}", dest.display()))),
    };
    let vault_id =
        sb_core::storage::vault_id::vault_id(dest).map_err(|e| Failure::new(e.code(), e))?;
    let mut out = json!({
        "status": if created { "initialized" } else { "already_initialized" },
        "vault_path": dest,
        "state_path": state,
        "commit": commit,
        "vault_id": vault_id,
        "files": files().len(),
    });
    if let Some((path, text)) = config {
        let written = write_config(path, &text)?;
        out["config_path"] = json!(path);
        out["config"] = json!(written);
        out["next_step"] = json!(format!(
            "Run `second-brain --config {} index`, then `health`.",
            path.display()
        ));
    } else {
        out["next_step"] = json!(format!(
            "Run `second-brain --vault {} index`, then `health`.",
            dest.display()
        ));
    }
    Ok(Output::Done(out))
}

/// Writes every starter file into the empty `dest`, then commits them as the root commit.
fn extract(dest: &Path) -> Result<String, Failure> {
    for (rel, bytes) in files() {
        let target = dest.join(&rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| Failure::new("io", format!("{}: {e}", parent.display())))?;
        }
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&target)
            .map_err(|e| Failure::new("io", format!("{}: {e}", target.display())))?;
        file.write_all(bytes)
            .map_err(|e| Failure::new("io", format!("{}: {e}", target.display())))?;
    }
    git(dest, &["init", "-q", "-b", "main"])?;
    git(dest, &["add", "-A"])?;
    git(
        dest,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--no-verify",
            "-m",
            "Initialize the Second Brain starter Vault",
        ],
    )?;
    let head = git(dest, &["rev-parse", "HEAD"])?;
    Ok(String::from_utf8_lossy(&head).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk_files(root: &Path) -> Vec<(String, Vec<u8>)> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    walk(root, &path, out);
                } else {
                    let rel = path
                        .strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned();
                    out.push((rel, fs::read(&path).unwrap()));
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out.sort();
        out
    }

    #[test]
    fn the_embedded_starter_vault_matches_the_checkout_byte_for_byte() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/starter-vault");
        let disk = disk_files(&root);
        let embedded: Vec<(String, Vec<u8>)> =
            files().into_iter().map(|(p, b)| (p, b.to_vec())).collect();
        assert_eq!(
            embedded.iter().map(|(p, _)| p).collect::<Vec<_>>(),
            disk.iter().map(|(p, _)| p).collect::<Vec<_>>()
        );
        assert_eq!(embedded, disk);
        assert_eq!(embedded.len(), 24);
    }

    #[test]
    fn the_sample_rules_file_is_the_scaffold_template() {
        let rules = files()
            .into_iter()
            .find(|(p, _)| p == "Projects/acme-api/RULES.md")
            .unwrap();
        assert_eq!(rules.1, sb_core::scaffold::OWNER_RULES_TEMPLATE.as_bytes());
    }

    #[test]
    fn the_config_text_parses_back() {
        let text = config_text(Path::new("/srv/vault \"x\""), Path::new("/srv/state")).unwrap();
        let config = Config::parse(&text, &Environment::default()).unwrap();
        assert_eq!(config.vault_path, Path::new("/srv/vault \"x\""));
        assert_eq!(config.state_path, Path::new("/srv/state"));
    }
}
