//! Atomic exchange on every local filesystem root available to the test process: the Cargo target
//! directory (the workspace filesystem), the system temp directory and `/dev/shm` when present.
//! Results are printed as a report (`--nocapture`).

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use sb_core::fs_exchange::{
    self as fx, Published, Support, TEMP_PREFIX, fsync_dir, is_cross_device, probe, publish_create,
    publish_delete, publish_delete_with, publish_move, publish_replace, publish_replace_with,
    rename_exchange, rename_noreplace, same_filesystem,
};
use tempfile::TempDir;

struct Root {
    label: &'static str,
    dir: TempDir,
}

fn fs_type(path: &Path) -> String {
    #[cfg(target_os = "linux")]
    {
        // Longest mount point prefix of the path in /proc/self/mounts.
        let mounts = fs::read_to_string("/proc/self/mounts").unwrap_or_default();
        let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let mut best = (0usize, String::from("unknown"));
        for line in mounts.lines() {
            let mut parts = line.split_whitespace();
            let (_, Some(target), Some(kind)) = (parts.next(), parts.next(), parts.next()) else {
                continue;
            };
            let target = target.replace("\\040", " ");
            if canon.starts_with(&target) && target.len() >= best.0 {
                best = (target.len(), kind.to_owned());
            }
        }
        best.1
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        String::from("unknown")
    }
}

fn roots() -> Vec<Root> {
    let mut found = vec![
        Root {
            label: "workspace",
            dir: tempfile::Builder::new()
                .prefix("fx-")
                .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
                .unwrap(),
        },
        Root {
            label: "temp",
            dir: tempfile::Builder::new().prefix("fx-").tempdir().unwrap(),
        },
    ];
    let shm = Path::new("/dev/shm");
    if shm.is_dir()
        && let Ok(dir) = tempfile::Builder::new().prefix("fx-").tempdir_in(shm)
    {
        found.push(Root { label: "shm", dir });
    }
    found
}

fn leftovers(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(TEMP_PREFIX)
        })
        .collect()
}

fn write(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
}

#[test]
fn report_all_roots() {
    let roots = roots();
    let mut report = Vec::new();
    for root in &roots {
        let dir = root.dir.path();
        let support = probe(dir).unwrap();
        assert_eq!(
            support,
            Support::Exchange,
            "{} must support exchange",
            root.label
        );
        report.push(format!(
            "{:<10} fs={:<8} probe={:?} create=ok replace=ok race=preserved open_fd=old_inode delete=ok move=ok dir_fsync=ok",
            root.label,
            fs_type(dir),
            support
        ));
    }
    for (i, a) in roots.iter().enumerate() {
        for b in &roots[i + 1..] {
            let same = same_filesystem(a.dir.path(), b.dir.path()).unwrap();
            report.push(format!(
                "{} <-> {}: {}",
                a.label,
                b.label,
                if same {
                    "same filesystem"
                } else {
                    "cross-mount (EXDEV)"
                }
            ));
        }
    }
    println!("Filesystem report:\n{}", report.join("\n"));
}

#[test]
fn create_uses_noreplace() {
    for root in roots() {
        let dir = root.dir.path();
        let target = dir.join("note.md");
        publish_create(&target, b"# Note\n").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"# Note\n");
        let err = publish_create(&target, b"# Other\n").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AlreadyExists, "{}", root.label);
        assert_eq!(fs::read(&target).unwrap(), b"# Note\n", "{}", root.label);
        assert!(leftovers(dir).is_empty(), "{}", root.label);
    }
}

#[test]
fn replace_swaps_and_removes_displaced_bytes() {
    for root in roots() {
        let dir = root.dir.path();
        let held = dir.join("held");
        let target = dir.join("note.md");
        write(&target, b"before");
        let outcome = publish_replace(&target, b"before", b"after", &held).unwrap();
        assert_eq!(outcome, Published::Done, "{}", root.label);
        assert_eq!(fs::read(&target).unwrap(), b"after");
        assert!(leftovers(dir).is_empty(), "{}", root.label);
        assert!(!held.exists());
    }
}

#[test]
fn replace_rescues_a_concurrent_save() {
    for root in roots() {
        let dir = root.dir.path();
        let held = dir.join("held");
        let target = dir.join("note.md");
        write(&target, b"before");
        // A person saves between Core's read and Core's exchange.
        let outcome = publish_replace_with(&target, b"before", b"core bytes", &held, |t| {
            write(t, b"human save");
        })
        .unwrap();
        let Published::HumanEditPreserved { held: kept } = outcome else {
            panic!("{}: concurrent save was not detected", root.label);
        };
        assert_eq!(fs::read(&target).unwrap(), b"human save", "{}", root.label);
        assert_eq!(fs::read(&kept).unwrap(), b"core bytes", "{}", root.label);
        assert!(kept.starts_with(&held));
        assert!(leftovers(dir).is_empty(), "{}", root.label);
    }
}

#[test]
fn replace_rescues_an_in_place_editor_write() {
    for root in roots() {
        let dir = root.dir.path();
        let held = dir.join("held");
        let target = dir.join("note.md");
        write(&target, b"before");
        // An editor that rewrites the same inode in place (truncate + write) during the window.
        let outcome = publish_replace_with(&target, b"before", b"core", &held, |t| {
            let mut f = OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(t)
                .unwrap();
            f.write_all(b"in place").unwrap();
            f.sync_all().unwrap();
        })
        .unwrap();
        assert!(matches!(outcome, Published::HumanEditPreserved { .. }));
        assert_eq!(fs::read(&target).unwrap(), b"in place", "{}", root.label);
    }
}

#[test]
fn open_fd_editor_keeps_the_displaced_inode() {
    for root in roots() {
        let dir = root.dir.path();
        let held = dir.join("held");
        let target = dir.join("note.md");
        write(&target, b"before");
        let mut reader = fs::File::open(&target).unwrap();
        let mut writer = OpenOptions::new().write(true).open(&target).unwrap();
        assert_eq!(
            publish_replace(&target, b"before", b"after", &held).unwrap(),
            Published::Done
        );
        // The open descriptor still reads the displaced (now unlinked) inode.
        let mut seen = Vec::new();
        reader.read_to_end(&mut seen).unwrap();
        assert_eq!(seen, b"before", "{}", root.label);
        // A late write through the stale descriptor never reaches the published file.
        writer.seek(SeekFrom::Start(0)).unwrap();
        writer.write_all(b"stale!").unwrap();
        writer.sync_all().unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"after", "{}", root.label);
    }
}

#[test]
fn delete_moves_aside_and_checks() {
    for root in roots() {
        let dir = root.dir.path();
        let held = dir.join("held");
        let target = dir.join("gone.md");
        write(&target, b"bytes");
        assert_eq!(
            publish_delete(&target, b"bytes", &held).unwrap(),
            Published::Done
        );
        assert!(!target.exists());
        assert!(leftovers(dir).is_empty(), "{}", root.label);

        write(&target, b"bytes");
        let outcome =
            publish_delete_with(&target, b"bytes", &held, |t| write(t, b"edited")).unwrap();
        assert!(matches!(outcome, Published::HumanEditPreserved { .. }));
        assert_eq!(fs::read(&target).unwrap(), b"edited", "{}", root.label);
        assert!(leftovers(dir).is_empty(), "{}", root.label);
    }
}

#[test]
fn move_never_replaces_a_destination() {
    for root in roots() {
        let dir = root.dir.path();
        fs::create_dir(dir.join("sub")).unwrap();
        let from = dir.join("a.md");
        let to = dir.join("sub/b.md");
        write(&from, b"moving");
        assert_eq!(
            publish_move(&from, &to, b"moving").unwrap(),
            Published::Done
        );
        assert!(!from.exists());
        assert_eq!(fs::read(&to).unwrap(), b"moving");

        write(&from, b"other");
        let err = publish_move(&from, &to, b"other").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AlreadyExists, "{}", root.label);
        assert_eq!(fs::read(&from).unwrap(), b"other");
        assert_eq!(fs::read(&to).unwrap(), b"moving");

        // Expected bytes differ (a save landed on the source): the move is undone.
        let outcome = publish_move(&from, &dir.join("c.md"), b"stale").unwrap();
        assert!(matches!(outcome, Published::HumanEditPreserved { .. }));
        assert_eq!(fs::read(&from).unwrap(), b"other");
        assert!(!dir.join("c.md").exists());
    }
}

#[test]
fn parent_directory_fsync_succeeds() {
    for root in roots() {
        fsync_dir(root.dir.path()).unwrap();
        let sub = root.dir.path().join("nested");
        fs::create_dir(&sub).unwrap();
        fsync_dir(&sub).unwrap();
    }
}

#[test]
fn exchange_of_missing_entries_fails_cleanly() {
    for root in roots() {
        let dir = root.dir.path();
        let present = dir.join("present.md");
        write(&present, b"x");
        let err = rename_exchange(&present, &dir.join("absent.md")).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound, "{}", root.label);
        assert_eq!(fs::read(&present).unwrap(), b"x");
    }
}

#[test]
fn cross_mount_renames_report_exdev() {
    let roots = roots();
    for (i, a) in roots.iter().enumerate() {
        for b in &roots[i + 1..] {
            let fa = a.dir.path().join("x.md");
            let fb = b.dir.path().join("y.md");
            write(&fa, b"a");
            write(&fb, b"b");
            let same = same_filesystem(a.dir.path(), b.dir.path()).unwrap();
            let exchange = rename_exchange(&fa, &fb);
            let noreplace = rename_noreplace(&fa, &b.dir.path().join("z.md"));
            if same {
                exchange.unwrap();
                noreplace.unwrap();
            } else {
                let e = exchange.unwrap_err();
                assert!(is_cross_device(&e), "{} -> {}: {e}", a.label, b.label);
                let e = noreplace.unwrap_err();
                assert!(is_cross_device(&e), "{} -> {}: {e}", a.label, b.label);
                // Nothing moved.
                assert_eq!(fs::read(&fa).unwrap(), b"a");
                assert_eq!(fs::read(&fb).unwrap(), b"b");
            }
            let _ = fs::remove_file(a.dir.path().join("x.md"));
            let _ = fs::remove_file(b.dir.path().join("y.md"));
            let _ = fs::remove_file(b.dir.path().join("z.md"));
        }
    }
}

#[test]
fn sibling_temps_are_unique_and_hidden() {
    let dir = Path::new("/nonexistent");
    let a = fx::sibling_temp(dir, "t");
    let b = fx::sibling_temp(dir, "t");
    assert_ne!(a, b);
    assert!(
        a.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(TEMP_PREFIX)
    );
}
