//! Step 9: publishing a commit's files into the working tree without losing a concurrent save.
//!
//! Each path moves from its `before` bytes to its `after` bytes (`None` = absent):
//!
//! - when the file already holds `after`, nothing happens;
//! - when it holds neither, a person saved it: their bytes stay untouched and Core's bytes are
//!   kept as a held save under `<git-common-dir>/second-brain-held/`;
//! - otherwise the new bytes are staged in a synced sibling temporary file and swapped in with
//!   one atomic exchange (`renameat2(RENAME_EXCHANGE)` / `renameatx_np(RENAME_SWAP)`), or created
//!   with a no-replace rename. The displaced bytes are compared with `before`; when a person saved
//!   in the window, their bytes are swapped straight back and Core's bytes are held.
//!
//! [`obstacle`] finds a path that cannot be published before the turn commits. When one turns up
//! only afterwards (a folder that lost its write permission, a parent that became a file), the
//! path alone is held as `unpublished` and every other path and write goes on; `second-brain
//! recover` publishes it once the cause is gone ([`go_through_unpublished`]). A commit that takes
//! such a write out of `HEAD` before that leaves it held.
//!
//! Every filesystem operation is anchored to directory descriptors opened from the Vault root one
//! component at a time with `O_NOFOLLOW` and an `st_dev` check ([`AnchoredDir`]): a symlinked
//! parent or target, or a mount boundary, is refused, and nothing outside the Vault is read or
//! written.
//!
//! Before an exchange or a removal's move-aside, the target, its sibling temporary name and the
//! SHA-256 of the expected `before` and `after` bytes are written durably to
//! `<git-common-dir>/second-brain-publish-journal.json`. When the process dies between the swap
//! and the inspection, recovery reads the journal first ([`recover_journal`]) and puts a person's
//! displaced save back instead of unlinking it. An entry in a folder Core may not change stays in
//! the journal until it may, and stops no other path.
//!
//! On a filesystem without atomic exchange the turn is refused before it commits
//! (`unsupported_filesystem`) unless `allow_non_exchange_rename = true`, which re-reads and
//! compares before a plain `rename` and leaves a documented residual window.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::request::HeldSave;
use crate::fs_exchange::{
    AnchoredDir, Held, fsync_dir, is_cross_device, is_escape, is_unsupported,
};

/// The held-save directory under the Git common directory.
pub const HELD_DIR: &str = "second-brain-held";
/// The publish journal under the Git common directory.
pub const JOURNAL_FILE: &str = "second-brain-publish-journal.json";

/// What a path holds on disk.
pub type Current = Held;

fn holds(found: &Held, wanted: Option<&[u8]>) -> bool {
    match (found, wanted) {
        (Held::Absent, None) => true,
        (Held::Bytes(b), Some(w)) => b == w,
        _ => false,
    }
}

/// `(directory, name)` of a Vault path.
fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// Reads what a Vault path holds through anchored descriptors, never following a symlink.
pub fn current(root: &Path, dev: u64, path: &str) -> io::Result<Current> {
    let (dir, name) = split(path);
    match AnchoredDir::open(root, dev, dir, false)? {
        Some(d) => d.read(name),
        None => Ok(Held::Absent),
    }
}

/// What keeps a path from being published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Obstacle {
    /// The name itself: the writer can choose another one.
    Name(String),
    /// The state of the file system around it, which only its owner can change.
    State(String),
}

/// Why `path` cannot be written or removed as the work tree stands: a name or a path longer than
/// the file system holds, a parent that is no directory of the Vault, or a folder this process
/// may not change. `None` when nothing stands in the way.
pub fn obstacle(root: &Path, dev: u64, path: &str) -> io::Result<Option<Obstacle>> {
    let Some(mut dir) = AnchoredDir::open(root, dev, "", false)? else {
        return Ok(None);
    };
    let limit = dir.name_max();
    if let Some(long) = path.split('/').find(|name| name.len() > limit) {
        return Ok(Some(Obstacle::Name(format!(
            "a name of {} bytes, over the {limit} bytes the file system holds",
            long.len()
        ))));
    }
    if root.as_os_str().len() + 1 + path.len() >= libc::PATH_MAX as usize {
        return Ok(Some(Obstacle::Name(format!(
            "a path of {} bytes, longer than the system can open under {}",
            path.len(),
            root.display()
        ))));
    }
    let (folders, _) = split(path);
    for part in folders.split('/').filter(|p| !p.is_empty()) {
        match dir.child(part, false) {
            Ok(Some(next)) => dir = next,
            // Core creates the missing folders in the last one there is.
            Ok(None) => break,
            Err(e) => return Ok(Some(Obstacle::State(format!("{path}: {e}")))),
        }
    }
    Ok((!dir.writable()).then(|| {
        let shown = if dir.shown.is_empty() {
            "the Vault's root folder"
        } else {
            &dir.shown
        };
        Obstacle::State(format!(
            "{path} cannot be published: {shown} does not let Core change what is in it"
        ))
    }))
}

/// Whether an error says that this path cannot be published as things stand, so that the next
/// attempt fails like this one: a name the file system refuses, a parent that is no directory, a
/// folder Core may not change. Every other error passes, or strikes every path alike (a full
/// disk), and leaves the commit to recovery.
pub(crate) fn lasting(e: &io::Error) -> bool {
    is_escape(e)
        || matches!(
            e.raw_os_error(),
            Some(libc::ENAMETOOLONG | libc::ENOTDIR | libc::ELOOP | libc::EACCES | libc::EPERM)
        )
}

/// What publishing one path did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placed {
    Published,
    AlreadyThere,
    Held(HeldSave),
}

/// A concurrent save to inject between staging and the exchange (fault injection).
pub type Race<'a> = Option<&'a (String, Vec<u8>)>;

/// The message of the fault-injected crash right after a swap.
pub const INJECTED_SWAP_CRASH: &str = "injected crash right after the swap";

/// Publishes the paths of one commit.
pub struct Publisher<'a> {
    pub root: &'a Path,
    /// The Vault root's `st_dev`; every anchored component must match it.
    pub dev: u64,
    pub held_dir: PathBuf,
    pub commit: &'a str,
    pub allow_rename: bool,
    pub race: Race<'a>,
    /// Fault injection: fail right after the exchange or the move-aside, before the displaced
    /// bytes are inspected (a process death in the window).
    pub crash_after_swap: bool,
}

/// Held saves and the journal can name a person's unpublished text: only the owner reads them.
const PRIVATE_MODE: u32 = 0o600;

/// Tells apart held saves this process names within one clock tick.
static HOLD_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn path_digest(path: &str) -> String {
    Sha256::digest(path.as_bytes())
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn sha_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn write_synced(path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)?;
    file.write_all(data)?;
    file.sync_all()
}

/// Which swap a journal entry covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalOp {
    /// `temp` (Core's bytes) is exchanged with the target.
    Exchange,
    /// The target is moved aside to `temp` before it is removed.
    Remove,
}

/// One swap in flight: the target, its sibling temporary entry and the expected bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalEntry {
    pub commit: String,
    pub path: String,
    /// The Vault-relative directory holding both the target and `temp`.
    pub dir: String,
    pub temp: String,
    pub op: JournalOp,
    pub before_sha256: Option<String>,
    pub after_sha256: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Journal {
    entries: Vec<JournalEntry>,
}

fn journal_path(held_dir: &Path) -> PathBuf {
    held_dir
        .parent()
        .map_or_else(|| PathBuf::from(JOURNAL_FILE), |p| p.join(JOURNAL_FILE))
}

/// The swaps a crashed publication left in flight.
pub fn journal_entries(held_dir: &Path) -> io::Result<Vec<JournalEntry>> {
    match fs::read(journal_path(held_dir)) {
        Ok(text) => serde_json::from_slice::<Journal>(&text)
            .map(|j| j.entries)
            .map_err(|e| {
                io::Error::new(io::ErrorKind::InvalidData, format!("publish journal: {e}"))
            }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Writes the journal atomically (temporary file, `fsync`, rename, directory `fsync`); an empty
/// journal is removed.
fn save_journal(held_dir: &Path, entries: &[JournalEntry]) -> io::Result<()> {
    let path = journal_path(held_dir);
    let dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
    if entries.is_empty() {
        match fs::remove_file(&path) {
            Ok(()) => return fsync_dir(&dir),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    let text = serde_json::to_vec(&Journal {
        entries: entries.to_vec(),
    })
    .map_err(io::Error::other)?;
    let temp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(PRIVATE_MODE)
            .open(&temp)?;
        file.write_all(&text)?;
        file.sync_all()?;
    }
    fs::rename(&temp, &path)?;
    fsync_dir(&dir)
}

fn journal_add(held_dir: &Path, entry: JournalEntry) -> io::Result<()> {
    let mut entries = journal_entries(held_dir)?;
    entries.retain(|e| !(e.dir == entry.dir && e.temp == entry.temp));
    entries.push(entry);
    save_journal(held_dir, &entries)
}

fn journal_done(held_dir: &Path, dir: &str, temp: &str) -> io::Result<()> {
    let mut entries = journal_entries(held_dir)?;
    let before = entries.len();
    entries.retain(|e| !(e.dir == dir && e.temp == temp));
    if entries.len() == before {
        return Ok(());
    }
    save_journal(held_dir, &entries)
}

enum HoldData<'a> {
    None,
    Bytes(&'a [u8]),
    /// An entry of an anchored Vault directory, moved into the held directory.
    File(&'a AnchoredDir, &'a str),
}

/// Why a save is held.
#[derive(Debug, Clone, Copy)]
enum Cause<'a> {
    /// Other bytes than Core's stand at the path, on the disk or in Git.
    Taken,
    /// The path could not be published; for the destination of a move, with its source.
    Unpublished(Option<&'a str>),
}

fn record_of(path: &str, commit: &str, detail: &str, cause: Cause<'_>) -> serde_json::Value {
    let mut record = json!({"path": path, "commit": commit, "detail": detail});
    if let Cause::Unpublished(source) = cause {
        record["unpublished"] = json!(true);
        if let Some(source) = source {
            record["source"] = json!(source);
        }
    }
    record
}

/// Keeps bytes (or only a record when `data` is `None`) as a held save of `commit`.
fn hold_into(
    held_dir: &Path,
    commit: &str,
    path: &str,
    data: HoldData<'_>,
    detail: &str,
    cause: Cause<'_>,
) -> io::Result<HeldSave> {
    let held = crate::fs_exchange::open_plain_dir(held_dir)?;
    let sequence = HOLD_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let name = format!("{commit}-{}-{}-{sequence:06}", path_digest(path), now_ns());
    let record_only = matches!(data, HoldData::None);
    match data {
        HoldData::None => {}
        HoldData::Bytes(bytes) => held.write_new(&name, bytes, PRIVATE_MODE)?,
        HoldData::File(dir, entry) => match dir.rename_noreplace(entry, &held, &name) {
            Ok(()) => {
                // A moved file keeps its mode: narrowed like the held saves Core writes.
                // Best-effort so a chmod error never leaves an already-moved file without its record.
                let _ = held.restrict(&name, PRIVATE_MODE);
                dir.sync()?;
            }
            Err(e) if is_cross_device(&e) => {
                // Streamed, so a file of any size is kept without being buffered.
                if !dir.copy_new(entry, &held, &name, PRIVATE_MODE)? {
                    return Err(e);
                }
                dir.unlink(entry)?;
                dir.sync()?;
            }
            Err(e) => return Err(e),
        },
    }
    write_synced(
        &held_dir.join(format!("{name}.json")),
        record_of(path, commit, detail, cause)
            .to_string()
            .as_bytes(),
        PRIVATE_MODE,
    )?;
    held.sync()?;
    let (unpublished, source) = match cause {
        Cause::Taken => (false, None),
        Cause::Unpublished(source) => (true, source.map(str::to_owned)),
    };
    Ok(HeldSave {
        path: path.to_owned(),
        commit: commit.to_owned(),
        held: held_name(&name, record_only),
        detail: detail.to_owned(),
        unpublished,
        source,
    })
}

/// The name of a held save's bytes in the held directory; its record ends in `.json`.
fn stem(save: &HeldSave) -> &str {
    let name = save.held.rsplit('/').next().unwrap_or(&save.held);
    name.strip_suffix(".json").unwrap_or(name)
}

/// Where a held save stands: its bytes, or its record when Core wanted the path gone and there
/// are no bytes to keep.
fn held_name(name: &str, record_only: bool) -> String {
    format!(
        "{HELD_DIR}/{name}{}",
        if record_only { ".json" } else { "" }
    )
}

/// Records that a later commit took the text of `commit` at `path` out of Git's `HEAD`, with
/// Core's bytes beside the record (`None` when Core had removed the document).
pub(crate) fn hold_undone(
    held_dir: &Path,
    commit: &str,
    path: &str,
    bytes: Option<&[u8]>,
    detail: &str,
) -> io::Result<HeldSave> {
    let data = bytes.map_or(HoldData::None, HoldData::Bytes);
    hold_into(held_dir, commit, path, data, detail, Cause::Taken)
}

/// Keeps an `unpublished` save for another reason: a later commit took it out of Git's `HEAD`.
/// The record is replaced in one step and the bytes stay where they are.
fn restate(held_dir: &Path, save: HeldSave, detail: String) -> io::Result<HeldSave> {
    let record = held_dir.join(format!("{}.json", stem(&save)));
    let temp = held_dir.join(AnchoredDir::temp_name("restate"));
    let text = record_of(&save.path, &save.commit, &detail, Cause::Taken).to_string();
    write_synced(&temp, text.as_bytes(), PRIVATE_MODE)?;
    fs::rename(&temp, &record)?;
    fsync_dir(held_dir)?;
    Ok(HeldSave {
        detail,
        unpublished: false,
        source: None,
        ..save
    })
}

/// Removes the directories a removed file leaves empty, up to the area directory, through
/// anchored descriptors.
pub fn prune(root: &Path, dev: u64, path: &str) {
    let mut parts: Vec<&str> = path.split('/').collect();
    parts.pop();
    while parts.len() > 1 {
        let Some(name) = parts.pop() else { return };
        let Ok(Some(parent)) = AnchoredDir::open(root, dev, &parts.join("/"), false) else {
            return;
        };
        if parent.rmdir(name).is_err() {
            return;
        }
        let _ = parent.sync();
    }
}

impl Publisher<'_> {
    fn hold(&self, path: &str, data: HoldData<'_>, detail: &str) -> io::Result<HeldSave> {
        hold_into(
            &self.held_dir,
            self.commit,
            path,
            data,
            detail,
            Cause::Taken,
        )
    }

    fn race(&self, path: &str) -> io::Result<()> {
        if let Some((target, bytes)) = self.race
            && target == path
        {
            fs::write(self.root.join(path), bytes)?;
        }
        Ok(())
    }

    fn crash(&self) -> io::Result<()> {
        if self.crash_after_swap {
            return Err(io::Error::other(INJECTED_SWAP_CRASH));
        }
        Ok(())
    }

    /// Moves one path from `before` to `after`. A path that cannot be published as things stand
    /// is held, so that it stops neither the other paths of the commit nor the next write.
    pub fn place(
        &self,
        path: &str,
        before: Option<&[u8]>,
        after: Option<&[u8]>,
        mode: FileMode<'_>,
    ) -> io::Result<Placed> {
        match self.try_place(path, before, after, mode) {
            Err(e) if lasting(&e) => {
                let data = after.map_or(HoldData::None, HoldData::Bytes);
                let what = if after.is_some() {
                    "published"
                } else {
                    "removed"
                };
                hold_into(
                    &self.held_dir,
                    self.commit,
                    path,
                    data,
                    &format!("the file could not be {what}: {e}"),
                    Cause::Unpublished(mode.like),
                )
                .map(Placed::Held)
            }
            other => other,
        }
    }

    /// [`Publisher::place`] that leaves every error to its caller.
    fn try_place(
        &self,
        path: &str,
        before: Option<&[u8]>,
        after: Option<&[u8]>,
        mode: FileMode<'_>,
    ) -> io::Result<Placed> {
        let (dir_rel, name) = split(path);
        let dir = AnchoredDir::open(self.root, self.dev, dir_rel, false)?;
        let found = match &dir {
            Some(d) => d.read(name)?,
            None => Held::Absent,
        };
        if holds(&found, after) {
            return Ok(Placed::AlreadyThere);
        }
        if !holds(&found, before) {
            let data = after.map_or(HoldData::None, HoldData::Bytes);
            return self
                .hold(
                    path,
                    data,
                    "the file holds a save Core did not write; it is kept and Core's bytes are held",
                )
                .map(Placed::Held);
        }
        match (after, dir) {
            (Some(after), Some(dir)) => self.put(&dir, name, path, before, after, mode),
            (Some(after), None) => {
                let dir = AnchoredDir::open(self.root, self.dev, dir_rel, true)?
                    .ok_or_else(|| io::Error::other(format!("{dir_rel} cannot be created")))?;
                self.put(&dir, name, path, before, after, mode)
            }
            (None, Some(dir)) => self.remove(&dir, name, path, before.unwrap_or_default()),
            (None, None) => Ok(Placed::AlreadyThere),
        }
    }

    fn put(
        &self,
        dir: &AnchoredDir,
        name: &str,
        path: &str,
        before: Option<&[u8]>,
        after: &[u8],
        mode: FileMode<'_>,
    ) -> io::Result<Placed> {
        let temp = AnchoredDir::temp_name("publish");
        // A file its owner made private stays private: the new bytes take the permission bits of
        // the file they replace, or of the one a move takes them from. Git's mode decides only
        // whether the file is executable.
        let kept = match (before, mode.like) {
            (Some(_), _) => dir.permissions(name)?,
            (None, Some(source)) => {
                let (dir_rel, name) = split(source);
                match AnchoredDir::open(self.root, self.dev, dir_rel, false)? {
                    Some(d) => d.permissions(name)?,
                    None => None,
                }
            }
            (None, None) => None,
        };
        match kept {
            None => dir.write_new(&temp, after, if mode.executable { 0o755 } else { 0o644 })?,
            Some(kept) => {
                let bits = if mode.executable {
                    kept | (kept & 0o444) >> 2
                } else {
                    kept & !0o111
                };
                dir.write_new(&temp, after, bits)?;
                // The process's umask may have cut bits the owner's file has.
                if dir.permissions(&temp)? != Some(bits) {
                    dir.restrict(&temp, bits)?;
                }
            }
        }
        self.race(path)?;
        let Some(before) = before else {
            return match dir.rename_noreplace(&temp, dir, name) {
                Ok(()) => {
                    dir.sync()?;
                    Ok(Placed::Published)
                }
                Err(e)
                    if e.kind() == io::ErrorKind::AlreadyExists
                        || e.kind() == io::ErrorKind::NotFound =>
                {
                    self.hold(
                        path,
                        HoldData::File(dir, &temp),
                        "the path changed while Core published it; Core's bytes are held",
                    )
                    .map(Placed::Held)
                }
                Err(e) if is_unsupported(&e) && self.allow_rename => {
                    if dir.read(name)? == Held::Absent {
                        dir.rename_replace(&temp, name)?;
                        dir.sync()?;
                        Ok(Placed::Published)
                    } else {
                        self.hold(
                            path,
                            HoldData::File(dir, &temp),
                            "the path changed while Core published it; Core's bytes are held",
                        )
                        .map(Placed::Held)
                    }
                }
                Err(e) => {
                    let _ = dir.unlink(&temp);
                    Err(e)
                }
            };
        };
        if let Err(e) = journal_add(
            &self.held_dir,
            JournalEntry {
                commit: self.commit.to_owned(),
                path: path.to_owned(),
                dir: dir.shown.clone(),
                temp: temp.clone(),
                op: JournalOp::Exchange,
                before_sha256: Some(sha_hex(before)),
                after_sha256: Some(sha_hex(after)),
            },
        ) {
            let _ = dir.unlink(&temp);
            return Err(e);
        }
        let placed = match dir.exchange(&temp, name) {
            Ok(()) => {
                self.crash()?;
                // `temp` now names the displaced entry.
                if dir.read(&temp)? == Held::Bytes(before.to_vec()) {
                    dir.unlink(&temp)?;
                    dir.sync()?;
                    Placed::Published
                } else {
                    // A person saved in the window: their bytes go straight back.
                    dir.exchange(&temp, name)?;
                    dir.sync()?;
                    self.hold(
                        path,
                        HoldData::File(dir, &temp),
                        "a person saved the file while Core published it; their save is kept and \
                         Core's bytes are held",
                    )
                    .map(Placed::Held)?
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => self
                .hold(
                    path,
                    HoldData::File(dir, &temp),
                    "the path changed while Core published it; Core's bytes are held",
                )
                .map(Placed::Held)?,
            Err(e) if is_unsupported(&e) && self.allow_rename => {
                // Residual window: compare, then a plain rename.
                if dir.read(name)? == Held::Bytes(before.to_vec()) {
                    dir.rename_replace(&temp, name)?;
                    dir.sync()?;
                    Placed::Published
                } else {
                    self.hold(
                        path,
                        HoldData::File(dir, &temp),
                        "a person saved the file while Core published it; Core's bytes are held",
                    )
                    .map(Placed::Held)?
                }
            }
            Err(e) => {
                let _ = dir.unlink(&temp);
                journal_done(&self.held_dir, &dir.shown, &temp)?;
                return Err(e);
            }
        };
        journal_done(&self.held_dir, &dir.shown, &temp)?;
        Ok(placed)
    }

    fn remove(
        &self,
        dir: &AnchoredDir,
        name: &str,
        path: &str,
        before: &[u8],
    ) -> io::Result<Placed> {
        let aside = AnchoredDir::temp_name("remove");
        self.race(path)?;
        journal_add(
            &self.held_dir,
            JournalEntry {
                commit: self.commit.to_owned(),
                path: path.to_owned(),
                dir: dir.shown.clone(),
                temp: aside.clone(),
                op: JournalOp::Remove,
                before_sha256: Some(sha_hex(before)),
                after_sha256: None,
            },
        )?;
        match dir.rename_noreplace(name, dir, &aside) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                journal_done(&self.held_dir, &dir.shown, &aside)?;
                return Ok(Placed::AlreadyThere);
            }
            Err(e) if is_unsupported(&e) && self.allow_rename => {
                journal_done(&self.held_dir, &dir.shown, &aside)?;
                if dir.read(name)? == Held::Bytes(before.to_vec()) {
                    dir.unlink(name)?;
                    dir.sync()?;
                    prune(self.root, self.dev, path);
                    return Ok(Placed::Published);
                }
                return self
                    .hold(
                        path,
                        HoldData::None,
                        "a person saved the file Core removes; it is kept",
                    )
                    .map(Placed::Held);
            }
            Err(e) => {
                journal_done(&self.held_dir, &dir.shown, &aside)?;
                return Err(e);
            }
        }
        self.crash()?;
        if dir.read(&aside)? == Held::Bytes(before.to_vec()) {
            dir.unlink(&aside)?;
            dir.sync()?;
            journal_done(&self.held_dir, &dir.shown, &aside)?;
            prune(self.root, self.dev, path);
            return Ok(Placed::Published);
        }
        let placed = match dir.rename_noreplace(&aside, dir, name) {
            Ok(()) => {
                dir.sync()?;
                self.hold(
                    path,
                    HoldData::None,
                    "a person saved the file while Core removed it; their save is kept",
                )
                .map(Placed::Held)?
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => self
                .hold(
                    path,
                    HoldData::File(dir, &aside),
                    "a person saved the file twice while Core removed it; the earlier save is held",
                )
                .map(Placed::Held)?,
            Err(e) => return Err(e),
        };
        journal_done(&self.held_dir, &dir.shown, &aside)?;
        Ok(placed)
    }
}

/// Which mode a published file takes.
#[derive(Debug, Clone, Copy, Default)]
pub struct FileMode<'a> {
    /// Whether Git records the file as executable.
    pub executable: bool,
    /// The path whose permission bits a new file takes: the source of a move.
    pub like: Option<&'a str>,
}

/// What to do with a held path that could not be published.
pub(crate) enum Unpublished {
    /// Its commit is not in this history, or nobody asked for another attempt: it stays as it is.
    Leave,
    /// A later write was built on it: nothing is missing, and the record goes.
    Superseded,
    /// A commit took it out of Git's `HEAD`, as the text says: it stays held for that.
    Undone(String),
    /// `HEAD` still wants it: another attempt.
    Retry(Wanted),
}

/// The states an unpublished path moves between.
pub(crate) struct Wanted {
    pub before: Option<Vec<u8>>,
    pub after: Option<Vec<u8>>,
    pub executable: bool,
    /// What the source of a move held, when `HEAD` has nothing there any more.
    pub source: Option<Vec<u8>>,
}

/// What going through the unpublished paths did.
#[derive(Debug, Default)]
pub(crate) struct WentThrough {
    pub published: Vec<String>,
    /// Writes a later commit undid, and saves a person made meanwhile at a path tried again.
    pub held: Vec<HeldSave>,
}

/// Goes through every `unpublished` held save and does with it what `judge` says. A path tried
/// again whose cause is gone moves to `HEAD`'s state and its record goes; the source of a move
/// follows its destination.
pub(crate) fn go_through_unpublished(
    root: &Path,
    dev: u64,
    held_dir: &Path,
    allow_rename: bool,
    judge: &mut dyn FnMut(&HeldSave) -> Unpublished,
) -> io::Result<WentThrough> {
    let mut done = WentThrough::default();
    for save in held_saves(held_dir) {
        if !save.unpublished {
            continue;
        }
        let wanted = match judge(&save) {
            Unpublished::Leave => continue,
            Unpublished::Superseded => {
                discard(held_dir, &save)?;
                continue;
            }
            Unpublished::Undone(detail) => {
                done.held.push(restate(held_dir, save, detail)?);
                continue;
            }
            Unpublished::Retry(wanted) => wanted,
        };
        let publisher = Publisher {
            root,
            dev,
            held_dir: held_dir.to_owned(),
            commit: &save.commit,
            allow_rename,
            race: None,
            crash_after_swap: false,
        };
        let mode = FileMode {
            executable: wanted.executable,
            like: save.source.as_deref(),
        };
        let placed = publisher.try_place(
            &save.path,
            wanted.before.as_deref(),
            wanted.after.as_deref(),
            mode,
        );
        match placed {
            Err(e) if lasting(&e) => continue,
            Err(e) => return Err(e),
            // A person took the path meanwhile: the document of a move stays at its source.
            Ok(Placed::Held(taken)) => done.held.push(taken),
            Ok(placed) => {
                if placed == Placed::Published {
                    done.published.push(save.path.clone());
                }
                if let (Some(source), Some(bytes)) = (&save.source, &wanted.source) {
                    match publisher.place(source, Some(bytes), None, FileMode::default())? {
                        Placed::Published => done.published.push(source.clone()),
                        Placed::Held(kept) => done.held.push(kept),
                        Placed::AlreadyThere => {}
                    }
                }
            }
        }
        discard(held_dir, &save)?;
    }
    Ok(done)
}

/// Removes a held save whose bytes are no longer needed: the bytes first, then the record.
fn discard(held_dir: &Path, save: &HeldSave) -> io::Result<()> {
    let stem = stem(save);
    for file in [stem.to_owned(), format!("{stem}.json")] {
        match fs::remove_file(held_dir.join(file)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    fsync_dir(held_dir)
}

/// What [`recover_journal`] did.
#[derive(Debug, Default)]
pub struct JournalRecovery {
    /// Paths whose displaced save was put back at the target.
    pub restored: Vec<String>,
    /// Displaced bytes kept as held saves because the target was taken meanwhile.
    pub rescued: Vec<HeldSave>,
    /// Temporary entries removed because they held only bytes Core knows.
    pub removed: Vec<String>,
    /// Swaps that cannot be settled as things stand; their entries stay in the journal.
    pub waiting: Vec<StuckSwap>,
}

/// A swap a crash left in flight, in a folder Core may not change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StuckSwap {
    pub path: String,
    /// The temporary entry beside it, which may hold a person's save.
    pub temp: String,
    pub cause: String,
}

impl std::fmt::Display for StuckSwap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: a crash left {} beside it, which may hold a person's save, and Core cannot \
             settle it: {}",
            self.path, self.temp, self.cause
        )
    }
}

impl JournalEntry {
    /// The Vault path of the temporary entry.
    pub fn temp_path(&self) -> String {
        if self.dir.is_empty() {
            self.temp.clone()
        } else {
            format!("{}/{}", self.dir, self.temp)
        }
    }

    fn stuck(&self, cause: String) -> StuckSwap {
        StuckSwap {
            path: self.path.clone(),
            temp: self.temp_path(),
            cause,
        }
    }
}

/// The swaps of the journal that stand in a folder Core may not change, read without a lock: a
/// publication under way stands in one it may.
pub fn stuck_swaps(root: &Path, held_dir: &Path) -> Vec<StuckSwap> {
    let entries = journal_entries(held_dir).unwrap_or_default();
    let Ok(dev) = fs::metadata(root).map(|m| m.dev()) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|e| match obstacle(root, dev, &e.path) {
            Ok(Some(Obstacle::State(cause))) => Some(e.stuck(cause)),
            _ => None,
        })
        .collect()
}

/// Settles every swap a crashed publication left in flight, before anything unlinks a temporary
/// file: a sibling temporary entry holding the expected `before` or `after` bytes is removed;
/// any other entry is a person's save displaced by the swap, which goes back to the target (or,
/// when the target was taken meanwhile, into the held directory). A swap in a folder Core may not
/// change waits in the journal.
pub fn recover_journal(root: &Path, dev: u64, held_dir: &Path) -> io::Result<JournalRecovery> {
    let mut report = JournalRecovery::default();
    let mut left = Vec::new();
    for entry in journal_entries(held_dir)? {
        match settle_swap(root, dev, held_dir, &entry, &mut report) {
            Ok(()) => {}
            Err(e) if lasting(&e) => {
                report.waiting.push(entry.stuck(e.to_string()));
                left.push(entry);
            }
            Err(e) => return Err(e),
        }
    }
    save_journal(held_dir, &left)?;
    Ok(report)
}

/// Settles one swap of the journal.
fn settle_swap(
    root: &Path,
    dev: u64,
    held_dir: &Path,
    e: &JournalEntry,
    report: &mut JournalRecovery,
) -> io::Result<()> {
    let Some(dir) = AnchoredDir::open(root, dev, &e.dir, false)? else {
        return Ok(());
    };
    let shown = e.temp_path();
    let known = |found: &Held| match found {
        Held::Bytes(b) => {
            let h = Some(sha_hex(b));
            h == e.before_sha256 || h == e.after_sha256
        }
        _ => false,
    };
    let found = dir.read(&e.temp)?;
    if found == Held::Absent {
        return Ok(());
    }
    if known(&found) {
        dir.unlink(&e.temp)?;
        dir.sync()?;
        report.removed.push(shown);
        return Ok(());
    }
    let (_, name) = split(&e.path);
    match e.op {
        JournalOp::Exchange => {
            let target = dir.read(name)?;
            let core_there = matches!(&target, Held::Bytes(b)
                if Some(sha_hex(b)) == e.after_sha256);
            if core_there {
                dir.exchange(&e.temp, name)?;
                dir.sync()?;
                report.restored.push(e.path.clone());
                // `temp` holds Core's bytes again: they are in Git.
                let back = dir.read(&e.temp)?;
                if known(&back) {
                    dir.unlink(&e.temp)?;
                    dir.sync()?;
                    report.removed.push(shown);
                } else if back != Held::Absent {
                    report.rescued.push(hold_into(
                        held_dir,
                        &e.commit,
                        &e.path,
                        HoldData::File(&dir, &e.temp),
                        "recovery found unexpected bytes in Core's temporary file; they are held",
                        Cause::Taken,
                    )?);
                }
            } else {
                report.rescued.push(hold_into(
                    held_dir,
                    &e.commit,
                    &e.path,
                    HoldData::File(&dir, &e.temp),
                    "a person's save was displaced when Core crashed mid-publication and the \
                     path changed again since; the displaced save is held",
                    Cause::Taken,
                )?);
            }
        }
        JournalOp::Remove => match dir.rename_noreplace(&e.temp, &dir, name) {
            Ok(()) => {
                dir.sync()?;
                report.restored.push(e.path.clone());
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                report.rescued.push(hold_into(
                    held_dir,
                    &e.commit,
                    &e.path,
                    HoldData::File(&dir, &e.temp),
                    "a person's save was moved aside when Core crashed mid-removal and the \
                     path was created again since; the displaced save is held",
                    Cause::Taken,
                )?);
            }
            Err(err) => return Err(err),
        },
    }
    Ok(())
}

/// Settles an unjournaled Core temporary file found in the Vault: removed when Git already holds
/// its bytes (`known`), otherwise moved into the held directory so no unknown bytes are lost.
pub fn settle_stray_temp(
    root: &Path,
    dev: u64,
    held_dir: &Path,
    commit: &str,
    path: &str,
    known: &dyn Fn(&[u8]) -> bool,
) -> io::Result<Option<Result<(), HeldSave>>> {
    let (dir_rel, name) = split(path);
    let Some(dir) = AnchoredDir::open(root, dev, dir_rel, false)? else {
        return Ok(None);
    };
    match dir.read(name)? {
        Held::Absent | Held::Entry => Ok(None),
        Held::Bytes(b) if known(&b) => {
            dir.unlink(name)?;
            dir.sync()?;
            Ok(Some(Ok(())))
        }
        Held::Bytes(_) | Held::Large => hold_into(
            held_dir,
            commit,
            path,
            HoldData::File(&dir, name),
            "recovery found a Core temporary file holding bytes Git does not know; they are held",
            Cause::Taken,
        )
        .map(|h| Some(Err(h))),
    }
}

/// Every held save recorded under the held directory.
pub fn held_saves(held_dir: &Path) -> Vec<HeldSave> {
    let Ok(entries) = fs::read_dir(held_dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".json"))
        .collect();
    names.sort();
    names
        .into_iter()
        .filter_map(|name| {
            let text = fs::read_to_string(held_dir.join(&name)).ok()?;
            let record: serde_json::Value = serde_json::from_str(&text).ok()?;
            let stem = name.trim_end_matches(".json");
            Some(HeldSave {
                path: record["path"].as_str()?.to_owned(),
                commit: record["commit"].as_str()?.to_owned(),
                held: held_name(stem, !held_dir.join(stem).exists()),
                detail: record["detail"].as_str().unwrap_or_default().to_owned(),
                unpublished: record["unpublished"].as_bool().unwrap_or(false),
                source: record["source"].as_str().map(str::to_owned),
            })
        })
        .collect()
}

/// Removes Core staging files (`.sb-turn-*`) from the held directory.
pub fn sweep_staging(held_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(held_dir) else {
        return Vec::new();
    };
    let mut removed = Vec::new();
    for entry in entries.filter_map(|e| e.ok()) {
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|n| n.starts_with(crate::fs_exchange::TEMP_PREFIX))
            && fs::remove_file(entry.path()).is_ok()
        {
            removed.push(entry.path());
        }
    }
    removed
}
