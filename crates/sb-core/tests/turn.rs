//! The 12-step write turn: commits, replays, refusals, rewrites, publication races and lock
//! contention.

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Barrier};
use std::time::Duration;

use sb_core::documents::ApprovalKind;
use sb_core::git::{CORE_EMAIL, PUBLISHED_REF, SETTLED_REF, trailers};
use sb_core::lock::WriterLock;
use sb_core::proposals::{ProposeOutcome, approve_proposal, propose_manual};
use sb_core::storage::Db;
use sb_core::turn::{
    Approval, ApprovedVia, Change, Core, Outcome, RefusalCode, TRAILER_KEYS, WriteRequest,
    held_saves,
};
use support::*;

fn followup(fx: &Fixture, path: &str) -> Option<(String, String)> {
    fx.db(Db::State)
        .query_row(
            "SELECT state, code FROM followups WHERE session = 'test-session' AND path = ?1",
            [path],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()
}

#[test]
fn a_clean_write_commits_publishes_indexes_and_settles() {
    let fx = Fixture::corpus(&[]);
    let metrics = fx.db(Db::Metrics);
    let text = note("New Fact", "Core writes this note through one atomic turn.");
    let mut req = request("req-clean", vec![put("Notes/new-fact.md", None, &text)]);
    req.observed = Some("2026-11-28".into());
    req.sources = vec!["Notes/search-glossary.md".into()];
    let out = fx.write(&req);
    let receipt = committed(&out);
    assert!(!receipt.replayed);
    assert!(receipt.pending.is_empty(), "{:?}", receipt.pending);
    assert_eq!(receipt.changed_paths, ["Notes/new-fact.md"]);
    assert_eq!(receipt.input_digest, req.input_digest());
    assert_eq!(fx.read("Notes/new-fact.md"), text);
    let head = fx.head();
    assert_eq!(receipt.commit_sha, head);
    assert_eq!(fx.git_ref(PUBLISHED_REF).as_deref(), Some(head.as_str()));
    assert_eq!(fx.git_ref(SETTLED_REF).as_deref(), Some(head.as_str()));
    assert_eq!(fx.indexed_commit(), head);
    assert_eq!(
        fx.ledger("req-clean"),
        Some((req.input_digest(), head.clone()))
    );
    // Identity and trailers.
    let author = fx.git(&["log", "-1", "--format=%an <%ae>|%cn <%ce>"]);
    assert_eq!(
        author.trim(),
        format!("Second Brain Core <{CORE_EMAIL}>|Second Brain Core <{CORE_EMAIL}>")
    );
    let message = fx.git(&["log", "-1", "--format=%B"]);
    let t: BTreeMap<String, String> = trailers(&message).into_iter().collect();
    assert_eq!(t["Request-Id"], "req-clean");
    assert_eq!(t["Input-Digest"], format!("sha256:{}", req.input_digest()));
    assert_eq!(t["Session"], "test-session");
    assert_eq!(t["Reason"], req.reason);
    assert_eq!(t["Observed"], "2026-11-28");
    assert_eq!(t["Sources"], "[\"Notes/search-glossary.md\"]");
    assert!(t.keys().all(|k| TRAILER_KEYS.contains(&k.as_str())));
    // The working tree and the real index agree with HEAD.
    assert_eq!(fx.git(&["status", "--porcelain"]), "");
    // The note is in the index and counted in metrics.
    let indexed: String = fx
        .db(Db::Search)
        .query_row(
            "SELECT revision FROM notes WHERE path = 'Notes/new-fact.md'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(indexed, fx.rev("Notes/new-fact.md"));
    let writes: i64 = metrics
        .query_row(
            "SELECT write_count FROM note_stats WHERE path = 'Notes/new-fact.md'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(writes, 1);
}

#[test]
fn replay_comes_before_revision_checks_and_conflicts_are_refused() {
    let fx = Fixture::corpus(&[]);
    let metrics = fx.db(Db::Metrics);
    let req = request(
        "req-replay",
        vec![put(
            "Notes/replayed.md",
            None,
            &note("Replayed", "Same input twice."),
        )],
    );
    let first = fx.write(&req);
    let first = committed(&first).clone();
    // The same request again: its `revision: null` is stale now, but the ledger answers first.
    let again = fx.write(&req);
    let again = committed(&again);
    assert!(again.replayed);
    assert_eq!(again.commit_sha, first.commit_sha);
    assert_eq!(again.changed_paths, first.changed_paths);
    // Metrics count the write once.
    let writes: i64 = metrics
        .query_row(
            "SELECT write_count FROM note_stats WHERE path = 'Notes/replayed.md'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(writes, 1);
    // Same id, other input.
    let other = request(
        "req-replay",
        vec![put(
            "Notes/replayed.md",
            None,
            &note("Replayed", "Other input."),
        )],
    );
    let out = fx.write(&other);
    assert_eq!(refusal(&out).code, RefusalCode::RequestConflict);
    assert_eq!(fx.head(), first.commit_sha);
}

#[test]
fn manual_edit_is_refused_even_when_the_caller_read_the_dirty_bytes() {
    let fx = Fixture::corpus(&[]);
    let path = "Notes/foo-and-bar.md";
    let dirty = note("Foo and Bar Placeholders", "An edit saved in Obsidian.");
    fx.edit(path, &dirty);
    let req = request(
        "req-manual",
        vec![put(
            path,
            Some(fx.rev(path)),
            &note("Foo and Bar Placeholders", "Core's edit."),
        )],
    );
    let out = fx.write(&req);
    let r = refusal(&out);
    assert_eq!(r.code, RefusalCode::ManualEdit);
    assert_eq!(r.paths, [path]);
    assert_eq!(fx.read(path), dirty, "the person's bytes are untouched");
    assert_eq!(
        followup(&fx, path),
        Some(("open".into(), "manual_edit".into()))
    );
    // Once the person commits, the same change built on what they committed goes through and
    // closes the followup.
    fx.human_commit("Edit in Obsidian");
    let req = request(
        "req-manual-2",
        vec![put(
            path,
            Some(fx.rev(path)),
            &note("Foo and Bar Placeholders", "Core's edit."),
        )],
    );
    committed(&fx.write(&req));
    assert_eq!(followup(&fx, path).unwrap().0, "closed");
}

#[test]
fn a_staged_change_is_a_manual_edit_too() {
    let fx = Fixture::corpus(&[]);
    let path = "Notes/foo-and-bar.md";
    let original = fx.read(path);
    fx.edit(
        path,
        &note("Foo and Bar Placeholders", "Staged, not committed."),
    );
    fx.git(&["add", path]);
    fx.edit(path, &original);
    let out = fx.write(&request(
        "req-staged",
        vec![put(
            path,
            Some(fx.rev(path)),
            &note("Foo and Bar Placeholders", "x"),
        )],
    ));
    assert_eq!(refusal(&out).code, RefusalCode::ManualEdit);
}

#[test]
fn a_stale_revision_names_the_current_one() {
    let fx = Fixture::corpus(&[]);
    let path = "Notes/foo-and-bar.md";
    let out = fx.write(&request(
        "req-stale",
        vec![put(
            path,
            Some("0".repeat(64)),
            &note("Foo and Bar Placeholders", "x"),
        )],
    ));
    let r = refusal(&out);
    assert_eq!(r.code, RefusalCode::Stale);
    assert_eq!(r.current.get(path), Some(&Some(fx.rev(path))));
    // Creating over an existing file is stale as well.
    let out = fx.write(&request(
        "req-stale-2",
        vec![put(path, None, &note("Foo and Bar Placeholders", "x"))],
    ));
    assert_eq!(refusal(&out).code, RefusalCode::Stale);
}

#[test]
fn a_move_rewrites_inbound_links_even_inside_a_finished_slice() {
    let fx = Fixture::corpus(&[(FINISHED_SLICE, FINISHED_SLICE_TEXT)]);
    let from = "Notes/embedding-models.md";
    let to = "Notes/embedding-model-notes.md";
    let before_slice = fx.read(FINISHED_SLICE);
    let req = request(
        "req-move",
        vec![Change::Move {
            path: from.into(),
            to: to.into(),
            revision: fx.rev(from),
        }],
    );
    let out = fx.write(&req);
    let receipt = committed(&out);
    let rewritten: BTreeSet<&str> = receipt.rewritten.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(
        rewritten,
        BTreeSet::from([FINISHED_SLICE, "Notes/search-glossary.md"])
    );
    assert!(!fx.exists(from) && fx.exists(to));
    let slice = fx.read(FINISHED_SLICE);
    assert_eq!(
        slice,
        before_slice.replace(
            "[[Notes/embedding-models]]",
            "[[Notes/embedding-model-notes]]"
        )
    );
    assert!(
        fx.read("Notes/search-glossary.md")
            .contains("[[Notes/embedding-model-notes]]")
    );
    let message = fx.git(&["log", "-1", "--format=%B"]);
    assert!(message.contains(&format!("Moved: {from} -> {to}")));
    assert_eq!(fx.git(&["status", "--porcelain"]), "");
    // The index follows: no note at the old path, links resolve to the new one.
    let search = fx.db(Db::Search);
    let old: i64 = search
        .query_row("SELECT count(*) FROM notes WHERE path = ?1", [from], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(old, 0);
    let resolved: i64 = search
        .query_row(
            "SELECT count(*) FROM edges WHERE resolved_path = ?1",
            [to],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(resolved, 2);
}

#[test]
fn a_retirement_needs_approval_and_rewrites_to_the_successor() {
    let linker = "Notes/org-links.md";
    let fx = Fixture::corpus(&[(
        linker,
        "# Org Links\n\nWhere the chart lives: [[Notes/organization-chart]].\n",
    )]);
    let gone = "Notes/organization-chart.md";
    let successor = "Notes/foo-and-bar.md";
    let req = request(
        "req-retire",
        vec![Change::Delete {
            path: gone.into(),
            revision: fx.rev(gone),
            successor: Some(successor.into()),
        }],
    );
    let out = fx.write(&req);
    let r = refusal(&out);
    assert_eq!(r.code, RefusalCode::ApprovalRequired);
    assert_eq!(
        r.approvals.get(gone),
        Some(&BTreeSet::from([ApprovalKind::Deletion]))
    );
    assert!(fx.exists(gone));
    let mut ctx = fx.ctx();
    ctx.approval = Some(Approval {
        via: ApprovedVia::Tty,
        proposal_id: Some("prop-retire".into()),
        kinds: BTreeMap::from([(gone.to_owned(), BTreeSet::from([ApprovalKind::Deletion]))]),
        rewritten: vec![sb_core::turn::Rewritten {
            path: linker.into(),
            before: fx.rev(linker),
            after: sb_core::vault::revision(
                fx.read(linker)
                    .replace("[[Notes/organization-chart]]", "[[Notes/foo-and-bar]]")
                    .as_bytes(),
            ),
        }],
    });
    let out = fx.core().write(&req, &ctx).unwrap();
    committed(&out);
    assert!(!fx.exists(gone));
    assert!(fx.read(linker).contains("[[Notes/foo-and-bar]]"));
    let message = fx.git(&["log", "-1", "--format=%B"]);
    assert!(message.contains(&format!("Retired: {gone} -> {successor}")));
    assert!(message.contains("Approved: tty"));
    assert!(message.contains("Proposal-Id: prop-retire"));
}

#[test]
fn approval_not_needed_and_rule_changes() {
    let fx = Fixture::corpus(&[]);
    let mut ctx = fx.ctx();
    ctx.approval = Some(Approval {
        via: ApprovedVia::Ui,
        proposal_id: None,
        kinds: BTreeMap::new(),
        rewritten: vec![],
    });
    let req = request(
        "req-plain",
        vec![put(
            "Notes/plain.md",
            None,
            &note("Plain", "Nothing gated here."),
        )],
    );
    let out = fx.core().write(&req, &ctx).unwrap();
    assert_eq!(refusal(&out).code, RefusalCode::ApprovalNotNeeded);
    let rules = "Projects/acme-api/RULES.md";
    let out = fx.write(&request(
        "req-rules",
        vec![put(
            rules,
            Some(fx.rev(rules)),
            "# Acme API Rules\n\nProject-specific rules for the Acme API.\n\n## Releases\n\nTag after review.\n",
        )],
    ));
    let r = refusal(&out);
    assert_eq!(r.code, RefusalCode::ApprovalRequired);
    assert!(r.approvals[rules].contains(&ApprovalKind::RuleChange));
    assert_eq!(
        followup(&fx, rules),
        Some(("open".into(), "approval_required".into()))
    );
}

#[test]
fn judged_changes_are_refused_with_problems() {
    let fx = Fixture::corpus(&[]);
    let out = fx.write(&request(
        "req-judged",
        vec![put(
            "Notes/no-title.md",
            None,
            "Just text without a title.\n",
        )],
    ));
    let r = refusal(&out);
    assert_eq!(r.code, RefusalCode::Judged);
    assert!(
        r.problems
            .iter()
            .any(|p| p.code.as_str() == "title_missing")
    );
    let out = fx.write(&request(
        "req-oversize",
        vec![put(
            "Notes/huge.md",
            None,
            &note("Huge", &"word ".repeat(4_000)),
        )],
    ));
    let r = refusal(&out);
    assert!(
        r.problems
            .iter()
            .any(|p| p.code.as_str() == "size_exceeded")
    );
    assert!(!fx.exists("Notes/huge.md"));
}

fn sized_note(chars: usize) -> String {
    let mut text = note("Measurements", "");
    text.push_str(&"\u{b5}".repeat(chars - text.chars().count()));
    text
}

#[test]
fn existing_document_appends_share_a_fixed_grace_ceiling() {
    let path = "Notes/measurements.md";
    let fx = Fixture::corpus(&[(path, &sized_note(15_500))]);
    let append = |id, size| request(id, vec![put(path, Some(fx.rev(path)), &sized_note(size))]);
    let out = fx.write(&append("first-append", 16_300));
    let receipt = committed(&out);
    assert!(receipt.pending.is_empty());
    assert_eq!(receipt.advisories.len(), 1);
    let notice = &receipt.advisories[0];
    assert_eq!(notice.code, "doc_soft_limit");
    for part in [
        "16300",
        "max_doc_chars (16000)",
        "grace band (up to 20000)",
        "organize",
        "audit",
    ] {
        assert!(notice.detail.contains(part), "{}", notice.detail);
    }
    assert_eq!(followup(&fx, path), None);
    let health =
        sb_core::health::health_read_only(&fx.options(), &Default::default(), None, 0.).unwrap();
    assert!(health.errors.iter().all(|f| f.paths != [path]));
    let advisory = health
        .advisories
        .iter()
        .find(|f| f.paths == [path] && f.kind == "doc_soft_limit")
        .unwrap();
    assert_eq!(
        format!("{} {}", advisory.detail, advisory.next_step),
        notice.detail
    );

    // Both proposal evaluation and the approved write judge the whole resulting document.
    let core = fx.core();
    let next = append("reviewed-append", 18_000);
    let proposal = propose_manual(&core, &next, &fx.ctx().session).unwrap();
    assert!(
        matches!(proposal, ProposeOutcome::Proposed(_)),
        "{proposal:?}"
    );
    let out = approve_proposal(&core, &next.request_id, ApprovedVia::Tty).unwrap();
    assert!(committed(&out).pending.is_empty());
    committed(&fx.write(&append("at-ceiling", 20_000)));
    assert_eq!(
        followup(&fx, path),
        Some(("closed".into(), "approval_required".into()))
    );
    let out = fx.write(&append("past-ceiling", 20_001));
    let problems = &refusal(&out).problems;
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0].code.as_str(), "size_exceeded");
    assert_eq!(problems[0].detail, "20,001 characters, over 20,000");
    assert_eq!(fx.read(path).chars().count(), 20_000);
    let blank = fx.write(&request(
        "blank-past-ceiling",
        vec![put(path, Some(fx.rev(path)), &" ".repeat(20_001))],
    ));
    assert!(
        refusal(&blank)
            .problems
            .iter()
            .any(|p| p.code.as_str() == "size_exceeded")
    );
}

#[test]
fn a_new_document_is_capped_and_an_oversized_document_can_shrink() {
    let path = "Notes/oversized.md";
    let fx = Fixture::corpus(&[(path, &sized_note(21_000))]);
    let fresh = "Notes/new-measurements.md";
    let out = fx.write(&request(
        "new-measurements",
        vec![put(fresh, None, &sized_note(16_300))],
    ));
    let problems = &refusal(&out).problems;
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0].code.as_str(), "size_exceeded");
    assert_eq!(problems[0].detail, "16,300 characters, over 16,000");
    assert!(!fx.exists(fresh));

    let out = fx.write(&request(
        "shrink",
        vec![put(path, Some(fx.rev(path)), &sized_note(20_500))],
    ));
    assert!(committed(&out).pending.is_empty());
    assert_eq!(fx.read(path).chars().count(), 20_500);
    assert_eq!(followup(&fx, path), None);
    let moved = "Notes/repaired.md";
    let out = fx.write(&request(
        "move-repaired",
        vec![Change::Move {
            path: path.into(),
            to: moved.into(),
            revision: fx.rev(path),
        }],
    ));
    assert!(committed(&out).pending.is_empty());
    assert_eq!(fx.read(moved).chars().count(), 20_500);
}

#[test]
fn a_write_that_breaks_an_anchor_is_refused_and_one_that_heals_it_commits() {
    let fx = Fixture::corpus(&[]);
    // Outbound: a new note links to a heading its target does not have.
    let out = fx.write(&request(
        "req-anchor-out",
        vec![put(
            "Notes/anchored.md",
            None,
            &note("Anchored", "See [[Notes/embedding-models#Nowhere]]."),
        )],
    ));
    let r = refusal(&out);
    assert_eq!(r.code, RefusalCode::Judged);
    assert_eq!(r.problems.len(), 1, "{:?}", r.problems);
    assert_eq!(r.problems[0].code.as_str(), "broken_anchor");
    assert_eq!(
        r.problems[0].constraint.as_deref(),
        Some("Notes/embedding-models#Nowhere")
    );
    assert!(!fx.exists("Notes/anchored.md"));
    // Inbound: renaming a heading another note links to.
    let headings = "Notes/repeated-headings.md";
    let glossary = "Notes/search-glossary.md";
    let renamed = fx.read(headings).replace("## Server", "## Backend");
    let out = fx.write(&request(
        "req-anchor-in",
        vec![put(headings, Some(fx.rev(headings)), &renamed)],
    ));
    let r = refusal(&out);
    assert_eq!(r.code, RefusalCode::Judged);
    assert!(r.paths.contains(&glossary.to_owned()), "{:?}", r.paths);
    assert_eq!(r.problems[0].code.as_str(), "broken_anchor");
    assert_eq!(r.problems[0].path, glossary);
    // The same rename with the caller updated in one change set commits.
    let caller = fx.read(glossary).replace(
        "[[Notes/repeated-headings#Server|",
        "[[Notes/repeated-headings#Backend|",
    );
    committed(&fx.write(&request(
        "req-anchor-both",
        vec![
            put(headings, Some(fx.rev(headings)), &renamed),
            put(glossary, Some(fx.rev(glossary)), &caller),
        ],
    )));
}

#[test]
fn an_unsupported_filesystem_fails_closed_unless_allowed() {
    let fx = Fixture::corpus(&[]);
    let req = request(
        "req-fs",
        vec![put(
            "Notes/fs.md",
            None,
            &note("Fs", "Exchange or nothing."),
        )],
    );
    let mut ctx = fx.ctx();
    ctx.faults.unsupported_filesystem = true;
    let head = fx.head();
    let out = fx.core().write(&req, &ctx).unwrap();
    assert_eq!(refusal(&out).code, RefusalCode::UnsupportedFilesystem);
    assert_eq!(fx.head(), head, "nothing was committed");
    let mut opts = fx.options();
    opts.allow_non_exchange_rename = true;
    let out = Core::open(opts).unwrap().write(&req, &ctx).unwrap();
    committed(&out);
    assert!(fx.exists("Notes/fs.md"));
}

#[test]
fn a_concurrent_obsidian_save_during_publication_is_preserved() {
    let fx = Fixture::corpus(&[]);
    let path = "Notes/foo-and-bar.md";
    let core_text = note("Foo and Bar Placeholders", "Core's new paragraph.");
    let human_text = note(
        "Foo and Bar Placeholders",
        "Saved in Obsidian mid-publication.",
    );
    let req = request("req-race", vec![put(path, Some(fx.rev(path)), &core_text)]);
    let mut ctx = fx.ctx();
    ctx.faults.concurrent_save = Some((path.into(), human_text.clone().into_bytes()));
    let out = fx.core().write(&req, &ctx).unwrap();
    let receipt = committed(&out);
    assert_eq!(fx.read(path), human_text, "the person's save survives");
    assert_eq!(receipt.held_saves.len(), 1);
    let held = &receipt.held_saves[0];
    assert_eq!(held.path, path);
    let held_bytes = std::fs::read(fx.core().repo().common_dir().join(&held.held)).unwrap();
    assert_eq!(held_bytes, core_text.as_bytes(), "Core's bytes are held");
    assert_eq!(held_saves(&fx.core().held_dir()).len(), 1);
    // HEAD has Core's bytes; the working tree holds the person's: a manual edit now.
    assert_eq!(fx.git(&["show", &format!("HEAD:{path}")]), core_text);
    let out = fx.write(&request(
        "req-race-2",
        vec![put(
            path,
            Some(fx.rev(path)),
            &note("Foo and Bar Placeholders", "x"),
        )],
    ));
    assert_eq!(refusal(&out).code, RefusalCode::ManualEdit);
    // The index records the uncommitted edit.
    let (rev, head_rev): (String, String) = fx
        .db(Db::Search)
        .query_row(
            "SELECT revision, head_revision FROM notes WHERE path = ?1",
            [path],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(rev, fx.rev(path));
    assert_eq!(head_rev, sb_core::vault::revision(core_text.as_bytes()));
}

#[test]
fn concurrent_writes_of_one_request_commit_once() {
    let fx = Arc::new(Fixture::corpus(&[]));
    let req = Arc::new(request(
        "req-concurrent",
        vec![put(
            "Notes/concurrent.md",
            None,
            &note("Concurrent", "One commit only."),
        )],
    ));
    let threads = 6;
    let barrier = Arc::new(Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|_| {
            let (fx, req, barrier) = (fx.clone(), req.clone(), barrier.clone());
            std::thread::spawn(move || {
                let core = fx.core();
                barrier.wait();
                core.write(&req, &fx.ctx()).unwrap()
            })
        })
        .collect();
    let outcomes: Vec<Outcome> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let receipts: Vec<_> = outcomes.iter().map(committed).collect();
    assert_eq!(receipts.iter().filter(|r| !r.replayed).count(), 1);
    let commits: BTreeSet<&str> = receipts.iter().map(|r| r.commit_sha.as_str()).collect();
    assert_eq!(commits.len(), 1);
    let log = fx.git(&["log", "--format=%H", "--grep=^Request-Id: req-concurrent$"]);
    assert_eq!(log.lines().count(), 1);
    // Other ids under contention all land, one after the other.
    let handles: Vec<_> = (0..4)
        .map(|i| {
            let fx = fx.clone();
            std::thread::spawn(move || {
                let r = request(
                    &format!("req-par-{i}"),
                    vec![put(
                        &format!("Notes/par-{i}.md"),
                        None,
                        &note(&format!("Par {i}"), "Serialized by the writer lock."),
                    )],
                );
                fx.core().write(&r, &fx.ctx()).unwrap()
            })
        })
        .collect();
    for h in handles {
        committed(&h.join().unwrap());
    }
    assert_eq!(fx.git(&["status", "--porcelain"]), "");
    assert_eq!(fx.indexed_commit(), fx.head());
}

#[test]
fn a_held_lock_refuses_busy() {
    let fx = Fixture::corpus(&[]);
    let core = fx.core();
    let _held = WriterLock::acquire(core.repo().common_dir(), Duration::from_secs(1)).unwrap();
    let mut opts = fx.options();
    opts.lock_wait = Duration::from_millis(50);
    let out = Core::open(opts)
        .unwrap()
        .write(
            &request("req-busy", vec![put("Notes/b.md", None, &note("B", "x"))]),
            &fx.ctx(),
        )
        .unwrap();
    assert_eq!(refusal(&out).code, RefusalCode::Busy);
    assert!(
        WriterLock::try_acquire(core.repo().common_dir())
            .unwrap()
            .is_none()
    );
}

#[test]
fn unreadable_targets_are_refused() {
    let fx = Fixture::corpus(&[("Notes/linked.md", "# Linked\n\nA hard-linked note.\n")]);
    // A symlink.
    std::os::unix::fs::symlink("foo-and-bar.md", fx.path("Notes/sym.md")).unwrap();
    // A hard link.
    let outside = tempfile::tempdir().unwrap();
    std::fs::hard_link(fx.path("Notes/linked.md"), outside.path().join("other")).unwrap();
    // Over 1 MiB.
    fx.edit("Notes/big.md", &"x".repeat(1_048_577));
    // An unreadable subtree.
    fx.edit("Notes/private/secret.md", "# Secret\n\nHidden.\n");
    let private = fx.path("Notes/private");
    std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o000)).unwrap();
    let cases: Vec<(&str, Option<String>)> = vec![
        ("Notes/sym.md", None),
        (
            "Notes/linked.md",
            Some(sb_core::vault::revision(
                b"# Linked\n\nA hard-linked note.\n",
            )),
        ),
        ("Notes/big.md", None),
        ("Notes/private/secret.md", None),
    ];
    for (i, (path, rev)) in cases.into_iter().enumerate() {
        let out = fx.write(&request(
            &format!("req-unreadable-{i}"),
            vec![put(path, rev, &note("Target", "x"))],
        ));
        let r = refusal(&out);
        assert_eq!(r.code, RefusalCode::Unreadable, "{path}: {}", r.detail);
    }
    // A write elsewhere is not blocked by the unreadable subtree.
    let out = fx.write(&request(
        "req-elsewhere",
        vec![put(
            "Projects/acme-api/notes-on-tokens.md",
            None,
            &note("Notes on Tokens", "Unrelated to the unreadable folder."),
        )],
    ));
    let result = out.committed().map(|_| ());
    std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(result.is_some(), "{:?}", out.refused());
    assert_eq!(
        std::fs::read_link(fx.path("Notes/sym.md"))
            .unwrap()
            .to_str(),
        Some("foo-and-bar.md")
    );
}

#[test]
fn a_state_directory_of_another_vault_is_refused() {
    let a = Fixture::corpus(&[]);
    let b = Fixture::corpus(&[]);
    committed(&a.write(&request(
        "req-a",
        vec![put("Notes/a.md", None, &note("A", "In Vault A."))],
    )));
    let mut opts = b.options();
    opts.state_path = a.state.path().join("state");
    let out = Core::open(opts)
        .unwrap()
        .write(
            &request("req-b", vec![put("Notes/b.md", None, &note("B", "x"))]),
            &b.ctx(),
        )
        .unwrap();
    assert_eq!(refusal(&out).code, RefusalCode::VaultMismatch);
}

#[test]
fn invalid_requests_are_input_errors() {
    let fx = Fixture::corpus(&[]);
    let mut req = request("bad id!", vec![put("Notes/x.md", None, "# X\n\nx\n")]);
    assert!(fx.core().write(&req, &fx.ctx()).is_err());
    req.request_id = "ok".into();
    req.reason = String::new();
    assert!(fx.core().write(&req, &fx.ctx()).is_err());
    let parsed = WriteRequest::from_json(
        r#"{"request_id":"j","reason":"r","changes":[{"kind":"put","path":"Notes/j.md","revision":null,"text":"x"}]}"#,
    )
    .unwrap();
    assert!(parsed.validate().is_ok());
}

/// A name holding a wikilink delimiter (`[ ] | # ^`) cannot be linked or rewritten, and a hidden
/// segment is never walked: a put or a move onto one is refused `path_syntax`, and nothing is
/// written or rewritten.
#[test]
fn delimiters_and_hidden_segments_are_refused_in_paths() {
    let fx = Fixture::corpus(&[]);
    let head = fx.head();
    let odd = [
        "Notes/x]y.md",
        "Notes/x[y.md",
        "Notes/x|y.md",
        "Notes/foo #bar.md",
        "Notes/a^b.md",
        "Notes/.obsidian/shadow.md",
        "Projects/acme-api/.gitignore/ghost.md",
        "Notes/.hidden.md",
    ];
    for (n, path) in odd.iter().enumerate() {
        let out = fx.write(&request(
            &format!("req-odd-put-{n}"),
            vec![put(path, None, &note("Odd Name", "Body."))],
        ));
        let r = refusal(&out);
        assert_eq!(r.code, RefusalCode::Judged, "{path}");
        assert!(
            r.problems.iter().any(|p| p.code.as_str() == "path_syntax"),
            "{path}: {:?}",
            r.problems
        );
        assert!(!fx.exists(path));
    }
    const LINKED: &str = "Notes/foo-bar-identifier.md";
    for (n, to) in ["Notes/x]y.md", "Notes/x|y.md", "Notes/foo #bar.md"]
        .iter()
        .enumerate()
    {
        let out = fx.write(&request(
            &format!("req-odd-move-{n}"),
            vec![Change::Move {
                path: LINKED.into(),
                to: (*to).into(),
                revision: fx.rev(LINKED),
            }],
        ));
        assert_eq!(refusal(&out).code, RefusalCode::Judged, "{to}");
    }
    assert_eq!(fx.head(), head);
    assert_eq!(fx.git(&["status", "--porcelain"]), "");
}

/// A clean committed attachment is no person's edit: a write naming it is refused for what it
/// is (Core never writes a non-document), not `manual_edit`.
#[test]
fn a_clean_attachment_is_not_reported_as_a_manual_edit() {
    let fx = Fixture::corpus(&[]);
    fx.edit("Projects/acme-api/diagram.png", "\u{1}png bytes\n");
    fx.human_commit("Add a diagram");
    let rev = fx.rev("Projects/acme-api/diagram.png");
    let out = fx.write(&request(
        "req-attachment",
        vec![Change::Delete {
            path: "Projects/acme-api/diagram.png".into(),
            revision: rev,
            successor: None,
        }],
    ));
    let r = refusal(&out);
    assert_eq!(r.code, RefusalCode::Judged, "{r:?}");
    assert!(
        r.problems.iter().any(|p| p.code.as_str() == "not_writable"),
        "{r:?}"
    );
    // An edited attachment is still the person's.
    fx.edit("Projects/acme-api/diagram.png", "\u{1}edited\n");
    let out = fx.write(&request(
        "req-attachment-2",
        vec![Change::Delete {
            path: "Projects/acme-api/diagram.png".into(),
            revision: fx.rev("Projects/acme-api/diagram.png"),
            successor: None,
        }],
    ));
    assert_eq!(refusal(&out).code, RefusalCode::ManualEdit);
}

/// A Vault holds no two names that differ only by case, whatever the file system: a new note,
/// a new folder and a rename that changes only the case are refused, and such a rename goes
/// through another name.
#[test]
fn names_that_differ_only_by_case_are_refused() {
    let fx = Fixture::corpus(&[]);
    const NOTE: &str = "Notes/search-glossary.md";
    const TWIN: &str = "Notes/Search-Glossary.md";
    let collides = |out: &Outcome, path: &str, other: &str| {
        let r = refusal(out);
        assert_eq!(r.code, RefusalCode::Judged, "{path}");
        assert!(
            r.problems.iter().any(|p| {
                p.code.as_str() == "path_case_collision"
                    && p.path == path
                    && p.constraint.as_deref() == Some(other)
            }),
            "{path}: {:?}",
            r.problems
        );
    };
    let tracked = |fx: &Fixture| fx.git(&["ls-tree", "-r", "--name-only", "HEAD"]);
    let head = fx.head();
    let text = fx.read(NOTE);

    // A new note beside a note.
    let out = fx.write(&request(
        "req-case-note",
        vec![put(
            TWIN,
            None,
            &note("Glossary Twin", "A second spelling."),
        )],
    ));
    collides(&out, TWIN, NOTE);

    // A new folder beside a folder.
    committed(&fx.write(&request(
        "req-case-folder-1",
        vec![put(
            "Notes/topic/idea.md",
            None,
            &note("Idea", "A note in a folder."),
        )],
    )));
    let head_with_folder = fx.head();
    let out = fx.write(&request(
        "req-case-folder-2",
        vec![put(
            "Notes/Topic/plan.md",
            None,
            &note("Plan", "A note in a folder of another case."),
        )],
    ));
    let r = refusal(&out);
    assert!(
        r.problems.iter().any(|p| {
            p.code.as_str() == "path_case_collision"
                && p.path == "Notes/Topic/plan.md"
                && p.constraint.as_deref() == Some("Notes/topic")
        }),
        "{:?}",
        r.problems
    );

    // A rename that changes only the case: refused, and the note stays as it was.
    let out = fx.write(&request(
        "req-case-move",
        vec![Change::Move {
            path: NOTE.into(),
            to: TWIN.into(),
            revision: fx.rev(NOTE),
        }],
    ));
    collides(&out, TWIN, NOTE);
    assert_eq!(fx.head(), head_with_folder);
    assert_ne!(head, head_with_folder);
    assert_eq!(fx.read(NOTE), text);
    assert_eq!(fx.git(&["status", "--porcelain"]), "");
    let names = tracked(&fx);
    assert!(names.lines().any(|n| n == NOTE), "{names}");
    assert!(!names.lines().any(|n| n == TWIN), "{names}");

    // Through another name, in two writes.
    const BETWEEN: &str = "Notes/search-glossary-renamed.md";
    for (id, from, to) in [
        ("req-case-step-1", NOTE, BETWEEN),
        ("req-case-step-2", BETWEEN, TWIN),
    ] {
        committed(&fx.write(&request(
            id,
            vec![Change::Move {
                path: from.into(),
                to: to.into(),
                revision: fx.rev(from),
            }],
        )));
    }
    let names = tracked(&fx);
    assert!(names.lines().any(|n| n == TWIN), "{names}");
    assert!(!names.lines().any(|n| n == NOTE || n == BETWEEN), "{names}");
    assert_eq!(fx.git(&["status", "--porcelain"]), "");
    // The directory spells the note the new way.
    let listed: Vec<String> = std::fs::read_dir(fx.root().join("Notes"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        listed.iter().any(|n| n == "Search-Glossary.md"),
        "{listed:?}"
    );
    assert!(
        !listed.iter().any(|n| n == "search-glossary.md"),
        "{listed:?}"
    );
}

/// The same holds for Unicode form: beside a file a person named in the decomposed spelling, a
/// note at the composed spelling is refused, and the finding says what the two differ by. The
/// person's file stays uncommitted here: where Git composes names itself (macOS) it would track
/// the file under the composed spelling.
#[test]
fn a_name_that_differs_only_by_unicode_form_is_refused() {
    let fx = Fixture::corpus(&[]);
    let decomposed = "Notes/cafe\u{301}.md";
    let composed = "Notes/caf\u{e9}.md";
    fx.edit(
        decomposed,
        &note("Cafe", "Named in the decomposed spelling."),
    );
    let head = fx.head();
    let out = fx.write(&request(
        "req-unicode-form",
        vec![put(composed, None, &note("Cafe", "The composed spelling."))],
    ));
    let r = refusal(&out);
    assert_eq!(r.code, RefusalCode::Judged);
    let found: Vec<&str> = r
        .problems
        .iter()
        .filter(|p| p.code.as_str() == "path_case_collision" && p.path == composed)
        .map(|p| p.detail.as_str())
        .collect();
    assert_eq!(found.len(), 1, "{:?}", r.problems);
    assert!(found[0].contains("ignores Unicode form"), "{}", found[0]);
    assert_eq!(fx.head(), head);
}

fn byte_sized_note(title: &str, body: &str, bytes: usize) -> String {
    let prefix =
        format!("# {title}\n\nA short lead for {title}.\n\n[[PRINCIPAL]]\n\n## Details\n\n{body}");
    let suffix = "\n";
    assert!(prefix.len() + suffix.len() <= bytes);
    let filler = bytes - prefix.len() - suffix.len();
    format!("{prefix}{}{suffix}", "x".repeat(filler))
}

fn large_limit_core(fx: &Fixture) -> Core {
    let mut opts = fx.options();
    opts.rules = Arc::new(sb_core::documents::JudgeRules {
        max_doc_chars: 1_000_000,
        grace_doc_chars: Some(100_000),
        ..sb_core::documents::JudgeRules::default()
    });
    Core::open(opts).unwrap()
}

#[test]
fn writes_over_one_mib_are_refused_before_commit() {
    let path = "Notes/large-ascii.md";
    let fx = Fixture::corpus(&[(path, &note("Large Ascii", "small"))]);
    let core = large_limit_core(&fx);
    let text = byte_sized_note("Large Ascii", "", 1_050_000);
    assert_eq!(text.len(), 1_050_000);
    let out = core
        .write(
            &request(
                "req-large-ascii",
                vec![put(path, Some(fx.rev(path)), &text)],
            ),
            &fx.ctx(),
        )
        .unwrap();
    let refusal = refusal(&out);
    assert_eq!(refusal.code, RefusalCode::Judged);
    assert_eq!(refusal.problems.len(), 1);
    assert_eq!(refusal.problems[0].code.as_str(), "size_exceeded");
    assert_eq!(
        refusal.problems[0].detail,
        "1,050,000 bytes, over 1,048,576 bytes"
    );
    assert!(fx.read(path).len() < 1_000);
}

#[test]
fn multibyte_text_over_one_mib_is_refused_before_commit() {
    let path = "Notes/large-multibyte.md";
    let fx = Fixture::corpus(&[(path, &note("Large Multibyte", "small"))]);
    let core = large_limit_core(&fx);
    let body = "\u{20ac}".repeat(600_000);
    let text = byte_sized_note("Large Multibyte", &body, 1_800_150);
    assert!(text.chars().count() < 1_000_000);
    assert!(text.len() > sb_core::vault::MAX_FILE_BYTES as usize);
    let out = core
        .write(
            &request(
                "req-large-multibyte",
                vec![put(path, Some(fx.rev(path)), &text)],
            ),
            &fx.ctx(),
        )
        .unwrap();
    let refusal = refusal(&out);
    assert_eq!(refusal.code, RefusalCode::Judged);
    assert!(
        refusal
            .problems
            .iter()
            .any(|p| p.code.as_str() == "size_exceeded" && p.detail.contains("1,048,576 bytes")),
        "{:?}",
        refusal.problems
    );
    assert!(fx.read(path).len() < 1_000);
}

#[test]
fn an_inbound_rewrite_over_one_mib_is_refused_before_commit() {
    let linker = "Notes/references-short-name.md";
    let from = "Notes/a.md";
    let to = "Notes/a-much-longer-target.md";
    let link_note = byte_sized_note(
        "References Short Name",
        "[[Notes/a]]\n\n",
        sb_core::vault::MAX_FILE_BYTES as usize - 2,
    );
    assert!(link_note.len() <= sb_core::vault::MAX_FILE_BYTES as usize);
    let fx = Fixture::corpus(&[(linker, &link_note), (from, &note("A", "The linked note."))]);
    let core = large_limit_core(&fx);
    let out = core
        .write(
            &request(
                "req-large-rewrite",
                vec![Change::Move {
                    path: from.into(),
                    to: to.into(),
                    revision: fx.rev(from),
                }],
            ),
            &fx.ctx(),
        )
        .unwrap();
    let refusal = refusal(&out);
    assert_eq!(refusal.code, RefusalCode::Judged);
    assert!(
        refusal.problems.iter().any(|p| p.path == linker
            && p.code.as_str() == "size_exceeded"
            && p.detail.contains("1,048,576 bytes")),
        "{:?}",
        refusal.problems
    );
    assert!(fx.exists(from));
    assert!(!fx.exists(to));
    assert_eq!(fx.read(linker), link_note);
}

/// Git's index drops an entry that stands in the way of a new one. A path under a document, or a
/// document over a folder, is refused before the commit, so a write never removes a document its
/// change set does not name.
#[test]
fn a_path_under_a_file_or_over_a_folder_is_refused() {
    let fx = Fixture::corpus(&[
        ("Notes/dir.md/inside.md", &note("Inside", "One.")),
        ("Notes/dir.md/second.md", &note("Second", "Two.")),
    ]);
    fs_write(&fx, "Notes/ideas", "a stray file without an ending\n");
    let head = fx.head();
    let text = note("New", "Text.");
    let folded = [
        vec![put("System/RULES.md/x.md", None, &text)],
        vec![put("Notes/dir.md", None, &text)],
        vec![put("Notes/ideas/plan.md", None, &text)],
        // Within one change set, in either order.
        vec![
            put("Notes/n.md", None, &text),
            put("Notes/n.md/m.md", None, &text),
        ],
        vec![
            put("Notes/n.md/m.md", None, &text),
            put("Notes/n.md", None, &text),
        ],
        vec![Change::Move {
            path: "Notes/search-glossary.md".into(),
            to: "Notes/search-glossary.md/part.md".into(),
            revision: fx.rev("Notes/search-glossary.md"),
        }],
    ];
    for (n, changes) in folded.into_iter().enumerate() {
        let out = fx.write(&request(&format!("req-fold-{n}"), changes.clone()));
        let r = refusal(&out);
        assert_eq!(r.code, RefusalCode::Judged, "{changes:?}");
        assert!(
            r.problems.iter().any(|p| p.code.as_str() == "not_writable"),
            "{changes:?}: {:?}",
            r.problems
        );
    }
    assert_eq!(fx.head(), head, "nothing was committed");
    assert!(fx.exists("System/RULES.md") && fx.exists("Notes/dir.md/inside.md"));
}

/// The comparison behind that refusal: a commit that changes a path no entry names is found
/// before a branch names it.
#[test]
fn a_commit_is_compared_with_its_change_set() {
    let fx = Fixture::corpus(&[]);
    let core = fx.core();
    let repo = core.repo();
    let head = fx.head();
    let tree = repo.tree(&head).unwrap();
    let entry = |text: &str| sb_core::git::Entry {
        mode: "100644".into(),
        oid: repo.write_blob(text.as_bytes()).unwrap(),
    };
    let unnamed = |entries: Vec<(String, Option<sb_core::git::Entry>)>| {
        let commit = repo
            .commit_tree(&head, &entries, "test\n", &core.held_dir())
            .unwrap();
        repo.unnamed_changes(&commit, &tree, &entries).unwrap()
    };
    let dropped = unnamed(vec![("System/RULES.md/x.md".into(), Some(entry("x\n")))]);
    assert_eq!(dropped.into_iter().collect::<Vec<_>>(), ["System/RULES.md"]);
    // An ordinary change set, a removal and an entry that changes nothing are exact.
    let same = "Notes/search-glossary.md".to_owned();
    assert!(
        unnamed(vec![
            ("Notes/brand-new.md".into(), Some(entry("new\n"))),
            ("Notes/foo-bar-identifier.md".into(), None),
            (same.clone(), tree.get(&same).cloned()),
        ])
        .is_empty()
    );
}

/// A name the file system cannot hold never reaches a commit, whose file could not be published.
#[test]
fn a_name_longer_than_the_file_system_holds_is_refused() {
    let fx = Fixture::corpus(&[]);
    let head = fx.head();
    let text = note("Long", "Text.");
    let long = format!("Notes/{}.md", "n".repeat(297));
    let folder = format!("Notes/{}/a.md", "\u{ac00}".repeat(90));
    let deep = format!("Notes/{}a.md", "folder/".repeat(700));
    for (n, path) in [&long, &folder, &deep].into_iter().enumerate() {
        let out = fx.write(&request(
            &format!("req-long-{n}"),
            vec![put(path, None, &text)],
        ));
        let r = refusal(&out);
        assert_eq!(r.code, RefusalCode::Judged);
        assert!(r.problems.iter().any(|p| p.code.as_str() == "path_syntax"));
    }
    assert_eq!(fx.head(), head);
    committed(&fx.write(&request(
        "req-after-long",
        vec![put("Notes/after.md", None, &text)],
    )));
}

/// A folder Core may not change refuses the write before its commit, and stops no other one.
#[test]
fn a_folder_core_may_not_change_is_refused_and_blocks_nothing() {
    if std::fs::metadata("/proc/self").is_ok_and(|m| std::os::unix::fs::MetadataExt::uid(&m) == 0) {
        return;
    }
    let deep = "Devices/workstation/fan-curve.md";
    let fx = Fixture::corpus(&[(deep, &note("Fan Curve", "Quiet below 60 degrees."))]);
    let folder = fx.path("Devices/workstation");
    let head = fx.head();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).unwrap();
    let text = note("Fan Curve", "Quiet below 70 degrees.");
    let shut: Vec<_> = [
        vec![put(deep, Some(fx.rev(deep)), &text)],
        vec![put("Devices/workstation/sub/new.md", None, &text)],
    ]
    .into_iter()
    .enumerate()
    .map(|(n, changes)| fx.write(&request(&format!("req-shut-{n}"), changes)))
    .collect();
    let refused_at = fx.head();
    let other = fx.write(&request(
        "req-open",
        vec![put("Notes/open.md", None, &note("Open", "Goes through."))],
    ));
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
    for out in &shut {
        let r = refusal(out);
        assert_eq!(r.code, RefusalCode::Unreadable);
        assert!(r.detail.contains("Devices/workstation"), "{}", r.detail);
        assert!(r.next_step.contains("principal"), "{}", r.next_step);
    }
    assert_eq!(refused_at, head, "nothing was committed");
    committed(&other);
}

/// A person's commit that lands right after Core's takes the old entry from their index. The
/// receipt says that `HEAD` no longer holds the write, instead of plain success.
#[test]
fn a_commit_in_the_window_of_publication_is_reported() {
    let fx = Fixture::corpus(&[]);
    let path = "Notes/foo-and-bar.md";
    let text = note("Foo and Bar Placeholders", "Written by Core.");
    fx.edit("Notes/human.md", &note("Human", "Written by a person."));
    let req = request("req-window", vec![put(path, Some(fx.rev(path)), &text)]);
    let mut ctx = fx.ctx();
    ctx.faults.person_commits = Some("Notes/human.md".into());
    let out = fx.core().write(&req, &ctx).unwrap();
    let receipt = committed(&out);
    assert_ne!(
        fx.head(),
        receipt.commit_sha,
        "the person's commit is on top"
    );
    let [save] = receipt.held_saves.as_slice() else {
        panic!("one replaced write: {receipt:?}");
    };
    assert_eq!(save.path, path);
    assert!(save.detail.contains(&fx.head()[..7]), "{}", save.detail);
    assert_eq!(fx.read(path), text, "the disk holds the write");
    // The index holds it too: an ordinary commit of the person keeps it.
    let staged = fx.git(&["diff", "--cached", "--name-only"]);
    assert_eq!(staged.trim(), path);
}

/// `search.sqlite` is a cache: a damaged one is set aside and built anew by `index --rebuild`
/// and by the next write.
#[test]
fn a_damaged_search_index_is_built_anew() {
    use std::io::{Seek, SeekFrom, Write};
    let damage = |fx: &Fixture| {
        let file = fx.state.path().join("state/search.sqlite");
        fx.db(Db::Search)
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
        let len = std::fs::metadata(&file).unwrap().len();
        let mut f = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
        f.seek(SeekFrom::Start(3 * 4096)).unwrap();
        f.write_all(&vec![0xA5; (len as usize) / 2]).unwrap();
        file
    };
    let dump = |fx: &Fixture| sb_core::index::logical_dump(&fx.db(Db::Search)).unwrap();
    let fx = Fixture::corpus(&[]);
    fx.core().index(false).unwrap().unwrap();
    let sound = dump(&fx);

    let file = damage(&fx);
    let report = fx.core().index(true).unwrap().unwrap().unwrap();
    assert!(report.rebuilt);
    assert_eq!(dump(&fx), sound);
    assert!(file.with_extension("sqlite.damaged").exists());

    damage(&fx);
    let out = fx.write(&request(
        "req-damaged",
        vec![put("Notes/healed.md", None, &note("Healed", "Text."))],
    ));
    assert!(committed(&out).pending.is_empty(), "{out:?}");
    assert_eq!(fx.indexed_commit(), fx.head());

    // Not a database at all.
    std::fs::write(
        &file,
        "not a database, but long enough to be read as one\n".repeat(200),
    )
    .unwrap();
    committed(&fx.write(&request(
        "req-no-database",
        vec![put(
            "Notes/healed-again.md",
            None,
            &note("Healed Again", "Text."),
        )],
    )));
    assert_eq!(fx.indexed_commit(), fx.head());
}

fn fs_write(fx: &Fixture, path: &str, text: &str) {
    std::fs::write(fx.path(path), text).unwrap();
}
