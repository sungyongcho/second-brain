//! Crash recovery: every row of the crash table, run once, twice, and after a person's commit.

mod support;

use sb_core::git::{PUBLISHED_REF, SETTLED_REF};
use sb_core::turn::{Change, CoreError, Faults, RecoveryReport, held_saves};
use support::*;

const PATH: &str = "Notes/foo-and-bar.md";

fn core_text() -> String {
    note(
        "Foo and Bar Placeholders",
        "Written by a turn that crashed.",
    )
}

/// Runs a turn that changes [`PATH`] and dies right after `step`.
fn crash_after(fx: &Fixture, id: &str, step: u8) -> String {
    let before = fx.head();
    let req = request(id, vec![put(PATH, Some(fx.rev(PATH)), &core_text())]);
    let mut ctx = fx.ctx();
    ctx.faults.crash_after = Some(step);
    match fx.core().write(&req, &ctx) {
        Err(CoreError::InjectedCrash(n)) => assert_eq!(n, step),
        other => panic!("expected a crash after step {step}: {other:?}"),
    }
    let head = fx.head();
    assert_ne!(head, before, "step 8 committed");
    head
}

fn recover(fx: &Fixture) -> RecoveryReport {
    fx.core().recover(&Faults::default()).unwrap().unwrap()
}

fn assert_settled(fx: &Fixture, id: &str, head: &str) {
    assert_eq!(fx.git_ref(PUBLISHED_REF).as_deref(), Some(head));
    assert_eq!(fx.git_ref(SETTLED_REF).as_deref(), Some(head));
    assert_eq!(fx.indexed_commit(), head);
    assert_eq!(fx.ledger(id).map(|(_, c)| c).as_deref(), Some(head));
    assert_eq!(fx.git(&["status", "--porcelain"]), "");
}

#[test]
fn a_crash_after_the_commit_is_published_by_recovery() {
    let fx = Fixture::corpus(&[]);
    let head = crash_after(&fx, "req-c8", 8);
    // The commit exists but nothing else happened.
    assert_ne!(fx.read(PATH), core_text());
    assert_ne!(fx.git_ref(PUBLISHED_REF).as_deref(), Some(head.as_str()));
    assert_eq!(fx.ledger("req-c8"), None);
    let report = recover(&fx);
    assert!(!report.fast_path);
    assert_eq!(report.core_commits, std::slice::from_ref(&head));
    assert_eq!(report.published, [PATH]);
    assert!(report.kept.is_empty() && report.held_saves.is_empty());
    assert_eq!(report.ledger_restored, ["req-c8"]);
    assert!(report.reindexed);
    assert!(report.unfinished.is_empty());
    assert_eq!(fx.read(PATH), core_text());
    assert_settled(&fx, "req-c8", &head);
}

#[test]
fn the_next_turn_recovers_and_replays_a_crashed_request() {
    let fx = Fixture::corpus(&[]);
    let head = crash_after(&fx, "req-c8-replay", 8);
    // The caller retries with the same request: step 2 publishes, step 3 replays.
    let rev = sb_core::vault::revision(fx.git(&["show", &format!("{head}~1:{PATH}")]).as_bytes());
    let req = request("req-c8-replay", vec![put(PATH, Some(rev), &core_text())]);
    let out = fx.write(&req);
    let receipt = committed(&out);
    assert!(receipt.replayed);
    assert_eq!(receipt.commit_sha, head);
    assert_eq!(fx.read(PATH), core_text());
    assert_settled(&fx, "req-c8-replay", &head);
}

#[test]
fn a_crash_after_publication_reindexes_and_settles() {
    let fx = Fixture::corpus(&[]);
    let head = crash_after(&fx, "req-c9", 9);
    assert_eq!(fx.read(PATH), core_text());
    assert_eq!(fx.git_ref(PUBLISHED_REF).as_deref(), Some(head.as_str()));
    assert_ne!(fx.indexed_commit(), head);
    let report = recover(&fx);
    assert!(report.published.is_empty());
    assert!(report.reindexed);
    assert_eq!(report.ledger_restored, ["req-c9"]);
    assert_settled(&fx, "req-c9", &head);
}

#[test]
fn a_crash_after_indexing_settles() {
    let fx = Fixture::corpus(&[]);
    let head = crash_after(&fx, "req-c10", 10);
    assert_eq!(fx.indexed_commit(), head);
    assert_eq!(fx.ledger("req-c10"), None);
    let report = recover(&fx);
    assert!(report.published.is_empty());
    assert!(!report.reindexed);
    assert_eq!(report.ledger_restored, ["req-c10"]);
    assert_settled(&fx, "req-c10", &head);
}

#[test]
fn a_crash_after_settlement_leaves_nothing_to_recover() {
    let fx = Fixture::corpus(&[]);
    let head = crash_after(&fx, "req-c11", 11);
    // Step 11 moved the settled ref in its last act; only best-effort metrics are lost.
    assert_settled(&fx, "req-c11", &head);
    let report = recover(&fx);
    assert!(report.fast_path);
    let writes: i64 = fx
        .db(sb_core::storage::Db::Metrics)
        .query_row(
            "SELECT count(*) FROM note_stats WHERE path = ?1",
            [PATH],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(writes, 0);
}

#[test]
fn recovery_keeps_an_edit_made_after_the_crash() {
    let fx = Fixture::corpus(&[]);
    let head = crash_after(&fx, "req-kept", 8);
    let human = note(
        "Foo and Bar Placeholders",
        "Typed in Obsidian after the crash.",
    );
    fx.edit(PATH, &human);
    let report = recover(&fx);
    assert_eq!(report.kept, [PATH]);
    assert_eq!(report.held_saves.len(), 1);
    assert_eq!(report.held_saves[0].commit, head);
    assert_eq!(
        fx.read(PATH),
        human,
        "the person's bytes are never overwritten"
    );
    let held = std::fs::read(
        fx.core()
            .repo()
            .common_dir()
            .join(&report.held_saves[0].held),
    )
    .unwrap();
    assert_eq!(held, core_text().as_bytes());
    assert_eq!(held_saves(&fx.core().held_dir()), report.held_saves);
    // Settled all the same; the edit is an ordinary uncommitted change now.
    assert_eq!(fx.git_ref(SETTLED_REF).as_deref(), Some(head.as_str()));
    assert_eq!(
        fx.git(&["status", "--porcelain"]).trim(),
        format!("M {PATH}")
    );
}

#[test]
fn recovery_interrupted_once_finishes_on_the_second_run() {
    let fx = Fixture::corpus(&[]);
    let head = crash_after(&fx, "req-twice", 8);
    let faults = Faults {
        crash_in_recovery: true,
        ..Faults::default()
    };
    match fx.core().recover(&faults) {
        Err(CoreError::InjectedCrash(2)) => {}
        other => panic!("expected a crash inside recovery: {other:?}"),
    }
    assert_eq!(fx.read(PATH), core_text());
    assert_eq!(fx.git_ref(PUBLISHED_REF).as_deref(), Some(head.as_str()));
    assert_ne!(fx.git_ref(SETTLED_REF).as_deref(), Some(head.as_str()));
    let second = recover(&fx);
    assert!(!second.fast_path);
    assert!(second.published.is_empty(), "nothing is published twice");
    assert!(second.kept.is_empty());
    assert_eq!(second.ledger_restored, ["req-twice"]);
    assert_settled(&fx, "req-twice", &head);
    let third = recover(&fx);
    assert!(third.fast_path);
    assert!(third.core_commits.is_empty());
}

#[test]
fn two_recoveries_in_a_row_are_idempotent() {
    let fx = Fixture::corpus(&[]);
    let head = crash_after(&fx, "req-idem", 9);
    let first = recover(&fx);
    assert!(!first.fast_path);
    let dump = sb_core::index::logical_dump(&fx.db(sb_core::storage::Db::Search)).unwrap();
    let second = recover(&fx);
    assert!(second.fast_path);
    assert_eq!(
        sb_core::index::logical_dump(&fx.db(sb_core::storage::Db::Search)).unwrap(),
        dump
    );
    assert_settled(&fx, "req-idem", &head);
}

#[test]
fn an_intervening_human_commit_is_reconciled() {
    let fx = Fixture::corpus(&[]);
    let core_head = crash_after(&fx, "req-human", 8);
    // A person commits another note on top of the unpublished Core commit.
    let other = "Notes/human-note.md";
    fx.edit(other, &note("Human Note", "Committed by a person."));
    fx.git(&["add", other]);
    fx.git(&[
        "commit",
        "-q",
        "--no-gpg-sign",
        "-m",
        "A person's note",
        "--",
        other,
    ]);
    let head = fx.head();
    assert_ne!(head, core_head);
    let report = recover(&fx);
    assert_eq!(report.core_commits, std::slice::from_ref(&core_head));
    assert_eq!(report.published, [PATH]);
    assert_eq!(report.ledger_restored, ["req-human"]);
    assert_eq!(fx.read(PATH), core_text());
    assert_eq!(fx.git_ref(PUBLISHED_REF).as_deref(), Some(head.as_str()));
    assert_eq!(fx.git_ref(SETTLED_REF).as_deref(), Some(head.as_str()));
    assert_eq!(fx.indexed_commit(), head);
    assert_eq!(fx.ledger("req-human").unwrap().1, core_head);
    assert_eq!(fx.git(&["status", "--porcelain"]), "");
    let indexed: i64 = fx
        .db(sb_core::storage::Db::Search)
        .query_row("SELECT count(*) FROM notes WHERE path = ?1", [other], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(indexed, 1);
}

#[test]
fn recovery_keeps_what_a_person_staged() {
    let fx = Fixture::corpus(&[]);
    crash_after(&fx, "req-staged", 8);
    let human = note(
        "Foo and Bar Placeholders",
        "Staged by a person after the crash.",
    );
    fx.edit(PATH, &human);
    fx.git(&["add", PATH]);
    let report = recover(&fx);
    assert_eq!(report.kept, [PATH]);
    assert_eq!(report.index_kept, [PATH]);
    assert_eq!(fx.git(&["diff", "--cached", "--name-only"]).trim(), PATH);
    assert_eq!(fx.git(&["show", &format!(":{PATH}")]), human);
}

#[test]
fn a_turn_leaves_an_unrelated_staged_change_alone() {
    let fx = Fixture::corpus(&[]);
    let staged = "Notes/organization-chart.md";
    let staged_text = note("Organization Chart", "Staged, not committed.");
    fx.edit(staged, &staged_text);
    fx.git(&["add", staged]);
    let out = fx.write(&request(
        "req-dirty-index",
        vec![put(PATH, Some(fx.rev(PATH)), &core_text())],
    ));
    committed(&out);
    assert_eq!(fx.git(&["diff", "--cached", "--name-only"]).trim(), staged);
    assert_eq!(fx.git(&["show", &format!(":{staged}")]), staged_text);
    assert_eq!(fx.git(&["show", &format!(":{PATH}")]), core_text());
    // The commit did not take the staged change.
    assert!(
        !fx.git(&["show", &format!("HEAD:{staged}")])
            .contains("Staged, not committed.")
    );
}

#[test]
fn recovery_publishes_multiple_unpublished_core_commits_on_the_same_path() {
    let fx = Fixture::corpus(&[]);
    let initial = fx.read(PATH);
    let base = fx.head();
    let first = note("Foo and Bar Placeholders", "First unpublished Core commit.");
    let second = note(
        "Foo and Bar Placeholders",
        "Second unpublished Core commit.",
    );
    // Commit first then second through Core, then simulate a host where neither reached disk.
    let out1 = fx.write(&request(
        "req-multi-1",
        vec![put(PATH, Some(fx.rev(PATH)), &first)],
    ));
    let c1 = committed(&out1).commit_sha.clone();
    let out2 = fx.write(&request(
        "req-multi-2",
        vec![put(PATH, Some(fx.rev(PATH)), &second)],
    ));
    let c2 = committed(&out2).commit_sha.clone();
    assert_ne!(c1, c2);
    // Reset disk, index, and recovery refs back to base while HEAD remains at c2.
    fx.edit(PATH, &initial);
    fx.git(&["add", PATH]);
    fx.git(&["update-ref", PUBLISHED_REF, &base]);
    fx.git(&["update-ref", SETTLED_REF, &base]);
    fx.db(sb_core::storage::Db::State)
        .execute("DELETE FROM request_ledger", [])
        .unwrap();
    fx.db(sb_core::storage::Db::State)
        .execute("DELETE FROM meta WHERE key = 'settled_commit'", [])
        .unwrap();

    let report = recover(&fx);
    assert_eq!(report.published, [PATH], "{report:?}");
    assert!(report.kept.is_empty(), "{report:?}");
    assert!(report.held_saves.is_empty(), "{report:?}");
    assert_eq!(fx.read(PATH), second);
    assert_settled(&fx, "req-multi-2", &c2);
}

#[test]
fn recovery_closes_followups_when_state_checkpoint_lags_settled_ref() {
    let fx = Fixture::corpus(&[]);
    let updated = note("Foo and Bar Placeholders", "Committed after a refusal.");
    let out = fx.write(&request(
        "req-lag-settle",
        vec![put(PATH, Some(fx.rev(PATH)), &updated)],
    ));
    let head = committed(&out).commit_sha.clone();
    // Simulate a restored state.sqlite whose settled_commit lags SETTLED_REF and still has an
    // open followup for PATH under the turn's session.
    let state = fx.db(sb_core::storage::Db::State);
    state
        .execute("DELETE FROM meta WHERE key = 'settled_commit'", [])
        .unwrap();
    state
        .execute(
            "INSERT INTO followups(session, boot_id, pid, process_start_time, path, request_id, \
                 code, next_step, state, reason, created_at, closed_at) \
             VALUES (?1, 'persistent', NULL, NULL, ?2, 'req-earlier', 'stale', 'Retry.', \
                 'open', NULL, 100.0, NULL)",
            rusqlite::params![fx.ctx().session.session, PATH],
        )
        .unwrap();
    drop(state);

    let report = recover(&fx);
    assert!(!report.fast_path);
    assert_eq!(report.head, head);
    let open: i64 = fx
        .db(sb_core::storage::Db::State)
        .query_row(
            "SELECT count(*) FROM followups WHERE path = ?1 AND state = 'open'",
            [PATH],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        open, 0,
        "lagging settlement must close the commit's followups"
    );
}

fn person(fx: &Fixture, args: &[&str]) {
    let mut all = vec![
        "-c",
        "user.name=Person",
        "-c",
        "user.email=person@example.invalid",
    ];
    all.extend_from_slice(args);
    fx.git(&all);
}

fn new_note(id: &str, path: &str, title: &str) -> sb_core::turn::WriteRequest {
    request(
        id,
        vec![put(path, None, &note(title, "Written through Core."))],
    )
}

#[test]
fn an_amended_core_commit_is_rebound_and_writes_continue() {
    let fx = Fixture::corpus(&[]);
    let one = new_note("req-amend-one", "Notes/amend-one.md", "Amend One");
    let first = committed(&fx.write(&one)).commit_sha.clone();
    person(
        &fx,
        &["commit", "-q", "--amend", "--no-edit", "--no-gpg-sign"],
    );
    let amended = fx.head();
    assert_ne!(amended, first);
    let two = new_note("req-amend-two", "Notes/amend-two.md", "Amend Two");
    let second = committed(&fx.write(&two)).commit_sha.clone();
    assert_eq!(fx.head(), second);
    assert_eq!(
        fx.ledger("req-amend-one").map(|(_, c)| c).as_deref(),
        Some(amended.as_str())
    );
    let out = fx.write(&one);
    let again = committed(&out);
    assert!(again.replayed);
    assert_eq!(again.commit_sha, amended);
    let report = recover(&fx);
    assert!(report.unfinished.is_empty(), "{report:?}");
}

#[test]
fn a_rebased_core_commit_is_rebound_and_writes_continue() {
    let fx = Fixture::corpus(&[]);
    let base = fx.head();
    let one = new_note("req-rebase-one", "Notes/rebase-one.md", "Rebase One");
    committed(&fx.write(&one));
    // Another machine's edit, then `git pull --rebase` replays the Core commit on top of it.
    fx.git(&["checkout", "-q", "-b", "upstream", &base]);
    fx.edit(
        PATH,
        &note("Foo and Bar Placeholders", "Edited on another machine."),
    );
    let upstream = fx.human_commit("Edit on another machine");
    fx.git(&["checkout", "-q", "main"]);
    person(&fx, &["rebase", "-q", "upstream"]);
    let rebased = fx.head();
    assert_eq!(fx.git(&["rev-parse", "HEAD~1"]).trim(), upstream);
    let two = new_note("req-rebase-two", "Notes/rebase-two.md", "Rebase Two");
    committed(&fx.write(&two));
    assert_eq!(
        fx.ledger("req-rebase-one").map(|(_, c)| c).as_deref(),
        Some(rebased.as_str())
    );
    assert!(committed(&fx.write(&one)).replayed);
}

#[test]
fn a_discarded_core_commit_leaves_the_ledger_and_a_resend_lands_again() {
    let fx = Fixture::corpus(&[]);
    let gamma = new_note("req-reset-gamma", "Notes/reset-gamma.md", "Reset Gamma");
    committed(&fx.write(&gamma));
    fx.git(&["reset", "-q", "--hard", "HEAD~1"]);
    assert!(!fx.exists("Notes/reset-gamma.md"));
    let report = recover(&fx);
    assert!(report.unfinished.is_empty(), "{report:?}");
    assert_eq!(report.ledger_dropped, vec!["req-reset-gamma".to_owned()]);
    assert_eq!(fx.ledger("req-reset-gamma"), None);
    let out = fx.write(&gamma);
    let again = committed(&out);
    // Applied again as a new write (the fixture's fixed dates may repeat the old SHA).
    assert!(!again.replayed);
    assert_eq!(fx.head(), again.commit_sha);
    assert!(fx.exists("Notes/reset-gamma.md"));
    assert_eq!(
        fx.ledger("req-reset-gamma").map(|(_, c)| c),
        Some(again.commit_sha.clone())
    );
}

#[test]
fn a_core_commit_on_another_branch_keeps_its_ledger_row() {
    let fx = Fixture::corpus(&[]);
    let base = fx.head();
    let side = new_note("req-branch-side", "Notes/branch-side.md", "Branch Side");
    let commit = committed(&fx.write(&side)).commit_sha.clone();
    fx.git(&["checkout", "-q", "-b", "elsewhere", &base]);
    let report = recover(&fx);
    assert!(report.unfinished.is_empty(), "{report:?}");
    assert!(report.ledger_dropped.is_empty(), "{report:?}");
    assert_eq!(fx.ledger("req-branch-side").map(|(_, c)| c), Some(commit));
}

#[test]
fn a_resend_never_replays_a_commit_a_deleted_branch_took_away() {
    let fx = Fixture::corpus(&[]);
    fx.git(&["checkout", "-q", "-b", "side"]);
    let side = new_note("req-gone-side", "Notes/gone-side.md", "Gone Side");
    let lost = committed(&fx.write(&side)).commit_sha.clone();
    // Back on main, a later write settles the switch while `side` still holds the commit.
    fx.git(&["checkout", "-q", "main"]);
    committed(&fx.write(&new_note(
        "req-gone-main",
        "Notes/gone-main.md",
        "Gone Main",
    )));
    assert_eq!(fx.ledger("req-gone-side").map(|(_, c)| c), Some(lost));
    // The person deletes the branch. The resend lands again instead of replaying a receipt for
    // a commit the Vault history no longer holds.
    fx.git(&["branch", "-q", "-D", "side"]);
    let out = fx.write(&side);
    let again = committed(&out);
    assert!(!again.replayed);
    assert_eq!(fx.head(), again.commit_sha);
    assert!(fx.exists("Notes/gone-side.md"));
    assert_eq!(
        fx.ledger("req-gone-side").map(|(_, c)| c),
        Some(again.commit_sha.clone())
    );
}

/// A crash leaves the old bytes and the old Git index in place; a person who then commits
/// something else takes the old entries from that index and undoes the write without knowing.
/// The replay of the request and `health` both say so, once.
#[test]
fn a_commit_that_undid_a_crashed_write_is_reported() {
    for all in [false, true] {
        let fx = Fixture::corpus(&[]);
        let first = note("First", "An earlier write settles the refs.");
        committed(&fx.write(&request(
            "req-first",
            vec![put("Notes/first.md", None, &first)],
        )));
        let old = fx.read(PATH);
        let req = request(
            "req-undone",
            vec![put(PATH, Some(fx.rev(PATH)), &core_text())],
        );
        let mut ctx = fx.ctx();
        ctx.faults.crash_after = Some(8);
        assert!(fx.core().write(&req, &ctx).is_err());
        let lost = fx.head();
        fx.edit("Notes/human.md", &note("Human", "Written by a person."));
        fx.git(&["add", if all { "-A" } else { "Notes/human.md" }]);
        fx.git(&["commit", "-q", "--no-gpg-sign", "-m", "person"]);
        let person = fx.head();
        assert_eq!(
            fx.git(&["show", &format!("HEAD:{PATH}")]),
            old,
            "the write is gone"
        );

        let out = fx.write(&req);
        let replay = committed(&out);
        assert!(replay.replayed);
        assert_eq!(replay.commit_sha, lost);
        let [save] = replay.held_saves.as_slice() else {
            panic!("one undone write: {:?}", replay.held_saves);
        };
        assert_eq!((save.path.as_str(), save.commit.as_str()), (PATH, &*lost));
        assert!(save.detail.contains(&person[..7]), "{}", save.detail);
        assert!(replay.advisories.iter().any(|a| a.code == "held_save"));
        let held = fx.core().held_dir();
        assert_eq!(
            std::fs::read_to_string(held.parent().unwrap().join(&save.held)).unwrap(),
            core_text()
        );
        let health = sb_core::health::health_with(
            &fx.options(),
            &sb_core::view::Settings::default(),
            None,
            0.0,
        )
        .unwrap();
        assert!(
            health
                .errors
                .iter()
                .any(|f| f.kind == "held_save" && f.paths == [PATH]),
            "{:?}",
            health.errors
        );
        // Nothing is recorded twice.
        recover(&fx);
        assert_eq!(held_saves(&held).len(), 1);
    }
}

/// An edit a person makes and commits after a write was on disk is theirs: recovery of a crash
/// in a later step reports nothing.
#[test]
fn a_later_edit_of_a_published_write_is_no_lost_write() {
    let fx = Fixture::corpus(&[]);
    let first = note("First", "An earlier write settles the refs.");
    committed(&fx.write(&request(
        "req-first",
        vec![put("Notes/first.md", None, &first)],
    )));
    crash_after(&fx, "req-edited", 9);
    fx.edit(PATH, &note("Foo and Bar Placeholders", "Edited on top."));
    fx.human_commit("person");
    let report = recover(&fx);
    assert!(report.held_saves.is_empty(), "{:?}", report.held_saves);
}

/// A fresh clone has no `refs/second-brain`: a walk of the whole history takes no old edit for a
/// lost write.
#[test]
fn a_vault_without_refs_reports_no_undone_write() {
    let fx = Fixture::corpus(&[]);
    committed(&fx.write(&request(
        "req-old",
        vec![put(PATH, Some(fx.rev(PATH)), &core_text())],
    )));
    fx.edit(PATH, &note("Foo and Bar Placeholders", "Edited later."));
    fx.human_commit("person");
    for name in [PUBLISHED_REF, SETTLED_REF] {
        fx.git(&["update-ref", "-d", name]);
    }
    let report = recover(&fx);
    assert_eq!(report.core_commits.len(), 1);
    assert!(report.held_saves.is_empty(), "{:?}", report.held_saves);
}

/// A person takes the destination of a move while the process is dead: the document stays at its
/// source, as it does when the turn itself meets the save.
#[test]
fn a_recovered_move_keeps_the_source_when_the_destination_is_taken() {
    let from = "Notes/travels.md";
    let fx = Fixture::corpus(&[(from, &note("Travels", "Moved while the process died."))]);
    let text = fx.read(from);
    let to = "Notes/moved.md";
    let req = request(
        "req-move",
        vec![sb_core::turn::Change::Move {
            path: from.into(),
            to: to.into(),
            revision: fx.rev(from),
        }],
    );
    let mut ctx = fx.ctx();
    ctx.faults.crash_after = Some(8);
    match fx.core().write(&req, &ctx) {
        Err(CoreError::InjectedCrash(8)) => {}
        other => panic!("expected a crash: {other:?}"),
    }
    fx.edit(to, "a person's note\n");
    let report = recover(&fx);
    assert_eq!(fx.read(to), "a person's note\n");
    assert_eq!(fx.read(from), text, "the document is still somewhere");
    assert_eq!(report.kept, [to, from]);
}

/// `grep.patternType` of the owner decides how `git log --author` reads its pattern: recovery
/// finds the Core commits whatever it says.
#[test]
fn recovery_finds_its_commits_under_any_pattern_type() {
    for kind in ["fixed", "perl", "extended"] {
        let fx = Fixture::corpus(&[]);
        fx.git(&["config", "grep.patternType", kind]);
        let head = crash_after(&fx, "req-pattern", 8);
        let report = recover(&fx);
        assert_eq!(report.core_commits, [head], "{kind}");
        assert_eq!(fx.read(PATH), core_text(), "{kind}");
    }
}

/// Directory permissions do not stop root.
fn root_user() -> bool {
    std::fs::metadata("/proc/self").is_ok_and(|m| std::os::unix::fs::MetadataExt::uid(&m) == 0)
}

/// Takes away or gives back the right to change a folder.
fn set_mode(fx: &Fixture, folder: &str, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(fx.path(folder), std::fs::Permissions::from_mode(mode)).unwrap();
}

fn health_errors(fx: &Fixture) -> Vec<sb_core::health::Finding> {
    let settings = sb_core::view::Settings::default();
    sb_core::health::health_with(&fx.options(), &settings, None, 0.0)
        .unwrap()
        .errors
}

/// Runs a request that commits and dies before it publishes anything.
fn commit_only(fx: &Fixture, req: &sb_core::turn::WriteRequest) {
    let mut ctx = fx.ctx();
    ctx.faults.crash_after = Some(8);
    match fx.core().write(req, &ctx) {
        Err(CoreError::InjectedCrash(8)) => {}
        other => panic!("expected a crash: {other:?}"),
    }
}

const SHUT: &str = "Devices/workstation";
const DEEP: &str = "Devices/workstation/fan-curve.md";

/// A write whose file cannot be put in place is no edit of a person. The refusal of the next
/// write and Health say so; when someone commits the old file all the same, the write stays held.
#[test]
fn a_commit_of_the_old_file_does_not_drop_an_unpublished_write() {
    if root_user() {
        return;
    }
    // The commit is met by the next write of anyone, or by the explicit command.
    for explicit in [false, true] {
        let fx = Fixture::corpus(&[(DEEP, &note("Fan Curve", "Quiet below 60 degrees."))]);
        let (old, text) = (fx.read(DEEP), note("Fan Curve", "Quiet below 70 degrees."));
        let req = request("req-shut", vec![put(DEEP, Some(fx.rev(DEEP)), &text)]);
        commit_only(&fx, &req);
        set_mode(&fx, SHUT, 0o555);
        recover(&fx);
        let next = fx.write(&request(
            "req-next",
            vec![put(DEEP, Some(fx.rev(DEEP)), &note("Fan Curve", "80."))],
        ));
        let health = health_errors(&fx);
        set_mode(&fx, SHUT, 0o755);
        let next = refusal(&next);
        assert_eq!(
            (next.code.as_str(), &*next.paths),
            ("busy", &[DEEP.to_owned()][..])
        );
        assert!(next.detail.contains("not in place yet"), "{next:?}");
        assert!(
            next.next_step.contains("Nobody should commit") && next.next_step.contains("recover"),
            "{next:?}"
        );
        let of_it: Vec<_> = health
            .iter()
            .filter(|f| f.paths == [DEEP])
            .map(|f| &*f.kind)
            .collect();
        assert_eq!(of_it, ["held_save"], "no word of an edit to commit");

        // Someone commits what `git status` shows: Git and the disk hold the old text again.
        let by = fx.human_commit("everything that differs");
        let told = if explicit {
            recover(&fx).held_saves
        } else {
            committed(&fx.write(&new_note("req-other", "Notes/other.md", "Other")));
            held_saves(&fx.core().held_dir())
        };
        let [save] = held_saves(&fx.core().held_dir()).try_into().expect("held");
        assert_eq!(told, std::slice::from_ref(&save));
        assert!(
            !save.unpublished && save.detail.contains(&by[..7]),
            "{save:?}"
        );
        let bytes = fx.root().join(".git").join(&save.held);
        assert_eq!(std::fs::read_to_string(bytes).unwrap(), text);
        assert_eq!(fx.read(DEEP), old);
        // Once told it stays told, and a write that knows the document goes on.
        assert!(recover(&fx).held_saves.is_empty());
        let after = note("Fan Curve", "Quiet below 90 degrees.");
        committed(&fx.write(&request(
            "req-after",
            vec![put(DEEP, Some(fx.rev(DEEP)), &after)],
        )));
        assert_eq!(held_saves(&fx.core().held_dir()), [save]);
    }
}

/// The held record goes without a word when a later write was built on the one it holds.
#[test]
fn a_write_put_in_place_by_hand_leaves_no_record_behind() {
    if root_user() {
        return;
    }
    let fx = Fixture::corpus(&[(DEEP, &note("Fan Curve", "Quiet below 60 degrees."))]);
    let text = note("Fan Curve", "Quiet below 70 degrees.");
    commit_only(
        &fx,
        &request("req-shut", vec![put(DEEP, Some(fx.rev(DEEP)), &text)]),
    );
    set_mode(&fx, SHUT, 0o555);
    recover(&fx);
    set_mode(&fx, SHUT, 0o755);
    fx.edit(DEEP, &text);
    let next = note("Fan Curve", "Quiet below 80 degrees.");
    committed(&fx.write(&request(
        "req-next",
        vec![put(DEEP, Some(fx.rev(DEEP)), &next)],
    )));
    let report = recover(&fx);
    assert!(report.held_saves.is_empty() && report.published.is_empty());
    assert!(held_saves(&fx.core().held_dir()).is_empty());
    assert_eq!(fx.read(DEEP), next);
}

/// The second half of a move follows the first: once the destination can be published, the source
/// goes, unless a person saved it meanwhile.
#[test]
fn a_move_published_later_leaves_no_copy_at_its_source() {
    if root_user() {
        return;
    }
    let (from, to) = ("Notes/travels.md", "Devices/workstation/travels.md");
    for edited in [false, true] {
        let fx = Fixture::corpus(&[
            (from, &note("Travels", "Moved to a folder that was shut.")),
            (DEEP, &note("Fan Curve", "Quiet below 60 degrees.")),
        ]);
        let text = fx.read(from);
        commit_only(
            &fx,
            &request(
                "req-move",
                vec![Change::Move {
                    path: from.into(),
                    to: to.into(),
                    revision: fx.rev(from),
                }],
            ),
        );
        set_mode(&fx, SHUT, 0o555);
        let shut = recover(&fx);
        let health = health_errors(&fx);
        set_mode(&fx, SHUT, 0o755);
        assert_eq!(shut.kept, [to, from]);
        assert_eq!(fx.read(from), text, "the document is still somewhere");
        assert!(
            !health.iter().any(|f| f.kind == "uncommitted"),
            "{health:?}"
        );
        if edited {
            fx.edit(from, "# Travels\n\nSaved by a person.\n");
        }
        let report = recover(&fx);
        assert_eq!(fx.read(to), text);
        if edited {
            assert_eq!(report.published, [to]);
            assert_eq!(fx.read(from), "# Travels\n\nSaved by a person.\n");
            assert_eq!(report.held_saves.len(), 1);
        } else {
            assert_eq!(report.published, [to, from]);
            assert!(!fx.exists(from), "no copy is left");
            assert!(held_saves(&fx.core().held_dir()).is_empty());
            assert_settled(&fx, "req-move", &fx.head());
        }
    }
}

/// A swap that a crash left in a folder Core may no longer change waits by itself: other writes
/// go on, the person's save it displaced is named, and it goes back once the folder opens.
#[test]
fn a_swap_in_a_shut_folder_stops_no_other_write() {
    if root_user() {
        return;
    }
    let saved = "# Fan Curve\n\nSaved by a person in the window.\n";
    let fx = Fixture::corpus(&[(DEEP, &note("Fan Curve", "Quiet below 60 degrees."))]);
    let text = note("Fan Curve", "Quiet below 70 degrees.");
    let mut ctx = fx.ctx();
    ctx.faults.concurrent_save = Some((DEEP.into(), saved.into()));
    ctx.faults.crash_after_swap = true;
    let req = request("req-swap", vec![put(DEEP, Some(fx.rev(DEEP)), &text)]);
    assert!(fx.core().write(&req, &ctx).is_err());
    set_mode(&fx, SHUT, 0o555);
    let other = fx.write(&new_note("req-other", "Notes/other.md", "Other"));
    let report = recover(&fx);
    let health = health_errors(&fx);
    set_mode(&fx, SHUT, 0o755);
    assert!(committed(&other).pending.is_empty());
    assert!(report.unfinished.is_empty(), "{:?}", report.unfinished);
    assert!(
        matches!(&report.waiting[..], [one] if one.starts_with(DEEP)),
        "{:?}",
        report.waiting
    );
    assert!(
        health
            .iter()
            .any(|f| f.kind == "held_save" && f.paths == [DEEP] && f.detail.contains("person's")),
        "{health:?}"
    );
    assert_eq!(fx.read(DEEP), text, "Core's bytes still stand there");

    let report = recover(&fx);
    assert_eq!(report.restored, [DEEP]);
    assert!(report.waiting.is_empty());
    assert_eq!(fx.read(DEEP), saved);
}

/// A path that stopped being publishable after its commit is held alone: other writes go on, and
/// the explicit command publishes it once the cause is gone.
#[test]
fn a_path_that_cannot_be_published_stops_only_itself() {
    use std::os::unix::fs::PermissionsExt;
    if root_user() {
        return;
    }
    let deep = "Devices/workstation/fan-curve.md";
    let fx = Fixture::corpus(&[(deep, &note("Fan Curve", "Quiet below 60 degrees."))]);
    let text = note("Fan Curve", "Quiet below 70 degrees.");
    let req = request("req-shut", vec![put(deep, Some(fx.rev(deep)), &text)]);
    let mut ctx = fx.ctx();
    ctx.faults.crash_after = Some(8);
    assert!(fx.core().write(&req, &ctx).is_err());
    let folder = fx.path("Devices/workstation");
    let shut = |mode| {
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    shut(0o555);
    let other = fx.write(&new_note("req-other", "Notes/other.md", "Other"));
    let again = fx.write(&request(
        "req-again",
        vec![put(deep, Some(fx.rev(deep)), &text)],
    ));
    let stuck = recover(&fx);
    shut(0o755);
    assert!(committed(&other).pending.is_empty());
    assert_eq!(fx.read("Notes/other.md").lines().next(), Some("# Other"));
    // The path itself takes no write: its bytes on disk are not the ones in Git.
    assert_eq!(refusal(&again).code.as_str(), "busy");
    assert!(stuck.published.is_empty() && stuck.unfinished.is_empty());
    let [save] = held_saves(&fx.core().held_dir())
        .try_into()
        .expect("one held path");
    assert!(save.unpublished && save.path == deep, "{save:?}");

    let report = recover(&fx);
    assert_eq!(report.published, [deep]);
    assert!(report.reindexed);
    assert_eq!(fx.read(deep), text);
    assert!(held_saves(&fx.core().held_dir()).is_empty());
    assert_settled(&fx, "req-other", &fx.head());
}
