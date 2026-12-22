//! Local write governance and diff-manifest proposals: auto-commit versus `approval_required`,
//! blanking as deletion, strict mode, `approval_not_needed`, manifest drift, and the
//! serialization of approve, reject and withdraw.

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Barrier};
use std::time::Duration;

use sb_core::documents::ApprovalKind;
use sb_core::git::trailers;
use sb_core::lock::WriterLock;
use sb_core::proposals::{
    self, DiffManifest, ProposeOutcome, approve_proposal, get_proposal, list_proposals,
    mark_outdated, propose, reject_proposal, withdraw_proposal,
};
use sb_core::scaffold::OWNER_RULES_TEMPLATE;
use sb_core::session::SessionIdentity;
use sb_core::storage::Db;
use sb_core::turn::{ApprovedVia, Change, Core, Outcome, RefusalCode, TurnContext};
use support::*;

const SESSION: &str = "test-session";

fn who() -> SessionIdentity {
    SessionIdentity::persistent(SESSION)
}

fn kinds(r: &sb_core::turn::Refusal, path: &str) -> BTreeSet<ApprovalKind> {
    r.approvals.get(path).cloned().unwrap_or_default()
}

fn proposed(out: &ProposeOutcome) -> &proposals::Proposed {
    match out {
        ProposeOutcome::Proposed(p) => p,
        ProposeOutcome::Staged { .. } => panic!("ordinary proposals must not stage audit fixes"),
        ProposeOutcome::Refused(r) => panic!("refused: {:?} {} {:?}", r.code, r.detail, r.problems),
    }
}

fn delete(fx: &Fixture, path: &str, successor: Option<&str>) -> Change {
    Change::Delete {
        path: path.into(),
        revision: fx.rev(path),
        successor: successor.map(str::to_owned),
    }
}

fn proposal_state(fx: &Fixture, id: &str) -> (String, Option<String>) {
    fx.db(Db::State)
        .query_row(
            "SELECT state, approved_via FROM proposals WHERE request_id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

fn open_followups(fx: &Fixture, id: &str) -> i64 {
    fx.db(Db::State)
        .query_row(
            "SELECT count(*) FROM followups WHERE request_id = ?1 AND state = 'open'",
            [id],
            |r| r.get(0),
        )
        .unwrap()
}

fn seed_followup(fx: &Fixture, session: &str, path: &str, id: &str) {
    fx.db(Db::State)
        .execute(
            "INSERT INTO followups(session, boot_id, path, request_id, code, next_step, state) \
         VALUES (?1, 'persistent', ?2, ?3, 'stale', '', 'open')",
            [session, path, id],
        )
        .unwrap();
}

fn followup_reason(fx: &Fixture, session: &str, path: &str) -> Option<String> {
    fx.db(Db::State)
        .query_row(
            "SELECT reason FROM followups WHERE session = ?1 AND path = ?2",
            [session, path],
            |r| r.get(0),
        )
        .unwrap()
}

const LOG: &str = "Projects/acme-api/logs/2026-01-15-tokenizer-outage.md";
const NEW_LOG: &str = "Projects/acme-api/logs/2026-11-28-cache-warmup.md";
const LONE: &str = "Notes/foo-bar-identifier.md";

fn new_log_text() -> String {
    "# Cache Warmup\n\nLog of the cache warmup after a deploy of \
     [[Projects/acme-api/acme-api|the Acme API]].\n\n## Outcome\n\nThe cache warmed within a \
     minute.\n"
        .to_owned()
}

#[test]
fn routine_writes_auto_commit_and_gated_writes_need_approval() {
    let fx = Fixture::corpus(&[]);
    // A routine note and a new dated log commit straight away.
    let out = fx.write(&request(
        "req-note",
        vec![put(
            "Notes/routine.md",
            None,
            &note("Routine", "Plain facts."),
        )],
    ));
    committed(&out);
    let out = fx.write(&request(
        "req-log",
        vec![put(NEW_LOG, None, &new_log_text())],
    ));
    committed(&out);

    // A rule document.
    let out = fx.write(&request(
        "req-principal",
        vec![put(
            "PRINCIPAL.md",
            Some(fx.rev("PRINCIPAL.md")),
            &format!("{}\nOne more principle.\n", fx.read("PRINCIPAL.md")),
        )],
    ));
    let r = refusal(&out);
    assert_eq!(r.code, RefusalCode::ApprovalRequired);
    assert!(kinds(r, "PRINCIPAL.md").contains(&ApprovalKind::RuleChange));
    let shared = "System/rules/shared.md";
    let out = fx.write(&request(
        "req-shared",
        vec![put(
            shared,
            Some(fx.rev(shared)),
            &format!("{}\nAnother shared rule.\n", fx.read(shared)),
        )],
    ));
    assert!(kinds(refusal(&out), shared).contains(&ApprovalKind::RuleChange));

    // An existing committed log.
    let out = fx.write(&request(
        "req-old-log",
        vec![put(
            LOG,
            Some(fx.rev(LOG)),
            &fx.read(LOG).replace("halfway", "at the start"),
        )],
    ));
    let r = refusal(&out);
    assert_eq!(r.code, RefusalCode::ApprovalRequired);
    assert_eq!(kinds(r, LOG), BTreeSet::from([ApprovalKind::LogChange]));

    // A deletion.
    let out = fx.write(&request("req-delete", vec![delete(&fx, LONE, None)]));
    let r = refusal(&out);
    assert_eq!(r.code, RefusalCode::ApprovalRequired);
    assert_eq!(kinds(r, LONE), BTreeSet::from([ApprovalKind::Deletion]));
    assert!(fx.exists(LONE));
}

#[test]
fn blanking_a_document_is_a_gated_deletion() {
    let personal = "Life/reading-list.md";
    let fx = Fixture::corpus(&[]);
    for (id, blank) in [("req-blank-1", ""), ("req-blank-2", "  \n\n\t\n")] {
        let out = fx.write(&request(
            id,
            vec![put(personal, Some(fx.rev(personal)), blank)],
        ));
        let r = refusal(&out);
        assert_eq!(r.code, RefusalCode::ApprovalRequired, "{blank:?}");
        assert_eq!(kinds(r, personal), BTreeSet::from([ApprovalKind::Deletion]));
    }
    assert!(!fx.read(personal).trim().is_empty());
    // Through propose and approval the blank bytes land.
    let core = fx.core();
    let req = request(
        "req-blank-3",
        vec![put(personal, Some(fx.rev(personal)), "")],
    );
    let out = propose(&core, &req, &who()).unwrap();
    let p = proposed(&out);
    assert_eq!(p.approvals[personal], vec!["deletion"]);
    let shown = get_proposal(&core, "req-blank-3").unwrap().unwrap();
    assert!(shown.manifest.as_ref().unwrap().changes[0].blanked);
    committed(&approve_proposal(&core, "req-blank-3", ApprovedVia::Tty).unwrap());
    assert_eq!(fx.read(personal), "");
    // Blanking or deleting a finished slice stays forbidden.
    let fx = Fixture::corpus(&[(FINISHED_SLICE, FINISHED_SLICE_TEXT)]);
    let out = fx.write(&request(
        "req-blank-slice",
        vec![put(FINISHED_SLICE, Some(fx.rev(FINISHED_SLICE)), "\n")],
    ));
    assert_eq!(refusal(&out).code, RefusalCode::Judged);
    let out = propose(
        &fx.core(),
        &request("req-del-slice", vec![delete(&fx, FINISHED_SLICE, None)]),
        &who(),
    )
    .unwrap();
    assert_eq!(out.refused().unwrap().code, RefusalCode::Judged);
}

#[test]
fn a_blank_payload_still_passes_text_hygiene() {
    let fx = Fixture::corpus(&[]);
    let core = fx.core();
    for (id, blank) in [
        ("req-blank-cr", "\r\u{a0}\u{c}\u{2028}\u{3000}"),
        ("req-blank-nbsp", "\u{a0}\r\u{b}\u{2028}"),
    ] {
        let req = request(id, vec![put(LONE, Some(fx.rev(LONE)), blank)]);
        let out = propose(&core, &req, &who()).unwrap();
        let r = out
            .refused()
            .unwrap_or_else(|| panic!("{blank:?} was proposed"));
        assert_eq!(r.code, RefusalCode::Judged, "{blank:?}");
        assert!(
            r.problems.iter().any(|p| p.code.as_str() == "text_invalid"),
            "{blank:?}: {:?}",
            r.problems
        );
        let direct = request(
            &format!("{id}-write"),
            vec![put(LONE, Some(fx.rev(LONE)), blank)],
        );
        assert_eq!(refusal(&fx.write(&direct)).code, RefusalCode::Judged);
    }
    assert!(!fx.read(LONE).trim().is_empty());
}

#[test]
fn a_write_never_takes_the_request_id_of_a_proposal() {
    let personal = "Life/reading-list.md";
    let fx = Fixture::corpus(&[]);
    let core = fx.core();
    let gated = request(
        "req-shared",
        vec![put(personal, Some(fx.rev(personal)), "")],
    );
    proposed(&propose(&core, &gated, &who()).unwrap());
    let unrelated = |id: &str| {
        request(
            id,
            vec![put(
                "Notes/shared-id-other.md",
                None,
                &note("Shared Id Other", "An unrelated note."),
            )],
        )
    };
    let out = fx.write(&unrelated("req-shared"));
    assert_eq!(refusal(&out).code, RefusalCode::RequestConflict);
    assert!(!fx.exists("Notes/shared-id-other.md"));
    // The owner's approval still executes the proposal.
    committed(&approve_proposal(&core, "req-shared", ApprovedVia::Tty).unwrap());
    assert_eq!(fx.read(personal), "");
    // A closed proposal keeps its id too.
    let fx = Fixture::corpus(&[]);
    let core = fx.core();
    let gated = request(
        "req-closed",
        vec![put(personal, Some(fx.rev(personal)), "")],
    );
    proposed(&propose(&core, &gated, &who()).unwrap());
    withdraw_proposal(&core, "req-closed", "Not needed", SESSION)
        .unwrap()
        .unwrap();
    let out = fx.write(&unrelated("req-closed"));
    assert_eq!(refusal(&out).code, RefusalCode::RequestConflict);
}

#[test]
fn strict_mode_gates_every_write_as_manual_review() {
    let fx = Fixture::corpus(&[]);
    let mut opts = fx.options();
    opts.gate_all_writes = true;
    let core = Core::open(opts).unwrap();
    let req = request(
        "req-strict",
        vec![put(
            "Notes/strict.md",
            None,
            &note("Strict", "Reviewed first."),
        )],
    );
    let out = core.write(&req, &TurnContext::new(who())).unwrap();
    let r = refusal(&out);
    assert_eq!(r.code, RefusalCode::ApprovalRequired);
    assert_eq!(
        kinds(r, "Notes/strict.md"),
        BTreeSet::from([ApprovalKind::ManualReview])
    );
    let out = propose(&core, &req, &who()).unwrap();
    assert_eq!(
        proposed(&out).approvals["Notes/strict.md"],
        vec!["manual_review"]
    );
    let receipt = approve_proposal(&core, "req-strict", ApprovedVia::Ui).unwrap();
    committed(&receipt);
    assert!(fx.exists("Notes/strict.md"));
    assert!(
        fx.git(&["log", "-1", "--format=%B"])
            .contains("Approved: ui")
    );
}

#[test]
fn propose_refuses_a_broken_anchor_like_write() {
    let fx = Fixture::corpus(&[]);
    let principal = "PRINCIPAL.md";
    let text = format!(
        "{}\nSee [[Notes/embedding-models#Nowhere]].\n",
        fx.read(principal)
    );
    let req = request(
        "req-anchor-propose",
        vec![put(principal, Some(fx.rev(principal)), &text)],
    );
    let out = propose(&fx.core(), &req, &who()).unwrap();
    let r = out.refused().expect("a broken anchor is never proposed");
    assert_eq!(r.code, RefusalCode::Judged);
    assert!(
        r.problems
            .iter()
            .any(|p| p.code.as_str() == "broken_anchor" && p.path == principal),
        "{:?}",
        r.problems
    );
    assert!(list_proposals(&fx.core(), false).unwrap().is_empty());
    // The same rule change with a heading the target has is proposed.
    let text = text.replace("#Nowhere", "#Candidates");
    let req = request(
        "req-anchor-propose-ok",
        vec![put(principal, Some(fx.rev(principal)), &text)],
    );
    proposed(&propose(&fx.core(), &req, &who()).unwrap());
}

#[test]
fn propose_refuses_when_nothing_is_gated() {
    let fx = Fixture::corpus(&[]);
    let req = request(
        "req-plain",
        vec![put(
            "Notes/plain.md",
            None,
            &note("Plain", "Nothing gated."),
        )],
    );
    let out = propose(&fx.core(), &req, &who()).unwrap();
    let r = out.refused().unwrap();
    assert_eq!(r.code, RefusalCode::ApprovalNotNeeded);
    assert_eq!(r.next_step, "Use write directly.");
    assert!(list_proposals(&fx.core(), false).unwrap().is_empty());
}

#[test]
fn a_proposal_persists_its_manifest_and_approval_settles_atomically() {
    let linker = "Notes/org-links.md";
    let fx = Fixture::corpus(&[(
        linker,
        "# Org Links\n\nWhere the chart lives: [[Notes/organization-chart]].\n",
    )]);
    let gone = "Notes/organization-chart.md";
    let req = request(
        "req-retire",
        vec![delete(&fx, gone, Some("Notes/foo-and-bar.md"))],
    );
    // write refuses and opens a followup; propose keeps it open.
    assert_eq!(refusal(&fx.write(&req)).code, RefusalCode::ApprovalRequired);
    let core = fx.core();
    let head = fx.head();
    let out = propose(&core, &req, &who()).unwrap();
    let p = proposed(&out);
    assert_eq!(
        p.next_step,
        "Ask the human owner to review `second-brain proposals show req-retire` and approve in \
         an interactive terminal or `second-brain ui`."
    );
    assert_eq!(p.approvals[gone], vec!["deletion"]);
    assert_eq!(p.rewrites, 1);
    assert_eq!(fx.head(), head, "propose commits nothing");
    // The stored manifest carries the explicit change and the computed rewrite.
    let (manifest, approvals, followers): (String, String, String) = fx
        .db(Db::State)
        .query_row(
            "SELECT diff_manifest, approvals, followers FROM proposals WHERE request_id = 'req-retire'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    let manifest: DiffManifest = serde_json::from_str(&manifest).unwrap();
    assert_eq!(manifest.version, 1);
    assert_eq!(manifest.changes[0].kind, "delete");
    assert_eq!(manifest.rewrites[0].source, linker);
    assert_eq!(manifest.rewrites[0].before_revision, fx.rev(linker));
    assert!(
        manifest.rewrites[0]
            .after_text
            .contains("[[Notes/foo-and-bar]]")
    );
    assert!(approvals.contains("deletion"));
    assert!(followers.contains(linker) && followers.contains(gone));
    let rendered = manifest.render(false);
    assert!(rendered.contains("-Where the chart lives: [[Notes/organization-chart]]."));
    assert!(rendered.contains("+Where the chart lives: [[Notes/foo-and-bar]]."));
    assert_eq!(open_followups(&fx, "req-retire"), 1);
    // Proposing the same request again is idempotent.
    assert!(proposed(&propose(&core, &req, &who()).unwrap()).replayed);

    let out = approve_proposal(&core, "req-ret", ApprovedVia::Tty).unwrap();
    let receipt = committed(&out);
    assert_eq!(fx.head(), receipt.commit_sha);
    let t: std::collections::BTreeMap<String, String> =
        trailers(&fx.git(&["log", "-1", "--format=%B"]))
            .into_iter()
            .collect();
    assert_eq!(t["Approved"], "tty");
    assert_eq!(t["Proposal-Id"], "req-retire");
    assert_eq!(t["Session"], SESSION);
    assert_eq!(
        proposal_state(&fx, "req-retire"),
        ("committed".into(), Some("tty".into()))
    );
    assert_eq!(fx.ledger("req-retire").unwrap().1, receipt.commit_sha);
    assert_eq!(open_followups(&fx, "req-retire"), 0);
    assert!(!fx.exists(gone));
    // A second approval finds nothing pending.
    let again = approve_proposal(&core, "req-retire", ApprovedVia::Tty).unwrap();
    assert_eq!(refusal(&again).code, RefusalCode::Stale);
}

#[test]
fn an_inbound_link_added_after_propose_makes_the_approval_stale() {
    let fx = Fixture::corpus(&[]);
    let gone = "Notes/organization-chart.md";
    let req = request(
        "req-drift",
        vec![delete(&fx, gone, Some("Notes/foo-and-bar.md"))],
    );
    let core = fx.core();
    assert_eq!(proposed(&propose(&core, &req, &who()).unwrap()).rewrites, 0);
    // A routine write adds an inbound link to the retired note.
    committed(&fx.write(&request(
        "req-new-link",
        vec![put(
            "Notes/new-link.md",
            None,
            "# New Link\n\nThe chart: [[Notes/organization-chart]].\n",
        )],
    )));
    seed_followup(&fx, "other", gone, "req-drift");
    let head = fx.head();
    let out = approve_proposal(&core, "req-drift", ApprovedVia::Ui).unwrap();
    let r = refusal(&out);
    assert_eq!(r.code, RefusalCode::Stale);
    assert!(
        r.paths.contains(&"Notes/new-link.md".to_owned()),
        "{:?}",
        r.paths
    );
    assert_eq!(fx.head(), head, "nothing committed");
    assert!(fx.exists(gone));
    assert_eq!(proposal_state(&fx, "req-drift").0, "refused");
    assert_eq!(
        followup_reason(&fx, SESSION, gone).as_deref(),
        Some("refused")
    );
    assert_eq!(followup_reason(&fx, "other", gone), None);
}

/// A pending proposal another edit has overtaken says so before anyone approves it, with the
/// paths that moved; an untouched one stays clean, and looking decides nothing.
#[test]
fn an_overtaken_proposal_is_marked_before_its_approval() {
    let fx = Fixture::corpus(&[]);
    let core = fx.core();
    let gone = "Notes/organization-chart.md";
    let retire = request(
        "req-retire",
        vec![delete(&fx, gone, Some("Notes/foo-and-bar.md"))],
    );
    let drop = request("req-drop", vec![delete(&fx, LONE, None)]);
    for req in [&retire, &drop] {
        proposed(&propose(&core, req, &who()).unwrap());
    }
    let marked = || {
        let mut list = list_proposals(&core, true).unwrap();
        mark_outdated(&core, &mut list).unwrap();
        list.into_iter()
            .map(|p| (p.request_id, p.outdated))
            .collect::<BTreeMap<_, _>>()
    };
    assert!(marked().values().all(Option::is_none));

    // A new link to the retired note, and an edit of the deleted one.
    committed(&fx.write(&request(
        "req-new-link",
        vec![put(
            "Notes/new-link.md",
            None,
            "# New Link\n\nThe chart: [[Notes/organization-chart]].\n",
        )],
    )));
    let found = marked();
    let overtaken = found["req-retire"].as_ref().expect("a notice");
    assert_eq!(overtaken.code, "stale");
    assert_eq!(overtaken.paths, ["Notes/new-link.md"]);
    let notice = overtaken.notice();
    assert!(
        notice.contains("can no longer be applied") && notice.contains("Notes/new-link.md"),
        "{notice}"
    );
    assert!(found["req-drop"].is_none());

    // The owner's own uncommitted edit only holds it up.
    fx.edit(LONE, &format!("{}\nEdited by hand.\n", fx.read(LONE)));
    let found = marked();
    let waiting = found["req-drop"].as_ref().expect("a notice");
    assert_eq!(waiting.code, "manual_edit");
    assert!(
        waiting.notice().contains("stays pending"),
        "{}",
        waiting.notice()
    );
    assert_eq!(proposal_state(&fx, "req-retire").0, "pending");
    assert_eq!(proposal_state(&fx, "req-drop").0, "pending");
}

#[test]
fn a_changed_target_revision_makes_the_approval_stale() {
    let fx = Fixture::corpus(&[]);
    let core = fx.core();
    let req = request("req-target", vec![delete(&fx, LONE, None)]);
    proposed(&propose(&core, &req, &who()).unwrap());
    let has_advisory = || {
        sb_core::health::health_with(
            &fx.options(),
            &sb_core::view::Settings::default(),
            None,
            sb_core::session::now(),
        )
        .unwrap()
        .advisories
        .iter()
        .any(|finding| finding.kind == "open_followups")
    };
    assert!(has_advisory());
    committed(&fx.write(&request(
        "req-touch",
        vec![put(
            LONE,
            Some(fx.rev(LONE)),
            &format!("{}\nSee [[Notes/foo-and-bar]].\n", fx.read(LONE)),
        )],
    )));
    let out = approve_proposal(&core, "req-target", ApprovedVia::Tty).unwrap();
    assert_eq!(refusal(&out).code, RefusalCode::Stale);
    assert_eq!(proposal_state(&fx, "req-target").0, "refused");
    assert_eq!(open_followups(&fx, "req-target"), 0);
    assert!(!has_advisory());
    assert!(fx.exists(LONE));
}

#[test]
fn a_busy_lock_leaves_the_proposal_pending() {
    let fx = Fixture::corpus(&[]);
    let mut opts = fx.options();
    opts.lock_wait = Duration::from_millis(50);
    let core = Core::open(opts).unwrap();
    proposed(
        &propose(
            &core,
            &request("req-busy", vec![delete(&fx, LONE, None)]),
            &who(),
        )
        .unwrap(),
    );
    let common = std::path::PathBuf::from(fx.git(&["rev-parse", "--git-common-dir"]).trim());
    let common = if common.is_absolute() {
        common
    } else {
        fx.root().join(common)
    };
    let held = WriterLock::acquire(&common, Duration::from_secs(1)).unwrap();
    let out = approve_proposal(&core, "req-busy", ApprovedVia::Tty).unwrap();
    assert_eq!(refusal(&out).code, RefusalCode::Busy);
    drop(held);
    assert_eq!(proposal_state(&fx, "req-busy"), ("pending".into(), None));
    assert_eq!(open_followups(&fx, "req-busy"), 1);
    committed(&approve_proposal(&core, "req-busy", ApprovedVia::Tty).unwrap());
}

#[test]
fn a_proposal_waits_for_the_writer_lock() {
    // `propose` shares the request-id namespace with `write`, so it takes the writer lock: a
    // proposal cannot claim an id between a write's id check and that write's ledger row.
    let fx = Fixture::corpus(&[]);
    let mut opts = fx.options();
    opts.lock_wait = Duration::from_millis(50);
    let core = Core::open(opts).unwrap();
    let common = std::path::PathBuf::from(fx.git(&["rev-parse", "--git-common-dir"]).trim());
    let common = if common.is_absolute() {
        common
    } else {
        fx.root().join(common)
    };
    let req = request("req-locked", vec![delete(&fx, LONE, None)]);
    let held = WriterLock::acquire(&common, Duration::from_secs(1)).unwrap();
    let out = propose(&core, &req, &who()).unwrap();
    assert_eq!(out.refused().map(|r| r.code), Some(RefusalCode::Busy));
    drop(held);
    proposed(&propose(&core, &req, &who()).unwrap());
}

#[test]
fn reject_and_withdraw_need_a_reason_and_close_followups() {
    let other = "Notes/spare.md";
    let fx = Fixture::corpus(&[(other, &note("Spare", "Nobody links here."))]);
    let core = fx.core();
    proposed(
        &propose(
            &core,
            &request("req-r", vec![delete(&fx, LONE, None)]),
            &who(),
        )
        .unwrap(),
    );
    assert_eq!(open_followups(&fx, "req-r"), 1);
    assert!(reject_proposal(&core, "req-r", "").is_err());
    assert!(reject_proposal(&core, "req-r", "two\nlines").is_err());
    let p = reject_proposal(&core, "req-r", "Keep the note")
        .unwrap()
        .unwrap();
    assert_eq!(p.state, "withdrawn");
    assert_eq!(p.withdrawn_by.as_deref(), Some("owner"));
    assert_eq!(p.reason.as_deref(), Some("Keep the note"));
    assert_eq!(open_followups(&fx, "req-r"), 0);
    let again = withdraw_proposal(&core, "req-r", "late", SESSION)
        .unwrap()
        .unwrap_err();
    assert_eq!(again.code, RefusalCode::Stale);

    proposed(
        &propose(
            &core,
            &request("req-w", vec![delete(&fx, other, None)]),
            &who(),
        )
        .unwrap(),
    );
    // Another session cannot withdraw it.
    let foreign = withdraw_proposal(&core, "req-w", "Not mine", "another-session")
        .unwrap()
        .unwrap_err();
    assert_eq!(foreign.code, RefusalCode::Stale);
    assert!(
        foreign.detail.contains("another session"),
        "{}",
        foreign.detail
    );
    assert_eq!(proposal_state(&fx, "req-w").0, "pending");
    assert_eq!(open_followups(&fx, "req-w"), 1);
    let p = withdraw_proposal(&core, "req-w", "Not needed", SESSION)
        .unwrap()
        .unwrap();
    assert_eq!(p.withdrawn_by.as_deref(), Some("proposer"));
    let missing = withdraw_proposal(&core, "nope", "x", SESSION)
        .unwrap()
        .unwrap_err();
    assert_eq!(missing.code, RefusalCode::SourceNotFound);
    assert!(fx.exists(LONE) && fx.exists(other));
}

#[test]
fn the_next_write_turn_repairs_settled_proposal_followups() {
    let fx = Fixture::corpus(&[]);
    let core = fx.core();
    for state in ["refused", "withdrawn", "committed", "pending"] {
        let path = format!("Notes/{state}.md");
        fx.db(Db::State).execute(
            "INSERT INTO proposals(request_id, session, state, input_digest, diff_manifest,
                approvals, followers, change_set, decided_at, refusal, commit_sha, withdrawn_by, reason)
             VALUES (?1, ?2, ?1, ?3, '{}', '{}', '[]',
                iif(?1='pending', '{}', NULL), iif(?1='pending', NULL, 1),
                iif(?1='refused', '{}', NULL), iif(?1='committed', 'abc', NULL),
                iif(?1='withdrawn', 'proposer', NULL), iif(?1='withdrawn', 'Done', NULL))",
            [state, SESSION, &"0".repeat(64)],
        ).unwrap();
        seed_followup(&fx, SESSION, &path, state);
        seed_followup(&fx, "other", &path, state);
    }
    let req = request(
        "next",
        vec![put("Notes/next.md", None, &note("Next", "A note."))],
    );
    committed(
        &core
            .write(
                &req,
                &TurnContext::new(SessionIdentity::persistent("third")),
            )
            .unwrap(),
    );
    for state in ["refused", "withdrawn", "committed", "pending"] {
        let path = format!("Notes/{state}.md");
        assert_eq!(
            followup_reason(&fx, SESSION, &path).as_deref(),
            (state != "pending").then_some("settled")
        );
        assert_eq!(followup_reason(&fx, "other", &path), None);
    }
}

#[test]
fn withdrawing_a_refused_write_closes_only_the_callers_matching_rows() {
    let fx = Fixture::corpus(&[]);
    let core = fx.core();
    let req = request("plain", vec![delete(&fx, LONE, None)]);
    assert_eq!(refusal(&fx.write(&req)).code, RefusalCode::ApprovalRequired);
    seed_followup(&fx, SESSION, "Notes/second.md", "plain");
    seed_followup(&fx, "other", LONE, "plain");
    seed_followup(&fx, SESSION, "Notes/another.md", "unrelated");
    let withdraw = |reason| proposals::withdraw_request(&core, "plain", reason, SESSION);
    assert!(withdraw("two\nlines").is_err());
    let result = withdraw("Keep the notes").unwrap().unwrap();
    assert_eq!(
        result["paths"],
        serde_json::json!([LONE, "Notes/second.md"])
    );
    for path in [LONE, "Notes/second.md"] {
        assert_eq!(
            followup_reason(&fx, SESSION, path).as_deref(),
            Some("Keep the notes")
        );
    }
    assert_eq!(open_followups(&fx, "plain"), 1);
    assert_eq!(open_followups(&fx, "unrelated"), 1);
    assert!(
        withdraw("again")
            .unwrap()
            .unwrap_err()
            .detail
            .contains("No open followups")
    );
}

#[test]
fn competing_approve_reject_and_withdraw_settle_exactly_once() {
    for round in 0..3 {
        let fx = Fixture::corpus(&[]);
        let id = format!("req-race-{round}");
        let head = fx.head();
        proposed(
            &propose(
                &fx.core(),
                &request(&id, vec![delete(&fx, LONE, None)]),
                &who(),
            )
            .unwrap(),
        );
        let barrier = Arc::new(Barrier::new(3));
        let fx = Arc::new(fx);
        let mut handles = Vec::new();
        for which in 0..3 {
            let (barrier, fx, id) = (barrier.clone(), fx.clone(), id.clone());
            handles.push(std::thread::spawn(move || {
                let core = fx.core();
                barrier.wait();
                match which {
                    0 => matches!(
                        approve_proposal(&core, &id, ApprovedVia::Tty).unwrap(),
                        Outcome::Committed(_)
                    ),
                    1 => reject_proposal(&core, &id, "No").unwrap().is_ok(),
                    _ => withdraw_proposal(&core, &id, "Never mind", SESSION)
                        .unwrap()
                        .is_ok(),
                }
            }));
        }
        let wins: Vec<bool> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(wins.iter().filter(|w| **w).count(), 1, "{wins:?}");
        let (state, _) = proposal_state(&fx, &id);
        if wins[0] {
            assert_eq!(state, "committed");
            assert_ne!(fx.head(), head);
            assert!(!fx.exists(LONE));
        } else {
            assert_eq!(state, "withdrawn");
            assert_eq!(fx.head(), head);
            assert!(fx.exists(LONE));
        }
    }
}

#[test]
fn the_scaffold_exemption_covers_only_the_exact_new_template() {
    let fx = Fixture::corpus(&[]);
    let hub = "---\nstatus: planned\n---\n# Beta\n\nHub of the Beta project.\n\n## Work\n\n- \
               Project rules: [[Projects/beta/RULES]].\n";
    let rules = "Projects/beta/RULES.md";
    let mut ctx = TurnContext::new(who());
    ctx.scaffold.insert(rules.to_owned());
    // Other bytes are a rule change even when named as a scaffold.
    let req = request(
        "req-beta-edited",
        vec![
            put("Projects/beta/beta.md", None, hub),
            put(rules, None, &OWNER_RULES_TEMPLATE.replace("yet", "so far")),
        ],
    );
    let out = fx.core().write(&req, &ctx).unwrap();
    assert!(kinds(refusal(&out), rules).contains(&ApprovalKind::RuleChange));
    // The exact template commits.
    let req = request(
        "req-beta",
        vec![
            put("Projects/beta/beta.md", None, hub),
            put(rules, None, OWNER_RULES_TEMPLATE),
        ],
    );
    committed(&fx.core().write(&req, &ctx).unwrap());
    // Every later edit is gated, scaffold or not.
    let req = request(
        "req-beta-2",
        vec![put(
            rules,
            Some(fx.rev(rules)),
            &format!("{OWNER_RULES_TEMPLATE}\nA first rule.\n"),
        )],
    );
    let out = fx.core().write(&req, &ctx).unwrap();
    assert_eq!(refusal(&out).code, RefusalCode::ApprovalRequired);
}

#[test]
fn cross_session_withdraw_next_step_names_reject_subcommand() {
    let fx = Fixture::corpus(&[]);
    proposed(
        &propose(
            &fx.core(),
            &request("req-withdraw-cmd", vec![delete(&fx, LONE, None)]),
            &who(),
        )
        .unwrap(),
    );
    let refusal = withdraw_proposal(&fx.core(), "req-withdraw-cmd", "Not mine", "other-session")
        .unwrap()
        .unwrap_err();
    assert!(
        refusal.next_step.contains("second-brain reject"),
        "{}",
        refusal.next_step
    );
    assert!(
        !refusal.next_step.contains("proposals reject"),
        "{}",
        refusal.next_step
    );
}

#[test]
fn refused_approval_preserves_process_scoped_session_followup() {
    let fx = Fixture::corpus(&[]);
    let proc_who = SessionIdentity {
        session: "proc:boot-9:42:999".into(),
        boot_id: "boot-9".into(),
        pid: Some(42),
        process_start_time: Some(999),
    };
    proposed(
        &propose(
            &fx.core(),
            &request("req-proc-scope", vec![delete(&fx, LONE, None)]),
            &proc_who,
        )
        .unwrap(),
    );
    // A concurrent human edit causes approval to refuse with ManualEdit and update the followup.
    fx.edit(LONE, "# Changed on disk\n\nHuman edit.\n");
    let out = approve_proposal(&fx.core(), "req-proc-scope", ApprovedVia::Tty).unwrap();
    assert_eq!(refusal(&out).code, RefusalCode::ManualEdit);
    let row: (String, Option<i64>, Option<i64>) = fx
        .db(Db::State)
        .query_row(
            "SELECT boot_id, pid, process_start_time FROM followups \
             WHERE session = ?1 AND path = ?2",
            [&proc_who.session, LONE],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(row, ("boot-9".to_owned(), Some(42), Some(999)));
}
