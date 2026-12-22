//! Git through the `git` CLI (`git >= 2.38`).
//!
//! Every command runs `git -C <vault> -c core.fsync=objects,reference -c commit.gpgSign=false`
//! through [`command`]: the variables that relocate a repository (`GIT_DIR`, `GIT_INDEX_FILE`,
//! ...) or inject configuration or programs (`GIT_CONFIG_PARAMETERS`, `GIT_EXEC_PATH`, ...) are
//! removed from the environment, `core.fsmonitor` is off and no hook runs
//! (`core.hooksPath=/dev/null`), so a mutating command syncs its objects and references and
//! nothing outside the Vault is touched or run. A ref or object id is passed after
//! `--end-of-options`, so it is never read as an option. Core commits are built on an isolated `GIT_INDEX_FILE` with
//! `read-tree` + `update-index --index-info` + `write-tree` + `commit-tree`, and the branch moves
//! only through an expected-old-OID `update-ref`, under the author and committer
//! `Second Brain Core <core@second-brain.invalid>`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use sha1::Sha1;
use sha2::{Digest, Sha256};

/// The oldest Git this build runs (`core.fsync=objects,reference` needs 2.38).
pub const MIN_GIT_VERSION: (u32, u32, u32) = (2, 38, 0);

/// Author and committer of every Core commit.
pub const CORE_NAME: &str = "Second Brain Core";
pub const CORE_EMAIL: &str = "core@second-brain.invalid";

/// The last Core commit whose files were published.
pub const PUBLISHED_REF: &str = "refs/second-brain/published";
/// The last commit whose `state.sqlite` settlement completed.
pub const SETTLED_REF: &str = "refs/second-brain/settled";

/// How long an update of the person's Git index waits for its lock.
pub const INDEX_LOCK_WAIT: Duration = Duration::from_secs(1);

/// Variables that would point Git at another repository, index or object store.
pub const LOCATING_VARIABLES: [&str; 8] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_CEILING_DIRECTORIES",
];

/// Variables that would inject configuration or programs into a Git process. The variables that
/// choose configuration files (`GIT_CONFIG_GLOBAL`, `GIT_CONFIG_SYSTEM`, `GIT_CONFIG_NOSYSTEM`)
/// are kept: they select the owner's own settings, as `HOME` does.
pub const INJECTING_VARIABLES: [&str; 6] = [
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG",
    "GIT_EXEC_PATH",
    "GIT_EXTERNAL_DIFF",
    "GIT_TEMPLATE_DIR",
];

/// Prefixes of the numbered `GIT_CONFIG_KEY_<n>` / `GIT_CONFIG_VALUE_<n>` variables.
const INJECTING_PREFIXES: [&str; 2] = ["GIT_CONFIG_KEY_", "GIT_CONFIG_VALUE_"];

/// Whether a Git process may run the repository's hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hooks {
    /// `core.hooksPath` is left as configured: for a command that only reads, and for one that
    /// must report where the repository's hooks live.
    Configured,
    /// `-c core.hooksPath=/dev/null`: no hook runs.
    Off,
}

/// A `git` command that runs only the repository it is pointed at: the variables that relocate
/// a repository ([`LOCATING_VARIABLES`]) or inject configuration or programs
/// ([`INJECTING_VARIABLES`], `GIT_CONFIG_KEY_*`, `GIT_CONFIG_VALUE_*`) are removed, and
/// `core.fsmonitor=false` keeps a repository's configuration from starting a monitor program.
/// The caller adds `-C <dir>` and the subcommand.
pub fn command(hooks: Hooks) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "core.fsmonitor=false"]);
    if hooks == Hooks::Off {
        cmd.args(["-c", "core.hooksPath=/dev/null"]);
    }
    for var in LOCATING_VARIABLES.iter().chain(&INJECTING_VARIABLES) {
        cmd.env_remove(var);
    }
    for (key, _) in std::env::vars_os() {
        let Some(key) = key.to_str() else { continue };
        if INJECTING_PREFIXES.iter().any(|p| key.starts_with(p)) {
            cmd.env_remove(key);
        }
    }
    cmd
}

/// A Git failure.
#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("git cannot run: {0}")]
    Spawn(String),
    #[error("git {args} failed ({code:?}): {stderr}")]
    Failed {
        args: String,
        code: Option<i32>,
        stderr: String,
    },
    #[error("{0}")]
    Invalid(String),
    #[error("git {found} is older than the required 2.38")]
    TooOld { found: String },
}

impl GitError {
    /// Whether a ref lookup found nothing (exit 1, no message).
    fn is_absent(&self) -> bool {
        matches!(self, GitError::Failed { code: Some(1), stderr, .. } if stderr.is_empty())
    }
}

/// The `git --version` triple.
pub fn git_version() -> Result<(u32, u32, u32), GitError> {
    let out = command(Hooks::Off)
        .arg("--version")
        .output()
        .map_err(|e| GitError::Spawn(e.to_string()))?;
    let text = String::from_utf8_lossy(&out.stdout);
    parse_version(&text).ok_or_else(|| GitError::Invalid(format!("unexpected version {text:?}")))
}

fn parse_version(text: &str) -> Option<(u32, u32, u32)> {
    let word = text
        .split_whitespace()
        .find(|w| w.starts_with(|c: char| c.is_ascii_digit()))?;
    let mut parts = word.split('.').map(|p| {
        p.chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse::<u32>()
            .ok()
    });
    Some((
        parts.next()??,
        parts.next()??,
        parts.next().flatten().unwrap_or(0),
    ))
}

/// Refuses a Git older than [`MIN_GIT_VERSION`] (for `doctor` and Core startup).
pub fn check_git_version() -> Result<(u32, u32, u32), GitError> {
    let found = git_version()?;
    if found < MIN_GIT_VERSION {
        return Err(GitError::TooOld {
            found: format!("{}.{}.{}", found.0, found.1, found.2),
        });
    }
    Ok(found)
}

/// One tree entry: mode and object id.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Entry {
    pub mode: String,
    pub oid: String,
}

/// A recursive tree listing by path.
pub type Tree = BTreeMap<String, Entry>;

/// One path's change in a commit: the entry before and after.
pub type Changed = BTreeMap<String, (Option<Entry>, Option<Entry>)>;

/// One commit of a path's history: id, parents, author e-mail and message.
pub type LogEntry = (String, Vec<String>, String, String);

/// A Core commit read back from history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreCommit {
    pub commit: String,
    pub parent: Option<String>,
    /// The committer time, in seconds since the UNIX epoch.
    pub time: i64,
    pub trailers: Vec<(String, String)>,
}

impl CoreCommit {
    pub fn trailer(&self, key: &str) -> Option<&str> {
        self.trailers
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    pub fn request_id(&self) -> Option<&str> {
        self.trailer("Request-Id")
    }

    /// The input digest without its `sha256:` prefix.
    pub fn input_digest(&self) -> Option<&str> {
        self.trailer("Input-Digest")
            .map(|d| d.strip_prefix("sha256:").unwrap_or(d))
    }

    /// `(old, new)` for every `Moved` trailer.
    pub fn moves(&self) -> Vec<(String, String)> {
        self.pairs("Moved")
    }

    /// `(old, successor)` for every `Retired` trailer.
    pub fn retirements(&self) -> Vec<(String, String)> {
        self.pairs("Retired")
    }

    fn pairs(&self, key: &str) -> Vec<(String, String)> {
        self.trailers
            .iter()
            .filter(|(k, _)| k == key)
            .filter_map(|(_, v)| parse_pair(v))
            .collect()
    }
}

/// The value of a `Moved` or `Retired` trailer: `<old> -> <new>`. A name that holds ` -> ` or
/// starts with `"` is written as a JSON string, so [`parse_pair`] reads every pair back exactly.
pub fn pair_value(old: &str, new: &str) -> String {
    let name = |n: &str| {
        if n.contains(" -> ") || n.starts_with('"') {
            serde_json::to_string(n).expect("a string serializes")
        } else {
            n.to_owned()
        }
    };
    format!("{} -> {}", name(old), name(new))
}

/// Reads a [`pair_value`]. A name that starts with `"` is a JSON string; any other ends at the
/// first ` -> ` (the writer quotes a name holding one).
pub fn parse_pair(value: &str) -> Option<(String, String)> {
    fn quoted(text: &str) -> Option<(String, &str)> {
        let mut stream = serde_json::Deserializer::from_str(text).into_iter::<String>();
        let name = stream.next()?.ok()?;
        Some((name, &text[stream.byte_offset()..]))
    }
    let (old, rest) = match value.starts_with('"').then(|| quoted(value)).flatten() {
        Some((old, rest)) => (old, rest.strip_prefix(" -> ")?),
        None => {
            let (old, rest) = value.split_once(" -> ")?;
            (old.to_owned(), rest)
        }
    };
    let new = match rest.starts_with('"').then(|| quoted(rest)).flatten() {
        Some((new, "")) => new,
        _ => rest.to_owned(),
    };
    Some((old, new))
}

/// The trailers of a commit message: the last paragraph's `Key: value` lines (a line starting
/// with a space continues the previous value).
pub fn trailers(message: &str) -> Vec<(String, String)> {
    let trimmed = message.trim_end_matches('\n');
    let last = trimmed.rsplit("\n\n").next().unwrap_or("");
    let mut found: Vec<(String, String)> = Vec::new();
    for line in last.split('\n') {
        if let Some(rest) = line.strip_prefix(' ')
            && let Some(previous) = found.last_mut()
        {
            previous.1.push('\n');
            previous.1.push_str(rest);
        } else if let Some((k, v)) = line.split_once(": ") {
            found.push((k.to_owned(), v.to_owned()));
        }
    }
    found
}

/// A commit message: the subject, a blank line and one `Key: value` line per trailer (a newline
/// in a value continues on a line starting with a space).
pub fn format_message(subject: &str, trailers: &[(String, String)]) -> String {
    let mut out = format!("{subject}\n\n");
    for (k, v) in trailers {
        out.push_str(&format!("{k}: {}\n", v.replace('\n', "\n ")));
    }
    out
}

/// The `git log` arguments that list the Core commits on the first-parent chain in
/// `bound..head` (all of `head`'s history when `bound` is `None`), oldest first, in the form
/// [`parse_core_log`] reads.
pub fn core_log_args(bound: Option<&str>, head: &str) -> Vec<String> {
    let range = match bound {
        Some(b) => format!("{b}..{head}"),
        None => head.to_owned(),
    };
    vec![
        "log".to_owned(),
        "-z".to_owned(),
        "--first-parent".to_owned(),
        "--reverse".to_owned(),
        // Whatever `grep.patternType` the owner set: a pattern that matched no Core commit would
        // make recovery settle a crashed write as if there were none.
        "--basic-regexp".to_owned(),
        format!("--author=<{}>", CORE_EMAIL.replace('.', "\\.")),
        "--format=%H%x00%P%x00%ct%x00%B".to_owned(),
        range,
    ]
}

/// The Core commits of a [`core_log_args`] listing: every commit that carries `Request-Id`.
pub fn parse_core_log(out: &[u8]) -> Vec<CoreCommit> {
    let text = String::from_utf8_lossy(out);
    let fields: Vec<&str> = text.split('\0').collect();
    let mut found = Vec::new();
    for chunk in fields.chunks(4) {
        let [commit, parents, time, body] = chunk else {
            continue;
        };
        let commit = commit.trim_start_matches('\n');
        if commit.is_empty() {
            continue;
        }
        let named = trailers(body);
        if !named.iter().any(|(k, _)| k == "Request-Id") {
            continue;
        }
        found.push(CoreCommit {
            commit: commit.to_owned(),
            parent: parents.split_whitespace().next().map(str::to_owned),
            time: time.trim().parse().unwrap_or(0),
            trailers: named,
        });
    }
    found
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A Vault's Git repository.
#[derive(Debug, Clone)]
pub struct Repo {
    root: PathBuf,
    git_dir: PathBuf,
    common_dir: PathBuf,
    branch: String,
    object_format: String,
    env: Vec<(OsString, OsString)>,
}

fn utf8(bytes: Vec<u8>, what: &str) -> Result<String, GitError> {
    String::from_utf8(bytes).map_err(|_| GitError::Invalid(format!("{what} is not UTF-8")))
}

fn line(bytes: Vec<u8>, what: &str) -> Result<String, GitError> {
    Ok(utf8(bytes, what)?.trim_end_matches(['\n', '\r']).to_owned())
}

fn absolute(root: &Path, text: &str) -> PathBuf {
    let path = PathBuf::from(text);
    if path.is_absolute() {
        path
    } else {
        root.join(path)
    }
}

impl Repo {
    /// Opens the repository whose work tree is exactly `root`, with `HEAD` on a branch that has
    /// a commit. `extra_env` is added to every command (tests pass an isolated `HOME`).
    pub fn open(root: &Path, extra_env: &[(OsString, OsString)]) -> Result<Repo, GitError> {
        let mut repo = Repo {
            root: root.to_owned(),
            git_dir: PathBuf::new(),
            common_dir: PathBuf::new(),
            branch: String::new(),
            object_format: "sha1".to_owned(),
            env: extra_env.to_vec(),
        };
        let top = line(
            repo.run(&["rev-parse", "--show-toplevel"])?,
            "the top level",
        )?;
        let top = std::fs::canonicalize(&top).unwrap_or_else(|_| PathBuf::from(&top));
        let wanted = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_owned());
        if top != wanted {
            return Err(GitError::Invalid(format!(
                "the Vault {} is not the work tree of its Git repository {}",
                root.display(),
                top.display()
            )));
        }
        repo.git_dir = absolute(
            root,
            &line(
                repo.run(&["rev-parse", "--absolute-git-dir"])?,
                "the Git dir",
            )?,
        );
        repo.common_dir = absolute(
            root,
            &line(
                repo.run(&["rev-parse", "--git-common-dir"])?,
                "the common dir",
            )?,
        );
        repo.branch = line(
            repo.run(&["symbolic-ref", "-q", "HEAD"])
                .map_err(|_| GitError::Invalid("HEAD does not name a branch".to_owned()))?,
            "the branch",
        )?;
        repo.run(&["rev-parse", "--verify", "-q", "HEAD^{commit}"])
            .map_err(|_| GitError::Invalid("the Vault has no commit yet".to_owned()))?;
        repo.object_format = line(
            repo.run(&["rev-parse", "--show-object-format"])?,
            "the object format",
        )?;
        if !matches!(repo.object_format.as_str(), "sha1" | "sha256") {
            return Err(GitError::Invalid(format!(
                "unknown object format {}",
                repo.object_format
            )));
        }
        Ok(repo)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// `<git-common-dir>`, shared by linked worktrees.
    pub fn common_dir(&self) -> &Path {
        &self.common_dir
    }

    /// The full branch ref `HEAD` names.
    pub fn branch(&self) -> &str {
        &self.branch
    }

    /// `sha1` or `sha256`.
    pub fn object_format(&self) -> &str {
        &self.object_format
    }

    /// The all-zero object id of the repository's format.
    pub fn zero_oid(&self) -> String {
        "0".repeat(if self.object_format == "sha256" {
            64
        } else {
            40
        })
    }

    /// Runs a Git command and returns its stdout.
    pub fn run(&self, args: &[&str]) -> Result<Vec<u8>, GitError> {
        self.run_with(args, None, &[])
    }

    /// Runs a Git command with stdin and extra variables.
    pub fn run_with(
        &self,
        args: &[&str],
        input: Option<&[u8]>,
        env: &[(&str, &OsStr)],
    ) -> Result<Vec<u8>, GitError> {
        let mut cmd = command(Hooks::Off);
        cmd.arg("-C")
            .arg(&self.root)
            .args([
                "-c",
                "core.fsync=objects,reference",
                "-c",
                "commit.gpgSign=false",
                "-c",
                "core.quotePath=false",
            ])
            .args(args);
        cmd.envs(self.env.iter().map(|(k, v)| (k, v)));
        cmd.envs(env.iter().copied());
        cmd.stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| GitError::Spawn(e.to_string()))?;
        let writer = input.map(|data| {
            let mut stdin = child.stdin.take().expect("stdin is piped");
            let data = data.to_vec();
            std::thread::spawn(move || {
                let _ = stdin.write_all(&data);
            })
        });
        let out = child
            .wait_with_output()
            .map_err(|e| GitError::Spawn(e.to_string()))?;
        if let Some(writer) = writer {
            let _ = writer.join();
        }
        if !out.status.success() {
            return Err(GitError::Failed {
                args: args.join(" "),
                code: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            });
        }
        Ok(out.stdout)
    }

    pub fn head(&self) -> Result<String, GitError> {
        line(self.run(&["rev-parse", "--verify", "-q", "HEAD"])?, "HEAD")
    }

    /// The commit a ref names, `None` when it does not exist.
    pub fn resolve_ref(&self, name: &str) -> Result<Option<String>, GitError> {
        match self.run(&[
            "rev-parse",
            "--verify",
            "-q",
            "--end-of-options",
            &format!("{name}^{{commit}}"),
        ]) {
            Ok(out) => Ok(Some(line(out, name)?).filter(|s| !s.is_empty())),
            Err(e) if e.is_absent() => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Moves a ref to `new`, only from `old` when given (`None` = any value).
    pub fn update_ref(&self, name: &str, new: &str, old: Option<&str>) -> Result<(), GitError> {
        let mut args = vec!["update-ref", "-m", "second-brain", name, new];
        if let Some(old) = old {
            args.push(old);
        }
        self.run(&args).map(|_| ())
    }

    /// The object id Git gives a blob of these bytes, computed in process.
    pub fn blob_id(&self, data: &[u8]) -> String {
        let header = format!("blob {}\0", data.len());
        let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        if self.object_format == "sha256" {
            let mut h = Sha256::new();
            h.update(header.as_bytes());
            h.update(data);
            hex(&h.finalize())
        } else {
            let mut h = Sha1::new();
            h.update(header.as_bytes());
            h.update(data);
            hex(&h.finalize())
        }
    }

    /// Writes a blob into the object store.
    pub fn write_blob(&self, data: &[u8]) -> Result<String, GitError> {
        line(
            self.run_with(
                &["hash-object", "-w", "-t", "blob", "--stdin"],
                Some(data),
                &[],
            )?,
            "a blob id",
        )
    }

    /// The recursive listing of a commit's tree.
    pub fn tree(&self, commit: &str) -> Result<Tree, GitError> {
        let out = self.run(&["ls-tree", "-r", "-z", "--full-tree", commit])?;
        let text = utf8(out, "a tree listing")?;
        let mut tree = Tree::new();
        for record in text.split('\0').filter(|r| !r.is_empty()) {
            let (meta, path) = record
                .split_once('\t')
                .ok_or_else(|| GitError::Invalid(format!("bad tree record {record:?}")))?;
            let mut fields = meta.split(' ');
            let (Some(mode), Some(_kind), Some(oid)) =
                (fields.next(), fields.next(), fields.next())
            else {
                return Err(GitError::Invalid(format!("bad tree record {record:?}")));
            };
            tree.insert(
                path.to_owned(),
                Entry {
                    mode: mode.to_owned(),
                    oid: oid.to_owned(),
                },
            );
        }
        Ok(tree)
    }

    /// The contents of objects, in one `cat-file --batch` process (`None` for a missing one).
    pub fn cat_objects(&self, specs: &[String]) -> Result<Vec<Option<Vec<u8>>>, GitError> {
        if specs.is_empty() {
            return Ok(Vec::new());
        }
        let input: String = specs.iter().map(|s| format!("{s}\n")).collect();
        let out = self.run_with(&["cat-file", "--batch"], Some(input.as_bytes()), &[])?;
        let mut found = Vec::with_capacity(specs.len());
        let mut at = 0usize;
        for _ in specs {
            let end = out[at..]
                .iter()
                .position(|b| *b == b'\n')
                .map(|p| at + p)
                .ok_or_else(|| GitError::Invalid("cat-file output ended early".to_owned()))?;
            let header = String::from_utf8_lossy(&out[at..end]).into_owned();
            at = end + 1;
            if header.ends_with(" missing") || header.ends_with(" ambiguous") {
                found.push(None);
                continue;
            }
            let size: usize = header
                .rsplit(' ')
                .next()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| GitError::Invalid(format!("bad cat-file header {header:?}")))?;
            let Some(next) = at.checked_add(size).and_then(|n| n.checked_add(1)) else {
                return Err(GitError::Invalid("cat-file output ended early".to_owned()));
            };
            if next > out.len() {
                return Err(GitError::Invalid("cat-file output ended early".to_owned()));
            }
            found.push(Some(out[at..at + size].to_vec()));
            at = next;
        }
        Ok(found)
    }

    /// One blob's bytes.
    pub fn blob(&self, oid: &str) -> Result<Vec<u8>, GitError> {
        self.run(&["cat-file", "blob", "--end-of-options", oid])
    }

    /// The bytes at `path` in `commit`, `None` when the path is absent there.
    pub fn blob_at(&self, commit: &str, path: &str) -> Result<Option<Vec<u8>>, GitError> {
        Ok(self
            .cat_objects(&[format!("{commit}:{path}")])?
            .pop()
            .flatten())
    }

    /// A commit's full message.
    pub fn message(&self, commit: &str) -> Result<String, GitError> {
        let raw = utf8(
            self.run(&["cat-file", "commit", "--end-of-options", commit])?,
            "a commit",
        )?;
        Ok(raw
            .split_once("\n\n")
            .map(|(_, m)| m.to_owned())
            .unwrap_or_default())
    }

    /// Builds a commit on `parent` with each path set to an entry or removed, on an isolated
    /// index file under `scratch`. The branch does not move.
    pub fn commit_tree(
        &self,
        parent: &str,
        entries: &[(String, Option<Entry>)],
        message: &str,
        scratch: &Path,
    ) -> Result<String, GitError> {
        std::fs::create_dir_all(scratch)
            .map_err(|e| GitError::Invalid(format!("{}: {e}", scratch.display())))?;
        let index = scratch.join(format!(
            "{}index-{}-{}",
            crate::fs_exchange::TEMP_PREFIX,
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let result = (|| {
            let env = [("GIT_INDEX_FILE", index.as_os_str())];
            self.run_with(&["read-tree", parent], None, &env)?;
            let zero = self.zero_oid();
            let info: String = entries
                .iter()
                .map(|(path, entry)| match entry {
                    None => format!("0 {zero}\t{path}\0"),
                    Some(e) => format!("{} {}\t{path}\0", e.mode, e.oid),
                })
                .collect();
            self.run_with(
                &["update-index", "-z", "--index-info"],
                Some(info.as_bytes()),
                &env,
            )?;
            let tree = line(self.run_with(&["write-tree"], None, &env)?, "a tree id")?;
            let person = [
                ("GIT_AUTHOR_NAME", OsStr::new(CORE_NAME)),
                ("GIT_AUTHOR_EMAIL", OsStr::new(CORE_EMAIL)),
                ("GIT_COMMITTER_NAME", OsStr::new(CORE_NAME)),
                ("GIT_COMMITTER_EMAIL", OsStr::new(CORE_EMAIL)),
            ];
            line(
                self.run_with(
                    &[
                        "commit-tree",
                        "--no-gpg-sign",
                        &tree,
                        "-p",
                        parent,
                        "-F",
                        "-",
                    ],
                    Some(message.as_bytes()),
                    &person,
                )?,
                "a commit id",
            )
        })();
        let _ = std::fs::remove_file(&index);
        let _ = std::fs::remove_file(index.with_extension("lock"));
        result
    }

    /// The full branch ref `HEAD` names right now (re-read, never the name cached at open).
    pub fn current_branch(&self) -> Result<String, GitError> {
        line(
            self.run(&["symbolic-ref", "-q", "HEAD"])
                .map_err(|_| GitError::Invalid("HEAD does not name a branch".to_owned()))?,
            "the branch",
        )
    }

    /// Whether the object exists in the object store.
    pub fn has_object(&self, oid: &str) -> bool {
        self.run(&["cat-file", "-e", "--end-of-options", oid])
            .is_ok()
    }

    /// Moves `branch` from `old` to `new` (refused when the branch moved meanwhile).
    pub fn advance_branch(
        &self,
        branch: &str,
        new: &str,
        old: &str,
        request_id: &str,
    ) -> Result<(), GitError> {
        self.run(&[
            "update-ref",
            "-m",
            &format!("second-brain: {request_id}"),
            branch,
            new,
            old,
        ])
        .map(|_| ())
    }

    /// The Core commits on the first-parent chain in `bound..head` (all of `head`'s history when
    /// `bound` is `None`), oldest first.
    pub fn core_commits(
        &self,
        bound: Option<&str>,
        head: &str,
    ) -> Result<Vec<CoreCommit>, GitError> {
        let args = core_log_args(bound, head);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        Ok(parse_core_log(&self.run(&refs)?))
    }

    /// A commit's committer time, in seconds since the UNIX epoch.
    pub fn commit_time(&self, commit: &str) -> Result<i64, GitError> {
        let out = line(
            self.run(&["show", "-s", "--format=%ct", "--end-of-options", commit])?,
            "a commit time",
        )?;
        out.trim()
            .parse()
            .map_err(|_| GitError::Invalid(format!("unexpected commit time {out:?}")))
    }

    /// What a commit changed against its first parent (against nothing for a root commit).
    pub fn changes(&self, commit: &str) -> Result<Changed, GitError> {
        let out = self.run(&[
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--no-commit-id",
            "--root",
            "-m",
            "--first-parent",
            commit,
        ])?;
        self.parse_raw_diff(&out)
    }

    /// The paths where `commit` differs from its parent otherwise than `entries` say: the ones
    /// it changes that no entry names, and the entries it does not hold. Git's index drops an
    /// entry that stands in the way of a new one without a word, so a commit is compared with
    /// what it was built from before a branch names it. `parent` is the parent's tree.
    pub fn unnamed_changes(
        &self,
        commit: &str,
        parent: &Tree,
        entries: &[(String, Option<Entry>)],
    ) -> Result<BTreeSet<String>, GitError> {
        let wanted: BTreeMap<&str, Option<&Entry>> = entries
            .iter()
            .map(|(path, entry)| (path.as_str(), entry.as_ref()))
            .collect();
        let changes = self.changes(commit)?;
        let mut unnamed: BTreeSet<String> = changes
            .iter()
            .filter(|(path, (_, after))| wanted.get(path.as_str()) != Some(&after.as_ref()))
            .map(|(path, _)| path.clone())
            .collect();
        unnamed.extend(
            wanted
                .iter()
                .filter(|(path, entry)| {
                    parent.get(**path) != **entry && !changes.contains_key(**path)
                })
                .map(|(path, _)| (*path).to_owned()),
        );
        Ok(unnamed)
    }

    fn parse_raw_diff(&self, out: &[u8]) -> Result<Changed, GitError> {
        let text = String::from_utf8_lossy(out).into_owned();
        let fields: Vec<&str> = text.split('\0').collect();
        let zero = self.zero_oid();
        let mut found = Changed::new();
        let mut i = 0;
        while i < fields.len() {
            let meta = fields[i];
            if let Some(meta) = meta.strip_prefix(':') {
                let path = fields.get(i + 1).copied().unwrap_or_default();
                let parts: Vec<&str> = meta.split(' ').collect();
                if parts.len() >= 4 {
                    let entry = |mode: &str, oid: &str| {
                        (oid != zero).then(|| Entry {
                            mode: mode.to_owned(),
                            oid: oid.to_owned(),
                        })
                    };
                    found.insert(
                        path.to_owned(),
                        (entry(parts[0], parts[2]), entry(parts[1], parts[3])),
                    );
                }
                i += 2;
            } else {
                i += 1;
            }
        }
        Ok(found)
    }

    /// The paths that differ between two commits.
    pub fn changed_paths(&self, from: &str, to: &str) -> Result<BTreeSet<String>, GitError> {
        let out = self.run(&["diff", "--name-only", "-z", "--no-renames", from, to])?;
        Ok(String::from_utf8_lossy(&out)
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// Whether `a` is an ancestor of (or equal to) `b`.
    pub fn is_ancestor(&self, a: &str, b: &str) -> bool {
        self.run(&["merge-base", "--is-ancestor", a, b]).is_ok()
    }

    /// Every commit reachable from `HEAD` or a local branch: the Vault history a request ledger
    /// row may name.
    pub fn history_commits(&self) -> Result<BTreeSet<String>, GitError> {
        let out = self.run(&["rev-list", "HEAD", "--branches"])?;
        Ok(String::from_utf8_lossy(&out)
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// Every commit reachable from any ref: what `git bundle create --all` (`backup`) holds.
    pub fn ref_commits(&self) -> Result<BTreeSet<String>, GitError> {
        let out = self.run(&["rev-list", "--all"])?;
        Ok(String::from_utf8_lossy(&out)
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// Whether the object exists and is a commit.
    pub fn is_commit(&self, oid: &str) -> bool {
        self.run(&[
            "cat-file",
            "-e",
            "--end-of-options",
            &format!("{oid}^{{commit}}"),
        ])
        .is_ok()
    }

    /// The real index's entries that differ from `head` (`None` = staged removal).
    pub fn staged(&self, head: &str) -> Result<BTreeMap<String, Option<Entry>>, GitError> {
        let out = self.run(&["diff-index", "--cached", "-z", "--no-renames", head])?;
        Ok(self
            .parse_raw_diff(&out)?
            .into_iter()
            .map(|(p, (_, after))| (p, after))
            .collect())
    }

    /// Sets real-index entries (`None` removes the path from the index). A Git command of the
    /// person holds the index lock for a moment: it is waited for, up to [`INDEX_LOCK_WAIT`].
    pub fn set_index_entries(&self, entries: &[(String, Option<Entry>)]) -> Result<(), GitError> {
        if entries.is_empty() {
            return Ok(());
        }
        let deadline = Instant::now() + INDEX_LOCK_WAIT;
        loop {
            match self.set_index_entries_once(entries) {
                Err(GitError::Failed { stderr, .. })
                    if stderr.contains("index.lock") && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(25));
                }
                done => return done,
            }
        }
    }

    fn set_index_entries_once(&self, entries: &[(String, Option<Entry>)]) -> Result<(), GitError> {
        let zero = self.zero_oid();
        let info: String = entries
            .iter()
            .map(|(path, entry)| match entry {
                None => format!("0 {zero}\t{path}\0"),
                Some(e) => format!("{} {}\t{path}\0", e.mode, e.oid),
            })
            .collect();
        self.run_with(
            &["update-index", "-z", "--index-info"],
            Some(info.as_bytes()),
            &[],
        )
        .map(|_| ())
    }

    /// The UNIX time of the last commit on `head`'s history that changed each path, from one
    /// batched `git log` (limited to `paths` when given).
    pub fn committed_at(
        &self,
        head: &str,
        paths: Option<&BTreeSet<String>>,
    ) -> Result<BTreeMap<String, i64>, GitError> {
        let mut args: Vec<String> = [
            "log",
            "-z",
            "--no-renames",
            "--name-only",
            "--format=%x01%ct",
            head,
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        if let Some(paths) = paths {
            if paths.is_empty() {
                return Ok(BTreeMap::new());
            }
            args.push("--".to_owned());
            args.extend(paths.iter().map(|p| format!(":(literal){p}")));
        }
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = self.run(&refs)?;
        let text = String::from_utf8_lossy(&out).into_owned();
        let mut found = BTreeMap::new();
        for record in text.split('\x01').filter(|r| !r.is_empty()) {
            let mut tokens = record
                .split(['\0', '\n'])
                .map(str::trim)
                .filter(|t| !t.is_empty());
            let Some(when) = tokens.next().and_then(|t| t.parse::<i64>().ok()) else {
                continue;
            };
            for path in tokens {
                found.entry(path.to_owned()).or_insert(when);
            }
        }
        Ok(found)
    }

    /// The commits that touched `path` from `start` back, newest first, with parents, author
    /// e-mail and message.
    pub fn path_log(&self, start: &str, path: &str) -> Result<Vec<LogEntry>, GitError> {
        let out = self.run(&[
            "log",
            "-z",
            "--no-renames",
            "--format=%H%x00%P%x00%ae%x00%B",
            "--end-of-options",
            start,
            "--",
            &format!(":(literal){path}"),
        ])?;
        let text = String::from_utf8_lossy(&out).into_owned();
        let fields: Vec<&str> = text.split('\0').collect();
        Ok(fields
            .chunks(4)
            .filter_map(|c| match c {
                [h, p, e, b] if !h.trim().is_empty() => Some((
                    h.trim_start_matches('\n').to_owned(),
                    p.split_whitespace().map(str::to_owned).collect(),
                    (*e).to_owned(),
                    (*b).to_owned(),
                )),
                _ => None,
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every pair reads back exactly, names holding ` -> ` or a leading `"` included, and a
    /// plain pair stays unquoted.
    #[test]
    fn move_pairs_round_trip_for_every_name() {
        for (old, new) in [
            ("Notes/a.md", "Notes/b.md"),
            ("Notes/a -> b.md", "Notes/dest.md"),
            ("Notes/src.md", "Notes/x -> y.md"),
            ("Notes/a -> b -> c.md", "Notes/d -> e.md"),
            ("Notes/\"quoted\".md", "Notes/plain.md"),
            ("Notes/café \\ x.md", "Notes/\"q -> r\".md"),
        ] {
            let value = pair_value(old, new);
            assert_eq!(
                parse_pair(&value),
                Some((old.to_owned(), new.to_owned())),
                "{value}"
            );
        }
        assert_eq!(
            pair_value("Notes/a.md", "Notes/b.md"),
            "Notes/a.md -> Notes/b.md"
        );
        assert_eq!(
            parse_pair("Notes/a.md -> Notes/b.md"),
            Some(("Notes/a.md".to_owned(), "Notes/b.md".to_owned()))
        );
        assert_eq!(parse_pair("no arrow"), None);
    }

    #[test]
    fn versions_parse() {
        assert_eq!(parse_version("git version 2.53.0\n"), Some((2, 53, 0)));
        assert_eq!(
            parse_version("git version 2.39.5 (Apple Git-154)"),
            Some((2, 39, 5))
        );
        assert_eq!(parse_version("git version 2.38"), Some((2, 38, 0)));
        assert!((2, 37, 9) < MIN_GIT_VERSION && (2, 38, 0) >= MIN_GIT_VERSION);
        check_git_version().expect("the test machine's git is new enough");
    }

    #[test]
    fn trailers_round_trip() {
        let t = vec![
            ("Request-Id".to_owned(), "req-1".to_owned()),
            ("Moved".to_owned(), "Notes/a.md -> Notes/b.md".to_owned()),
            ("Reason".to_owned(), "two\nlines".to_owned()),
        ];
        let message = format_message("Subject line", &t);
        assert_eq!(trailers(&message), t);
        assert!(trailers("only a subject\n").is_empty() || trailers("only a subject\n").len() <= 1);
    }

    #[test]
    fn blob_ids_match_git() {
        let repo = Repo {
            root: PathBuf::from("/"),
            git_dir: PathBuf::new(),
            common_dir: PathBuf::new(),
            branch: String::new(),
            object_format: "sha1".to_owned(),
            env: Vec::new(),
        };
        // `printf 'hello\n' | git hash-object --stdin`
        assert_eq!(
            repo.blob_id(b"hello\n"),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
        let sha256 = Repo {
            object_format: "sha256".to_owned(),
            ..repo
        };
        assert_eq!(sha256.blob_id(b"").len(), 64);
    }
}
