//! The four databases: schema, pragmas, identity, constraints, FTS and WAL concurrency.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::Duration;

use rusqlite::{Connection, params};
use sb_core::storage::vault_id::{self, FILE_NAME, new_uuid};
use sb_core::storage::{Db, Storage, StorageError, open, open_read_only, with_immediate_tx};

fn fresh() -> (tempfile::TempDir, Storage) {
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage {
        state_path: dir.path().join("state"),
        vault_id: new_uuid().unwrap(),
    };
    (dir, storage)
}

fn meta(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
        .ok()
}

fn pragma_i64(conn: &Connection, name: &str) -> i64 {
    conn.query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))
        .unwrap()
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn constraint_fails(result: rusqlite::Result<usize>) -> bool {
    matches!(
        result,
        Err(rusqlite::Error::SqliteFailure(f, _)) if f.code == rusqlite::ErrorCode::ConstraintViolation
    )
}

const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[test]
fn every_open_sets_pragmas_modes_and_meta() {
    let (_dir, storage) = fresh();
    storage.initialize(true).unwrap();
    assert_eq!(mode(&storage.state_path), 0o700);
    for (db, sync, timeout) in [
        (Db::State, 2, 10_000),
        (Db::Search, 1, 10_000),
        (Db::Vectors, 1, 5_000),
        (Db::Metrics, 1, 100),
    ] {
        let conn = storage.open(db).unwrap();
        let journal: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(journal, "wal", "{db:?}");
        assert_eq!(pragma_i64(&conn, "foreign_keys"), 1, "{db:?}");
        assert_eq!(pragma_i64(&conn, "synchronous"), sync, "{db:?}");
        assert_eq!(pragma_i64(&conn, "busy_timeout"), timeout, "{db:?}");
        assert_eq!(
            meta(&conn, "schema_version").as_deref(),
            Some("1"),
            "{db:?}"
        );
        let expected_id = db.holds_vault_id().then(|| storage.vault_id.clone());
        assert_eq!(meta(&conn, "vault_id"), expected_id, "{db:?}");
        let file = storage.state_path.join(db.file_name());
        assert_eq!(mode(&file), 0o600, "{db:?}");
        let wal = storage.state_path.join(format!("{}-wal", db.file_name()));
        if wal.exists() {
            assert_eq!(mode(&wal), 0o600, "{db:?} wal");
        }
    }
    let search = storage.open(Db::Search).unwrap();
    assert_eq!(meta(&search, "index_generation").as_deref(), Some("0"));
    assert_eq!(meta(&search, "indexed_commit").as_deref(), Some(""));
    let epoch = meta(&search, "index_epoch").unwrap();
    assert!(vault_id::is_uuid(&epoch));
    drop(search);
    // Reopening keeps the epoch and every seeded value.
    let search = storage.open(Db::Search).unwrap();
    assert_eq!(meta(&search, "index_epoch").unwrap(), epoch);
    let metrics = storage.open(Db::Metrics).unwrap();
    assert_eq!(meta(&metrics, "dropped_events").as_deref(), Some("0"));
}

#[test]
fn a_loose_state_directory_is_tightened() {
    let (_dir, storage) = fresh();
    std::fs::create_dir_all(&storage.state_path).unwrap();
    std::fs::set_permissions(&storage.state_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let file = storage.state_path.join("state.sqlite");
    std::fs::write(&file, b"").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    storage.open(Db::State).unwrap();
    assert_eq!(mode(&storage.state_path), 0o700);
    assert_eq!(mode(&file), 0o600);
}

#[test]
fn vault_mismatch_and_schema_version_are_refused() {
    let (_dir, storage) = fresh();
    storage.initialize(true).unwrap();
    let other = new_uuid().unwrap();
    for db in [Db::State, Db::Search, Db::Vectors] {
        let err = open(&storage.state_path, db, &other).unwrap_err();
        assert_eq!(err.code(), "vault_mismatch", "{db:?}: {err}");
        let err = open_read_only(&storage.state_path, db, &other).unwrap_err();
        assert_eq!(err.code(), "vault_mismatch", "{db:?}: {err}");
    }
    // Metrics names no Vault.
    open(&storage.state_path, Db::Metrics, &other).unwrap();
    // The refused open changed nothing.
    let state = storage.open(Db::State).unwrap();
    assert_eq!(meta(&state, "vault_id").unwrap(), storage.vault_id);
    state
        .execute(
            "UPDATE meta SET value = '2' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
    drop(state);
    assert_eq!(
        storage.open(Db::State).unwrap_err().code(),
        "schema_version"
    );
    assert_eq!(
        storage.open_read_only(Db::State).unwrap_err().code(),
        "schema_version"
    );
    assert_eq!(
        open(&storage.state_path, Db::State, "not-a-uuid")
            .unwrap_err()
            .code(),
        "vault_id_invalid"
    );
}

#[test]
fn vault_id_lives_in_the_git_common_dir_and_binds_the_databases() {
    let vault = sb_testkit::TempVault::materialize(&sb_testkit::corpus_dir());
    let common = vault.path().join(".git");
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("state");
    let storage = {
        let id = vault_id::read_or_create(&common).unwrap();
        Storage {
            state_path: state_path.clone(),
            vault_id: id,
        }
    };
    let stored = std::fs::read_to_string(common.join(FILE_NAME)).unwrap();
    assert_eq!(stored.trim_end(), storage.vault_id);
    assert_eq!(vault_id::read_or_create(&common).unwrap(), storage.vault_id);
    storage.initialize(false).unwrap();
    // A linked worktree resolves the same common directory.
    let worktree = dir.path().join("linked");
    vault.git(&["worktree", "add", "-q", worktree.to_str().unwrap()]);
    let resolved = vault_id::git_common_dir(&worktree).unwrap();
    assert_eq!(
        std::fs::canonicalize(resolved).unwrap(),
        std::fs::canonicalize(&common).unwrap()
    );
    assert_eq!(vault_id::vault_id(&worktree).unwrap(), storage.vault_id);
    // Replacing the id file makes every Vault-bound database refuse.
    std::fs::remove_file(common.join(FILE_NAME)).unwrap();
    let replaced = vault_id::vault_id(vault.path()).unwrap();
    assert_ne!(replaced, storage.vault_id);
    let err = open(&state_path, Db::State, &replaced).unwrap_err();
    assert!(matches!(err, StorageError::VaultMismatch { .. }), "{err}");
}

#[test]
fn state_defaults_and_checks() {
    let (_dir, storage) = fresh();
    let conn = storage.open(Db::State).unwrap();
    conn.execute(
        "INSERT INTO request_ledger(request_id, input_digest, commit_sha) VALUES ('r1', ?1, 'c1')",
        [DIGEST],
    )
    .unwrap();
    let recorded: f64 = conn
        .query_row("SELECT recorded_at FROM request_ledger", [], |r| r.get(0))
        .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    assert!((recorded - now).abs() < 60.0, "{recorded} vs {now}");
    for bad in [
        "short",
        &DIGEST.to_uppercase(),
        &format!("{}g", &DIGEST[..63]),
    ] {
        assert!(
            constraint_fails(conn.execute(
                "INSERT INTO request_ledger(request_id, input_digest, commit_sha) VALUES ('r2', ?1, 'c')",
                [bad],
            )),
            "{bad}"
        );
    }
    let proposal = |change_set: Option<&str>, diff: &str| {
        conn.execute(
            "INSERT INTO proposals(request_id, input_digest, session, change_set, diff_manifest, \
             approvals, followers, state) VALUES (?1, ?2, 's', ?3, ?4, '{}', '[]', 'pending')",
            params![format!("p{}", diff.len()), DIGEST, change_set, diff],
        )
    };
    proposal(Some("{\"changes\":[]}"), "{\"v\":1}").unwrap();
    assert!(constraint_fails(proposal(
        Some("{\"changes\":[]}"),
        "not json"
    )));
    assert!(constraint_fails(proposal(Some("{broken"), "{\"v\":12}")));
    // A pending proposal carries its change set and no decision time.
    assert!(constraint_fails(proposal(None, "{\"v\":123}")));
    let created: f64 = conn
        .query_row("SELECT created_at FROM proposals", [], |r| r.get(0))
        .unwrap();
    assert!(created > 0.0);
    // followups: open rows carry no closed_at and no reason.
    conn.execute(
        "INSERT INTO followups(session, boot_id, path, request_id, code, next_step, state) \
         VALUES ('s', 'persistent', 'Notes/a.md', 'r1', 'c', 'n', 'open')",
        [],
    )
    .unwrap();
    assert!(constraint_fails(conn.execute(
        "INSERT INTO followups(session, boot_id, path, request_id, code, next_step, state, reason) \
         VALUES ('s', 'persistent', 'Notes/b.md', 'r1', 'c', 'n', 'open', 'why')",
        [],
    )));
}

fn insert_note(conn: &Connection, path: &str, title: &str, summary: &str) -> i64 {
    conn.query_row(
        "INSERT INTO notes(path, folder, stem, title, role, area, scope, summary, char_count, \
         signature, revision, mtime_ns, ctime_ns, size) \
         VALUES (?1, 'Notes', ?2, ?3, 'note', 'Notes', 'Notes', ?4, 10, 'sig', 'rev', 1, 1, 10) \
         ON CONFLICT(path) DO UPDATE SET title = excluded.title, summary = excluded.summary \
         RETURNING id",
        params![path, path.trim_end_matches(".md"), title, summary],
        |r| r.get(0),
    )
    .unwrap()
}

#[test]
fn search_graph_constraints_and_cascades() {
    let (_dir, storage) = fresh();
    let conn = storage.open(Db::Search).unwrap();
    let a = insert_note(&conn, "Notes/a.md", "Alpha", "Alpha summary.");
    insert_note(&conn, "Notes/b.md", "Beta", "Beta summary.");
    assert!(constraint_fails(conn.execute(
        "INSERT INTO notes(path, folder, stem, title, role, area, scope, summary, char_count, \
         signature, revision, mtime_ns, ctime_ns, size) VALUES ('Notes/c.md', 'Notes', 'c', 'C', \
         'person', 'Notes', 'Notes', 's', 1, 's', 'r', 1, 1, 1)",
        [],
    )));
    let standing: String = conn
        .query_row("SELECT standing FROM notes WHERE id = ?1", [a], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(standing, "active");

    // A self-anchor stores target '' and a valid anchor by default.
    conn.execute(
        "INSERT INTO edges(source, ordinal, line, anchor, target_path, resolved_path) \
         VALUES ('Notes/a.md', 0, 3, 'Heading', 'Notes/a.md', 'Notes/a.md')",
        [],
    )
    .unwrap();
    let (target, embed, valid): (String, i64, i64) = conn
        .query_row(
            "SELECT target, embed, anchor_valid FROM edges WHERE ordinal = 0",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((target.as_str(), embed, valid), ("", 0, 1));
    // A missing link keeps its target_path, no resolved_path, and a reason.
    conn.execute(
        "INSERT INTO edges(source, ordinal, line, target, target_path, reason, anchor_valid) \
         VALUES ('Notes/a.md', 1, 4, 'Notes/gone', 'Notes/gone.md', 'missing', 0)",
        [],
    )
    .unwrap();
    // resolved_path and reason exclude each other.
    for (resolved, reason) in [(Some("Notes/b.md"), Some("missing")), (None, None)] {
        assert!(constraint_fails(conn.execute(
            "INSERT INTO edges(source, ordinal, line, target, resolved_path, reason) \
             VALUES ('Notes/a.md', 9, 1, 'x', ?1, ?2)",
            params![resolved, reason],
        )));
    }
    assert!(constraint_fails(conn.execute(
        "INSERT INTO edges(source, ordinal, line, target, resolved_path) VALUES ('Notes/a.md', 8, 0, 'x', 'Notes/b.md')",
        [],
    )));
    assert!(constraint_fails(conn.execute(
        "INSERT INTO edges(source, ordinal, line, target, reason) VALUES ('Notes/a.md', 7, 1, 'x', 'other')",
        [],
    )));
    // An edge's source is a note path; renaming the note carries its edges.
    assert!(constraint_fails(conn.execute(
        "INSERT INTO edges(source, ordinal, line, target, resolved_path) VALUES ('Notes/none.md', 0, 1, 'x', 'Notes/b.md')",
        [],
    )));
    conn.execute("UPDATE notes SET path = 'Notes/a2.md' WHERE id = ?1", [a])
        .unwrap();
    let moved: i64 = conn
        .query_row(
            "SELECT count(*) FROM edges WHERE source = 'Notes/a2.md'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(moved, 2);

    // chunks are unique per (note_id, ord).
    let chunk = |ord: i64| {
        conn.execute(
            "INSERT INTO chunks(note_id, ord, breadcrumb, level, start_line, end_line, text, chunk_hash) \
             VALUES (?1, ?2, 'Alpha', 1, 1, 2, 'body', 'h')",
            params![a, ord],
        )
    };
    chunk(0).unwrap();
    chunk(1).unwrap();
    assert!(constraint_fails(chunk(1)));
    assert!(constraint_fails(conn.execute(
        "INSERT INTO chunks(note_id, ord, breadcrumb, level, start_line, end_line, text, chunk_hash) \
         VALUES (?1, 5, 'x', 0, 3, 2, 't', 'h')",
        [a],
    )));

    conn.execute(
        "INSERT INTO note_findings(note_id, ord, severity, code, detail, next_step) \
         VALUES (?1, 0, 'block', 'lead_missing', 'd', 'n')",
        [a],
    )
    .unwrap();
    assert!(constraint_fails(conn.execute(
        "INSERT INTO note_findings(note_id, ord, severity, code, detail, next_step) \
         VALUES (?1, 1, 'report', 'x', 'd', 'n')",
        [a],
    )));
    conn.execute(
        "INSERT INTO note_paragraphs(note_id, ord, para_hash, start_line) VALUES (?1, 0, 'ph', 5)",
        [a],
    )
    .unwrap();
    assert!(constraint_fails(conn.execute(
        "INSERT INTO note_paragraphs(note_id, ord, para_hash, start_line) VALUES (?1, 1, 'ph', 0)",
        [a],
    )));
    conn.execute("INSERT INTO tags(note_id, tag) VALUES (?1, 'x')", [a])
        .unwrap();

    // An evidence record is a fact (value, kind) or a question, with a period that ends later
    // than it starts and a resolution only where the period is closed.
    let evidence = |ord: i64, columns: &str, values: &str| {
        conn.execute(
            &format!(
                "INSERT INTO note_evidence(note_id, ord, line, key, source, valid_from, {columns}) \
                 VALUES (?1, ?2, 3, 'contract.price', 'agreement p.4', '2024-05-13', {values})"
            ),
            params![a, ord],
        )
    };
    evidence(0, "value, kind", "'44.00', 'decision'").unwrap();
    evidence(1, "question", "'Which value applies?'").unwrap();
    evidence(
        2,
        "question, valid_to, resolution, resolved_source",
        "'Which?', '2024-09-09', '44.00 applies', 'amendment p.2'",
    )
    .unwrap();
    evidence(
        3,
        "value, kind, valid_to",
        "'44.00', 'absence', '2024-05-14'",
    )
    .unwrap();
    // (note_id, ord) is unique.
    assert!(constraint_fails(evidence(
        0,
        "value, kind",
        "'44.00', 'decision'"
    )));
    for (columns, values) in [
        ("value", "'44.00'"),
        ("value, kind", "'44.00', 'guess'"),
        ("question, kind", "'Which?', 'decision'"),
        ("value, question, kind", "'44.00', 'Which?', 'decision'"),
        ("kind", "'decision'"),
        ("value, kind, valid_to", "'44.00', 'decision', '2024-05-13'"),
        (
            "value, kind, valid_to, resolution",
            "'44.00', 'decision', '2024-09-09', 'r'",
        ),
        (
            "value, kind, resolution, resolved_source",
            "'44.00', 'decision', 'r', 's'",
        ),
        ("question, valid_to", "'Which?', '2024-09-09'"),
    ] {
        assert!(constraint_fails(evidence(9, columns, values)), "{columns}");
    }
    // A line is 1-based.
    assert!(constraint_fails(conn.execute(
        "INSERT INTO note_evidence(note_id, ord, line, key, value, kind, source, valid_from) \
         VALUES (?1, 9, 0, 'k', 'v', 'decision', 's', '2024-05-13')",
        [a],
    )));

    // Deleting the note cascades to every child row.
    conn.execute("DELETE FROM notes WHERE id = ?1", [a])
        .unwrap();
    for table in [
        "edges",
        "chunks",
        "note_findings",
        "note_paragraphs",
        "note_evidence",
        "tags",
    ] {
        let left: i64 = conn
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0, "{table}");
    }
}

#[test]
fn fts_follows_upserts_and_stays_consistent() {
    let (_dir, storage) = fresh();
    let conn = storage.open(Db::Search).unwrap();
    let id = insert_note(
        &conn,
        "Notes/embed.md",
        "Embedding pipeline",
        "How embeddings are built.",
    );
    let hits = |query: &str| -> i64 {
        conn.query_row(
            "SELECT count(*) FROM notes_fts WHERE notes_fts MATCH ?1",
            [query],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(hits("embedding"), 1);
    assert_eq!(hits("pipelines"), 1, "porter stemming");
    // The upsert keeps the row id and replaces the indexed text.
    let again = insert_note(&conn, "Notes/embed.md", "Configuration guide", "Settings.");
    assert_eq!(again, id);
    assert_eq!(hits("embedding"), 0);
    assert_eq!(hits("configuration"), 1);
    let rows: i64 = conn
        .query_row("SELECT count(*) FROM notes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 1);
    conn.execute(
        "INSERT INTO chunks(note_id, ord, breadcrumb, level, start_line, end_line, text, chunk_hash) \
         VALUES (?1, 0, 'Configuration guide', 1, 1, 3, 'Caf\u{e9} settings explained', 'h')",
        [id],
    )
    .unwrap();
    let chunk_hits: i64 = conn
        .query_row(
            "SELECT count(*) FROM chunks_fts WHERE chunks_fts MATCH 'cafe'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(chunk_hits, 1, "remove_diacritics");
    conn.execute(
        "UPDATE chunks SET text = 'other words' WHERE note_id = ?1",
        [id],
    )
    .unwrap();
    for table in ["notes_fts", "chunks_fts"] {
        conn.execute(
            &format!("INSERT INTO {table}({table}) VALUES ('integrity-check')"),
            [],
        )
        .unwrap();
    }
    conn.execute("DELETE FROM notes WHERE id = ?1", [id])
        .unwrap();
    assert_eq!(hits("configuration"), 0);
    for table in ["notes_fts", "chunks_fts"] {
        conn.execute(
            &format!("INSERT INTO {table}({table}) VALUES ('integrity-check')"),
            [],
        )
        .unwrap();
    }
}

#[test]
fn vectors_and_metrics_constraints() {
    let (_dir, storage) = fresh();
    let vectors = storage.open(Db::Vectors).unwrap();
    let insert = |hash: &str, model: &str, dim: i64, blob: Vec<u8>| {
        vectors.execute(
            "INSERT INTO vec_chunks(chunk_hash, embed_model, embed_dim, embedding) VALUES (?1, ?2, ?3, ?4)",
            params![hash, model, dim, blob],
        )
    };
    insert("h1", "m1", 2, vec![0; 8]).unwrap();
    insert("h1", "m2", 2, vec![0; 8]).unwrap();
    assert!(
        constraint_fails(insert("h1", "m1", 2, vec![0; 8])),
        "composite key"
    );
    assert!(
        constraint_fails(insert("h2", "m1", 2, vec![0; 7])),
        "blob length"
    );
    assert!(
        constraint_fails(insert("h3", "m1", 0, vec![])),
        "positive dimension"
    );

    let metrics = storage.open(Db::Metrics).unwrap();
    let usage = |transport: &str, client: &str| {
        metrics.execute(
            "INSERT INTO calls(day, transport, client, tool, outcome) VALUES ('2026-01-01', ?1, ?2, 'search', 'ok')",
            params![transport, client],
        )
    };
    usage("mcp_stdio", "claude-code").unwrap();
    usage("cli", "unknown").unwrap();
    assert!(constraint_fails(usage("cli", "someone-else")));
    assert!(constraint_fails(usage("smoke", "cli")));
    metrics
        .execute(
            "INSERT INTO note_stats(path, read_count) VALUES ('Notes/a.md', 1)",
            [],
        )
        .unwrap();
}

#[test]
fn read_only_opens_never_write() {
    let (_dir, storage) = fresh();
    drop(storage.open(Db::Search).unwrap());
    let conn = storage.open_read_only(Db::Search).unwrap();
    assert_eq!(meta(&conn, "schema_version").as_deref(), Some("1"));
    let err = conn
        .execute("INSERT INTO meta(key, value) VALUES ('x', 'y')", [])
        .unwrap_err();
    assert!(
        matches!(&err, rusqlite::Error::SqliteFailure(f, _) if f.code == rusqlite::ErrorCode::ReadOnly),
        "{err}"
    );
    // A missing database is not created by a read-only open.
    assert!(storage.open_read_only(Db::Vectors).is_err());
    assert!(!storage.state_path.join("vectors.sqlite").exists());
}

#[test]
fn immediate_transactions_commit_or_roll_back() {
    let (_dir, storage) = fresh();
    let mut conn = storage.open(Db::State).unwrap();
    with_immediate_tx(&mut conn, |tx| {
        tx.execute(
            "INSERT INTO request_ledger(request_id, input_digest, commit_sha) VALUES ('a', ?1, 'c')",
            [DIGEST],
        )?;
        Ok(())
    })
    .unwrap();
    let err = with_immediate_tx(&mut conn, |tx| {
        tx.execute(
            "INSERT INTO request_ledger(request_id, input_digest, commit_sha) VALUES ('b', ?1, 'c')",
            [DIGEST],
        )?;
        Err::<(), _>(StorageError::Git("abandoned".into()))
    })
    .unwrap_err();
    assert_eq!(err.code(), "git");
    let rows: i64 = conn
        .query_row("SELECT count(*) FROM request_ledger", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 1);
}

#[test]
fn contention_maps_to_busy() {
    let (_dir, storage) = fresh();
    // metrics.sqlite waits only 100 ms, so contention surfaces quickly.
    let mut holder = storage.open(Db::Metrics).unwrap();
    let tx = holder
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    tx.execute("INSERT INTO note_stats(path) VALUES ('Notes/a.md')", [])
        .unwrap();
    let mut other = storage.open_read_only(Db::Metrics).unwrap();
    // Readers are never blocked by the writer under WAL.
    let rows: i64 = other
        .query_row("SELECT count(*) FROM note_stats", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 0);
    drop(other);
    other = Connection::open(storage.state_path.join("metrics.sqlite")).unwrap();
    other.busy_timeout(Duration::from_millis(50)).unwrap();
    let err = with_immediate_tx(&mut other, |_| Ok(())).unwrap_err();
    assert_eq!(err.code(), "busy", "{err}");
    let err = open(&storage.state_path, Db::Metrics, &storage.vault_id).unwrap_err();
    assert_eq!(err.code(), "busy", "{err}");
    tx.commit().unwrap();
    with_immediate_tx(&mut other, |_| Ok(())).unwrap();
}

#[test]
fn wal_readers_and_writers_run_without_busy_snapshot() {
    let (_dir, storage) = fresh();
    drop(storage.open(Db::State).unwrap());
    const WRITERS: usize = 4;
    const READERS: usize = 4;
    const ROWS: usize = 50;
    let barrier = Arc::new(Barrier::new(WRITERS + READERS));
    let failures = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();
    for w in 0..WRITERS {
        let (storage, barrier, failures) = (storage.clone(), barrier.clone(), failures.clone());
        handles.push(std::thread::spawn(move || {
            let mut conn = storage.open(Db::State).unwrap();
            barrier.wait();
            for i in 0..ROWS {
                // A read inside the write transaction would upgrade a deferred one; IMMEDIATE
                // takes the write lock first, so no SQLITE_BUSY_SNAPSHOT can arise.
                let result = with_immediate_tx(&mut conn, |tx| {
                    let count: i64 =
                        tx.query_row("SELECT count(*) FROM request_ledger", [], |r| r.get(0))?;
                    tx.execute(
                        "INSERT INTO request_ledger(request_id, input_digest, commit_sha) VALUES (?1, ?2, ?3)",
                        params![format!("w{w}-{i}"), DIGEST, count.to_string()],
                    )?;
                    Ok(())
                });
                if result.is_err() {
                    failures.fetch_add(1, Ordering::SeqCst);
                }
            }
        }));
    }
    for _ in 0..READERS {
        let (storage, barrier, failures) = (storage.clone(), barrier.clone(), failures.clone());
        handles.push(std::thread::spawn(move || {
            let mut conn = storage.open_read_only(Db::State).unwrap();
            barrier.wait();
            let mut last = 0i64;
            for _ in 0..ROWS * 2 {
                let tx = conn.transaction().unwrap();
                let read = tx.query_row("SELECT count(*) FROM request_ledger", [], |r| {
                    r.get::<_, i64>(0)
                });
                match read {
                    Ok(count) => {
                        assert!(count >= last, "a reader never goes back in time");
                        last = count;
                    }
                    Err(_) => {
                        failures.fetch_add(1, Ordering::SeqCst);
                    }
                }
                tx.finish().unwrap();
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(failures.load(Ordering::SeqCst), 0);
    let conn = storage.open(Db::State).unwrap();
    let rows: i64 = conn
        .query_row("SELECT count(*) FROM request_ledger", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows as usize, WRITERS * ROWS);
    let check: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(check, "ok");
}
