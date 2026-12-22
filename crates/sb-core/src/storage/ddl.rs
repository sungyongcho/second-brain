//! The schema of the four databases.
//!
//! Each constant is executed as one batch inside the opening `BEGIN IMMEDIATE` transaction;
//! every statement is idempotent (`IF NOT EXISTS`, `INSERT OR IGNORE`).

/// `state.sqlite`: permanent runtime state (`synchronous = FULL`, backed up).
pub const STATE: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
);
INSERT OR IGNORE INTO meta(key, value) VALUES ('schema_version', '1');
-- Application atomically writes ('vault_id', '<uuid>') in the same init transaction.

CREATE TABLE IF NOT EXISTS request_ledger (
    request_id   TEXT PRIMARY KEY NOT NULL,
    input_digest TEXT NOT NULL CHECK(length(input_digest) = 64 AND input_digest NOT GLOB '*[^0-9a-f]*'),
    commit_sha   TEXT NOT NULL,
    recorded_at  REAL NOT NULL DEFAULT (unixepoch('subsec'))
);

CREATE TABLE IF NOT EXISTS proposals (
    request_id    TEXT PRIMARY KEY NOT NULL,
    input_digest  TEXT NOT NULL CHECK(length(input_digest) = 64 AND input_digest NOT GLOB '*[^0-9a-f]*'),
    session       TEXT NOT NULL,
    change_set    TEXT CHECK(change_set IS NULL OR json_valid(change_set)),
    diff_manifest TEXT NOT NULL CHECK(json_valid(diff_manifest)), -- versioned full reviewed diff + computed inbound rewrites
    approvals     TEXT NOT NULL CHECK(json_valid(approvals)),     -- JSON path-to-kinds map
    followers     TEXT NOT NULL CHECK(json_valid(followers)),     -- JSON array of affected paths
    state         TEXT NOT NULL CHECK(state IN ('pending', 'committed', 'refused', 'withdrawn')),
    refusal       TEXT CHECK(refusal IS NULL OR json_valid(refusal)),
    commit_sha    TEXT,
    approved_via  TEXT CHECK(approved_via IN ('tty', 'ui')),
    withdrawn_by  TEXT CHECK(withdrawn_by IN ('proposer', 'owner')),
    reason        TEXT,
    created_at    REAL NOT NULL DEFAULT (unixepoch('subsec')),
    decided_at    REAL,
    CHECK((state = 'pending')   = (change_set IS NOT NULL)),
    CHECK((state = 'pending')   = (decided_at IS NULL)),
    CHECK((state = 'committed') = (commit_sha IS NOT NULL)),
    CHECK((state = 'refused')   = (refusal IS NOT NULL)),
    CHECK((state = 'withdrawn') = (withdrawn_by IS NOT NULL)),
    CHECK((state = 'withdrawn') = (reason IS NOT NULL))
);
CREATE INDEX IF NOT EXISTS proposals_state_created ON proposals(state, created_at);

CREATE TABLE IF NOT EXISTS followups (
    session            TEXT NOT NULL,
    boot_id            TEXT NOT NULL,   -- host boot UUID or 'persistent' (exempt from dead-boot/pid reap)
    pid                INTEGER,         -- owning process PID (NULL when boot_id = 'persistent')
    process_start_time INTEGER,         -- OS process start ticks/epoch (NULL when boot_id = 'persistent')
    path               TEXT NOT NULL,
    request_id         TEXT NOT NULL,
    code               TEXT NOT NULL,
    next_step          TEXT NOT NULL,
    state              TEXT NOT NULL CHECK(state IN ('open', 'closed', 'expired')),
    reason             TEXT,
    created_at         REAL NOT NULL DEFAULT (unixepoch('subsec')),
    closed_at          REAL,
    PRIMARY KEY (session, path),
    CHECK((state = 'open') = (closed_at IS NULL)),
    CHECK(state != 'open' OR reason IS NULL)
);
CREATE INDEX IF NOT EXISTS followups_open ON followups(state, boot_id, created_at) WHERE state = 'open';

-- A cache of the `Acknowledged` trailers of the Vault history, one row per trailer, in history
-- order. `meta.acknowledged_through` names the Vault commit the rows are complete through;
-- recovery rebuilds them from the trailers.
CREATE TABLE IF NOT EXISTS acknowledgements (
    seq          INTEGER PRIMARY KEY AUTOINCREMENT,
    repository   TEXT NOT NULL,   -- the repository as its hub lists it
    commit_sha   TEXT NOT NULL,   -- the repository commit acknowledged
    digest       TEXT NOT NULL CHECK(digest IN ('clean', 'unknown') OR (length(digest) = 64 AND digest NOT GLOB '*[^0-9a-f]*')),
    vault_commit TEXT NOT NULL,   -- the Core commit that carries the trailer
    kind         TEXT NOT NULL CHECK(kind IN ('record', 'reason')),
    subject      TEXT NOT NULL,   -- the subject of that commit: the reason of the request
    at           INTEGER NOT NULL, -- its committer time, in seconds since the UNIX epoch
    UNIQUE(vault_commit, repository, commit_sha, digest)
);
CREATE INDEX IF NOT EXISTS acknowledgements_repository ON acknowledgements(repository, seq);
"#;

/// `search.sqlite`: the rebuildable lexical index, link graph and persisted judge projection.
pub const SEARCH: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
);
INSERT OR IGNORE INTO meta(key, value) VALUES
    ('schema_version', '1'),
    ('index_generation', '0'),
    ('indexed_commit', '');
-- Application atomically writes ('vault_id', '<uuid>') and ('index_epoch', '<uuid>') on creation/rebuild.

CREATE TABLE IF NOT EXISTS notes (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    path               TEXT NOT NULL UNIQUE,
    folder             TEXT NOT NULL,
    stem               TEXT NOT NULL,
    title              TEXT NOT NULL,
    role               TEXT NOT NULL CHECK(role IN ('hub','rules','todo','plan','slice','log','account','note')),
    area               TEXT NOT NULL,     -- Projects|Accounts|Deployments|Devices|Life|Notes|System|root
    scope              TEXT NOT NULL,     -- owner/device slug or area prefix
    standing           TEXT NOT NULL DEFAULT 'active' CHECK(standing IN ('active','finished')),
    summary            TEXT NOT NULL,     -- lead paragraph (<= 300 chars)
    aliases_text       TEXT NOT NULL DEFAULT '',
    tags_text          TEXT NOT NULL DEFAULT '',
    frontmatter_json   TEXT NOT NULL DEFAULT '{}' CHECK(json_valid(frontmatter_json)),
    verified_at        TEXT,              -- ISO date/timestamp if present, else NULL
    char_count         INTEGER NOT NULL CHECK(char_count >= 0),
    signature          TEXT NOT NULL,     -- dev:ino:size:mtime_ns:ctime_ns stat signature
    revision           TEXT NOT NULL,     -- SHA-256 hex of current working-tree bytes
    head_revision      TEXT,              -- SHA-256 hex at Git HEAD (NULL if untracked; revision != head_revision => manual edit)
    committed_at       REAL,              -- UNIX timestamp of last content-changing Git commit (drives stale_running_slice)
    mtime_ns           INTEGER NOT NULL,
    ctime_ns           INTEGER NOT NULL,
    size               INTEGER NOT NULL CHECK(size >= 0),
    indexed_at         REAL NOT NULL DEFAULT (unixepoch('subsec'))
);
CREATE INDEX IF NOT EXISTS notes_folder   ON notes(folder);
CREATE INDEX IF NOT EXISTS notes_stem     ON notes(stem COLLATE NOCASE);
CREATE INDEX IF NOT EXISTS notes_area     ON notes(area);
CREATE INDEX IF NOT EXISTS notes_scope    ON notes(scope);
CREATE INDEX IF NOT EXISTS notes_role     ON notes(role);
CREATE INDEX IF NOT EXISTS notes_standing ON notes(standing);

CREATE TABLE IF NOT EXISTS chunks (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    note_id     INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
    ord         INTEGER NOT NULL CHECK(ord >= 0),
    breadcrumb  TEXT NOT NULL,
    level       INTEGER NOT NULL CHECK(level >= 0),
    start_line  INTEGER NOT NULL CHECK(start_line >= 1),
    end_line    INTEGER NOT NULL CHECK(end_line >= start_line),
    text        TEXT NOT NULL,
    chunk_hash  TEXT NOT NULL,            -- model-agnostic SHA-256 of (breadcrumb || '\n' || text)
    UNIQUE(note_id, ord)
);
CREATE INDEX IF NOT EXISTS chunks_note ON chunks(note_id);
CREATE INDEX IF NOT EXISTS chunks_hash ON chunks(chunk_hash);

CREATE TABLE IF NOT EXISTS tags (
    note_id INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
    tag     TEXT NOT NULL,
    PRIMARY KEY (note_id, tag)
);
CREATE INDEX IF NOT EXISTS tags_tag ON tags(tag);

-- Unified link graph: drives Structural Graph PPR, 1-hop hints, pull_note links, and health.
-- Document link resolution (resolved_path / reason) is decoupled from heading-anchor validity (anchor_valid).
CREATE TABLE IF NOT EXISTS edges (
    source        TEXT NOT NULL REFERENCES notes(path) ON DELETE CASCADE ON UPDATE CASCADE,
    ordinal       INTEGER NOT NULL CHECK(ordinal >= 0),
    place         TEXT,                  -- frontmatter key or NULL for body
    line          INTEGER NOT NULL CHECK(line >= 1),
    target        TEXT NOT NULL DEFAULT '', -- '' for same-note self-anchor [[#Heading]]
    anchor        TEXT,                  -- optional #heading or ^block-id
    embed         INTEGER NOT NULL DEFAULT 0 CHECK(embed IN (0, 1)),
    target_path   TEXT,                  -- canonical Vault path (populated even when reason = 'missing')
    resolved_path TEXT,                  -- canonical Vault path ONLY when target exists and is valid
    reason        TEXT CHECK(reason IN ('missing', 'not_full_path')),
    anchor_valid  INTEGER NOT NULL DEFAULT 1 CHECK(anchor_valid IN (0, 1)),
    PRIMARY KEY (source, ordinal),
    CHECK((resolved_path IS NOT NULL) = (reason IS NULL))
);
CREATE INDEX IF NOT EXISTS edges_target   ON edges(target_path);
CREATE INDEX IF NOT EXISTS edges_resolved ON edges(resolved_path);

-- Persisted per-note judge projection (enables 5-15 ms index-only hooks & incremental health/writes).
CREATE TABLE IF NOT EXISTS note_findings (
    note_id    INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
    ord        INTEGER NOT NULL CHECK(ord >= 0),
    severity   TEXT NOT NULL CHECK(severity IN ('reject', 'block', 'advisory')),
    code       TEXT NOT NULL,
    detail     TEXT NOT NULL,
    next_step  TEXT NOT NULL,
    PRIMARY KEY (note_id, ord)
);
CREATE INDEX IF NOT EXISTS note_findings_sev ON note_findings(severity, code);

-- Hashes of normalized non-log paragraphs with >= 40 chars outside their wikilinks, for O(1)
-- duplicate-paragraph detection in health.
CREATE TABLE IF NOT EXISTS note_paragraphs (
    note_id    INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
    ord        INTEGER NOT NULL CHECK(ord >= 0),
    para_hash  TEXT NOT NULL,
    start_line INTEGER NOT NULL CHECK(start_line >= 1),
    PRIMARY KEY (note_id, ord)
);
CREATE INDEX IF NOT EXISTS note_paragraphs_hash ON note_paragraphs(para_hash);

-- The records of each note's top-level `sb-evidence` blocks, in note order: a fact (`value`,
-- `kind`) or a question, its source and its period [valid_from, valid_to), open while valid_to
-- is NULL. Dates are YYYY-MM-DD. An index an earlier build created gains the table, empty, when
-- it is next opened for writing, and its rows on the rebuild the projection version asks for.
CREATE TABLE IF NOT EXISTS note_evidence (
    note_id         INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
    ord             INTEGER NOT NULL CHECK(ord >= 0),
    line            INTEGER NOT NULL CHECK(line >= 1),
    key             TEXT NOT NULL,
    value           TEXT,
    question        TEXT,
    kind            TEXT CHECK(kind IN ('observation', 'decision', 'inference', 'absence')),
    source          TEXT NOT NULL,
    valid_from      TEXT NOT NULL,
    valid_to        TEXT,
    observed_at     TEXT,
    resolution      TEXT,
    resolved_source TEXT,
    PRIMARY KEY (note_id, ord),
    CHECK((value IS NULL) != (question IS NULL)),
    CHECK((kind IS NULL) = (value IS NULL)),
    CHECK(valid_to IS NULL OR valid_to > valid_from),
    CHECK((resolution IS NULL) = (resolved_source IS NULL)),
    CHECK(resolution IS NULL OR valid_to IS NOT NULL),
    CHECK(question IS NULL OR (valid_to IS NULL) = (resolution IS NULL))
);
CREATE INDEX IF NOT EXISTS note_evidence_key ON note_evidence(key, valid_from);

CREATE VIRTUAL TABLE IF NOT EXISTS notes_fts USING fts5 (
    title, summary, path, aliases_text, tags_text,
    content = 'notes', content_rowid = 'id',
    tokenize = 'porter unicode61 remove_diacritics 2'
);

CREATE TRIGGER IF NOT EXISTS notes_ai AFTER INSERT ON notes BEGIN
    INSERT INTO notes_fts(rowid, title, summary, path, aliases_text, tags_text)
    VALUES (new.id, new.title, new.summary, new.path, new.aliases_text, new.tags_text);
END;

CREATE TRIGGER IF NOT EXISTS notes_ad AFTER DELETE ON notes BEGIN
    INSERT INTO notes_fts(notes_fts, rowid, title, summary, path, aliases_text, tags_text)
    VALUES ('delete', old.id, old.title, old.summary, old.path, old.aliases_text, old.tags_text);
END;

CREATE TRIGGER IF NOT EXISTS notes_au AFTER UPDATE ON notes BEGIN
    INSERT INTO notes_fts(notes_fts, rowid, title, summary, path, aliases_text, tags_text)
    VALUES ('delete', old.id, old.title, old.summary, old.path, old.aliases_text, old.tags_text);
    INSERT INTO notes_fts(rowid, title, summary, path, aliases_text, tags_text)
    VALUES (new.id, new.title, new.summary, new.path, new.aliases_text, new.tags_text);
END;

CREATE VIRTUAL TABLE IF NOT EXISTS chunks_fts USING fts5 (
    breadcrumb, text,
    content = 'chunks', content_rowid = 'id',
    tokenize = 'porter unicode61 remove_diacritics 2'
);

CREATE TRIGGER IF NOT EXISTS chunks_ai AFTER INSERT ON chunks BEGIN
    INSERT INTO chunks_fts(rowid, breadcrumb, text)
    VALUES (new.id, new.breadcrumb, new.text);
END;

CREATE TRIGGER IF NOT EXISTS chunks_ad AFTER DELETE ON chunks BEGIN
    INSERT INTO chunks_fts(chunks_fts, rowid, breadcrumb, text)
    VALUES ('delete', old.id, old.breadcrumb, old.text);
END;

CREATE TRIGGER IF NOT EXISTS chunks_au AFTER UPDATE ON chunks BEGIN
    INSERT INTO chunks_fts(chunks_fts, rowid, breadcrumb, text)
    VALUES ('delete', old.id, old.breadcrumb, old.text);
    INSERT INTO chunks_fts(rowid, breadcrumb, text)
    VALUES (new.id, new.breadcrumb, new.text);
END;
"#;

/// `vectors.sqlite`: the optional BLOB vector store.
pub const VECTORS: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
);
INSERT OR IGNORE INTO meta(key, value) VALUES ('schema_version', '1');
-- Application writes ('vault_id', '<uuid>'), ('active_model', 'multilingual-e5-small'), ('active_dim', '384').

CREATE TABLE IF NOT EXISTS vec_chunks (
    chunk_hash  TEXT NOT NULL,
    embed_model TEXT NOT NULL,
    embed_dim   INTEGER NOT NULL CHECK(embed_dim > 0),
    embedding   BLOB NOT NULL CHECK(length(embedding) = embed_dim * 4),
    created_at  REAL NOT NULL DEFAULT (unixepoch('subsec')),
    PRIMARY KEY (chunk_hash, embed_model)
);
CREATE INDEX IF NOT EXISTS vec_chunks_model ON vec_chunks(embed_model);
"#;

/// `metrics.sqlite`: best-effort local observability.
pub const METRICS: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
);
INSERT OR IGNORE INTO meta(key, value) VALUES
    ('schema_version', '1'),
    ('dropped_events', '0');

-- Privacy-preserving aggregate counters (NEVER stores query strings or note bodies).
CREATE TABLE IF NOT EXISTS calls (
    day        TEXT NOT NULL,   -- UTC YYYY-MM-DD
    transport  TEXT NOT NULL CHECK(transport IN ('cli', 'mcp_stdio', 'hook', 'ui')),
    client     TEXT NOT NULL CHECK(client IN ('claude-code','codex','antigravity','devin','cursor','grok','opencode','audit','cli','ui','unknown')),
    tool       TEXT NOT NULL,
    outcome    TEXT NOT NULL CHECK(outcome IN ('ok', 'empty', 'refused', 'error')),
    code       TEXT NOT NULL DEFAULT '',   -- of a refusal or an error
    calls      INTEGER NOT NULL DEFAULT 0,
    total_ms   INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (day, transport, client, tool, outcome, code)
);

CREATE TABLE IF NOT EXISTS note_stats (
    path            TEXT PRIMARY KEY NOT NULL,
    read_count      INTEGER NOT NULL DEFAULT 0,
    write_count     INTEGER NOT NULL DEFAULT 0,
    last_read_at    REAL,
    last_written_at REAL
);
"#;
