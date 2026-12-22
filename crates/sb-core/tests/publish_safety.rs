//! Publication and recovery safety: the publish journal keeps a person's save displaced by a
//! crash mid-swap, descriptor-anchored publication refuses symlinked parents and targets, the
//! ledger checkpoint rebuilds a lost `request_ledger`, replays keep their receipts, and the
//! branch and the index are read under the writer lock.

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;

use sb_core::documents::ApprovalKind;
use sb_core::git::SETTLED_REF;
use sb_core::turn::publish::{FileMode, JOURNAL_FILE, Placed, Publisher, journal_entries};
use sb_core::turn::{
    Approval, ApprovedVia, Change, CoreError, Faults, Outcome, RefusalCode, held_saves,
};
use support::*;

const PATH: &str = "Notes/foo-and-bar.md";
const LONE: &str = "Notes/foo-bar-identifier.md";

fn core_text() -> String {
    note(
        "Foo and Bar Placeholders",
        "Written by a turn that crashed.",
    )
}

fn human_text() -> String {
    note(
        "Foo and Bar Placeholders",
        "Saved in the editor during the swap.",
    )
}

fn temps_in(fx: &Fixture, dir: &str) -> Vec<String> {
    fs::read_dir(fx.path(dir))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with(".sb-turn-"))
        .collect()
}

#[test]
fn a_crash_right_after_the_exchange_keeps_the_concurrent_save() {
    let fx = Fixture::corpus(&[]);
    let req = request(
        "req-swap-crash",
        vec![put(PATH, Some(fx.rev(PATH)), &core_text())],
    );
    let mut ctx = fx.ctx();
    ctx.faults.concurrent_save = Some((PATH.into(), human_text().into_bytes()));
    ctx.faults.crash_after_swap = true;
    match fx.core().write(&req, &ctx) {
        Err(CoreError::InjectedCrash(9)) => {}
        other => panic!("expected a crash right after the exchange: {other:?}"),
    }
    // The process died between the exchange and the inspection: Core's bytes are at the
    // target, the person's save sits in the displaced sibling temporary inode, and the journal
    // names it.
    assert_eq!(fx.read(PATH), core_text());
    let temps = temps_in(&fx, "Notes");
    assert_eq!(temps.len(), 1, "{temps:?}");
    assert_eq!(
        fs::read_to_string(fx.path(&format!("Notes/{}", temps[0]))).unwrap(),
        human_text()
    );
    let held_dir = fx.core().held_dir();
    let journal = journal_entries(&held_dir).unwrap();
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0].path, PATH);
    assert_eq!(journal[0].temp, temps[0]);
    assert!(held_dir.parent().unwrap().join(JOURNAL_FILE).exists());

    let report = fx.core().recover(&Faults::default()).unwrap().unwrap();
    assert!(report.unfinished.is_empty(), "{:?}", report.unfinished);
    assert_eq!(report.restored, [PATH]);
    assert_eq!(fx.read(PATH), human_text(), "the person's save is rescued");
    assert!(temps_in(&fx, "Notes").is_empty());
    assert!(journal_entries(&held_dir).unwrap().is_empty());
    // Core's bytes are kept as a held save, and the turn is settled.
    assert_eq!(report.kept, [PATH]);
    let saves = held_saves(&held_dir);
    assert_eq!(saves.len(), 1);
    assert_eq!(
        fs::read(held_dir.parent().unwrap().join(&saves[0].held)).unwrap(),
        core_text().as_bytes()
    );
    let head = fx.head();
    assert_eq!(fx.git_ref(SETTLED_REF).as_deref(), Some(head.as_str()));
}

#[test]
fn a_crash_right_after_the_move_aside_keeps_the_concurrent_save() {
    let fx = Fixture::corpus(&[]);
    let req = request(
        "req-remove-crash",
        vec![Change::Delete {
            path: LONE.into(),
            revision: fx.rev(LONE),
            successor: None,
        }],
    );
    let mut ctx = fx.ctx();
    ctx.approval = Some(Approval {
        via: ApprovedVia::Tty,
        proposal_id: None,
        kinds: BTreeMap::from([(LONE.to_owned(), BTreeSet::from([ApprovalKind::Deletion]))]),
        rewritten: Vec::new(),
    });
    ctx.faults.concurrent_save = Some((LONE.into(), human_text().into_bytes()));
    ctx.faults.crash_after_swap = true;
    match fx.core().write(&req, &ctx) {
        Err(CoreError::InjectedCrash(9)) => {}
        other => panic!("expected a crash right after the move-aside: {other:?}"),
    }
    assert!(!fx.exists(LONE));
    let temps = temps_in(&fx, "Notes");
    assert_eq!(temps.len(), 1);
    let report = fx.core().recover(&Faults::default()).unwrap().unwrap();
    assert!(report.unfinished.is_empty(), "{:?}", report.unfinished);
    assert_eq!(report.restored, [LONE]);
    assert_eq!(fx.read(LONE), human_text(), "the person's save is back");
    assert!(temps_in(&fx, "Notes").is_empty());
    assert!(journal_entries(&fx.core().held_dir()).unwrap().is_empty());
}

#[test]
fn an_unjournaled_temp_with_unknown_bytes_is_held_not_unlinked() {
    let fx = Fixture::corpus(&[]);
    let req = request(
        "req-stray",
        vec![put(PATH, Some(fx.rev(PATH)), &core_text())],
    );
    let mut ctx = fx.ctx();
    ctx.faults.crash_after = Some(8);
    assert!(fx.core().write(&req, &ctx).is_err());
    // A stray temporary file whose bytes Git never saw.
    let stray = "Notes/.sb-turn-999-1.publish";
    fs::write(fx.path(stray), "bytes only this file holds\n").unwrap();
    let report = fx.core().recover(&Faults::default()).unwrap().unwrap();
    assert!(!fx.exists(stray));
    let held = report
        .held_saves
        .iter()
        .find(|h| h.path == stray)
        .expect("the stray bytes are held");
    let dir = fx.core().held_dir();
    assert_eq!(
        fs::read_to_string(dir.parent().unwrap().join(&held.held)).unwrap(),
        "bytes only this file holds\n"
    );
}

/// A Publisher over the fixture, for the symlink tests.
fn publisher<'a>(fx: &'a Fixture, root: &'a std::path::Path, commit: &'a str) -> Publisher<'a> {
    use std::os::unix::fs::MetadataExt;
    Publisher {
        root,
        dev: fs::metadata(root).unwrap().dev(),
        held_dir: fx.core().held_dir(),
        commit,
        allow_rename: false,
        race: None,
        crash_after_swap: false,
    }
}

#[test]
fn publication_refuses_a_symlinked_parent_without_touching_the_outside() {
    let fx = Fixture::corpus(&[]);
    let outside = tempfile::tempdir().unwrap();
    let before = fs::read(fx.path(PATH)).unwrap();
    // The parent directory is swapped for a symlink to a directory outside the Vault holding
    // the same bytes; the outside file is unreadable, so any read through the link would fail
    // with a permission error rather than the refusal.
    let outside_notes = outside.path().join("Notes");
    fs::create_dir_all(&outside_notes).unwrap();
    let target = outside_notes.join("foo-and-bar.md");
    fs::write(&target, &before).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o000)).unwrap();
    let root = fx.root();
    fs::rename(root.join("Notes"), root.join("Notes-moved")).unwrap();
    std::os::unix::fs::symlink(&outside_notes, root.join("Notes")).unwrap();

    let p = publisher(&fx, &root, "0000000");
    let mode = FileMode::default();
    let text = core_text();
    for (path, was, now) in [
        (PATH, Some(before.as_slice()), Some(text.as_bytes())),
        (PATH, Some(before.as_slice()), None),
        ("Notes/brand-new.md", None, Some(b"new\n".as_slice())),
    ] {
        match p.place(path, was, now, mode).unwrap() {
            Placed::Held(save) => {
                assert!(save.unpublished, "{save:?}");
                assert!(save.detail.contains("refused: "), "{save:?}");
            }
            other => panic!("expected a held path: {other:?}"),
        }
    }
    fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        fs::read(&target).unwrap(),
        before,
        "the outside file is untouched"
    );
    let names: Vec<_> = fs::read_dir(&outside_notes)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 1, "nothing was created outside: {names:?}");
}

#[test]
fn publication_never_follows_a_symlinked_target() {
    let fx = Fixture::corpus(&[]);
    let outside = tempfile::tempdir().unwrap();
    let before = fs::read(fx.path(PATH)).unwrap();
    let target = outside.path().join("secret.md");
    fs::write(&target, &before).unwrap();
    fs::remove_file(fx.path(PATH)).unwrap();
    std::os::unix::fs::symlink(&target, fx.path(PATH)).unwrap();
    let root = fx.root();
    let p = publisher(&fx, &root, "0000000");
    // The symlink is an entry Core did not write: it stays, Core's bytes are held, and the
    // outside file is neither read into the held save nor replaced.
    match p
        .place(
            PATH,
            Some(&before),
            Some(core_text().as_bytes()),
            FileMode::default(),
        )
        .unwrap()
    {
        Placed::Held(_) => {}
        other => panic!("expected a held save: {other:?}"),
    }
    assert!(
        fs::symlink_metadata(fx.path(PATH))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read(&target).unwrap(), before);
}

#[test]
fn recovery_refuses_a_symlinked_parent_after_a_crash() {
    let fx = Fixture::corpus(&[]);
    let req = request(
        "req-escape",
        vec![put(PATH, Some(fx.rev(PATH)), &core_text())],
    );
    let mut ctx = fx.ctx();
    ctx.faults.crash_after = Some(8);
    assert!(fx.core().write(&req, &ctx).is_err());
    let before = fs::read(fx.path(PATH)).unwrap();
    let outside = tempfile::tempdir().unwrap();
    let outside_notes = outside.path().join("Notes");
    fs::create_dir_all(&outside_notes).unwrap();
    let target = outside_notes.join("foo-and-bar.md");
    fs::write(&target, &before).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o000)).unwrap();
    let root = fx.root();
    fs::rename(root.join("Notes"), root.join("Notes-moved")).unwrap();
    std::os::unix::fs::symlink(&outside_notes, root.join("Notes")).unwrap();

    let report = fx.core().recover(&Faults::default()).unwrap().unwrap();
    assert!(report.unfinished.is_empty(), "{:?}", report.unfinished);
    let [save] = report.held_saves.as_slice() else {
        panic!("one held path: {:?}", report.held_saves);
    };
    assert!(
        save.unpublished && save.detail.contains("refused"),
        "{save:?}"
    );
    assert!(report.published.is_empty());
    fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(fs::read(&target).unwrap(), before);
    assert_eq!(fs::read_dir(&outside_notes).unwrap().count(), 1);

    // Once the folder is back, the explicit command puts the file in place and drops the record.
    fs::remove_file(root.join("Notes")).unwrap();
    fs::rename(root.join("Notes-moved"), root.join("Notes")).unwrap();
    let report = fx.core().recover(&Faults::default()).unwrap().unwrap();
    assert_eq!(report.published, [PATH]);
    assert_eq!(fx.read(PATH), core_text());
    assert!(held_saves(&fx.core().held_dir()).is_empty());
    assert_eq!(fx.git(&["status", "--porcelain"]), "");
    assert!(
        fx.core()
            .recover(&Faults::default())
            .unwrap()
            .unwrap()
            .fast_path
    );
}

#[test]
fn a_fresh_state_for_a_settled_vault_rebuilds_the_ledger_and_replays() {
    let fx = Fixture::corpus(&[]);
    let req = request(
        "req-settled",
        vec![put(PATH, Some(fx.rev(PATH)), &core_text())],
    );
    let receipt = committed(&fx.write(&req)).clone();
    let head = fx.head();
    assert_eq!(fx.git_ref(SETTLED_REF).as_deref(), Some(head.as_str()));

    // Point Core at a brand-new state.sqlite: the Git refs still say "settled".
    let fresh = tempfile::tempdir().unwrap();
    let mut opts = fx.options();
    opts.state_path = fresh.path().join("state");
    let core = sb_core::turn::Core::open(opts).unwrap();
    let report = core.recover(&Faults::default()).unwrap().unwrap();
    assert!(
        !report.fast_path,
        "a state without the checkpoint is never trusted"
    );
    assert_eq!(report.ledger_restored, ["req-settled"]);
    let out = core.write(&req, &fx.ctx()).unwrap();
    let replay = committed(&out);
    assert!(replay.replayed);
    assert_eq!(replay.commit_sha, receipt.commit_sha);
    assert_eq!(fx.head(), head, "nothing is committed twice");
    // Recovery is a fast path once the checkpoint is written.
    assert!(core.recover(&Faults::default()).unwrap().unwrap().fast_path);
}

#[test]
fn a_replay_keeps_the_receipt_advisories_and_held_saves() {
    let fx = Fixture::corpus(&[]);
    let req = request(
        "req-receipt",
        vec![put(PATH, Some(fx.rev(PATH)), &core_text())],
    );
    let mut ctx = fx.ctx();
    ctx.faults.concurrent_save = Some((PATH.into(), human_text().into_bytes()));
    let first = committed(&fx.core().write(&req, &ctx).unwrap()).clone();
    assert_eq!(first.held_saves.len(), 1);
    assert!(first.advisories.iter().any(|a| a.code == "held_save"));
    let again = fx.write(&req);
    let replay = committed(&again);
    assert!(replay.replayed);
    assert_eq!(replay.held_saves, first.held_saves);
    assert_eq!(replay.advisories, first.advisories);
}

#[test]
fn the_branch_is_read_under_the_lock() {
    let fx = Fixture::corpus(&[]);
    let core = fx.core();
    let main = core.repo().branch().to_owned();
    // A person switches branch after Core opened the Vault.
    fx.git(&["checkout", "-q", "-b", "side"]);
    let main_before = fx.git(&["rev-parse", &main]).trim().to_owned();
    let out = core
        .write(
            &request(
                "req-branch",
                vec![put(PATH, Some(fx.rev(PATH)), &core_text())],
            ),
            &fx.ctx(),
        )
        .unwrap();
    let receipt = committed(&out);
    assert_eq!(
        fx.git(&["rev-parse", &main]).trim(),
        main_before,
        "the branch HEAD left is never moved"
    );
    assert_eq!(
        fx.git(&["rev-parse", "refs/heads/side"]).trim(),
        receipt.commit_sha
    );
    assert_eq!(fx.git(&["status", "--porcelain"]), "");
}

#[test]
fn index_alignment_keeps_a_staged_mode_only_change() {
    let fx = Fixture::corpus(&[]);
    let req = request(
        "req-mode",
        vec![put(PATH, Some(fx.rev(PATH)), &core_text())],
    );
    let mut ctx = fx.ctx();
    ctx.faults.crash_after = Some(8);
    assert!(fx.core().write(&req, &ctx).is_err());
    // A person stages a mode-only change: same object id as before the commit, mode 100755.
    fx.git(&["update-index", "--chmod=+x", PATH]);
    let report = fx.core().recover(&Faults::default()).unwrap().unwrap();
    assert_eq!(report.index_kept, [PATH]);
    assert!(fx.git(&["ls-files", "-s", PATH]).starts_with("100755 "));
}

#[test]
fn a_failed_settlement_leaves_the_proposal_with_the_ledger() {
    use sb_core::proposals::{approve_proposal_with, propose};
    use sb_core::session::SessionIdentity;
    let fx = Fixture::corpus(&[]);
    let core = fx.core();
    let req = request(
        "req-split",
        vec![Change::Delete {
            path: LONE.into(),
            revision: fx.rev(LONE),
            successor: None,
        }],
    );
    assert!(
        propose(&core, &req, &SessionIdentity::persistent("s"))
            .unwrap()
            .proposed()
            .is_some()
    );
    let faults = Faults {
        fail_settlement: true,
        ..Faults::default()
    };
    let out = approve_proposal_with(&core, "req-split", ApprovedVia::Tty, faults).unwrap();
    let receipt = match &out {
        Outcome::Committed(r) => r.clone(),
        Outcome::Refused(r) => panic!("refused: {r:?}"),
    };
    assert!(!receipt.pending.is_empty());
    // No second transaction settles the proposal apart from the ledger.
    let state = fx.db(sb_core::storage::Db::State);
    let status: String = state
        .query_row(
            "SELECT state FROM proposals WHERE request_id = 'req-split'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "pending");
    assert_eq!(fx.ledger("req-split"), None);
    // Recovery settles both together.
    let report = core.recover(&Faults::default()).unwrap().unwrap();
    assert_eq!(report.ledger_restored, ["req-split"]);
    let status: String = state
        .query_row(
            "SELECT state FROM proposals WHERE request_id = 'req-split'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "committed");
    assert_eq!(fx.ledger("req-split").unwrap().1, receipt.commit_sha);
    let _ = RefusalCode::Stale;
}
