//! Stage-2 `pull_note` over a real Git Vault.

mod support;

use sb_search::{
    PullBatchItem, PullOutcome, PullRefusal, PullRequest, Pulled, pull_note, pull_notes,
};
use support::*;

const REPEATED: &str = "Notes/repeated-headings.md";
const GLOSSARY: &str = "Notes/search-glossary.md";

fn pull(fx: &Fx, req: PullRequest) -> PullOutcome {
    pull_note(&fx.options(), &req).unwrap()
}

fn pulled(outcome: PullOutcome) -> Pulled {
    match outcome {
        PullOutcome::Pulled(p) => p,
        PullOutcome::Refused(r) => panic!("refused: {r:?}"),
    }
}

fn refused(outcome: PullOutcome) -> PullRefusal {
    match outcome {
        PullOutcome::Refused(r) => r,
        PullOutcome::Pulled(p) => panic!("pulled: {p:?}"),
    }
}

fn path(p: &str) -> PullRequest {
    PullRequest {
        path: p.to_owned(),
        ..PullRequest::default()
    }
}

#[test]
fn full_note_mode_returns_the_live_document_and_links() {
    let fx = Fx::new(&[]);
    let p = pulled(pull(&fx, path(GLOSSARY)));
    assert_eq!(p.mode, "full");
    assert_eq!(
        p.text,
        std::fs::read_to_string(fx.root().join(GLOSSARY)).unwrap()
    );
    assert_eq!(p.revision, sb_core::vault::revision(p.text.as_bytes()));
    assert!(p.committed && !p.truncated);
    assert_eq!((p.start_line, p.end_line), (1, 14));
    assert_eq!(
        p.outbound_links.unwrap(),
        ["Notes/embedding-models.md", "Notes/repeated-headings.md"]
    );
    let hub = pulled(pull(&fx, path(HUB)));
    let inbound = hub.inbound_links.unwrap();
    for source in [DEPLOYMENT, OUTAGE_LOG, "System/rules/shared.md"] {
        assert!(inbound.contains(&source.to_owned()), "{inbound:?}");
    }
    // The `.md` suffix may be left out.
    assert_eq!(
        pulled(pull(&fx, path("Notes/search-glossary"))).path,
        GLOSSARY
    );
}

#[test]
fn uncommitted_edits_are_live_and_not_committed() {
    let fx = Fx::new(&[]);
    let text = "# Search Glossary\n\nShort definitions, edited by hand.\n";
    fx.edit(GLOSSARY, text);
    let p = pulled(pull(&fx, path(GLOSSARY)));
    assert_eq!(p.text, text);
    assert!(!p.committed);
}

#[test]
fn full_note_mode_is_capped_at_64_kib() {
    let big = format!(
        "# Big Note\n\nA lead for the big note.\n\n## Body\n\n{}\n",
        "\u{ac00}\u{b098}\u{b2e4}\u{b77c} ".repeat(6_000)
    );
    let fx = Fx::new(&[("Notes/big-note.md", big.clone())]);
    let p = pulled(pull(&fx, path("Notes/big-note.md")));
    assert!(p.truncated);
    assert!(p.text.len() <= sb_search::pull::MAX_FULL_BYTES);
    assert!(big.starts_with(&p.text));
    assert_eq!(p.revision, sb_core::vault::revision(big.as_bytes()));
}

/// A truncated full pull ends after a whole line, `end_line` names the last line it returns, and
/// a line span from `end_line + 1` continues it without losing a byte.
#[test]
fn a_truncated_pull_names_the_last_line_it_returns() {
    let line = format!("{}\n", "x".repeat(80));
    let big = format!("# Many Lines\n\nA lead.\n\n{}", line.repeat(1_200));
    let fx = Fx::new(&[("Notes/many-lines.md", big.clone())]);
    let p = pulled(pull(&fx, path("Notes/many-lines.md")));
    assert!(p.truncated);
    assert!(p.text.len() <= sb_search::pull::MAX_FULL_BYTES);
    assert!(p.text.ends_with('\n'), "cut inside a line");
    assert_eq!(p.start_line, 1);
    assert_eq!(
        p.end_line,
        p.text.lines().count(),
        "end_line past the returned text"
    );
    let total = big.lines().count();
    assert!(p.end_line < total);
    let rest = pulled(pull(
        &fx,
        PullRequest {
            lines: Some((p.end_line + 1, total)),
            ..path("Notes/many-lines.md")
        },
    ));
    assert_eq!(format!("{}{}\n", p.text, rest.text), big);
}

#[test]
fn sections_resolve_by_breadcrumb_and_refuse_ambiguity() {
    let fx = Fx::new(&[]);
    let r = refused(pull(
        &fx,
        PullRequest {
            section: Some("Setup".into()),
            ..path(REPEATED)
        },
    ));
    assert_eq!(r.code, "ambiguous_section");
    let spans: Vec<(&str, i64, i64)> = r
        .matches
        .iter()
        .map(|s| (s.breadcrumb.as_str(), s.start_line, s.end_line))
        .collect();
    assert_eq!(
        spans,
        [
            ("Repeated Headings > Server > Setup", 7, 9),
            ("Repeated Headings > Client > Setup", 17, 19),
        ]
    );
    let p = pulled(pull(
        &fx,
        PullRequest {
            section: Some("Client > Setup".into()),
            ..path(REPEATED)
        },
    ));
    assert_eq!(p.mode, "section");
    assert_eq!(
        p.breadcrumb.as_deref(),
        Some("Repeated Headings > Client > Setup")
    );
    assert_eq!(
        p.text,
        "### Setup\n\nInstall the client package and point it at the server address."
    );
    // A parent section runs to the next heading of its level.
    let server = pulled(pull(
        &fx,
        PullRequest {
            section: Some("Server".into()),
            ..path(REPEATED)
        },
    ));
    assert_eq!((server.start_line, server.end_line), (5, 13));
    let missing = refused(pull(
        &fx,
        PullRequest {
            section: Some("Nowhere".into()),
            ..path(REPEATED)
        },
    ));
    assert_eq!(missing.code, "section_not_found");
    assert_eq!(missing.sections.len(), 7);
}

#[test]
fn line_spans_are_one_based_and_inclusive() {
    let fx = Fx::new(&[]);
    let p = pulled(pull(
        &fx,
        PullRequest {
            lines: Some((3, 3)),
            ..path(GLOSSARY)
        },
    ));
    assert_eq!(
        p.text,
        "Short definitions of search terms used across the Vault."
    );
    assert_eq!((p.mode, p.start_line, p.end_line), ("lines", 3, 3));
    for lines in [(0, 1), (4, 3), (15, 16)] {
        let err = pull_note(
            &fx.options(),
            &PullRequest {
                lines: Some(lines),
                ..path(GLOSSARY)
            },
        )
        .unwrap_err();
        assert_eq!(err.code(), "invalid_request", "{lines:?}");
    }
    let both = pull_note(
        &fx.options(),
        &PullRequest {
            lines: Some((1, 2)),
            section: Some("Terms".into()),
            ..path(GLOSSARY)
        },
    )
    .unwrap_err();
    assert_eq!(both.code(), "invalid_request");
}

#[test]
fn a_stale_revision_refuses_with_refreshed_spans() {
    let fx = Fx::new(&[]);
    let hit = fx.search(&req("search glossary", 1)).results.remove(0);
    let old = hit.revision.clone();
    // A line inserted above shifts every section down by two lines.
    let text = std::fs::read_to_string(fx.root().join(GLOSSARY)).unwrap();
    fx.edit(
        GLOSSARY,
        &text.replacen("\n## Terms", "\nA new paragraph.\n\n## Terms", 1),
    );
    let r = refused(pull(
        &fx,
        PullRequest {
            revision: Some(old.clone()),
            lines: Some((5, 9)),
            ..path(GLOSSARY)
        },
    ));
    assert_eq!(r.code, "stale");
    assert_eq!(r.requested_revision.as_deref(), Some(old.as_str()));
    let fresh = r.revision.clone().unwrap();
    assert_ne!(fresh, old);
    let terms = r
        .sections
        .iter()
        .find(|s| s.breadcrumb.ends_with("Terms"))
        .unwrap();
    assert_eq!(terms.start_line, 7);
    // With the refreshed revision the pull succeeds.
    let p = pulled(pull(
        &fx,
        PullRequest {
            revision: Some(fresh),
            section: Some("Terms".into()),
            ..path(GLOSSARY)
        },
    ));
    assert_eq!(p.start_line, 7);
    // The matching revision passes.
    let current = pulled(pull(&fx, path(GLOSSARY))).revision;
    assert!(matches!(
        pull(
            &fx,
            PullRequest {
                revision: Some(current),
                ..path(GLOSSARY)
            }
        ),
        PullOutcome::Pulled(_)
    ));
}

#[test]
fn missing_documents_get_deterministic_candidates() {
    let fx = Fx::new(&[]);
    let r = refused(pull(&fx, path("Notes/embeding-models.md")));
    assert_eq!(r.code, "source_not_found");
    assert_eq!(r.next_step, "Use search_vault to locate the document.");
    let candidates = r.candidates.clone().unwrap();
    assert!(candidates.len() <= 3 && !candidates.is_empty());
    assert_eq!(candidates[0], "Notes/embedding-models.md");
    assert_eq!(
        refused(pull(&fx, path("Notes/embeding-models.md")))
            .candidates
            .unwrap(),
        candidates
    );
    // System documents are candidates only for a System path.
    let outside = refused(pull(&fx, path("Notes/sharred.md")))
        .candidates
        .unwrap();
    assert!(
        outside.iter().all(|p| !p.starts_with("System/")),
        "{outside:?}"
    );
    let inside = refused(pull(&fx, path("System/rules/sharred.md")))
        .candidates
        .unwrap();
    assert_eq!(inside[0], "System/rules/shared.md");
}

#[test]
fn paths_outside_the_layout_are_invalid() {
    let fx = Fx::new(&[]);
    for bad in ["../etc/passwd", "notes.txt", "Elsewhere/x.md"] {
        let err = pull_note(&fx.options(), &path(bad)).unwrap_err();
        assert_eq!(err.code(), "invalid_path", "{bad}");
    }
}

#[test]
fn a_human_commit_is_indexed_by_the_next_read_and_pulls_as_committed() {
    let fx = Fx::new(&[]);
    let text = "# Search Glossary\n\nShort definitions, committed by a person: quokkaword.\n";
    fx.edit(GLOSSARY, text);
    fx.human_commit("A person's edit");
    // No Core turn is unfinished (settled == published), so the read refreshes to HEAD.
    let p = pulled(pull(&fx, path(GLOSSARY)));
    assert_eq!(p.text, text);
    assert!(p.committed, "freshly human-committed bytes are committed");
    let found = fx.search(&req("quokkaword", 5));
    assert!(!found.index_stale);
    assert_eq!(paths(&found), [GLOSSARY]);
}

#[test]
fn a_repaired_rejected_note_is_searchable_on_the_next_read() {
    let broken = "---\nstate: [unclosed\n---\n# Repaired Note\n\nA lead about wombatword.\n";
    let fx = Fx::new(&[("Notes/repaired-note.md", broken.to_owned())]);
    let indexed: i64 = fx
        .search_db()
        .query_row(
            "SELECT count(*) FROM notes WHERE path = 'Notes/repaired-note.md'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(indexed, 0, "the broken note is rejected");
    assert!(paths(&fx.search(&req("wombatword", 5))).is_empty());
    fx.edit(
        "Notes/repaired-note.md",
        "# Repaired Note\n\nA lead about wombatword.\n",
    );
    let found = fx.search(&req("wombatword", 5));
    assert_eq!(paths(&found), ["Notes/repaired-note.md"]);
}

#[test]
fn a_stale_index_checks_committed_against_the_live_head() {
    let fx = Fx::new(&[]);
    let text = "# Search Glossary\n\nCommitted while a writer holds the lock.\n";
    fx.edit(GLOSSARY, text);
    fx.human_commit("A person's edit");
    let common = fx.core().repo().common_dir().to_owned();
    let _lock =
        sb_core::lock::WriterLock::acquire(&common, std::time::Duration::from_secs(5)).unwrap();
    let p = pulled(pull(&fx, path(GLOSSARY)));
    assert_eq!(p.text, text);
    assert!(p.committed, "the live HEAD blob holds these bytes");
}

#[test]
fn pull_reports_committed_before_index_and_for_judge_rejected_notes() {
    let broken = "---\nstate: [unclosed\n---\n# Broken Note\n\nCommitted despite bad YAML.\n";
    let fx = Fx::new(&[("Notes/broken.md", broken.to_owned())]);
    // After index, the broken note has no row in `notes`, yet its bytes match HEAD.
    let p_rejected = pulled(pull(&fx, path("Notes/broken.md")));
    assert!(
        p_rejected.committed,
        "a committed judge-rejected note still matches HEAD"
    );

    // Without search.sqlite at all, a clean committed note reports committed = true,
    // and an edited working-tree copy reports committed = false.
    let search_db = fx.state_path().join("search.sqlite");
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", search_db.display()));
    }
    let p_clean = pulled(pull(&fx, path(GLOSSARY)));
    assert!(
        p_clean.committed,
        "committed note must report committed = true before index exists"
    );
    fx.edit(GLOSSARY, "# Search Glossary\n\nUncommitted edit.\n");
    let p_dirty = pulled(pull(&fx, path(GLOSSARY)));
    assert!(!p_dirty.committed, "dirty working tree is not committed");
}

fn batch_item(item: &PullBatchItem) -> (&str, Option<&Pulled>, Option<&PullRefusal>) {
    match item {
        PullBatchItem::Ok(p) => ("ok", Some(p), None),
        PullBatchItem::Refused(r) => (r.code, None, Some(r)),
    }
}

#[test]
fn batch_pulls_multiple_notes_and_sections_of_one_note() {
    let fx = Fx::new(&[]);
    let batch = pull_notes(
        &fx.options(),
        &[
            path(GLOSSARY),
            PullRequest {
                section: Some("Server > Setup".into()),
                ..path(REPEATED)
            },
            PullRequest {
                section: Some("Client > Setup".into()),
                ..path("Notes/repeated-headings")
            },
        ],
    )
    .unwrap();
    assert_eq!(batch.results.len(), 3);
    assert!(!batch.truncated);
    let (status, full, _) = batch_item(&batch.results[0]);
    assert_eq!(status, "ok");
    assert_eq!(full.unwrap().mode, "full");
    let server = match &batch.results[1] {
        PullBatchItem::Ok(p) => p,
        other => panic!("server section failed: {other:?}"),
    };
    let client = match &batch.results[2] {
        PullBatchItem::Ok(p) => p,
        other => panic!("client section failed: {other:?}"),
    };
    assert_eq!(server.path, REPEATED);
    assert_eq!(client.path, REPEATED);
    assert_eq!(
        server.breadcrumb.as_deref(),
        Some("Repeated Headings > Server > Setup")
    );
    assert_eq!(
        client.breadcrumb.as_deref(),
        Some("Repeated Headings > Client > Setup")
    );
    assert!(server.text.contains("Install the server package"));
    assert!(client.text.contains("Install the client package"));
    let serialized = serde_json::to_value(&batch.results[0]).unwrap();
    assert_eq!(serialized["status"], "ok");
}

#[test]
fn batch_items_are_independent_across_stale_missing_and_valid_pulls() {
    let fx = Fx::new(&[]);
    let old = pulled(pull(&fx, path(GLOSSARY))).revision;
    fx.edit(
        GLOSSARY,
        "# Search Glossary\n\nEdited after the revision was read.\n",
    );
    let batch = pull_notes(
        &fx.options(),
        &[
            PullRequest {
                revision: Some(old.clone()),
                ..path(GLOSSARY)
            },
            path("Notes/embeding-models.md"),
            PullRequest {
                section: Some("Client > Setup".into()),
                ..path(REPEATED)
            },
        ],
    )
    .unwrap();
    let stale = match &batch.results[0] {
        PullBatchItem::Refused(r) => r,
        other => panic!("not refused: {other:?}"),
    };
    assert_eq!(stale.code, "stale");
    assert_eq!(stale.requested_revision.as_deref(), Some(old.as_str()));
    assert!(!stale.sections.is_empty());
    let serialized = serde_json::to_value(&batch.results[0]).unwrap();
    assert_eq!(serialized["status"], "refused");
    let missing = match &batch.results[1] {
        PullBatchItem::Refused(r) => r,
        other => panic!("not refused: {other:?}"),
    };
    assert_eq!(missing.code, "source_not_found");
    assert_eq!(
        missing.candidates.as_ref().unwrap()[0],
        "Notes/embedding-models.md"
    );
    assert!(matches!(&batch.results[2], PullBatchItem::Ok(p) if p.text.contains("client package")));
}

#[test]
fn batch_byte_budget_truncates_one_item_and_refuses_the_rest() {
    let long = "x".repeat(sb_search::pull::MAX_BATCH_BYTES + 100);
    let text = format!("# Big Line\n\nA lead.\n\n## Body\n\n{long}\n");
    let fx = Fx::new(&[("Notes/big-line.md", text)]);
    let line = pulled(pull(
        &fx,
        PullRequest {
            lines: Some((7, 7)),
            ..path("Notes/big-line.md")
        },
    ));
    assert_eq!(line.text.len(), sb_search::pull::MAX_BATCH_BYTES + 100);
    let batch = pull_notes(
        &fx.options(),
        &[
            PullRequest {
                lines: Some((7, 7)),
                ..path("Notes/big-line.md")
            },
            PullRequest {
                lines: Some((3, 3)),
                ..path(GLOSSARY)
            },
        ],
    )
    .unwrap();
    assert!(batch.truncated);
    let first = match &batch.results[0] {
        PullBatchItem::Ok(p) => p,
        other => panic!("not pulled: {other:?}"),
    };
    assert!(first.truncated);
    assert_eq!(first.text.len(), sb_search::pull::MAX_BATCH_BYTES);
    assert_eq!((first.start_line, first.end_line), (7, 7));
    let refused = match &batch.results[1] {
        PullBatchItem::Refused(r) => r,
        other => panic!("not refused: {other:?}"),
    };
    assert_eq!(refused.code, "budget_exceeded");
    assert_eq!(refused.detail, "batch byte budget exhausted");
    assert_eq!(
        refused.next_step,
        "Pull the remaining items in a follow-up request."
    );
    assert!(refused.revision.is_some());
}

#[test]
fn batch_size_is_bounded() {
    let fx = Fx::new(&[]);
    for count in [0, sb_search::pull::MAX_BATCH_PULLS + 1] {
        let reqs = vec![path(GLOSSARY); count];
        let err = pull_notes(&fx.options(), &reqs).unwrap_err();
        assert_eq!(err.code(), "invalid_request", "{count}");
    }
    let max = vec![path(GLOSSARY); sb_search::pull::MAX_BATCH_PULLS];
    assert_eq!(
        pull_notes(&fx.options(), &max).unwrap().results.len(),
        sb_search::pull::MAX_BATCH_PULLS
    );
}

/// Links come from the index, the text from the disk: when a writer holds the index back, the
/// answer says that they may differ.
#[test]
fn a_pull_flags_links_older_than_its_text() {
    let fx = Fx::new(&[]);
    let pull = || match pull_note(&fx.options(), &path(GLOSSARY)).unwrap() {
        PullOutcome::Pulled(p) => p,
        PullOutcome::Refused(r) => panic!("refused: {r:?}"),
    };
    assert!(!pull().links_stale);
    let common = fx.core().repo().common_dir().to_owned();
    let lock = sb_core::lock::WriterLock::acquire(&common, std::time::Duration::from_secs(1));
    let text = std::fs::read_to_string(fx.root().join(GLOSSARY)).unwrap();
    fx.edit(GLOSSARY, &format!("{text}\nRun as in [[{DEPLOYMENT}]].\n"));
    let stale = pull();
    assert!(stale.links_stale && stale.text.contains("Run as in [["));
    assert!(
        !stale
            .outbound_links
            .unwrap()
            .contains(&DEPLOYMENT.to_owned())
    );
    drop(lock);
    let fresh = pull();
    assert!(!fresh.links_stale);
    assert!(
        fresh
            .outbound_links
            .unwrap()
            .contains(&DEPLOYMENT.to_owned())
    );
}

#[test]
fn batch_reports_committed_for_judge_rejected_notes() {
    let broken = "---\nstate: [unclosed\n---\n# Broken Note\n\nCommitted despite bad YAML.\n";
    let fx = Fx::new(&[("Notes/broken.md", broken.to_owned())]);
    let batch = pull_notes(&fx.options(), &[path("Notes/broken.md"), path(GLOSSARY)]).unwrap();
    for item in &batch.results {
        let (_, p, _) = batch_item(item);
        assert!(p.unwrap().committed, "{item:?}");
    }
}

#[test]
fn batch_answers_what_exists_and_turns_the_rest_into_item_refusals() {
    let fx = Fx::new(&[]);
    let batch = pull_notes(
        &fx.options(),
        &[
            path(GLOSSARY),
            PullRequest {
                lines: Some((1, 10_000)),
                ..path(REPEATED)
            },
            PullRequest {
                lines: Some((9_000, 10_000)),
                ..path(REPEATED)
            },
        ],
    )
    .unwrap();
    assert!(matches!(&batch.results[0], PullBatchItem::Ok(_)));
    let whole = std::fs::read_to_string(fx.root().join(REPEATED)).unwrap();
    let total = whole.lines().count();
    let PullBatchItem::Ok(all) = &batch.results[1] else {
        panic!("not pulled: {:?}", batch.results[1]);
    };
    assert_eq!((all.start_line, all.end_line), (1, total));
    assert_eq!(all.text.trim_end(), whole.trim_end());
    assert_eq!(
        all.note.as_deref(),
        Some(&*format!(
            "{REPEATED} ends at line {total}, before the line 10000 asked for."
        ))
    );
    let outside = match &batch.results[2] {
        PullBatchItem::Refused(r) => r,
        other => panic!("not refused: {other:?}"),
    };
    assert_eq!(outside.code, "lines_out_of_range");
    assert_eq!(
        outside.detail,
        format!("lines 9000:10000 are outside 1:{total} of {REPEATED}")
    );
    assert_eq!(
        outside.next_step,
        "Pass a line span within the document's current line count."
    );
    assert!(outside.revision.is_some());

    let bad = "Notes/not-utf8.md";
    fx.edit(bad, "# Bad Encoding\n\nA lead.\n");
    std::fs::write(
        fx.root().join(bad),
        b"# Bad Encoding\n\nA lead.\n\n\xff\xfe",
    )
    .unwrap();
    let batch = pull_notes(&fx.options(), &[path(GLOSSARY), path(bad)]).unwrap();
    assert!(matches!(&batch.results[0], PullBatchItem::Ok(_)));
    let unreadable = match &batch.results[1] {
        PullBatchItem::Refused(r) => r,
        other => panic!("not refused: {other:?}"),
    };
    assert_eq!(unreadable.code, "unreadable");
    assert!(unreadable.detail.contains("not valid UTF-8"));
    assert_eq!(
        unreadable.next_step,
        "Inspect the file encoding or permissions before pulling it."
    );
}

#[test]
fn batch_full_note_truncation_sets_the_item_and_batch_flags() {
    let big = format!(
        "# Big Note\n\nA lead for the big note.\n\n## Body\n\n{}\n",
        "abcdefgh\n".repeat(9_000)
    );
    assert!(big.len() > sb_search::pull::MAX_BATCH_BYTES);
    let fx = Fx::new(&[("Notes/big-batch-note.md", big)]);
    let batch = pull_notes(&fx.options(), &[path("Notes/big-batch-note.md")]).unwrap();
    assert!(batch.truncated);
    let pulled = match &batch.results[0] {
        PullBatchItem::Ok(p) => p,
        other => panic!("not pulled: {other:?}"),
    };
    assert!(pulled.truncated);
    assert!(pulled.text.len() <= sb_search::pull::MAX_BATCH_BYTES);
}

fn line_request(note_path: &str, line: usize) -> PullRequest {
    PullRequest {
        lines: Some((line, line)),
        ..path(note_path)
    }
}

#[test]
fn batch_budget_handles_empty_multibyte_and_midline_cuts() {
    let width = sb_search::pull::MAX_BATCH_BYTES;
    let filler = format!(
        "# Filler\n\nA lead.\n\n## Body\n\n{}\n",
        "x".repeat(width - 1)
    );
    let euro = "# Euro\n\nA lead.\n\n## Body\n\n\u{20ac}tail\n";
    let ascii = format!("# Ascii\n\nA lead.\n\n## Body\n\n{}\n", "y".repeat(80));
    let fx = Fx::new(&[
        ("Notes/filler.md", filler),
        ("Notes/euro.md", euro.to_owned()),
        ("Notes/ascii.md", ascii.clone()),
    ]);

    let batch = pull_notes(
        &fx.options(),
        &[
            line_request("Notes/filler.md", 7),
            line_request("Notes/euro.md", 7),
        ],
    )
    .unwrap();
    assert!(batch.truncated);
    assert!(matches!(&batch.results[0], PullBatchItem::Ok(_)));
    let refused = match &batch.results[1] {
        PullBatchItem::Refused(r) => r,
        other => panic!("not refused: {other:?}"),
    };
    assert_eq!(refused.code, "budget_exceeded");
    assert!(refused.revision.is_some());

    let short = format!(
        "# Filler\n\nA lead.\n\n## Body\n\n{}\n",
        "x".repeat(width - 10)
    );
    let fx = Fx::new(&[("Notes/filler.md", short), ("Notes/ascii.md", ascii)]);
    let batch = pull_notes(
        &fx.options(),
        &[
            line_request("Notes/filler.md", 7),
            line_request("Notes/ascii.md", 7),
        ],
    )
    .unwrap();
    assert!(batch.truncated);
    let cut = match &batch.results[1] {
        PullBatchItem::Ok(p) => p,
        other => panic!("not pulled: {other:?}"),
    };
    assert!(cut.truncated && cut.partial_line);
    assert_eq!((cut.start_line, cut.end_line, cut.text.len()), (7, 7, 10));
}

#[test]
fn malformed_line_spans_are_invalid_before_lookup_or_revision_checks() {
    let fx = Fx::new(&[]);
    for (note_path, lines, revision) in [
        ("Notes/missing.md", (0, 1), None),
        (GLOSSARY, (5, 2), Some("0".repeat(64))),
    ] {
        let err = pull_note(
            &fx.options(),
            &PullRequest {
                lines: Some(lines),
                revision,
                ..path(note_path)
            },
        )
        .unwrap_err();
        assert_eq!(err.code(), "invalid_request");
    }
}

#[test]
fn repeated_unindexed_pulls_share_one_committed_answer() {
    let broken = "---\nstate: [unclosed\n---\n# Broken Note\n\nCommitted despite bad YAML.\n";
    let fx = Fx::new(&[("Notes/broken.md", broken.to_owned())]);
    let batch = pull_notes(
        &fx.options(),
        &[path("Notes/broken.md"), path("Notes/broken.md")],
    )
    .unwrap();
    let committed: Vec<bool> = batch
        .results
        .iter()
        .map(|item| match item {
            PullBatchItem::Ok(p) => p.committed,
            other => panic!("not pulled: {other:?}"),
        })
        .collect();
    assert_eq!(committed, [true, true]);
}
