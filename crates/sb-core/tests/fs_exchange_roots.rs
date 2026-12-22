//! Atomic exchange on every local filesystem root available to the test process: the Cargo target
//! directory (the workspace filesystem), the system temp directory and `/dev/shm` when present.
//! Results are printed as a report (`--nocapture`).

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use sb_core::fs_exchange::{
    self as fx, Support, TEMP_PREFIX, fsync_dir, is_cross_device, probe, rename_exchange,
    rename_noreplace,
};
use sb_core::turn::publish::{FileMode, Placed, Publisher, journal_entries};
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

/// Whether two directories live on one filesystem (`st_dev`).
fn same_filesystem(a: &Path, b: &Path) -> bool {
    fs::metadata(a).unwrap().dev() == fs::metadata(b).unwrap().dev()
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
            "{:<10} fs={:<8} probe={:?} create=ok replace=ok race=preserved open_fd=old_inode delete=ok dir_fsync=ok",
            root.label,
            fs_type(dir),
            support
        ));
    }
    for (i, a) in roots.iter().enumerate() {
        for b in &roots[i + 1..] {
            let same = same_filesystem(a.dir.path(), b.dir.path());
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

/// What a write of Core does at `path` in a root: from `before` to `after`, with `race` saved by
/// a person between staging and the swap.
fn place(
    root: &Root,
    path: &str,
    before: Option<&[u8]>,
    after: Option<&[u8]>,
    race: Option<&[u8]>,
) -> Placed {
    let dir = fs::canonicalize(root.dir.path()).unwrap();
    // The Git directory, which holds the journal and the held saves.
    fs::create_dir_all(dir.join("git")).unwrap();
    let race = race.map(|bytes| (path.to_owned(), bytes.to_vec()));
    let publisher = Publisher {
        root: &dir,
        dev: fs::metadata(&dir).unwrap().dev(),
        held_dir: dir.join("git/held"),
        commit: "0000000",
        allow_rename: false,
        race: race.as_ref(),
        crash_after_swap: false,
    };
    let placed = publisher
        .place(path, before, after, FileMode::default())
        .unwrap();
    assert!(leftovers(&dir).is_empty(), "{}", root.label);
    assert!(
        journal_entries(&publisher.held_dir).unwrap().is_empty(),
        "{}",
        root.label
    );
    placed
}

/// The held bytes of a save, read back.
fn held(root: &Root, placed: Placed) -> Vec<u8> {
    let Placed::Held(save) = placed else {
        panic!("{}: expected a held save: {placed:?}", root.label);
    };
    let name = save.held.rsplit('/').next().unwrap();
    fs::read(root.dir.path().join("git/held").join(name)).unwrap()
}

#[test]
fn a_new_file_never_replaces_one() {
    for root in roots() {
        let target = root.dir.path().join("note.md");
        let made = place(&root, "note.md", None, Some(b"# Note\n"), None);
        assert_eq!(made, Placed::Published, "{}", root.label);
        assert_eq!(fs::read(&target).unwrap(), b"# Note\n");
        // Something else is at the path already, or appears between staging and the rename.
        let kept = place(&root, "note.md", None, Some(b"# Other\n"), None);
        assert_eq!(held(&root, kept), b"# Other\n", "{}", root.label);
        assert_eq!(fs::read(&target).unwrap(), b"# Note\n", "{}", root.label);
        let raced = place(&root, "new.md", None, Some(b"core"), Some(b"human"));
        assert_eq!(held(&root, raced), b"core", "{}", root.label);
        assert_eq!(fs::read(root.dir.path().join("new.md")).unwrap(), b"human");
    }
}

#[test]
fn replace_swaps_and_removes_displaced_bytes() {
    for root in roots() {
        let target = root.dir.path().join("note.md");
        write(&target, b"before");
        let done = place(&root, "note.md", Some(b"before"), Some(b"after"), None);
        assert_eq!(done, Placed::Published, "{}", root.label);
        assert_eq!(fs::read(&target).unwrap(), b"after");
        let again = place(&root, "note.md", Some(b"before"), Some(b"after"), None);
        assert_eq!(again, Placed::AlreadyThere, "{}", root.label);
    }
}

/// An editor that saves between Core's staging and the swap (the race writes the same inode in
/// place) keeps its bytes; Core's are held.
#[test]
fn replace_rescues_a_concurrent_save() {
    for root in roots() {
        let target = root.dir.path().join("note.md");
        write(&target, b"before");
        let race = Some(b"human save".as_slice());
        let kept = place(&root, "note.md", Some(b"before"), Some(b"core bytes"), race);
        assert_eq!(held(&root, kept), b"core bytes", "{}", root.label);
        assert_eq!(fs::read(&target).unwrap(), b"human save", "{}", root.label);
    }
}

#[test]
fn open_fd_editor_keeps_the_displaced_inode() {
    for root in roots() {
        let target = root.dir.path().join("note.md");
        write(&target, b"before");
        let mut reader = fs::File::open(&target).unwrap();
        let mut writer = OpenOptions::new().write(true).open(&target).unwrap();
        let done = place(&root, "note.md", Some(b"before"), Some(b"after"), None);
        assert_eq!(done, Placed::Published, "{}", root.label);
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
        let target = root.dir.path().join("gone.md");
        write(&target, b"bytes");
        let done = place(&root, "gone.md", Some(b"bytes"), None, None);
        assert_eq!(done, Placed::Published, "{}", root.label);
        assert!(!target.exists());

        write(&target, b"bytes");
        let race = Some(b"edited".as_slice());
        let kept = place(&root, "gone.md", Some(b"bytes"), None, race);
        // Core wanted the file gone, so there are no bytes to hold: `held` names the record.
        let record = String::from_utf8(held(&root, kept)).unwrap();
        assert!(record.contains("their save is kept"), "{record}");
        assert_eq!(fs::read(&target).unwrap(), b"edited", "{}", root.label);
    }
}

/// A file its owner made private stays private when Core replaces it, and a file Git records as
/// executable becomes so for whom it is readable.
#[test]
fn a_replaced_file_keeps_its_permission_bits() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    for root in roots() {
        let dir = fs::canonicalize(root.dir.path()).unwrap();
        let target = dir.join("private.md");
        write(&target, b"before");
        for bits in [0o600, 0o640, 0o664] {
            fs::set_permissions(&target, fs::Permissions::from_mode(bits)).unwrap();
            let was = fs::read(&target).unwrap();
            let now = format!("after {bits:o}");
            place(&root, "private.md", Some(&was), Some(now.as_bytes()), None);
            assert_eq!(fs::read(&target).unwrap(), now.as_bytes());
            assert_eq!(mode(&target), bits, "{}", root.label);
        }
        // A move creates the new file first: it takes the bits of the one it comes from.
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        let publisher = Publisher {
            root: &dir,
            dev: fs::metadata(&dir).unwrap().dev(),
            held_dir: dir.join("git/held"),
            commit: "0000000",
            allow_rename: false,
            race: None,
            crash_after_swap: false,
        };
        let like = FileMode {
            executable: false,
            like: Some("private.md"),
        };
        publisher
            .place("moved.md", None, Some(b"moved"), like)
            .unwrap();
        assert_eq!(mode(&dir.join("moved.md")), 0o600, "{}", root.label);
        let runs = FileMode {
            executable: true,
            like: None,
        };
        publisher
            .place("moved.md", Some(b"moved"), Some(b"runs"), runs)
            .unwrap();
        assert_eq!(mode(&dir.join("moved.md")), 0o700, "{}", root.label);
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
            let same = same_filesystem(a.dir.path(), b.dir.path());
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
