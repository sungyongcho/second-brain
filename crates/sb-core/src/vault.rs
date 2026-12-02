//! The Vault working tree: a safe walk and a safe reader.
//!
//! The walk lists every regular file under the Vault root and never follows a symlink, never
//! crosses a filesystem boundary (`st_dev` differs from the root's) and never descends into a
//! hidden entry:
//!
//! - `.git` (directory or linked-worktree file) and `.obsidian` at the root, and `.gitignore`,
//!   `.gitkeep` and `.DS_Store` anywhere, are administrative and ignored; so is an empty root
//!   `.trash` directory.
//! - Core's own staging files (names starting with [`TEMP_PREFIX`]) are listed apart so recovery
//!   can remove the ones a crash left behind.
//! - Every other hidden entry is an `unclean_hidden_entry` finding: it is never indexed as a note
//!   and blocks no unrelated write.
//!
//! Symlinks, special files, mount points, hard links (`st_nlink > 1`), files over
//! [`MAX_FILE_BYTES`] and directories Core cannot list are skipped and recorded in the survey; a
//! write naming one is refused (`unreadable`).
//!
//! The reader opens a path one component at a time with `O_NOFOLLOW`, refuses the same entries,
//! and returns bytes only when the file's stat signature (`dev:ino:size:mtime_ns:ctime_ns`) held
//! still through the read and the path still names the same file afterwards.
//!
//! A path names a file only by its exact spelling. Where the file system ignores case or
//! Unicode form, a lookup finds an entry under any of its spellings; the reader then compares
//! the name with the directory's own listing and reports another spelling as absent.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

pub use crate::fs_exchange::TEMP_PREFIX;

/// The largest Vault file Core reads: 1 MiB.
pub const MAX_FILE_BYTES: u64 = 1_048_576;

/// Hidden names ignored at any depth.
pub const IGNORED_ANYWHERE: [&str; 3] = [".gitignore", ".gitkeep", ".DS_Store"];

/// Hidden names ignored at the Vault root.
pub const IGNORED_AT_ROOT: [&str; 2] = [".git", ".obsidian"];

/// The finding code of an unexpected hidden entry.
pub const UNCLEAN_HIDDEN_ENTRY: &str = "unclean_hidden_entry";

/// SHA-256 hex of bytes: a file's `revision`.
pub fn revision(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The stat fields Core tracks for a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stat {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub nlink: u64,
    pub mode: u32,
}

impl Stat {
    pub fn from_metadata(m: &fs::Metadata) -> Stat {
        Stat {
            dev: m.dev(),
            ino: m.ino(),
            size: m.size(),
            mtime_ns: m.mtime() * 1_000_000_000 + m.mtime_nsec(),
            ctime_ns: m.ctime() * 1_000_000_000 + m.ctime_nsec(),
            nlink: m.nlink(),
            mode: m.mode(),
        }
    }

    // The `stat` field types differ across platforms; the casts are no-ops on some of them.
    #[allow(clippy::unnecessary_cast)]
    fn from_libc(s: &libc::stat) -> Stat {
        Stat {
            dev: s.st_dev as u64,
            ino: s.st_ino as u64,
            size: s.st_size as u64,
            mtime_ns: s.st_mtime as i64 * 1_000_000_000 + s.st_mtime_nsec as i64,
            ctime_ns: s.st_ctime as i64 * 1_000_000_000 + s.st_ctime_nsec as i64,
            nlink: s.st_nlink as u64,
            mode: s.st_mode as u32,
        }
    }

    /// `dev:ino:size:mtime_ns:ctime_ns`.
    pub fn signature(&self) -> String {
        format!(
            "{}:{}:{}:{}:{}",
            self.dev, self.ino, self.size, self.mtime_ns, self.ctime_ns
        )
    }

    #[allow(clippy::unnecessary_cast)]
    pub fn is_regular(&self) -> bool {
        self.mode & libc::S_IFMT as u32 == libc::S_IFREG as u32
    }

    pub fn is_executable(&self) -> bool {
        self.mode & 0o100 != 0
    }
}

/// Why the walk skipped an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Skipped {
    Symlink,
    Special,
    Mount,
    /// A directory Core cannot list or search.
    Unreadable,
    HardLink,
    TooLarge,
}

impl Skipped {
    pub fn as_str(self) -> &'static str {
        match self {
            Skipped::Symlink => "symlink",
            Skipped::Special => "special",
            Skipped::Mount => "mount",
            Skipped::Unreadable => "unreadable",
            Skipped::HardLink => "hard_link",
            Skipped::TooLarge => "too_large",
        }
    }

    /// Why a write naming such an entry is refused.
    pub fn detail(self, path: &str) -> String {
        match self {
            Skipped::Symlink => format!("{path} is a symlink; Core never follows symlinks"),
            Skipped::Special => format!("{path} is not a regular file"),
            Skipped::Mount => format!("{path} crosses a filesystem mount boundary"),
            Skipped::Unreadable => format!("{path} cannot be listed or opened"),
            Skipped::HardLink => format!("{path} has more than one hard link"),
            Skipped::TooLarge => format!("{path} is larger than {MAX_FILE_BYTES} bytes"),
        }
    }
}

/// What a walk found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Survey {
    /// Every eligible regular file, with its stat.
    pub files: BTreeMap<String, Stat>,
    /// Directories the walk entered, including empty directories.
    pub directories: BTreeSet<String>,
    /// Entries the walk refused, and why.
    pub skipped: BTreeMap<String, Skipped>,
    /// Unexpected hidden entries (`unclean_hidden_entry`).
    pub hidden: BTreeSet<String>,
    /// Core staging files left in the Vault.
    pub temps: BTreeSet<String>,
}

impl Survey {
    /// The skipped directory or entry that holds or is `path`.
    pub fn blocked(&self, path: &str) -> Option<(String, Skipped)> {
        if let Some(why) = self.skipped.get(path) {
            return Some((path.to_owned(), *why));
        }
        let parts: Vec<&str> = path.split('/').collect();
        (1..parts.len()).find_map(|end| {
            let dir = parts[..end].join("/");
            self.skipped
                .get_key_value(dir.as_str())
                .map(|(k, v)| (k.clone(), *v))
        })
    }

    /// The directories the walk could not enter (unreadable or mounted).
    pub fn closed(&self) -> BTreeSet<String> {
        self.skipped
            .iter()
            .filter(|(_, why)| matches!(why, Skipped::Unreadable | Skipped::Mount))
            .map(|(p, _)| p.clone())
            .collect()
    }
}

/// Why the Vault cannot be opened or walked.
#[derive(Debug, thiserror::Error)]
pub enum VaultError {
    #[error("the Vault {0} must be an existing directory without symlink ancestors")]
    NotADirectory(PathBuf),
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: io::Error },
}

/// Why a file was not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    /// Nothing is at the path.
    Absent,
    /// Something is at the path, but Core refuses to read it.
    Unreadable(String),
    /// The file changed while it was read.
    Changed(String),
}

impl ReadError {
    pub fn detail(&self, path: &str) -> String {
        match self {
            ReadError::Absent => format!("{path} does not exist"),
            ReadError::Unreadable(d) | ReadError::Changed(d) => d.clone(),
        }
    }
}

/// A file's bytes and the stat they were read under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileBytes {
    pub data: Vec<u8>,
    pub stat: Stat,
}

/// A Vault root.
#[derive(Debug, Clone)]
pub struct Vault {
    root: PathBuf,
    dev: u64,
}

fn c_name(name: &str) -> io::Result<CString> {
    CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "name holds a NUL byte"))
}

fn open_at(dir: libc::c_int, name: &str, flags: libc::c_int) -> io::Result<OwnedFd> {
    let c = c_name(name)?;
    // SAFETY: `c` is a valid NUL-terminated string and `dir` an open directory descriptor (or
    // AT_FDCWD); the returned descriptor is owned by the `OwnedFd`.
    let fd = unsafe { libc::openat(dir, c.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: `fd` is a fresh descriptor nobody else owns.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn fstat(fd: &OwnedFd) -> io::Result<Stat> {
    // SAFETY: `stat` is plain old data and `fd` is open for the call.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Stat::from_libc(&st))
}

fn lstat_at(dir: &OwnedFd, name: &str) -> io::Result<Stat> {
    let c = c_name(name)?;
    // SAFETY: as in `fstat`; the name is NUL-terminated.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            c.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(Stat::from_libc(&st))
}

/// Spellings a file system that ignores case or Unicode form takes for `name`: the name with its
/// first cased character in the other case, and its decomposed and composed forms.
fn other_spellings(name: &str) -> Vec<String> {
    let mut found = Vec::new();
    let cased = name.char_indices().find_map(|(at, c)| {
        let other: String = if c.is_lowercase() {
            c.to_uppercase().collect()
        } else if c.is_uppercase() {
            c.to_lowercase().collect()
        } else {
            return None;
        };
        (other != c.to_string()).then_some((at, c, other))
    });
    if let Some((at, c, other)) = cased {
        found.push(format!(
            "{}{other}{}",
            &name[..at],
            &name[at + c.len_utf8()..]
        ));
    }
    // A caller may spell the name in either Unicode form; the disk may hold the other.
    for form in [name.nfd().collect::<String>(), name.nfc().collect()] {
        if form != name && !found.contains(&form) {
            found.push(form);
        }
    }
    found
}

/// Clears `errno`, so that a null from `readdir` tells an error from the end of the listing.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn clear_errno() {
    // SAFETY: the thread's own errno.
    unsafe { *libc::__errno_location() = 0 };
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
fn clear_errno() {
    // SAFETY: the thread's own errno.
    unsafe { *libc::__error() = 0 };
}

/// Whether this platform's `errno` can be cleared before a call: elsewhere a null from `readdir`
/// is read as the end of the listing.
const ERRNO_CLEARED: bool = cfg!(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd"
));

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd"
)))]
fn clear_errno() {}

/// Calls `visit` with each name `dir` lists (without `.` and `..`) until it returns `true`.
/// Reads a stream of its own, from the first entry, and leaves `dir` open.
pub(crate) fn each_entry(
    dir: &impl AsRawFd,
    mut visit: impl FnMut(&[u8]) -> bool,
) -> io::Result<()> {
    // A stream of its own: `closedir` closes the descriptor it reads.
    // SAFETY: `dir` is open; the duplicate is owned by the stream below or closed here.
    let fd = unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh directory descriptor.
    let stream = unsafe { libc::fdopendir(fd) };
    if stream.is_null() {
        let error = io::Error::last_os_error();
        // SAFETY: `fd` is still ours when `fdopendir` fails.
        unsafe { libc::close(fd) };
        return Err(error);
    }
    // The duplicate shares its position with `dir`: start at the first entry.
    // SAFETY: `stream` is open until `closedir` below; each entry is read before the next call.
    unsafe { libc::rewinddir(stream) };
    let mut outcome = Ok(());
    loop {
        clear_errno();
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            let error = io::Error::last_os_error();
            if ERRNO_CLEARED && error.raw_os_error().is_some_and(|code| code != 0) {
                outcome = Err(error);
            }
            break;
        }
        let listed = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if listed == b"." || listed == b".." {
            continue;
        }
        if visit(listed) {
            break;
        }
    }
    unsafe { libc::closedir(stream) };
    outcome
}

/// Whether `dir` lists an entry spelled exactly `name`.
fn lists(dir: &OwnedFd, name: &str) -> io::Result<bool> {
    let mut found = false;
    each_entry(dir, |listed| {
        found = listed == name.as_bytes();
        found
    })?;
    Ok(found)
}

/// Whether the entry a lookup of `name` in `dir` found (the one with `stat`) is spelled exactly
/// `name`. Only a directory that finds the same entry under another spelling is listed.
fn spelled_exactly(dir: &OwnedFd, name: &str, stat: &Stat) -> io::Result<bool> {
    let same_entry = |other: &String| {
        lstat_at(dir, other).is_ok_and(|found| found.dev == stat.dev && found.ino == stat.ino)
    };
    if !other_spellings(name).iter().any(same_entry) {
        return Ok(true);
    }
    lists(dir, name)
}

/// Whether the open directory `dir` can be searched (its entries examined).
fn searchable(dir: &OwnedFd) -> bool {
    // SAFETY: `dir` is open and "." is NUL-terminated; "." names `dir` itself, never a link.
    unsafe { libc::faccessat(dir.as_raw_fd(), c".".as_ptr(), libc::X_OK, libc::AT_EACCESS) == 0 }
}

/// Opens the directory `name` in `dir` without following a symlink.
fn open_dir_at(dir: &OwnedFd, name: &str) -> io::Result<OwnedFd> {
    open_at(
        dir.as_raw_fd(),
        name,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
    )
}

fn is_permission(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::EACCES) | Some(libc::EPERM))
}

impl Vault {
    /// Opens a Vault root: an existing directory whose path has no symlink.
    pub fn open(root: &Path) -> Result<Vault, VaultError> {
        let resolved = fs::canonicalize(root).map_err(|e| VaultError::Io {
            path: root.to_owned(),
            source: e,
        })?;
        let meta = fs::symlink_metadata(root).map_err(|e| VaultError::Io {
            path: root.to_owned(),
            source: e,
        })?;
        if resolved != root || !meta.is_dir() {
            return Err(VaultError::NotADirectory(root.to_owned()));
        }
        Ok(Vault {
            root: resolved,
            dev: meta.dev(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The root's `st_dev`.
    pub fn device(&self) -> u64 {
        self.dev
    }

    /// The absolute path of a Vault path.
    pub fn absolute(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }

    /// Walks the Vault.
    ///
    /// Every directory is opened relative to its parent's descriptor with `O_NOFOLLOW`, and every
    /// entry is examined relative to the descriptor of the directory that lists it, so a
    /// directory swapped for a symlink during the walk is never followed.
    pub fn walk(&self) -> Result<Survey, VaultError> {
        let mut survey = Survey::default();
        let io_error = |source| VaultError::Io {
            path: self.root.clone(),
            source,
        };
        let root = self.root.to_string_lossy().into_owned();
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
        let fd = open_at(libc::AT_FDCWD, &root, flags).map_err(io_error)?;
        if fstat(&fd).map_err(io_error)?.dev != self.dev {
            return Err(VaultError::NotADirectory(self.root.clone()));
        }
        if !searchable(&fd) {
            return Err(io_error(io::Error::from_raw_os_error(libc::EACCES)));
        }
        self.walk_dir(&fd, "", &mut survey)?;
        Ok(survey)
    }

    /// Walks the open directory `dir` at the Vault path `rel` (empty at the root).
    fn walk_dir(&self, dir: &OwnedFd, rel: &str, survey: &mut Survey) -> Result<(), VaultError> {
        let at_root = rel.is_empty();
        let io_error = |source| VaultError::Io {
            path: self.root.join(rel),
            source,
        };
        let mut names: Vec<Vec<u8>> = Vec::new();
        let listed = if at_root || searchable(dir) {
            each_entry(dir, |name| {
                names.push(name.to_vec());
                false
            })
        } else {
            Err(io::Error::from_raw_os_error(libc::EACCES))
        };
        match listed {
            Ok(()) => {}
            Err(e) if at_root => return Err(io_error(e)),
            Err(_) => {
                survey.skipped.insert(rel.to_owned(), Skipped::Unreadable);
                return Ok(());
            }
        }
        names.sort();
        // Results are kept apart so an unsearchable directory discards what it half-listed.
        let mut local = Survey::default();
        for name in names {
            let name = match String::from_utf8(name) {
                Ok(name) => name,
                Err(e) => {
                    // A name that is not UTF-8 cannot be a Vault path.
                    let shown = String::from_utf8_lossy(e.as_bytes()).into_owned();
                    local.skipped.insert(join(rel, &shown), Skipped::Special);
                    continue;
                }
            };
            let path = join(rel, &name);
            if name.starts_with('.') {
                if IGNORED_ANYWHERE.contains(&name.as_str())
                    || (at_root && IGNORED_AT_ROOT.contains(&name.as_str()))
                {
                    continue;
                }
                if name.starts_with(TEMP_PREFIX) {
                    local.temps.insert(path);
                    continue;
                }
                if at_root && name == ".trash" && self.is_empty_dir(dir, &name) {
                    continue;
                }
                local.hidden.insert(path);
                continue;
            }
            let stat = match lstat_at(dir, &name) {
                Ok(stat) => stat,
                Err(e) if is_permission(&e) && !at_root => {
                    survey.skipped.insert(rel.to_owned(), Skipped::Unreadable);
                    return Ok(());
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(VaultError::Io {
                        path: self.root.join(&path),
                        source: e,
                    });
                }
            };
            self.walk_entry(dir, &name, path, stat, &mut local)?;
        }
        survey.files.extend(local.files);
        if !at_root {
            survey.directories.insert(rel.to_owned());
        }
        survey.directories.extend(local.directories);
        survey.skipped.extend(local.skipped);
        survey.hidden.extend(local.hidden);
        survey.temps.extend(local.temps);
        Ok(())
    }

    /// Records the entry `name` of `dir`, which `lstat` found as `stat`, descending into it when
    /// it is a directory on the Vault's device.
    #[allow(clippy::unnecessary_cast)]
    fn walk_entry(
        &self,
        dir: &OwnedFd,
        name: &str,
        path: String,
        stat: Stat,
        local: &mut Survey,
    ) -> Result<(), VaultError> {
        let kind = stat.mode & libc::S_IFMT as u32;
        if kind == libc::S_IFLNK as u32 {
            local.skipped.insert(path, Skipped::Symlink);
        } else if stat.dev != self.dev {
            local.skipped.insert(path, Skipped::Mount);
        } else if kind == libc::S_IFDIR as u32 {
            let child = match open_dir_at(dir, name) {
                Ok(fd) => fd,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                // Swapped since the `lstat`: a symlink is still never followed (Linux reports
                // one as `ENOTDIR` under `O_DIRECTORY`, macOS as `ELOOP`).
                Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
                    let link = lstat_at(dir, name)
                        .is_ok_and(|now| now.mode & libc::S_IFMT as u32 == libc::S_IFLNK as u32);
                    let why = if link {
                        Skipped::Symlink
                    } else {
                        Skipped::Special
                    };
                    local.skipped.insert(path, why);
                    return Ok(());
                }
                Err(_) => {
                    local.skipped.insert(path, Skipped::Unreadable);
                    return Ok(());
                }
            };
            // The directory opened is checked again: it may have been swapped since the `lstat`.
            match fstat(&child) {
                Ok(now) if now.dev != self.dev => {
                    local.skipped.insert(path, Skipped::Mount);
                }
                Ok(_) => self.walk_dir(&child, &path, local)?,
                Err(_) => {
                    local.skipped.insert(path, Skipped::Unreadable);
                }
            }
        } else if stat.is_regular() {
            if stat.nlink > 1 {
                local.skipped.insert(path, Skipped::HardLink);
            } else if stat.size > MAX_FILE_BYTES {
                local.skipped.insert(path, Skipped::TooLarge);
            } else {
                local.files.insert(path, stat);
            }
        } else {
            local.skipped.insert(path, Skipped::Special);
        }
        Ok(())
    }

    /// Whether `name` in `dir` is an empty directory on the Vault's device, opened without
    /// following a symlink.
    fn is_empty_dir(&self, dir: &OwnedFd, name: &str) -> bool {
        let Ok(child) = open_dir_at(dir, name) else {
            return false;
        };
        if !fstat(&child).is_ok_and(|s| s.dev == self.dev) {
            return false;
        }
        let mut empty = true;
        each_entry(&child, |_| {
            empty = false;
            true
        })
        .is_ok()
            && empty
    }

    /// Opens the parent directory of a Vault path component by component, refusing symlinks
    /// and mount boundaries. `Ok(None)` when a directory on the way does not exist, also when
    /// `exact` is set and the directory is there under another spelling.
    fn parent_fd(&self, path: &str, exact: bool) -> Result<Option<(OwnedFd, String)>, ReadError> {
        let parts: Vec<&str> = path.split('/').collect();
        if parts
            .iter()
            .any(|p| p.is_empty() || *p == "." || *p == "..")
        {
            return Err(ReadError::Unreadable(format!(
                "{path} is not a canonical Vault path"
            )));
        }
        let root = self.root.to_string_lossy().into_owned();
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
        let mut current = open_at(libc::AT_FDCWD, &root, flags)
            .map_err(|e| ReadError::Unreadable(format!("the Vault root cannot be opened: {e}")))?;
        for (i, part) in parts[..parts.len() - 1].iter().enumerate() {
            let shown = parts[..=i].join("/");
            let next = match open_at(current.as_raw_fd(), part, flags) {
                Ok(fd) => fd,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
                    return Err(ReadError::Unreadable(Skipped::Symlink.detail(&shown)));
                }
                Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => {
                    return Err(ReadError::Unreadable(format!("{shown} is not a directory")));
                }
                Err(e) => {
                    return Err(ReadError::Unreadable(format!(
                        "{shown} cannot be opened: {e}"
                    )));
                }
            };
            let stat = fstat(&next).map_err(|e| ReadError::Unreadable(e.to_string()))?;
            if stat.dev != self.dev {
                return Err(ReadError::Unreadable(Skipped::Mount.detail(&shown)));
            }
            if exact && !self.exact(&current, part, &stat, &shown)? {
                return Ok(None);
            }
            current = next;
        }
        Ok(Some((current, parts[parts.len() - 1].to_owned())))
    }

    fn exact(
        &self,
        dir: &OwnedFd,
        name: &str,
        stat: &Stat,
        shown: &str,
    ) -> Result<bool, ReadError> {
        spelled_exactly(dir, name, stat)
            .map_err(|e| ReadError::Unreadable(format!("{shown} cannot be examined: {e}")))
    }

    fn eligible(&self, path: &str, stat: &Stat) -> Result<(), ReadError> {
        if !stat.is_regular() {
            return Err(ReadError::Unreadable(Skipped::Special.detail(path)));
        }
        if stat.dev != self.dev {
            return Err(ReadError::Unreadable(Skipped::Mount.detail(path)));
        }
        if stat.nlink != 1 {
            return Err(ReadError::Unreadable(Skipped::HardLink.detail(path)));
        }
        if stat.size > MAX_FILE_BYTES {
            return Err(ReadError::Unreadable(Skipped::TooLarge.detail(path)));
        }
        Ok(())
    }

    /// The entry's stat at a Vault path without reading it: `Ok(None)` when absent.
    pub fn stat(&self, path: &str) -> Result<Option<Stat>, ReadError> {
        let Some((parent, name)) = self.parent_fd(path, true)? else {
            return Ok(None);
        };
        match lstat_at(&parent, &name) {
            Ok(stat) if !self.exact(&parent, &name, &stat, path)? => Ok(None),
            Ok(stat) => Ok(Some(stat)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(ReadError::Unreadable(format!(
                "{path} cannot be examined: {e}"
            ))),
        }
    }

    /// Reads an eligible file's bytes. The path names the file by its exact spelling.
    pub fn read(&self, path: &str) -> Result<FileBytes, ReadError> {
        self.read_with(path, true)
    }

    /// [`Vault::read`] of a path a walk listed: the listing spelled it, so the spelling is not
    /// compared again.
    pub fn read_listed(&self, path: &str) -> Result<FileBytes, ReadError> {
        self.read_with(path, false)
    }

    fn read_with(&self, path: &str, exact: bool) -> Result<FileBytes, ReadError> {
        let Some((parent, name)) = self.parent_fd(path, exact)? else {
            return Err(ReadError::Absent);
        };
        let fd = match open_at(
            parent.as_raw_fd(),
            &name,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        ) {
            Ok(fd) => fd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(ReadError::Absent),
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
                return Err(ReadError::Unreadable(Skipped::Symlink.detail(path)));
            }
            Err(e) if is_permission(&e) => {
                return Err(ReadError::Unreadable(format!(
                    "{path} cannot be opened: permission denied"
                )));
            }
            Err(e) => {
                return Err(ReadError::Unreadable(format!(
                    "{path} cannot be opened: {e}"
                )));
            }
        };
        let before = fstat(&fd).map_err(|e| ReadError::Unreadable(e.to_string()))?;
        if exact && !self.exact(&parent, &name, &before, path)? {
            return Err(ReadError::Absent);
        }
        self.eligible(path, &before)?;
        let mut file = File::from(fd);
        let mut data = Vec::with_capacity(before.size as usize);
        (&mut file)
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut data)
            .map_err(|e| ReadError::Unreadable(format!("{path} cannot be read: {e}")))?;
        let after =
            fstat(&OwnedFd::from(file)).map_err(|e| ReadError::Unreadable(e.to_string()))?;
        if data.len() as u64 > MAX_FILE_BYTES {
            return Err(ReadError::Unreadable(Skipped::TooLarge.detail(path)));
        }
        if before.signature() != after.signature() || data.len() as u64 != before.size {
            return Err(ReadError::Changed(format!(
                "{path} changed while it was read"
            )));
        }
        match lstat_at(&parent, &name) {
            Ok(now) if now.signature() == before.signature() => {}
            _ => {
                return Err(ReadError::Changed(format!(
                    "{path} was replaced while it was read"
                )));
            }
        }
        Ok(FileBytes { data, stat: before })
    }

    /// [`Vault::read_listed`], retried a few times while the file keeps changing.
    pub fn read_settled(&self, path: &str) -> Result<FileBytes, ReadError> {
        let mut last = ReadError::Absent;
        for _ in 0..3 {
            match self.read_listed(path) {
                Err(ReadError::Changed(d)) => last = ReadError::Changed(d),
                other => return other,
            }
        }
        Err(last)
    }
}

fn join(rel: &str, name: &str) -> String {
    if rel.is_empty() {
        name.to_owned()
    } else {
        format!("{rel}/{name}")
    }
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    let mut current = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        current[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            current[j + 1] = (previous[j] + cost)
                .min(previous[j + 1] + 1)
                .min(current[j] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[b.len()]
}

fn stem(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.strip_suffix(".md").unwrap_or(name).to_lowercase()
}

/// Up to `limit` candidate paths nearest to a missing one: ranked by stem distance, then by
/// whole-path distance (both case-insensitive), then by path. Deterministic; never one silently
/// chosen.
pub fn nearest_paths<'a>(
    missing: &str,
    candidates: impl IntoIterator<Item = &'a str>,
    limit: usize,
) -> Vec<String> {
    let wanted_stem = stem(missing);
    let wanted = missing.to_lowercase();
    let mut ranked: Vec<(usize, usize, &str)> = candidates
        .into_iter()
        .filter(|c| *c != missing)
        .map(|c| {
            (
                levenshtein(&wanted_stem, &stem(c)),
                levenshtein(&wanted, &c.to_lowercase()),
                c,
            )
        })
        .collect();
    ranked.sort();
    ranked.dedup_by(|a, b| a.2 == b.2);
    ranked
        .into_iter()
        .take(limit)
        .map(|(_, _, c)| c.to_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn other_spellings_swap_one_case_and_decompose() {
        assert_eq!(other_spellings("Topic.md"), ["topic.md"]);
        assert_eq!(other_spellings("2026-01-02-x.md"), ["2026-01-02-X.md"]);
        assert_eq!(
            other_spellings("caf\u{e9}.md"),
            ["Caf\u{e9}.md", "cafe\u{301}.md"]
        );
        // Hangul has no case; its decomposed form is another spelling.
        assert_eq!(other_spellings("\u{ac00}"), ["\u{1100}\u{1161}".to_owned()]);
        assert!(other_spellings("2026-01-02").is_empty());
        // A decomposed name also checks its composed spelling.
        assert_eq!(
            other_spellings("cafe\u{301}.md"),
            ["Cafe\u{301}.md", "caf\u{e9}.md"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_walk_never_follows_a_directory_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.md"), "x").unwrap();
        fs::create_dir(root.join("Notes")).unwrap();
        fs::write(root.join("Notes/a.md"), "a").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("Linked")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join(".trash")).unwrap();
        let survey = Vault::open(&root).unwrap().walk().unwrap();
        assert_eq!(survey.files.keys().collect::<Vec<_>>(), ["Notes/a.md"]);
        assert_eq!(survey.skipped.get("Linked"), Some(&Skipped::Symlink));
        // A symlinked `.trash` is not an empty directory.
        assert!(survey.hidden.contains(".trash"));
    }

    #[test]
    fn the_walk_ignores_only_an_empty_trash() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir(root.join(".trash")).unwrap();
        let vault = Vault::open(&root).unwrap();
        assert!(vault.walk().unwrap().hidden.is_empty());
        fs::write(root.join(".trash/old.md"), "x").unwrap();
        assert!(vault.walk().unwrap().hidden.contains(".trash"));
    }

    #[test]
    fn a_swapped_directory_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.md"), "x").unwrap();
        fs::create_dir(root.join("Notes")).unwrap();
        let vault = Vault::open(&root).unwrap();
        let fd = open_at(
            libc::AT_FDCWD,
            &root.to_string_lossy(),
            libc::O_RDONLY | libc::O_DIRECTORY,
        )
        .unwrap();
        // `lstat` saw a directory; by the time it is opened it is a symlink.
        let stat = lstat_at(&fd, "Notes").unwrap();
        fs::remove_dir(root.join("Notes")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("Notes")).unwrap();
        let mut survey = Survey::default();
        vault
            .walk_entry(&fd, "Notes", "Notes".into(), stat, &mut survey)
            .unwrap();
        assert!(survey.files.is_empty());
        assert_eq!(survey.skipped.get("Notes"), Some(&Skipped::Symlink));
    }

    #[test]
    fn a_directory_lists_a_name_only_as_spelled() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("Topic.md"), "x").unwrap();
        let root = dir.path().to_string_lossy().into_owned();
        let fd = open_at(libc::AT_FDCWD, &root, libc::O_RDONLY | libc::O_DIRECTORY).unwrap();
        assert!(lists(&fd, "Topic.md").unwrap());
        assert!(!lists(&fd, "topic.md").unwrap());
        assert!(!lists(&fd, "Topic").unwrap());
        // The listing starts over each time.
        assert!(lists(&fd, "Topic.md").unwrap());
        let stat = lstat_at(&fd, "Topic.md").unwrap();
        assert!(spelled_exactly(&fd, "Topic.md", &stat).unwrap());
    }

    #[test]
    fn distances() {
        assert_eq!(levenshtein("kitten", "sitting"), 3);
        assert_eq!(levenshtein("", "abc"), 3);
        assert_eq!(levenshtein("caf\u{e9}", "cafe"), 1);
    }

    #[test]
    fn nearest_is_deterministic() {
        let candidates = [
            "Notes/sqlite-floor.md",
            "Notes/sqlite-flor.md",
            "Notes/other.md",
            "Projects/acme/sqlite-floor.md",
            "Notes/zzz.md",
        ];
        let found = nearest_paths("Notes/sqlite-flooor.md", candidates, 3);
        assert_eq!(
            found,
            [
                "Notes/sqlite-floor.md",
                "Projects/acme/sqlite-floor.md",
                "Notes/sqlite-flor.md"
            ]
        );
        assert!(nearest_paths("Notes/a.md", ["Notes/a.md"], 3).is_empty());
    }

    #[test]
    fn signatures_name_five_fields() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a");
        fs::write(&file, b"x").unwrap();
        let stat = Stat::from_metadata(&fs::metadata(&file).unwrap());
        assert_eq!(stat.signature().split(':').count(), 5);
        assert!(stat.is_regular());
    }
}
