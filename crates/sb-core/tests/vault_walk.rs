//! The Vault walk and reader: administrative and hidden entries, staging files, and every kind
//! of entry Core refuses to read.

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use sb_core::vault::{MAX_FILE_BYTES, ReadError, Skipped, TEMP_PREFIX, Vault, revision};
use support::*;

/// The Vault root for a temporary directory: its resolved path, as `Fixture::root` uses. A Vault
/// root may have no symlink ancestor, and the system temp directory can sit below one (on macOS
/// `$TMPDIR` is under `/var`, a symlink to `private/var`).
fn vault_root(dir: &tempfile::TempDir) -> PathBuf {
    fs::canonicalize(dir.path()).unwrap()
}

fn write(root: &Path, path: &str, data: &[u8]) {
    let full = root.join(path);
    fs::create_dir_all(full.parent().unwrap()).unwrap();
    fs::write(full, data).unwrap();
}

#[test]
fn the_walk_ignores_administrative_entries_and_flags_hidden_ones() {
    let dir = tempfile::tempdir().unwrap();
    let root = &vault_root(&dir);
    write(root, "Notes/a.md", b"# A\n");
    write(root, "Notes/b.txt", b"b");
    write(root, ".git/HEAD", b"ref: refs/heads/main\n");
    write(root, ".obsidian/app.json", b"{}");
    write(root, ".gitignore", b"");
    write(root, "Notes/.gitkeep", b"");
    write(root, "Notes/.DS_Store", b"");
    fs::create_dir(root.join(".trash")).unwrap();
    write(root, "Notes/.obsidian/x", b"not at the root");
    write(root, ".hidden-note.md", b"# Hidden\n");
    write(root, "Notes/.secret/inside.md", b"# Inside\n");
    write(root, &format!("Notes/{TEMP_PREFIX}abc"), b"left by a crash");
    let survey = Vault::open(root).unwrap().walk().unwrap();
    let files: Vec<&str> = survey.files.keys().map(String::as_str).collect();
    assert_eq!(files, ["Notes/a.md", "Notes/b.txt"]);
    let hidden: Vec<&str> = survey.hidden.iter().map(String::as_str).collect();
    assert_eq!(
        hidden,
        [".hidden-note.md", "Notes/.obsidian", "Notes/.secret"]
    );
    assert_eq!(
        survey.temps.iter().collect::<Vec<_>>(),
        [&format!("Notes/{TEMP_PREFIX}abc")]
    );
    assert!(survey.skipped.is_empty());
    // A non-empty root `.trash` is a hidden entry like any other.
    write(root, ".trash/old.md", b"# Old\n");
    let survey = Vault::open(root).unwrap().walk().unwrap();
    assert!(survey.hidden.contains(".trash"));
}

#[test]
fn the_walk_skips_what_core_refuses_to_read() {
    let dir = tempfile::tempdir().unwrap();
    let root = &vault_root(&dir);
    write(root, "Notes/ok.md", b"# Ok\n");
    write(root, "Notes/linked.md", b"# Linked\n");
    let outside = tempfile::tempdir().unwrap();
    fs::hard_link(root.join("Notes/linked.md"), outside.path().join("twin")).unwrap();
    std::os::unix::fs::symlink("ok.md", root.join("Notes/sym.md")).unwrap();
    std::os::unix::fs::symlink(outside.path(), root.join("Linked dir")).unwrap();
    write(
        root,
        "Notes/big.md",
        &vec![b'x'; MAX_FILE_BYTES as usize + 1],
    );
    write(root, "Notes/edge.md", &vec![b'x'; MAX_FILE_BYTES as usize]);
    write(root, "Locked/inside.md", b"# Inside\n");
    let locked = root.join("Locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let survey = Vault::open(root).unwrap().walk();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    let survey = survey.unwrap();
    let skipped: Vec<(&str, Skipped)> = survey
        .skipped
        .iter()
        .map(|(p, s)| (p.as_str(), *s))
        .collect();
    assert_eq!(
        skipped,
        [
            ("Linked dir", Skipped::Symlink),
            ("Locked", Skipped::Unreadable),
            ("Notes/big.md", Skipped::TooLarge),
            ("Notes/linked.md", Skipped::HardLink),
            ("Notes/sym.md", Skipped::Symlink),
        ]
    );
    let files: Vec<&str> = survey.files.keys().map(String::as_str).collect();
    assert_eq!(files, ["Notes/edge.md", "Notes/ok.md"]);
    assert_eq!(
        survey.blocked("Locked/inside.md"),
        Some(("Locked".to_owned(), Skipped::Unreadable))
    );
    assert_eq!(survey.blocked("Notes/ok.md"), None);
    assert_eq!(survey.closed().into_iter().collect::<Vec<_>>(), ["Locked"]);
}

#[test]
fn the_reader_refuses_the_same_entries_and_reports_absence() {
    let dir = tempfile::tempdir().unwrap();
    let root = &vault_root(&dir);
    write(root, "Notes/ok.md", b"# Ok\n");
    write(root, "Notes/linked.md", b"# Linked\n");
    fs::hard_link(root.join("Notes/linked.md"), root.join("twin")).unwrap();
    std::os::unix::fs::symlink("ok.md", root.join("Notes/sym.md")).unwrap();
    std::os::unix::fs::symlink("Notes", root.join("Alias")).unwrap();
    write(
        root,
        "Notes/big.md",
        &vec![b'x'; MAX_FILE_BYTES as usize + 1],
    );
    let vault = Vault::open(root).unwrap();
    let ok = vault.read("Notes/ok.md").unwrap();
    assert_eq!(ok.data, b"# Ok\n");
    assert_eq!(revision(&ok.data), revision(b"# Ok\n"));
    assert_eq!(ok.stat.signature().split(':').count(), 5);
    assert_eq!(vault.read_settled("Notes/ok.md").unwrap(), ok);
    for path in [
        "Notes/linked.md",
        "Notes/sym.md",
        "Alias/ok.md",
        "Notes/big.md",
        "Notes",
    ] {
        match vault.read(path) {
            Err(ReadError::Unreadable(detail)) => assert!(!detail.is_empty()),
            other => panic!("{path}: {other:?}"),
        }
    }
    assert_eq!(vault.read("Notes/none.md"), Err(ReadError::Absent));
    assert_eq!(vault.read("Missing/none.md"), Err(ReadError::Absent));
    assert_eq!(vault.stat("Notes/none.md"), Ok(None));
}

/// A path names a file only by its exact spelling: another case of a folder or of a file is
/// absent, also on a file system that finds the entry under it.
#[test]
fn the_reader_names_a_file_only_by_its_exact_spelling() {
    let dir = tempfile::tempdir().unwrap();
    let root = &vault_root(&dir);
    write(root, "Notes/Topic.md", b"# Topic\n");
    write(root, "Notes/caf\u{e9}.md", b"# Cafe\n");
    let vault = Vault::open(root).unwrap();
    assert_eq!(vault.read("Notes/Topic.md").unwrap().data, b"# Topic\n");
    assert!(vault.stat("Notes/Topic.md").unwrap().is_some());
    assert_eq!(vault.read("Notes/caf\u{e9}.md").unwrap().data, b"# Cafe\n");
    for other in [
        "Notes/topic.md",
        "Notes/TOPIC.md",
        "notes/Topic.md",
        "NOTES/Topic.md",
        "Notes/Caf\u{e9}.md",
        "Notes/cafe\u{301}.md",
    ] {
        assert!(
            matches!(vault.read(other), Err(ReadError::Absent)),
            "{other}"
        );
        assert!(vault.stat(other).unwrap().is_none(), "{other}");
    }
    // A walk lists each name as the directory spells it; such a path is read as listed.
    let survey = vault.walk().unwrap();
    assert!(survey.files.contains_key("Notes/Topic.md"));
    assert_eq!(
        vault.read_listed("Notes/Topic.md").unwrap().data,
        b"# Topic\n"
    );
}

#[test]
fn a_snapshot_tells_committed_bytes_from_uncommitted_edits() {
    let fx = Fixture::corpus(&[]);
    let path = "Notes/foo-and-bar.md";
    fx.edit(path, &note("Foo and Bar Placeholders", "Uncommitted."));
    fx.edit("Notes/fresh.md", &note("Fresh", "Never committed."));
    fx.edit("Notes/.draft.md", "# Draft\n");
    let snap = fx.core().snapshot().unwrap();
    assert_eq!(snap.head, fx.head());
    let edited = &snap.files[path];
    assert!(!edited.committed());
    assert_eq!(edited.revision, fx.rev(path));
    assert_eq!(
        edited.head_revision.as_deref(),
        Some(revision(fx.git(&["show", &format!("HEAD:{path}")]).as_bytes()).as_str())
    );
    assert!(!snap.matches_head(path));
    assert_eq!(snap.files["Notes/fresh.md"].head_revision, None);
    assert!(snap.files["Notes/search-glossary.md"].committed());
    assert!(snap.matches_head("Notes/search-glossary.md"));
    assert!(snap.blocked("Notes/.draft.md").is_some());
    assert!(!snap.files.contains_key("Notes/.draft.md"));
    assert_eq!(snap.revision(path), Some(fx.rev(path).as_str()));
}
