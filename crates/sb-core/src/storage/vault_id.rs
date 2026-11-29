//! The Vault identity: a random UUIDv4 kept at `<git-common-dir>/second-brain-vault-id`.
//!
//! The file is created once, atomically and exclusively: the id is written and synced to a fresh
//! sibling opened with `O_CREAT | O_EXCL`, which is then hard-linked to the final name. A link
//! never replaces an existing name, so concurrent initializations agree on the first id written,
//! and a reader never sees a partial file.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::StorageError;

/// The file name under the Git common directory.
pub const FILE_NAME: &str = "second-brain-vault-id";

fn io(path: &Path, source: std::io::Error) -> StorageError {
    StorageError::Io {
        path: path.to_owned(),
        source,
    }
}

/// The Git common directory of the repository at `vault` (`git rev-parse --git-common-dir`,
/// which names the main repository's directory from a linked worktree too).
pub fn git_common_dir(vault: &Path) -> Result<PathBuf, StorageError> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(vault)
        .args(["rev-parse", "--git-common-dir"])
        .env("GIT_TERMINAL_PROMPT", "0");
    for name in crate::git::LOCATING_VARIABLES {
        cmd.env_remove(name);
    }
    let output = cmd
        .output()
        .map_err(|e| StorageError::Git(format!("git cannot run: {e}")))?;
    if !output.status.success() {
        return Err(StorageError::Git(format!(
            "{} is not a Git repository: {}",
            vault.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|_| StorageError::Git("the Git common directory is not UTF-8".to_owned()))?;
    let dir = PathBuf::from(text.trim_end_matches(['\n', '\r']));
    Ok(if dir.is_absolute() {
        dir
    } else {
        vault.join(dir)
    })
}

/// Whether a text is a lower-case hyphenated UUID.
pub fn is_uuid(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_digit() || (b'a'..=b'f').contains(c),
        })
}

/// A random UUIDv4 from the system's random source.
pub fn new_uuid() -> Result<String, StorageError> {
    let path = Path::new("/dev/urandom");
    let mut bytes = [0u8; 16];
    fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| io(path, e))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

fn read_id(path: &Path) -> Result<String, StorageError> {
    let text = fs::read_to_string(path).map_err(|e| io(path, e))?;
    let id = text.trim_end_matches('\n');
    if !is_uuid(id) {
        return Err(StorageError::VaultIdInvalid(path.to_owned()));
    }
    Ok(id.to_owned())
}

/// The id stored in `common_dir`, creating it when there is none.
pub fn read_or_create(common_dir: &Path) -> Result<String, StorageError> {
    let path = common_dir.join(FILE_NAME);
    if path.exists() {
        return read_id(&path);
    }
    let id = new_uuid()?;
    let temp = common_dir.join(format!(".{FILE_NAME}.{}.{}", std::process::id(), &id[..8]));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
            .map_err(|e| io(&temp, e))?;
        file.write_all(format!("{id}\n").as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|e| io(&temp, e))?;
        match fs::hard_link(&temp, &path) {
            Ok(()) => {
                if let Ok(dir) = fs::File::open(common_dir) {
                    let _ = dir.sync_all();
                }
                Ok(id.clone())
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => read_id(&path),
            Err(e) => Err(io(&path, e)),
        }
    })();
    let _ = fs::remove_file(&temp);
    result
}

/// The Vault's id, creating it on first use.
pub fn vault_id(vault: &Path) -> Result<String, StorageError> {
    read_or_create(&git_common_dir(vault)?)
}

/// The Vault's id when one was created; `None` before initialization.
pub fn existing_vault_id(vault: &Path) -> Result<Option<String>, StorageError> {
    let path = git_common_dir(vault)?.join(FILE_NAME);
    if path.exists() {
        read_id(&path).map(Some)
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuids_are_v4() {
        let id = new_uuid().unwrap();
        assert!(is_uuid(&id), "{id}");
        assert_eq!(&id[14..15], "4");
        assert!("89ab".contains(&id[19..20]));
        assert_ne!(id, new_uuid().unwrap());
        assert!(!is_uuid("not-a-uuid"));
    }

    #[test]
    fn created_once_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let first = read_or_create(dir.path()).unwrap();
        assert_eq!(read_or_create(dir.path()).unwrap(), first);
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, [FILE_NAME], "no temporary file is left");
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(dir.path().join(FILE_NAME))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn concurrent_creation_agrees() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_owned();
        let ids: Vec<String> = (0..8)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || read_or_create(&path).unwrap())
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect();
        assert!(ids.iter().all(|id| *id == ids[0]));
    }

    #[test]
    fn a_damaged_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(FILE_NAME), "garbage\n").unwrap();
        assert!(matches!(
            read_or_create(dir.path()),
            Err(StorageError::VaultIdInvalid(_))
        ));
    }
}
