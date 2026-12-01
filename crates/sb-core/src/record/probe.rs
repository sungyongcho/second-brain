//! Git in a repository that is not the Vault, bounded in time, and the state of one checkout.
//!
//! [`git`] runs `git -C <dir>` through [`crate::git::command`], with the variables that would
//! point Git elsewhere (a pre-push hook runs with `GIT_DIR` set) or inject configuration or
//! programs removed and `core.fsmonitor` off, with `GIT_OPTIONAL_LOCKS=0` so that a read never
//! writes the repository's index, and without a prompt. The process is killed at its deadline.
//!
//! [`read_state`] makes two such calls: `git rev-parse` for the commit `HEAD` names, and `git
//! status --porcelain -z --no-renames --untracked-files=no --ignore-submodules=dirty` for the
//! tracked paths that differ from it. It then looks at what the work tree holds at those
//! paths. The digest is the SHA-256 of, for each path in byte order, `path NUL mode NUL content
//! NUL`. `mode` names the kind of entry the work tree holds, in Git's octal modes: `000000`
//! nothing, `100644` or `100755` a regular file, `120000` a symlink, `160000` a submodule,
//! `040000` any other directory. `content` is `-` where there is none, the SHA-256 of a
//! regular file's bytes or of a symlink's target, or the commit a submodule has checked out.
//! The digest names content, not staging and not Git's patch text, so it does not move when a
//! change is staged, when a diff setting changes or when Git is upgraded.

use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Stdio;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use sha2::{Digest as _, Sha256};

use super::trailer::{Digest, is_commit_id};
use crate::view::{fs_git_dirs, fs_head};

/// How long a finished process may take to hand over what it printed.
const DRAIN: Duration = Duration::from_millis(500);

/// Why a bounded Git call gave no answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProbeError {
    #[error("git cannot run: {0}")]
    Spawn(String),
    #[error("git {args} did not answer in time")]
    TimedOut { args: String },
    #[error("git {args} failed ({code:?}): {stderr}")]
    Failed {
        args: String,
        code: Option<i32>,
        stderr: String,
    },
    #[error("{0}")]
    Invalid(String),
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Variables added to every Git call (tests pass an isolated `HOME`), as
/// [`crate::turn::CoreOptions::git_env`] holds them.
pub type GitEnv = [(OsString, OsString)];

/// Runs `git -C <dir> <args>` and returns its standard output, or gives up at `deadline`.
pub fn git(
    env: &GitEnv,
    dir: &Path,
    args: &[&str],
    input: Option<&[u8]>,
    deadline: Instant,
) -> Result<Vec<u8>, ProbeError> {
    let shown = || args.join(" ");
    if Instant::now() >= deadline {
        return Err(ProbeError::TimedOut { args: shown() });
    }
    // Hooks keep their configured place: `hooks_dir` asks Git for it, and no probe command
    // runs one.
    let mut cmd = crate::git::command(crate::git::Hooks::Configured);
    cmd.arg("-C")
        .arg(dir)
        .args(["-c", "core.quotePath=false"])
        .args(args);
    cmd.envs(env.iter().map(|(k, v)| (k, v)))
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| ProbeError::Spawn(e.to_string()))?;
    // The helper threads end when the process closes its pipes; none is joined, so a process
    // that hangs never keeps the caller past the deadline.
    if let Some(data) = input {
        let mut stdin = child.stdin.take().expect("stdin is piped");
        let data = data.to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&data);
        });
    }
    let (out_tx, out_rx) = mpsc::channel();
    let mut stdout = child.stdout.take().expect("stdout is piped");
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        let _ = out_tx.send(out);
    });
    let (err_tx, err_rx) = mpsc::channel();
    let mut stderr = child.stderr.take().expect("stderr is piped");
    std::thread::spawn(move || {
        let mut err = Vec::new();
        let _ = stderr.read_to_end(&mut err);
        let _ = err_tx.send(err);
    });
    let stop = |child: &mut std::process::Child| {
        let _ = child.kill();
        let _ = child.wait();
        ProbeError::TimedOut { args: shown() }
    };
    // Standard output closes when the process ends.
    let out = match out_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(out) => out,
        Err(_) => return Err(stop(&mut child)),
    };
    let mut pause = Duration::from_micros(200);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                return Err(ProbeError::Spawn(e.to_string()));
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(stop(&mut child));
        }
        std::thread::sleep(pause.min(deadline - now));
        pause = (pause * 2).min(Duration::from_millis(5));
    };
    if !status.success() {
        let stderr = err_rx.recv_timeout(DRAIN).unwrap_or_default();
        return Err(ProbeError::Failed {
            args: shown(),
            code: status.code(),
            stderr: String::from_utf8_lossy(&stderr).trim().to_owned(),
        });
    }
    Ok(out)
}

/// What one bounded read of a checkout found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutState {
    /// The commit `HEAD` names; `None` when the repository has no commit yet.
    pub head: Option<String>,
    pub digest: Digest,
    /// The tracked paths that differ from `HEAD`, in byte order.
    pub edited: Vec<String>,
}

/// The tracked paths of a `status --porcelain -z` listing that differ from `HEAD`, in byte
/// order. Each record is two status letters, a space and the path, which keeps its own spaces.
fn parse_status(out: &[u8]) -> Result<Vec<&[u8]>, ProbeError> {
    let mut paths = Vec::new();
    for record in out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        match record {
            // Untracked and ignored files are no tracked change.
            [b'?', b'?', b' ', ..] | [b'!', b'!', b' ', ..] => {}
            [_, _, b' ', path @ ..] if !path.is_empty() => paths.push(path),
            _ => {
                return Err(ProbeError::Invalid(format!(
                    "unexpected status record {:?}",
                    String::from_utf8_lossy(record)
                )));
            }
        }
    }
    paths.sort_unstable();
    paths.dedup();
    Ok(paths)
}

/// What the work tree holds at a changed path, as the digest names it: the kind of entry, in
/// Git's octal modes, and its content. `None` when it cannot be read before `deadline`.
fn held_at(checkout: &Path, path: &[u8], deadline: Instant) -> Option<(&'static str, String)> {
    use std::io::ErrorKind;
    let full = checkout.join(OsStr::from_bytes(path));
    let meta = match std::fs::symlink_metadata(&full) {
        Ok(meta) => meta,
        // Nothing is there, or a file stands where a directory of the path was.
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Some(("000000", "-".to_owned()));
        }
        Err(_) => return None,
    };
    let kind = meta.file_type();
    if kind.is_symlink() {
        let target = std::fs::read_link(&full).ok()?;
        let named = hex(&Sha256::digest(target.as_os_str().as_bytes()));
        Some(("120000", named))
    } else if kind.is_dir() {
        // A submodule names the commit it has checked out, read from its own files; any
        // other directory holds no tracked content at this path.
        let checked_out =
            fs_git_dirs(&full).and_then(|(git_dir, common)| fs_head(&git_dir, &common));
        Some(match checked_out {
            Some(commit) => ("160000", commit),
            None => ("040000", "-".to_owned()),
        })
    } else if kind.is_file() {
        let mode = if meta.permissions().mode() & 0o100 == 0 {
            "100644"
        } else {
            "100755"
        };
        let mut file = std::fs::File::open(&full).ok()?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            if Instant::now() >= deadline {
                return None;
            }
            match file.read(&mut buf).ok()? {
                0 => break,
                n => hasher.update(&buf[..n]),
            }
        }
        Some((mode, hex(&hasher.finalize())))
    } else {
        None
    }
}

/// The state of the checkout at `checkout`: `HEAD`, the digest of its uncommitted tracked
/// changes and the paths they touch. An error means the state was not read; a digest that
/// could not be read in time is [`Digest::Unknown`]. A repository without a commit has no
/// state to acknowledge: its `HEAD` is `None` and nothing counts as edited.
pub fn read_state(
    env: &GitEnv,
    checkout: &Path,
    deadline: Instant,
) -> Result<CheckoutState, ProbeError> {
    let Some(head) = head(env, checkout, deadline)? else {
        return Ok(CheckoutState {
            head: None,
            digest: Digest::Clean,
            edited: Vec::new(),
        });
    };
    let out = git(
        env,
        checkout,
        &[
            "status",
            "--porcelain",
            "-z",
            "--no-renames",
            "--untracked-files=no",
            "--ignore-submodules=dirty",
        ],
        None,
        deadline,
    )?;
    let paths = parse_status(&out)?;
    let edited: Vec<String> = paths
        .iter()
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect();
    let digest = if paths.is_empty() {
        Digest::Clean
    } else {
        let mut hasher = Sha256::new();
        let mut known = true;
        for path in &paths {
            let Some((mode, content)) = held_at(checkout, path, deadline) else {
                known = false;
                break;
            };
            for part in [*path, mode.as_bytes(), content.as_bytes()] {
                hasher.update(part);
                hasher.update([0]);
            }
        }
        if known {
            Digest::Changed(hex(&hasher.finalize()))
        } else {
            Digest::Unknown
        }
    };
    Ok(CheckoutState {
        head: Some(head),
        digest,
        edited,
    })
}

/// The commit `HEAD` names in `dir`, `None` when the repository has no commit yet.
pub fn head(env: &GitEnv, dir: &Path, deadline: Instant) -> Result<Option<String>, ProbeError> {
    let args = ["rev-parse", "--verify", "-q", "HEAD^{commit}"];
    match git(env, dir, &args, None, deadline) {
        Ok(out) => {
            let oid = String::from_utf8_lossy(&out).trim().to_owned();
            if is_commit_id(&oid) {
                Ok(Some(oid))
            } else {
                Err(ProbeError::Invalid(format!("unexpected HEAD {oid:?}")))
            }
        }
        Err(ProbeError::Failed {
            code: Some(1),
            stderr,
            ..
        }) if stderr.is_empty() => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_listings_parse() {
        let out = b" M z last.txt\0D  b file.txt\0UU both.txt\0A  new name\0\
                    ?? untracked.txt\0!! ignored.txt\0MM b file.txt\0";
        let paths = parse_status(out).unwrap();
        let listed: Vec<&str> = paths
            .iter()
            .map(|path| std::str::from_utf8(path).unwrap())
            .collect();
        assert_eq!(listed, ["b file.txt", "both.txt", "new name", "z last.txt"]);
        assert!(parse_status(b"").unwrap().is_empty());
        for bad in [&b"M"[..], b" M", b" M ", b"what is this\0", b" Mfile\0"] {
            assert!(
                parse_status(bad).is_err(),
                "{:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    /// The kind and the content of what the work tree holds at a path.
    #[test]
    fn entries_are_named_by_kind_and_content() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let soon = Instant::now() + Duration::from_secs(20);
        let at = |path: &str| held_at(root, path.as_bytes(), soon).unwrap();
        std::fs::write(root.join("plain.txt"), "text\n").unwrap();
        let text = hex(&Sha256::digest(b"text\n"));
        assert_eq!(at("plain.txt"), ("100644", text.clone()));
        std::fs::set_permissions(
            root.join("plain.txt"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert_eq!(at("plain.txt"), ("100755", text));
        std::os::unix::fs::symlink("plain.txt", root.join("link")).unwrap();
        assert_eq!(at("link"), ("120000", hex(&Sha256::digest(b"plain.txt"))));
        // A link is named by its target, never read through, even when it dangles.
        std::os::unix::fs::symlink("nowhere", root.join("dangling")).unwrap();
        assert_eq!(at("dangling").0, "120000");
        // Nothing there, and a file where a directory of the path was.
        assert_eq!(at("gone.txt"), ("000000", "-".to_owned()));
        assert_eq!(at("plain.txt/below"), ("000000", "-".to_owned()));
        // A directory that is no repository, and one that is: its checked-out commit.
        std::fs::create_dir_all(root.join("folder")).unwrap();
        assert_eq!(at("folder"), ("040000", "-".to_owned()));
        let commit = "1379f4c5fe37558e68b0c6d6e29d21ac47c17311";
        std::fs::create_dir_all(root.join("module/.git")).unwrap();
        std::fs::write(root.join("module/.git/HEAD"), format!("{commit}\n")).unwrap();
        assert_eq!(at("module"), ("160000", commit.to_owned()));
        // Past the deadline a file's content is not read.
        assert_eq!(held_at(root, b"plain.txt", Instant::now()), None);
    }

    #[test]
    fn a_call_past_its_deadline_is_not_made() {
        let dir = tempfile::tempdir().unwrap();
        let err = git(&[], dir.path(), &["--version"], None, Instant::now()).unwrap_err();
        assert!(matches!(err, ProbeError::TimedOut { .. }), "{err}");
    }
}
