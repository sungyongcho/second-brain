//! `search.sqlite`: the full rebuild, full-text search, and an incremental sync that always
//! equals a rebuild of the same Vault.

mod support;

use std::collections::BTreeSet;

use rusqlite::Connection;
use sb_core::storage::Db;
use sb_core::turn::Core;
use support::*;

const LINKER: &str = "Notes/forward-links.md";
const MISSING: &str = "Notes/not-yet.md";
const TOKENIZER: &str = "Projects/acme-api/plans/search-index/slices/tokenizer.md";
const RANKING: &str = "Projects/acme-api/plans/search-index/slices/ranking.md";
const PLAN: &str = "Projects/acme-api/plans/search-index/search-index.md";

/// Syncs the index incrementally, rebuilds a second index of the same Vault from scratch, and
/// asserts both hold the same rows.
fn assert_sync_equals_rebuild(fx: &Fixture, other_state: &tempfile::TempDir) {
    let report = fx.core().index(false).unwrap().unwrap();
    if let Some(r) = &report {
        assert!(!r.rebuilt, "the step was incremental");
    }
    let incremental = sb_core::index::logical_dump(&fx.db(Db::Search)).unwrap();
    let mut opts = fx.options();
    opts.state_path = other_state.path().join("state");
    let core = Core::open(opts).unwrap();
    let rebuilt = core.index(true).unwrap().unwrap().unwrap();
    assert!(rebuilt.rebuilt);
    let fresh =
        sb_core::index::logical_dump(&core.storage().unwrap().open(Db::Search).unwrap()).unwrap();
    if incremental != fresh {
        for key in [
            "notes",
            "chunks",
            "tags",
            "edges",
            "findings",
            "paragraphs",
            "evidence",
            "fts",
            "meta",
        ] {
            assert_eq!(incremental[key], fresh[key], "table {key} differs");
        }
    }
}

fn scalar(conn: &Connection, sql: &str, path: &str) -> Option<String> {
    conn.query_row(sql, [path], |r| r.get::<_, Option<String>>(0))
        .ok()
        .flatten()
}

fn edge_resolution(fx: &Fixture) -> Option<String> {
    scalar(
        &fx.db(Db::Search),
        "SELECT resolved_path FROM edges WHERE source = ?1 AND target = 'Notes/not-yet'",
        LINKER,
    )
}

fn standing(fx: &Fixture, path: &str) -> String {
    scalar(
        &fx.db(Db::Search),
        "SELECT standing FROM notes WHERE path = ?1",
        path,
    )
    .unwrap()
}

#[test]
fn a_rebuild_projects_the_corpus_and_feeds_full_text_search() {
    let fx = Fixture::corpus(&[]);
    let report = fx.core().index(true).unwrap().unwrap().unwrap();
    assert!(report.rebuilt);
    assert_eq!(report.indexed_commit, fx.head());
    let search = fx.db(Db::Search);
    let notes: i64 = search
        .query_row("SELECT count(*) FROM notes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(notes as usize, report.upserted.len());
    assert!(notes >= 20, "{notes} notes");
    let hits: Vec<String> = search
        .prepare(
            "SELECT n.path FROM notes_fts f JOIN notes n ON n.id = f.rowid \
             WHERE notes_fts MATCH 'tokenizer' ORDER BY n.path",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(hits.contains(&TOKENIZER.to_owned()), "{hits:?}");
    let chunk: String = search
        .query_row(
            "SELECT n.path || ' > ' || c.breadcrumb FROM chunks_fts f \
             JOIN chunks c ON c.id = f.rowid JOIN notes n ON n.id = c.note_id \
             WHERE chunks_fts MATCH 'porter'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(chunk, format!("{TOKENIZER} > Tokenizer > Scope"));
    // The glossary's anchored link to `#Server` is valid and resolved.
    let (resolved, valid): (String, i64) = search
        .query_row(
            "SELECT resolved_path, anchor_valid FROM edges \
             WHERE source = 'Notes/search-glossary.md' AND anchor = 'Server'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(resolved, "Notes/repeated-headings.md");
    assert_eq!(valid, 1);
    // Nothing changed: a refresh is a no-op.
    assert!(fx.core().index(false).unwrap().unwrap().is_none());
}

#[test]
fn an_incremental_sync_always_equals_a_rebuild() {
    let fx = Fixture::corpus(&[]);
    let other = tempfile::tempdir().unwrap();
    fx.core().index(true).unwrap().unwrap();
    let generation = |fx: &Fixture| {
        sb_core::index::meta(&fx.db(Db::Search), "index_generation")
            .unwrap()
            .unwrap()
    };
    let start = generation(&fx);

    // 1. An uncommitted note linking to a note that does not exist yet.
    fx.edit(
        LINKER,
        &note(
            "Forward Links",
            "Points ahead to [[Notes/not-yet]] before it exists.",
        ),
    );
    assert_sync_equals_rebuild(&fx, &other);
    assert_eq!(edge_resolution(&fx), None);
    assert_ne!(generation(&fx), start);

    // 2. The missing target appears: the linker's edge is repaired without touching the linker.
    fx.edit(MISSING, &note("Not Yet", "Now it exists."));
    assert_sync_equals_rebuild(&fx, &other);
    assert_eq!(edge_resolution(&fx).as_deref(), Some(MISSING));

    // 3. And disappears again.
    std::fs::remove_file(fx.path(MISSING)).unwrap();
    assert_sync_equals_rebuild(&fx, &other);
    assert_eq!(edge_resolution(&fx), None);

    // 4. Every slice finishes in a person's commit: the parent plan's standing flips.
    let plan_before = standing(&fx, PLAN);
    fx.edit(
        TOKENIZER,
        &(fx.read(TOKENIZER)
            .replace("state: in_progress", "state: completed")
            + "\nCompleted once the stemming tests passed.\n"),
    );
    fx.edit(
        RANKING,
        &(fx.read(RANKING)
            .replace("state: planned", "state: completed")
            + "\n## State Changes\n\nStarted after the tokenizer.\n\nCompleted once the query set \
               passed.\n"),
    );
    fx.human_commit("Finish the search index slices");
    assert_sync_equals_rebuild(&fx, &other);
    assert_ne!(
        standing(&fx, PLAN),
        plan_before,
        "the plan's standing follows its slices"
    );

    // 5. A renamed heading breaks an anchored link in another note.
    let headings = "Notes/repeated-headings.md";
    fx.edit(
        headings,
        &fx.read(headings).replace("## Server", "## Backend"),
    );
    assert_sync_equals_rebuild(&fx, &other);
    let valid: i64 = fx
        .db(Db::Search)
        .query_row(
            "SELECT anchor_valid FROM edges \
             WHERE source = 'Notes/search-glossary.md' AND anchor = 'Server'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(valid, 0);

    // 6. Hidden and unreadable entries go to the survey, not the notes.
    fx.edit("Notes/.draft.md", "# Draft\n\nHidden.\n");
    assert_sync_equals_rebuild(&fx, &other);
    let survey = sb_core::index::meta(&fx.db(Db::Search), "survey_json")
        .unwrap()
        .unwrap();
    assert!(survey.contains("Notes/.draft.md"), "{survey}");
}

#[test]
fn a_core_write_repairs_incoming_edges_in_its_own_turn() {
    let fx = Fixture::corpus(&[(
        LINKER,
        "# Forward Links\n\nPoints ahead to [[Notes/not-yet]] before it exists.\n",
    )]);
    let other = tempfile::tempdir().unwrap();
    fx.core().index(true).unwrap().unwrap();
    assert_eq!(edge_resolution(&fx), None);
    committed(&fx.write(&request(
        "req-repair",
        vec![put(MISSING, None, &note("Not Yet", "Written by Core."))],
    )));
    // Step 10 already repaired the edge; nothing is left for a refresh.
    assert_eq!(edge_resolution(&fx).as_deref(), Some(MISSING));
    assert_eq!(fx.indexed_commit(), fx.head());
    assert!(fx.core().index(false).unwrap().unwrap().is_none());
    assert_sync_equals_rebuild(&fx, &other);
}

#[test]
fn an_index_from_an_unrelated_history_is_rebuilt() {
    let fx = Fixture::corpus(&[]);
    fx.core().index(true).unwrap().unwrap();
    fx.db(Db::Search)
        .execute(
            "UPDATE meta SET value = ?1 WHERE key = 'indexed_commit'",
            ["0".repeat(40)],
        )
        .unwrap();
    let report = fx.core().index(false).unwrap().unwrap().unwrap();
    assert!(report.rebuilt);
    assert_eq!(fx.indexed_commit(), fx.head());
}

/// A sync projects a note again only for a change it can see, so rows another build projected
/// would stay as that build wrote them. An index that holds such rows is rebuilt instead: one
/// that Release 1 built (no stamp), one that another projection version built, and one that a
/// build without the stamp wrote into since (its generation moved past the stamp).
#[test]
fn an_index_another_build_projected_is_rebuilt() {
    let fx = Fixture::corpus(&[]);
    fx.core().index(true).unwrap().unwrap();
    let stamp = |fx: &Fixture| {
        let search = fx.db(Db::Search);
        ["projection_version", "projection_generation"]
            .map(|key| sb_core::index::meta(&search, key).unwrap().unwrap())
    };
    let generation = |fx: &Fixture| {
        sb_core::index::meta(&fx.db(Db::Search), "index_generation")
            .unwrap()
            .unwrap()
    };
    let current = |fx: &Fixture| {
        [
            sb_core::index::PROJECTION_VERSION.to_owned(),
            generation(fx),
        ]
    };
    assert_eq!(stamp(&fx), current(&fx));

    // A sync of this build moves the stamp on with the generation.
    fx.edit(LINKER, &note("Forward Links", "Points nowhere yet."));
    let report = fx.core().index(false).unwrap().unwrap().unwrap();
    assert!(!report.rebuilt);
    assert_eq!(stamp(&fx), current(&fx));

    for earlier in [
        "DELETE FROM meta WHERE key IN ('projection_version', 'projection_generation')",
        "UPDATE meta SET value = '1' WHERE key = 'projection_version'",
        "UPDATE meta SET value = value + 1 WHERE key = 'index_generation'",
    ] {
        let search = fx.db(Db::Search);
        search.execute(earlier, []).unwrap();
        // A row this build does not project, on a note no sync has a reason to touch.
        search
            .execute(
                "INSERT INTO note_paragraphs(note_id, ord, para_hash, start_line) \
                 SELECT id, 99, 'earlier', 1 FROM notes WHERE path = 'Notes/search-glossary.md'",
                [],
            )
            .unwrap();
        drop(search);
        let report = fx.core().index(false).unwrap().unwrap().unwrap();
        assert!(report.rebuilt, "{earlier}");
        assert_eq!(stamp(&fx), current(&fx), "{earlier}");
        let left: i64 = fx
            .db(Db::Search)
            .query_row(
                "SELECT count(*) FROM note_paragraphs WHERE para_hash = 'earlier'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0, "{earlier}");
        // The rebuilt index is this build's: nothing is left for a refresh.
        assert!(fx.core().index(false).unwrap().unwrap().is_none());
    }

    // A sync never vouches for rows it did not write: only a rebuild stamps such an index.
    let mut search = fx.db(Db::Search);
    search
        .execute("DELETE FROM meta WHERE key = 'projection_generation'", [])
        .unwrap();
    let core = fx.core();
    let snap = core.snapshot().unwrap();
    let synced = sb_core::index::sync_paths(&mut search, &snap, core.repo(), &BTreeSet::new());
    assert!(!synced.unwrap().rebuilt);
    assert!(!sb_core::index::projection_current(&search).unwrap());
    drop(search);
    assert!(core.index(false).unwrap().unwrap().unwrap().rebuilt);
    assert_eq!(stamp(&fx), current(&fx));
}
