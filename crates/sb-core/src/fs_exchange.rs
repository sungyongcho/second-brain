//! Filesystem atomic-exchange publication primitives.
//!
//! Core publishes a file by staging the new bytes in a sibling temporary file and swapping it with
//! the target in one atomic step, then inspecting the displaced bytes. If they are not the bytes
//! Core expected, a person saved the file concurrently (for example from Obsidian) and Core puts
//! that save back instead of destroying it ([`crate::turn::publish`]). This module holds the
//! renames and the anchored directories that publication is built from.
//!
//! - Linux: `renameat2(RENAME_EXCHANGE)` and `renameat2(RENAME_NOREPLACE)` (raw syscall, so the
//!   binary does not depend on the glibc wrapper).
//! - macOS: `renamex_np(RENAME_SWAP)` and `renamex_np(RENAME_EXCL)`.
//! - Elsewhere: every primitive returns [`io::ErrorKind::Unsupported`]; callers fail closed.
//!
//! Verified behavior and tiers are documented in `docs/filesystem-support.md`.

use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Prefix of Core's sibling temporary files; Vault walks ignore it.
pub const TEMP_PREFIX: &str = ".sb-turn-";

fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL byte"))
}

#[cfg(target_os = "linux")]
mod sys {
    use std::ffi::CStr;
    use std::io;

    pub const RENAME_NOREPLACE: libc::c_uint = 1;
    pub const RENAME_EXCHANGE: libc::c_uint = 2;

    pub fn renameat2(from: &CStr, to: &CStr, flags: libc::c_uint) -> io::Result<()> {
        // SAFETY: both pointers are valid NUL-terminated strings for the duration of the call,
        // and AT_FDCWD resolves relative paths against the working directory.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                flags,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub fn exchange(from: &CStr, to: &CStr) -> io::Result<()> {
        renameat2(from, to, RENAME_EXCHANGE)
    }

    pub fn noreplace(from: &CStr, to: &CStr) -> io::Result<()> {
        renameat2(from, to, RENAME_NOREPLACE)
    }

    /// `renameat2` between two open directory descriptors.
    pub fn renameat2_at(
        from_dir: libc::c_int,
        from: &CStr,
        to_dir: libc::c_int,
        to: &CStr,
        flags: libc::c_uint,
    ) -> io::Result<()> {
        // SAFETY: both names are valid NUL-terminated strings and both descriptors are open
        // directories for the duration of the call.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                from_dir,
                from.as_ptr(),
                to_dir,
                to.as_ptr(),
                flags,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub fn exchange_at(fd: libc::c_int, a: &CStr, b: &CStr) -> io::Result<()> {
        renameat2_at(fd, a, fd, b, RENAME_EXCHANGE)
    }

    pub fn noreplace_at(
        from_dir: libc::c_int,
        from: &CStr,
        to_dir: libc::c_int,
        to: &CStr,
    ) -> io::Result<()> {
        renameat2_at(from_dir, from, to_dir, to, RENAME_NOREPLACE)
    }
}

#[cfg(target_os = "macos")]
mod sys {
    use std::ffi::CStr;
    use std::io;

    pub const RENAME_SWAP: libc::c_uint = 0x0000_0002;
    pub const RENAME_EXCL: libc::c_uint = 0x0000_0004;

    unsafe extern "C" {
        fn renamex_np(
            from: *const libc::c_char,
            to: *const libc::c_char,
            flags: libc::c_uint,
        ) -> libc::c_int;
        fn renameatx_np(
            from_dir: libc::c_int,
            from: *const libc::c_char,
            to_dir: libc::c_int,
            to: *const libc::c_char,
            flags: libc::c_uint,
        ) -> libc::c_int;
    }

    fn call_at(
        from_dir: libc::c_int,
        from: &CStr,
        to_dir: libc::c_int,
        to: &CStr,
        flags: libc::c_uint,
    ) -> io::Result<()> {
        // SAFETY: both names are NUL-terminated and both descriptors are open directories.
        let rc = unsafe { renameatx_np(from_dir, from.as_ptr(), to_dir, to.as_ptr(), flags) };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub fn exchange_at(fd: libc::c_int, a: &CStr, b: &CStr) -> io::Result<()> {
        call_at(fd, a, fd, b, RENAME_SWAP)
    }

    pub fn noreplace_at(
        from_dir: libc::c_int,
        from: &CStr,
        to_dir: libc::c_int,
        to: &CStr,
    ) -> io::Result<()> {
        call_at(from_dir, from, to_dir, to, RENAME_EXCL)
    }

    fn call(from: &CStr, to: &CStr, flags: libc::c_uint) -> io::Result<()> {
        // SAFETY: both pointers are valid NUL-terminated strings for the duration of the call.
        let rc = unsafe { renamex_np(from.as_ptr(), to.as_ptr(), flags) };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub fn exchange(from: &CStr, to: &CStr) -> io::Result<()> {
        call(from, to, RENAME_SWAP)
    }

    pub fn noreplace(from: &CStr, to: &CStr) -> io::Result<()> {
        call(from, to, RENAME_EXCL)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod sys {
    use std::ffi::CStr;
    use std::io;

    fn unsupported() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "atomic exchange is not available on this platform",
        )
    }

    pub fn exchange(_: &CStr, _: &CStr) -> io::Result<()> {
        Err(unsupported())
    }

    pub fn noreplace(_: &CStr, _: &CStr) -> io::Result<()> {
        Err(unsupported())
    }

    pub fn exchange_at(_: libc::c_int, _: &CStr, _: &CStr) -> io::Result<()> {
        Err(unsupported())
    }

    pub fn noreplace_at(_: libc::c_int, _: &CStr, _: libc::c_int, _: &CStr) -> io::Result<()> {
        Err(unsupported())
    }
}

/// Atomically swaps the directory entries `a` and `b`; both must exist on one filesystem.
pub fn rename_exchange(a: &Path, b: &Path) -> io::Result<()> {
    sys::exchange(&c_path(a)?, &c_path(b)?)
}

/// Atomically renames `from` to `to`, failing with `AlreadyExists` instead of replacing `to`.
pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    sys::noreplace(&c_path(from)?, &c_path(to)?)
}

/// Flushes a directory's entries (after a create, rename or unlink inside it).
pub fn fsync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Whether `err` is a cross-filesystem rename (`EXDEV`).
pub fn is_cross_device(err: &io::Error) -> bool {
    err.raw_os_error() == Some(libc::EXDEV)
}

/// Whether `err` means the filesystem (or kernel) does not implement the requested rename flag.
pub fn is_unsupported(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EINVAL) | Some(libc::ENOSYS) | Some(libc::ENOTSUP)
    ) || err.kind() == io::ErrorKind::Unsupported
}

/// Result of probing a directory for atomic-exchange support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Support {
    /// Exchange and no-replace renames both work and swap contents as expected.
    Exchange,
    /// The filesystem refuses the rename flags; Core must fail closed (`unsupported_filesystem`).
    Unsupported,
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A fresh sibling temporary path inside `dir`.
pub fn sibling_temp(dir: &Path, tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("{TEMP_PREFIX}{}-{n}.{tag}", std::process::id()))
}

fn write_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Probes `dir` by exchanging two scratch files and checking a no-replace rename refuses.
pub fn probe(dir: &Path) -> io::Result<Support> {
    let a = sibling_temp(dir, "probe-a");
    let b = sibling_temp(dir, "probe-b");
    let outcome = (|| {
        write_synced(&a, b"a")?;
        write_synced(&b, b"b")?;
        match rename_exchange(&a, &b) {
            Ok(()) => {}
            Err(e) if is_unsupported(&e) => return Ok(Support::Unsupported),
            Err(e) => return Err(e),
        }
        if fs::read(&a)? != b"b" || fs::read(&b)? != b"a" {
            return Ok(Support::Unsupported);
        }
        match rename_noreplace(&a, &b) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(Support::Exchange),
            Err(e) if is_unsupported(&e) => Ok(Support::Unsupported),
            Err(e) => Err(e),
            Ok(()) => Ok(Support::Unsupported),
        }
    })();
    let _ = fs::remove_file(&a);
    let _ = fs::remove_file(&b);
    outcome
}

/// What an entry of an anchored directory holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Held {
    Absent,
    Bytes(Vec<u8>),
    /// A regular file larger than [`crate::vault::MAX_FILE_BYTES`]: never buffered, so it can
    /// match no bytes Core wrote, and it is moved or copied as a whole when it is kept.
    Large,
    /// A symlink, directory or other non-regular entry (never followed).
    Entry,
}

/// Whether `err` is Core refusing a symlink, a non-directory or a mount boundary on the way to
/// a Vault path.
pub fn is_escape(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied && err.to_string().starts_with("refused: ")
}

fn escape(detail: String) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("refused: {detail}"),
    )
}

fn c_name(name: &str) -> io::Result<CString> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name:?} is not a single path component"),
        ));
    }
    CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "name holds a NUL byte"))
}

fn raw_open(
    dir: libc::c_int,
    name: &CString,
    flags: libc::c_int,
    mode: libc::mode_t,
) -> io::Result<File> {
    use std::os::fd::FromRawFd;
    // SAFETY: `name` is NUL-terminated and `dir` is an open directory (or AT_FDCWD); the
    // returned descriptor is owned by the `File`.
    let fd = unsafe {
        libc::openat(
            dir,
            name.as_ptr(),
            flags | libc::O_CLOEXEC,
            mode as libc::c_uint,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: `fd` is a fresh descriptor nobody else owns.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

/// A directory inside the Vault, reached from the Vault root one component at a time with
/// `O_NOFOLLOW` and an `st_dev` check at every step. Every operation on its entries goes through
/// the descriptor (`openat`, `renameat2`, `unlinkat`), so a symlink swapped into a parent after
/// the check can never redirect a create, read, exchange or unlink outside the Vault.
#[derive(Debug)]
pub struct AnchoredDir {
    file: File,
    dev: u64,
    /// The Vault-relative path of the directory, for messages.
    pub shown: String,
}

impl AnchoredDir {
    /// Opens `dir` (a `/`-separated Vault-relative directory, `""` for the root) under `root`,
    /// whose `st_dev` must be `dev`. `create` makes missing directories (syncing each parent);
    /// otherwise `Ok(None)` when one is missing. A symlinked, non-directory or other-device
    /// component is refused ([`is_escape`]).
    pub fn open(root: &Path, dev: u64, dir: &str, create: bool) -> io::Result<Option<AnchoredDir>> {
        use std::os::unix::fs::MetadataExt;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
        let root_c = c_path(root)?;
        let file = match raw_open(libc::AT_FDCWD, &root_c, flags, 0) {
            Ok(f) => f,
            Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR)) => {
                return Err(escape(format!(
                    "the Vault root {} is not a directory",
                    root.display()
                )));
            }
            Err(e) => return Err(e),
        };
        if file.metadata()?.dev() != dev {
            return Err(escape(format!(
                "the Vault root {} moved to another device",
                root.display()
            )));
        }
        let mut current = AnchoredDir {
            file,
            dev,
            shown: String::new(),
        };
        for part in dir.split('/').filter(|p| !p.is_empty()) {
            match current.child(part, create)? {
                Some(next) => current = next,
                None => return Ok(None),
            }
        }
        Ok(Some(current))
    }

    pub(crate) fn child(&self, part: &str, create: bool) -> io::Result<Option<AnchoredDir>> {
        use std::os::unix::fs::MetadataExt;
        let name = c_name(part)?;
        let shown = if self.shown.is_empty() {
            part.to_owned()
        } else {
            format!("{}/{part}", self.shown)
        };
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
        let fd = self.fd();
        let file = match raw_open(fd, &name, flags, 0) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound && create => {
                // SAFETY: `name` is NUL-terminated and `fd` an open directory.
                if unsafe { libc::mkdirat(fd, name.as_ptr(), 0o755) } != 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::AlreadyExists {
                        return Err(err);
                    }
                }
                self.sync()?;
                return self.child(part, false);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            // A name the file system cannot hold names nothing there.
            Err(e) if e.raw_os_error() == Some(libc::ENAMETOOLONG) && !create => return Ok(None),
            Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR)) => {
                return Err(escape(format!("{shown} is a symlink or not a directory")));
            }
            Err(e) => return Err(e),
        };
        if file.metadata()?.dev() != self.dev {
            return Err(escape(format!("{shown} is on another filesystem")));
        }
        Ok(Some(AnchoredDir {
            file,
            dev: self.dev,
            shown,
        }))
    }

    fn fd(&self) -> libc::c_int {
        use std::os::fd::AsRawFd;
        self.file.as_raw_fd()
    }

    fn shown_entry(&self, name: &str) -> String {
        if self.shown.is_empty() {
            name.to_owned()
        } else {
            format!("{}/{name}", self.shown)
        }
    }

    /// Flushes the directory's entries.
    pub fn sync(&self) -> io::Result<()> {
        self.file.sync_all()
    }

    /// The `lstat` of an entry, `None` when absent (never follows a symlink).
    pub fn lstat(&self, name: &str) -> io::Result<Option<libc::stat>> {
        let c = c_name(name)?;
        // SAFETY: `stat` is plain old data; the name is NUL-terminated; the fd is open.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatat(self.fd(), c.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0
        {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::NotFound {
                Ok(None)
            } else {
                Err(e)
            };
        }
        Ok(Some(st))
    }

    /// Opens a regular file on the Vault's device for reading, never following a symlink:
    /// `Err(held)` when the entry is absent or not a regular file.
    fn open_regular(&self, name: &str) -> io::Result<Result<(File, u64), Held>> {
        use std::os::unix::fs::MetadataExt;
        let c = c_name(name)?;
        let file = match raw_open(
            self.fd(),
            &c,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
        ) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Err(Held::Absent)),
            Err(e) if e.raw_os_error() == Some(libc::ENAMETOOLONG) => {
                return Ok(Err(Held::Absent));
            }
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Ok(Err(Held::Entry)),
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) => return Ok(Err(Held::Entry)),
            Err(e) => return Err(e),
        };
        let meta = file.metadata()?;
        if !meta.file_type().is_file() {
            return Ok(Err(Held::Entry));
        }
        if meta.dev() != self.dev {
            return Err(escape(format!(
                "{} is on another filesystem",
                self.shown_entry(name)
            )));
        }
        Ok(Ok((file, meta.len())))
    }

    /// What an entry holds: the bytes of a regular file on the Vault's device, never following a
    /// symlink. A file over [`crate::vault::MAX_FILE_BYTES`] is [`Held::Large`], also when it
    /// grows past the bound while it is read: no more than the bound and one byte is buffered.
    pub fn read(&self, name: &str) -> io::Result<Held> {
        use std::io::Read;
        let limit = crate::vault::MAX_FILE_BYTES;
        let (file, len) = match self.open_regular(name)? {
            Ok(found) => found,
            Err(held) => return Ok(held),
        };
        if len > limit {
            return Ok(Held::Large);
        }
        let mut data = Vec::with_capacity(len as usize);
        file.take(limit + 1).read_to_end(&mut data)?;
        if data.len() as u64 > limit {
            return Ok(Held::Large);
        }
        Ok(Held::Bytes(data))
    }

    /// Sets the mode of the regular file `name` through its own descriptor; a symlink or other
    /// entry is left alone.
    pub fn restrict(&self, name: &str, mode: u32) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        if let Ok((file, _)) = self.open_regular(name)? {
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    }

    /// Copies the regular file `name` to `to` in `dest` (never replacing anything), streamed and
    /// synced, whatever its size. `Ok(false)` when `name` is absent or not a regular file.
    pub fn copy_new(
        &self,
        name: &str,
        dest: &AnchoredDir,
        to: &str,
        mode: u32,
    ) -> io::Result<bool> {
        let mut source = match self.open_regular(name)? {
            Ok((file, _)) => file,
            Err(_) => return Ok(false),
        };
        let c = c_name(to)?;
        let mut out = raw_open(
            dest.fd(),
            &c,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
            mode as libc::mode_t,
        )?;
        if let Err(e) = io::copy(&mut source, &mut out).and_then(|_| out.sync_all()) {
            drop(out);
            let _ = dest.unlink(to);
            return Err(e);
        }
        Ok(true)
    }

    /// Creates `name` (never replacing anything) with `data`, synced. A file that was not
    /// written whole is removed again.
    pub fn write_new(&self, name: &str, data: &[u8], mode: u32) -> io::Result<()> {
        let c = c_name(name)?;
        let mut file = raw_open(
            self.fd(),
            &c,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
            mode as libc::mode_t,
        )?;
        if let Err(e) = file.write_all(data).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = self.unlink(name);
            return Err(e);
        }
        Ok(())
    }

    /// The permission bits of the regular file `name`, `None` when it is absent or no regular
    /// file.
    pub fn permissions(&self, name: &str) -> io::Result<Option<u32>> {
        use std::os::unix::fs::PermissionsExt;
        Ok(match self.open_regular(name)? {
            Ok((file, _)) => Some(file.metadata()?.permissions().mode() & 0o777),
            Err(_) => None,
        })
    }

    /// Whether this process may create, rename and remove entries of the directory.
    pub fn writable(&self) -> bool {
        // SAFETY: the descriptor is open and "." is NUL-terminated; "." names the directory
        // itself, never a link.
        unsafe {
            libc::faccessat(
                self.fd(),
                c".".as_ptr(),
                libc::W_OK | libc::X_OK,
                libc::AT_EACCESS,
            ) == 0
        }
    }

    /// The most bytes a name in the directory may have.
    pub fn name_max(&self) -> usize {
        // SAFETY: the descriptor is open for the call.
        let limit = unsafe { libc::fpathconf(self.fd(), libc::_PC_NAME_MAX) };
        usize::try_from(limit).unwrap_or(255)
    }

    /// Atomically swaps two entries of this directory.
    pub fn exchange(&self, a: &str, b: &str) -> io::Result<()> {
        sys::exchange_at(self.fd(), &c_name(a)?, &c_name(b)?)
    }

    /// Renames `from` here to `to` in `dest`, refusing (`AlreadyExists`) to replace anything.
    pub fn rename_noreplace(&self, from: &str, dest: &AnchoredDir, to: &str) -> io::Result<()> {
        sys::noreplace_at(self.fd(), &c_name(from)?, dest.fd(), &c_name(to)?)
    }

    /// Plain `renameat` (the documented non-exchange fallback only).
    pub fn rename_replace(&self, from: &str, to: &str) -> io::Result<()> {
        let (a, b) = (c_name(from)?, c_name(to)?);
        // SAFETY: both names are NUL-terminated; the fd is open.
        if unsafe { libc::renameat(self.fd(), a.as_ptr(), self.fd(), b.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Unlinks a file entry.
    pub fn unlink(&self, name: &str) -> io::Result<()> {
        let c = c_name(name)?;
        // SAFETY: the name is NUL-terminated; the fd is open.
        if unsafe { libc::unlinkat(self.fd(), c.as_ptr(), 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Removes an empty subdirectory.
    pub fn rmdir(&self, name: &str) -> io::Result<()> {
        let c = c_name(name)?;
        // SAFETY: the name is NUL-terminated; the fd is open.
        if unsafe { libc::unlinkat(self.fd(), c.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// A fresh sibling temporary name for this directory.
    pub fn temp_name(tag: &str) -> String {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        format!("{TEMP_PREFIX}{}-{n}.{tag}", std::process::id())
    }
}

/// Opens a trusted directory outside the Vault (the held directory under the Git common
/// directory) as an anchor for cross-directory renames, creating it when missing.
pub fn open_plain_dir(path: &Path) -> io::Result<AnchoredDir> {
    use std::os::unix::fs::MetadataExt;
    fs::create_dir_all(path)?;
    let c = c_path(path)?;
    let file = raw_open(libc::AT_FDCWD, &c, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
    let dev = file.metadata()?.dev();
    Ok(AnchoredDir {
        file,
        dev,
        shown: path.display().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_oversized_file_is_large_and_still_copied_whole() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let vault = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(vault.path()).unwrap();
        let dev = fs::metadata(&root).unwrap().dev();
        let big = vec![b'x'; crate::vault::MAX_FILE_BYTES as usize + 1];
        fs::write(root.join("big.md"), &big).unwrap();
        fs::write(root.join("small.md"), b"small").unwrap();
        let dir = AnchoredDir::open(&root, dev, "", false).unwrap().unwrap();
        assert_eq!(dir.read("big.md").unwrap(), Held::Large);
        assert_eq!(
            dir.read("small.md").unwrap(),
            Held::Bytes(b"small".to_vec())
        );
        assert_eq!(dir.read("missing.md").unwrap(), Held::Absent);

        let held = tempfile::tempdir().unwrap();
        let held = open_plain_dir(held.path()).unwrap();
        assert!(dir.copy_new("big.md", &held, "kept", 0o600).unwrap());
        assert!(!dir.copy_new("missing.md", &held, "none", 0o600).unwrap());
        let kept = Path::new(&held.shown).join("kept");
        assert_eq!(fs::read(&kept).unwrap(), big);
        assert_eq!(
            fs::metadata(&kept).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
