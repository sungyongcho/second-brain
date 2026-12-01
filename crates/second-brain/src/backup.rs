//! `second-brain backup [--dest <dir>] [--verify-restore] [--retain N]`: a coordinated snapshot
//! of `state.sqlite` and the Vault's Git history, and an honest restore check.
//!
//! Under `<git-common-dir>/second-brain-writer.lock`, so both halves capture the same turn:
//!
//! 1. list uncommitted work-tree and index changes and held saves;
//! 2. copy `state.sqlite` with SQLite's online backup API into `state.sqlite.bak`;
//! 3. `git bundle create vault.bundle --all` (`HEAD`, branches and `refs/second-brain/*`);
//! 4. write `manifest.json`: the Vault id, `HEAD` and every ref OID, the SHA-256 of each
//!    artifact, and the dirty and held paths.
//!
//! A Vault without a `state.sqlite` yet gets an empty, valid one created under the lock, so every
//! snapshot holds both halves; a snapshot that still lacks `state.sqlite.bak` is never verified
//! (`state_backup_missing`).
//!
//! `--verify-restore` then restores both artifacts into a temporary directory (with the source's
//! Git object format, `sha1` or `sha256`), checks the hashes, runs `PRAGMA integrity_check`,
//! checks that every `request_ledger` commit exists in the restored repository, and rebuilds
//! `search.sqlite` there. `restore_verified` is `true` only when every check passed and nothing
//! was dirty or held: a snapshot never claims to cover edits it could not see.
//!
//! `--retain N` keeps the newest `N` managed snapshots, and always the newest verified one: a
//! failed or unverified backup never prunes the last snapshot known to restore. Only immediate
//! child directories named `second-brain-backup-*` (no separator, no `..`, no symlink) are ever
//! removed. `search.sqlite`, `vectors.sqlite` and `metrics.sqlite` are not backed up; the first
//! two rebuild from the Vault and the last is best effort.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read as _;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use sb_core::config::Config;
use sb_core::git::{self as core_git, Hooks, Repo};
use sb_core::lock::WriterLock;
use sb_core::storage::Db;
use sb_core::turn::{Core, CoreOptions, held_saves};
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};

use crate::tools::{Failure, Output};

/// The prefix of every snapshot directory this command manages.
pub const SNAPSHOT_PREFIX: &str = "second-brain-backup-";
/// The retention manifest in the destination directory.
pub const RETENTION_FILE: &str = "second-brain-backups.json";
/// The artifacts of one snapshot.
pub const STATE_ARTIFACT: &str = "state.sqlite.bak";
pub const BUNDLE_ARTIFACT: &str = "vault.bundle";
pub const MANIFEST: &str = "manifest.json";

fn io(path: &Path) -> impl Fn(std::io::Error) -> Failure + '_ {
    move |e| Failure::new("io", format!("{}: {e}", path.display()))
}

fn sha256_file(path: &Path) -> Result<(String, u64), Failure> {
    let mut file = fs::File::open(path).map_err(io(path))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf).map_err(io(path))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        hasher.update(&buf[..n]);
    }
    Ok((
        hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
        total,
    ))
}

/// A `git` command that runs no hook, with the locating and injecting variables removed.
fn git(dir: &Path) -> Command {
    let mut cmd = core_git::command(Hooks::Off);
    cmd.arg("-C").arg(dir);
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd
}

fn run_git(dir: &Path, args: &[&str]) -> Result<Vec<u8>, Failure> {
    let out = git(dir)
        .args(args)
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

/// Every ref and its OID, from `git for-each-ref`.
fn refs(dir: &Path) -> Result<BTreeMap<String, String>, Failure> {
    let out = run_git(dir, &["for-each-ref", "--format=%(refname) %(objectname)"])?;
    Ok(String::from_utf8_lossy(&out)
        .lines()
        .filter_map(|l| l.split_once(' '))
        .map(|(r, o)| (r.to_owned(), o.to_owned()))
        .collect())
}

/// Paths `git status` reports as differing from `HEAD` (work tree, index or untracked).
fn dirty_paths(repo: &Repo) -> Result<Vec<String>, Failure> {
    let out = repo
        .run(&["status", "--porcelain=v1", "-z", "--untracked-files=all"])
        .map_err(|e| Failure::new("git", e))?;
    let mut paths = Vec::new();
    let mut fields = out.split(|b| *b == 0).filter(|f| !f.is_empty());
    while let Some(entry) = fields.next() {
        if entry.len() < 4 {
            continue;
        }
        let (code, path) = (&entry[..2], &entry[3..]);
        paths.push(String::from_utf8_lossy(path).into_owned());
        // A rename or copy carries its source path as the next field.
        if code.contains(&b'R') || code.contains(&b'C') {
            fields.next();
        }
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn backup_state(
    core: &Core,
    state_path: &Path,
    vault_id: &str,
    dest: &Path,
) -> Result<bool, Failure> {
    let source = state_path.join(Db::State.file_name());
    if !source.is_file() {
        // A fresh Vault: create the empty, valid state.sqlite (schema and Vault id) under the
        // writer lock the caller holds, so the snapshot covers real state.
        let storage = core.storage().map_err(Failure::from)?;
        storage
            .open(Db::State)
            .map_err(|e| Failure::new(e.code(), e))?;
    }
    if !source.is_file() {
        return Ok(false);
    }
    let src = sb_core::storage::open_read_only(state_path, Db::State, vault_id)
        .map_err(|e| Failure::new(e.code(), e))?;
    let mut dst = Connection::open(dest).map_err(|e| Failure::new("storage", e))?;
    {
        let backup = rusqlite::backup::Backup::new(&src, &mut dst)
            .map_err(|e| Failure::new("storage", e))?;
        backup
            .run_to_completion(256, Duration::from_millis(5), None)
            .map_err(|e| Failure::new("storage", e))?;
    }
    // A standalone file: no WAL beside it.
    dst.query_row("PRAGMA journal_mode = DELETE", [], |_| Ok(()))
        .map_err(|e| Failure::new("storage", e))?;
    dst.close().map_err(|(_, e)| Failure::new("storage", e))?;
    Ok(true)
}

fn utc_stamp(now: f64) -> String {
    let secs = now as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Civil date from days since the epoch (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}

/// Whether a retention entry names a snapshot this command may manage: one path component,
/// `second-brain-backup-*`, and an immediate child directory that is not a symlink.
fn managed_name(dest: &Path, name: &str) -> bool {
    name.starts_with(SNAPSHOT_PREFIX)
        && !name.contains(['/', '\\', '\0'])
        && name != "."
        && name != ".."
        && !name.contains("..")
        && Path::new(name).components().count() == 1
        && fs::symlink_metadata(dest.join(name)).is_ok_and(|m| m.file_type().is_dir())
}

/// Whether a snapshot's manifest records a verified restore.
fn snapshot_verified(dest: &Path, name: &str) -> bool {
    fs::read_to_string(dest.join(name).join(MANIFEST))
        .ok()
        .and_then(|t| serde_json::from_str::<Json>(&t).ok())
        .is_some_and(|m| m["restore_verified"].as_bool() == Some(true))
}

/// The managed snapshot names in the retention manifest.
fn read_retention(dest: &Path) -> Vec<String> {
    fs::read_to_string(dest.join(RETENTION_FILE))
        .ok()
        .and_then(|t| serde_json::from_str::<Json>(&t).ok())
        .and_then(|v| {
            v["snapshots"].as_array().map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(str::to_owned))
                    .collect()
            })
        })
        .unwrap_or_default()
}

fn write_json(path: &Path, value: &Json) -> Result<(), Failure> {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    // A name no other writer uses, synced before it replaces the file.
    let tmp = path.with_extension(format!(
        "{}.{}.tmp",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let text = serde_json::to_string_pretty(value).expect("JSON prints") + "\n";
    let written = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut file| {
            file.write_all(text.as_bytes())?;
            file.sync_all()
        });
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(io(&tmp)(e));
    }
    fs::rename(&tmp, path).map_err(io(path))?;
    if let Some(dir) = path.parent() {
        let _ = fs::File::open(dir).and_then(|d| d.sync_all());
    }
    Ok(())
}

/// The restore check of one snapshot directory.
fn verify_restore(snapshot: &Path, manifest: &Json) -> Result<Json, Failure> {
    let mut checks = serde_json::Map::new();
    let mut ok = true;
    let mut record = |name: &str, passed: bool, detail: String| {
        ok &= passed;
        checks.insert(name.to_owned(), json!({"ok": passed, "detail": detail}));
    };
    for (name, want) in manifest["artifacts"].as_object().into_iter().flatten() {
        let (sha, _) = sha256_file(&snapshot.join(name))?;
        let passed = want["sha256"].as_str() == Some(sha.as_str());
        record(
            &format!("sha256 {name}"),
            passed,
            if passed {
                "the artifact matches its recorded hash".to_owned()
            } else {
                format!("hash {sha} differs from the manifest")
            },
        );
    }
    let temp = tempfile::Builder::new()
        .prefix("second-brain-restore-")
        .tempdir()
        .map_err(|e| Failure::new("io", e))?;
    // On macOS, std::env::temp_dir() lives under /var -> /private/var; Vault::open requires a
    // canonical path with no symlink ancestors.
    let base = fs::canonicalize(temp.path()).map_err(io(temp.path()))?;
    let vault = base.join("vault");
    let state = base.join("state");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&state)
        .map_err(io(&state))?;
    let vault_id = manifest["vault_id"].as_str().unwrap_or_default().to_owned();
    // state.sqlite: required, a Git-only snapshot never restores fully.
    let mut ledger: Vec<String> = Vec::new();
    let has_state = manifest["artifacts"].get(STATE_ARTIFACT).is_some();
    record(
        "state_backup",
        has_state,
        if has_state {
            "state.sqlite.bak is part of the snapshot".to_owned()
        } else {
            "the snapshot holds no state.sqlite.bak; it cannot restore the runtime state".to_owned()
        },
    );
    if has_state {
        let restored = state.join(Db::State.file_name());
        fs::copy(snapshot.join(STATE_ARTIFACT), &restored).map_err(io(&restored))?;
        let conn = Connection::open_with_flags(&restored, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| Failure::new("storage", e))?;
        let integrity: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .map_err(|e| Failure::new("storage", e))?;
        record(
            "state_integrity",
            integrity == "ok",
            format!("PRAGMA integrity_check: {integrity}"),
        );
        let stored: Option<String> = conn
            .query_row("SELECT value FROM meta WHERE key = 'vault_id'", [], |r| {
                r.get(0)
            })
            .ok();
        record(
            "state_vault_id",
            stored.as_deref() == Some(vault_id.as_str()),
            format!(
                "state.sqlite names the Vault id {}",
                stored.unwrap_or_default()
            ),
        );
        let mut stmt = conn
            .prepare("SELECT commit_sha FROM request_ledger ORDER BY recorded_at")
            .map_err(|e| Failure::new("storage", e))?;
        ledger = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| Failure::new("storage", e))?
            .collect::<rusqlite::Result<_>>()
            .map_err(|e| Failure::new("storage", e))?;
    }
    // vault.bundle
    let bundle = snapshot.join(BUNDLE_ARTIFACT);
    let bundle_text = bundle.to_string_lossy().into_owned();
    fs::create_dir(&vault).map_err(io(&vault))?;
    let branch = manifest["head"]["ref"]
        .as_str()
        .and_then(|r| r.strip_prefix("refs/heads/"))
        .unwrap_or("main")
        .to_owned();
    let head = manifest["head"]["oid"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    if !sb_core::record::trailer::is_commit_id(&head) {
        return Err(Failure::new(
            "invalid_request",
            format!("manifest head oid {head:?} is not a commit object id"),
        ));
    }
    let format = manifest["object_format"].as_str().unwrap_or("sha1");
    if !matches!(format, "sha1" | "sha256") {
        return Err(Failure::new(
            "invalid_request",
            format!("unknown object format {format}"),
        ));
    }
    run_git(
        &vault,
        &[
            "init",
            "-q",
            &format!("--object-format={format}"),
            // One argument, so a branch name is never read as an option.
            &format!("--initial-branch={branch}"),
        ],
    )?;
    run_git(&vault, &["bundle", "verify", "-q", &bundle_text])?;
    run_git(
        &vault,
        &[
            "fetch",
            "-q",
            "--update-head-ok",
            &bundle_text,
            "+refs/*:refs/*",
        ],
    )?;
    // `head` is validated above as a 40- or 64-character hex commit id, so it cannot be read
    // as an option; Git 2.39 (Debian Bookworm) rejects `--end-of-options` on `git reset`.
    run_git(&vault, &["reset", "-q", "--hard", &head, "--"])?;
    let restored_refs = refs(&vault)?;
    let want_refs: BTreeMap<String, String> = manifest["refs"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_owned()))
        .collect();
    record(
        "refs",
        restored_refs == want_refs,
        format!(
            "{} refs restored, recovery refs included",
            restored_refs.len()
        ),
    );
    // Every ledger commit must exist in the restored history.
    let missing: Vec<&String> = ledger
        .iter()
        .filter(|sha| {
            run_git(
                &vault,
                &[
                    "cat-file",
                    "-e",
                    "--end-of-options",
                    &format!("{sha}^{{commit}}"),
                ],
            )
            .is_err()
        })
        .collect();
    record(
        "request_ledger",
        missing.is_empty(),
        if missing.is_empty() {
            format!(
                "all {} ledger commits exist in the restored history",
                ledger.len()
            )
        } else {
            format!("ledger commits missing from the bundle: {missing:?}")
        },
    );
    // Rebind the Vault id and rebuild search.sqlite from the restored work tree.
    let common = vault.join(".git");
    fs::write(
        common.join(sb_core::storage::vault_id::FILE_NAME),
        format!("{vault_id}\n"),
    )
    .map_err(io(&common))?;
    let rebuilt = Core::open(CoreOptions::new(vault.clone(), state.clone()))
        .map_err(Failure::from)
        .and_then(|core| core.index(true).map_err(Failure::from));
    match rebuilt {
        Ok(Ok(Some(report))) => {
            let notes: i64 = sb_core::storage::open_read_only(&state, Db::Search, &vault_id)
                .ok()
                .and_then(|c| {
                    c.query_row("SELECT count(*) FROM notes", [], |r| r.get(0))
                        .ok()
                })
                .unwrap_or(0);
            record(
                "search_rebuild",
                report.indexed_commit == head,
                format!(
                    "search.sqlite rebuilt at {} with {notes} notes",
                    report.indexed_commit
                ),
            );
        }
        Ok(Ok(None)) => record("search_rebuild", true, "the index was current".to_owned()),
        Ok(Err(refusal)) => record("search_rebuild", false, refusal.detail.clone()),
        Err(f) => record("search_rebuild", false, f.detail),
    }
    Ok(json!({"ok": ok, "checks": checks}))
}

/// `second-brain backup`.
pub fn backup(
    config: &Config,
    dest: Option<&Path>,
    verify: bool,
    retain: Option<usize>,
    now: f64,
) -> Result<Output, Failure> {
    let opts = CoreOptions::from_config(config)?;
    let core = Core::open(opts.clone())?;
    let repo = core.repo();
    let vault_id = sb_core::view::stored_vault_id(repo.common_dir()).ok_or_else(|| {
        Failure::new(
            "index_not_ready",
            "the Vault has no id yet; run `second-brain index` first",
        )
    })?;
    let dest: PathBuf = dest
        .map(Path::to_owned)
        .unwrap_or_else(|| config.state_path.join("backups"));
    // Compared and used as the filesystem resolves it: a symlinked ancestor or a `..` segment
    // never smuggles a snapshot into the Vault.
    let dest = sb_core::config::resolved(&dest);
    if dest.starts_with(sb_core::config::resolved(&config.vault_path)) {
        return Err(Failure::new(
            "invalid_request",
            "--dest lies inside the Vault; backups never live in the Vault",
        ));
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dest)
        .map_err(io(&dest))?;
    // Held to the end: two backups into one destination never interleave their snapshot,
    // pruning and retention-manifest updates. Taken before the writer lock, never after it.
    let _dest_lock =
        WriterLock::acquire_dir(&dest, opts.lock_wait).map_err(|e| Failure::new("busy", e))?;
    let name = format!("{SNAPSHOT_PREFIX}{}", utc_stamp(now));
    let snapshot = dest.join(&name);
    let partial = dest.join(format!(".{name}.partial"));
    struct PartialDir(Option<PathBuf>);
    impl Drop for PartialDir {
        fn drop(&mut self) {
            if let Some(path) = self.0.take() {
                let _ = fs::remove_dir_all(path);
            }
        }
    }
    let mut partial_guard = PartialDir(None);
    // Steps 1-4 under the writer lock; create `.partial` only once the lock is held and clean it
    // up automatically if any step fails before the atomic rename.
    let mut manifest = {
        let _lock = WriterLock::acquire(repo.common_dir(), opts.lock_wait)
            .map_err(|e| Failure::new("busy", e))?;
        if snapshot.exists() {
            return Err(Failure::new(
                "busy",
                format!(
                    "{} already exists; try again in a second",
                    snapshot.display()
                ),
            ));
        }
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&partial)
            .map_err(io(&partial))?;
        partial_guard.0 = Some(partial.clone());
        let dirty = dirty_paths(repo)?;
        let held: Vec<String> = held_saves(&core.held_dir())
            .into_iter()
            .map(|h| h.path)
            .collect();
        let has_state = backup_state(
            &core,
            &config.state_path,
            &vault_id,
            &partial.join(STATE_ARTIFACT),
        )?;
        let bundle = partial.join(BUNDLE_ARTIFACT);
        run_git(
            repo.root(),
            &["bundle", "create", "-q", &bundle.to_string_lossy(), "--all"],
        )?;
        let head = repo.head().map_err(|e| Failure::new("git", e))?;
        let all_refs = refs(repo.root())?;
        let mut artifacts = serde_json::Map::new();
        for artifact in [STATE_ARTIFACT, BUNDLE_ARTIFACT] {
            if artifact == STATE_ARTIFACT && !has_state {
                continue;
            }
            let (sha, bytes) = sha256_file(&partial.join(artifact))?;
            artifacts.insert(artifact.to_owned(), json!({"sha256": sha, "bytes": bytes}));
        }
        let recovery: BTreeMap<&String, &String> = all_refs
            .iter()
            .filter(|(r, _)| r.starts_with("refs/second-brain/"))
            .collect();
        json!({
            "format": 1,
            "name": name,
            "created_at": now,
            "vault_id": vault_id,
            "head": {"ref": repo.current_branch().unwrap_or_else(|_| repo.branch().to_owned()), "oid": head},
            "object_format": repo.object_format(),
            "recovery_refs": recovery,
            "refs": all_refs,
            "artifacts": artifacts,
            "dirty_worktree_files": dirty,
            "held_save_files": held,
            "excluded": ["search.sqlite", "vectors.sqlite", "metrics.sqlite"],
        })
    };
    write_json(&partial.join(MANIFEST), &manifest)?;
    fs::rename(&partial, &snapshot).map_err(io(&snapshot))?;
    partial_guard.0 = None;
    let state_missing = manifest["artifacts"].get(STATE_ARTIFACT).is_none();
    let unverified: Vec<String> = manifest["dirty_worktree_files"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(manifest["held_save_files"].as_array().into_iter().flatten())
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    if verify {
        let verification = verify_restore(&snapshot, &manifest).unwrap_or_else(
            |f| json!({"ok": false, "error": format!("{}: {}", f.code, f.detail), "checks": {}}),
        );
        let verified_ok = verification["ok"].as_bool() == Some(true);
        manifest["verification"] = verification;
        manifest["restore_verified"] =
            json!(verified_ok && unverified.is_empty() && !state_missing);
        manifest["dirty_worktree_unverified"] = json!(!unverified.is_empty());
        if !unverified.is_empty() {
            manifest["unverified_paths"] = json!(unverified);
        }
    } else {
        manifest["restore_verified"] = json!(false);
        manifest["dirty_worktree_unverified"] = json!(!unverified.is_empty());
    }
    if state_missing {
        manifest["state_backup_missing"] = json!(true);
    }
    write_json(&snapshot.join(MANIFEST), &manifest)?;
    // Retention and unmanaged entries: only validated immediate children are managed.
    let mut managed = read_retention(&dest);
    managed.retain(|n| managed_name(&dest, n));
    managed.push(name.clone());
    managed.sort();
    managed.dedup();
    let mut pruned = Vec::new();
    if let Some(keep) = retain {
        let keep = keep.max(1);
        // The newest snapshot known to restore is never pruned, whatever this backup's outcome.
        let protected = managed
            .iter()
            .rev()
            .find(|n| snapshot_verified(&dest, n))
            .cloned();
        let mut i = 0;
        while managed.len() > keep && i < managed.len() {
            let old = managed[i].clone();
            let path = dest.join(&old);
            if old == name
                || protected.as_deref() == Some(old.as_str())
                || !managed_name(&dest, &old)
                || !path.join(MANIFEST).is_file()
            {
                i += 1;
                continue;
            }
            fs::remove_dir_all(&path).map_err(io(&path))?;
            managed.remove(i);
            pruned.push(old);
        }
    }
    write_json(
        &dest.join(RETENTION_FILE),
        &json!({"format": 1, "snapshots": managed}),
    )?;
    let mut unmanaged: Vec<String> = fs::read_dir(&dest)
        .map_err(io(&dest))?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n != RETENTION_FILE && !managed.contains(n))
        .collect();
    unmanaged.sort();
    let restore_verified = manifest["restore_verified"].as_bool() == Some(true);
    let mut out = json!({
        "status": if !verify { "backed_up" } else if restore_verified { "verified" } else { "unverified" },
        "snapshot": snapshot,
        "vault_id": manifest["vault_id"],
        "head": manifest["head"],
        "recovery_refs": manifest["recovery_refs"],
        "artifacts": manifest["artifacts"],
        "dirty_worktree_files": manifest["dirty_worktree_files"],
        "held_save_files": manifest["held_save_files"],
        "restore_verified": restore_verified,
        "object_format": manifest["object_format"],
        "dirty_worktree_unverified": manifest["dirty_worktree_unverified"],
        "pruned": pruned,
        "unmanaged_entries": unmanaged,
    });
    if verify {
        out["verification"] = manifest["verification"].clone();
    }
    if state_missing {
        out["state_backup_missing"] = json!(true);
    }
    if !unverified.is_empty() {
        out["unverified_paths"] = json!(unverified);
        out["next_step"] = json!(
            "Commit, restore or discard the listed uncommitted edits and held saves, then back \
             up again; this snapshot does not contain them."
        );
    }
    if !unmanaged.is_empty() {
        out["warning"] = json!(format!(
            "{} entries in the destination are not managed snapshots; retention never touches \
             them",
            unmanaged.len()
        ));
    }
    Ok(if verify && !restore_verified {
        Output::Refused(out)
    } else {
        Output::Done(out)
    })
}
