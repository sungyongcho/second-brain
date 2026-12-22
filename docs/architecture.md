# Architecture

Second Brain is one executable. This note is the storage and process design that executable
implements. Numbers below are constants or checks in the repository, not timings measured for
this document. The session-start latency bounds live in [hooks.md](hooks.md).

## Shape of the system

There is no daemon and no network listener in the default path. `second-brain` is the CLI, the
stdio MCP server, the hooks and, when the `ui` feature is on, the loopback viewer.
Each MCP client starts its own `second-brain mcp` process. `second-brain hook session-start`,
`hook stop` and `hook pre-push` are other processes of the same binary. `second-brain ui` is a foreground process that binds a
loopback address only while it runs. A build with `--no-default-features` omits the `ui`
command; that is the container image.

## Source of truth

The Vault is a directory of Markdown files in a Git repository. A successful write is one Git
commit, created with `commit-tree` and moved onto the branch with an expected-old-OID
`update-ref` (`crates/sb-core/src/turn/mod.rs`, step 8). Every database is either a projection
of those files or workflow state that Git does not hold. `index --rebuild` recreates the search
projection from the files.

## Semantic drift audits

Audit state is plain JSON under `<state_path>/audit/`: `settings.json` for the UI-writable
overrides, `state.json` for the watermark, `runs/<run-id>.json` for bounded run history,
`refused.json` for the verified findings no fix has settled yet, `tmp/`
for per-run provider files and staged timer requests, `audit.lock` for the advisory lock that serializes runs, and
`settings.lock` for settings updates. The audit directory and those children are opened through
pinned directory descriptors with `O_NOFOLLOW` name lookups, so replacing a component with a
symlink cannot redirect reads or writes. Audit state is outside the SQLite databases and does not
change their schema version; losing it loses audit history, not proposals, the ledger or the
search projection.

The audit boundary is a provider subprocess, not an API client in this binary. Core builds one
argv array, never invokes a shell, writes the prompt to a private file, caps captured output and
terminates the child's process group at the configured timeout. The executable itself needs no
provider API key: a built-in provider uses the authentication already configured for its CLI or
local client, and a custom command comes only from `config.toml`. Each built-in provider connects
to `second-brain mcp --profile audit`, which serves the read tools plus `propose` and omits
`write` and `withdraw`. The child receives `SECOND_BRAIN_AUDIT=1` and cannot commit through
the write tool. Manual audits and strict mode force human review.

Only the timer parent in normal mode creates `tmp/<run-id>-fixes.jsonl` and, beside it,
`tmp/<run-id>-refused.jsonl` for the submissions Core refused. Submissions use the
ordinary proposal judge. A gated request becomes one proposal; only `approval_not_needed`
allows the request to be staged under the batch lock. The parent verifies the provider's exit
and final report against both the attributed proposals and the batch, then runs a fresh,
unapproved write turn for each staged request. The batch holds at most two requests and 1 MiB
in total. It is not a pending queue and is never replayed by another run.

The timer uses the same [maintenance rules](cli.md#scheduled-repairs) at submission and under
the writer lock. It checks the composed corpus, not just the bytes named by the provider. Other
sessions go on writing while a provider works, so nothing outside the paths of a fix is pinned: the
write turn judges the whole request again on the Vault as it is then, conflicts and inbound links
included, and refuses `stale` when a path it names moved. After each commit a fresh scan checks
Health, and the safe reader compares every changed path with the commit, including rewritten
callers. Health is compared only when no other commit stands between the two scans. A refused fix
is recorded and the next one goes on; a failed check ends the run.
The commits are independent: a later failure preserves earlier receipts but not a new watermark.

A refusal ends an attempt, not the finding. `refused.json` holds each open one with digests of the
lines it would have replaced and added, never their text. It is open while one of the replaced lines
still stands, and ends when an applied fix of a run replaced one of them. One that replaced no line,
such as an added line or a move, is open while its note is as it was.

`state.json` holds the last verified timer day and the next page independently of the bounded
run history. Successful timers advance the page; manual, failed and skipped runs do not.
The fingerprint covers the full candidate set, not the page. A verified repair can cover
its own commit without covering skipped history or a newly exposed candidate.

The run record maps automatically applied request ids to Vault commit ids in `applied`. A
proposal carries `audit_run_id` in the JSON `DiffManifest` in `state.sqlite`. Both commit
paths add `Audit-Run-Id`; only the approval path adds `Approved` and `Proposal-Id`. Attribution
needs no SQLite schema bump and `schema_version` remains `"1"`.

`sb_core::organize` is the deterministic graph- and causality-aware organization analyzer. It
uses the lexical index to group related sections and sibling notes. The index stores source
heading offsets in `meta` and includes directories in `meta.survey_json`. These preserve exact
section lengths and occupied destinations under schema version `"1"`. The analyzer supplies
health advisories, the `second-brain organize` CLI, the `/audit` preview and the audit prompt
fingerprint. The write judge measures size directly for its receipt.

## Storage

A default build uses three SQLite files under the state directory. A fourth exists only when an
`embed` build stores vectors. All four open in WAL mode (`PRAGMA journal_mode = WAL`), with
foreign keys on. `crates/sb-core/src/storage/mod.rs` sets `synchronous` and the busy timeout per
file. `crates/sb-core/tests/storage.rs` (`every_open_sets_pragmas_modes_and_meta`) checks the
values below. `synchronous=FULL` is SQLite's `2`, `NORMAL` is `1`.

Each file is created on first use. `state.sqlite` and `search.sqlite` appear on the first index,
write or recovery (`Core::open_dbs`), `metrics.sqlite` on the first counted call, and
`vectors.sqlite` only when an `embed` build runs `embed-pending`
(`sb_search::vectors::open_store`, compiled only with that feature).

| File | What it holds | If it is lost | `synchronous` | Busy timeout | Who writes it | In `backup` |
|---|---|---|---|---|---|---|
| `state.sqlite` | Proposals, the request ledger, followups, the `settled_commit` checkpoint, and a cache of the acknowledgements of the record check (`acknowledgements`, `acknowledged_through`) | Pending proposals and followups are gone. `recover` inserts ledger rows again from `Request-Id` and `Input-Digest` trailers of Core commits still in history, and the acknowledgements from their `Acknowledged` trailers. It updates a proposal row only when that row is still there | `FULL` | 10 s | The writer: turns, `propose`, approval, `recover` | Yes. SQLite online backup of this file, plus a `git bundle` of the Vault |
| `search.sqlite` | FTS5 (`notes_fts`, `chunks_fts`), the link graph, chunk text, dated records (`note_evidence`), the judge projection, `indexed_commit` | Rebuilt from the Vault by `index` or `index --rebuild`. Until then reads report `index_stale` | `NORMAL` | 10 s | The writer (`index`, step 10 of a turn, `recover`). A live read may refresh it after it takes the writer lock | No. `--verify-restore` rebuilds it |
| `metrics.sqlite` | Per-day counts of each tool's calls by outcome and code (`calls`), and per-path read and write counts (`note_stats`). No query text and no note body | Counters start over. Calls keep working | `NORMAL` | 100 ms | CLI, MCP, the viewer and step 12 of a turn, each best-effort inside 100 ms | No |
| `vectors.sqlite` | Little-endian `f32` BLOBs keyed by `(chunk_hash, embed_model)`. Present only with `embed` | Search uses BM25 and the graph and reports `vectors_used: false`. `embed-pending` fills it again | `NORMAL` | 5 s | `embed-pending` on an `embed` build | No |

`metrics.sqlite` does not store a Vault id. The other three do.

### Why not one file

SQLite allows one writer per database file. The split is four separate files so that rule
applies per file.

- Only workflow state needs an `fsync` on every transaction. `state.sqlite` is `synchronous=FULL`.
  Index, vector and counter writes are `NORMAL`, so they do not pay that `fsync`.
  `crates/sb-core/src/sqlite.rs` states the same split: durable on every commit for state,
  durable at checkpoints for the other three.
- `index --rebuild` rewrites `search.sqlite` in place (`DELETE FROM notes`, a new `index_epoch`)
  and does not update proposal rows. A file SQLite finds damaged is set aside as
  `search.sqlite.damaged` instead, and a new one is filled. `index` does run `recover` first, and
  recovery may finish an interrupted turn in `state.sqlite`; one it cannot finish refuses `busy`.
  The rebuild itself leaves proposals alone.
- Reads write too. Every CLI, MCP and viewer call adds to a counter, and a `pull` adds to a
  per-path read count (`crates/sb-core/src/metrics.rs`). In one file, every read would be a
  writer of the durable database: it would queue behind the write turn and pay its `fsync`. In
  `metrics.sqlite` a counter write has 100 ms to open the file and write; past that it is
  dropped and counted in `dropped_events`. Counting a read never waits on a write turn and
  never delays one.
- A writer of `metrics.sqlite` or `search.sqlite` does not take the lock of another file. A
  counter write does not wait on an index transaction, and an index write does not wait on a
  counter transaction. The session-start hook opens `search.sqlite` and `state.sqlite`
  read-only and takes no writer lock, so it does not become a writer of either file.
- `backup` copies the file that cannot be rebuilt: `state.sqlite`. The manifest lists
  `search.sqlite`, `vectors.sqlite` and `metrics.sqlite` as excluded
  (`crates/second-brain/src/backup.rs`).

### Why SQLite

One OS user, one machine, one binary. The library is bundled (`rusqlite` with `bundled`, SQLite
3.51.3 or newer). There is no database process to install, open a port for, or keep running.
A CLI command opens the files it needs and exits. The MCP server stays up for that client's
session, on stdio, and the viewer stays up on loopback while it runs. Neither is a separate
service to install.

### Why vectors are BLOBs

The vector lane does not load a SQLite vector extension. `vec_chunks.embedding` is a BLOB whose
length is `embed_dim * 4`. The `embed` code encodes and decodes little-endian `f32` with
`to_le_bytes` and `from_le_bytes` (`crates/sb-search/src/vectors.rs`). A query scores cosine
similarity in Rust over the BLOBs of the eligible chunks, not inside SQL. The production model
name and dimension are `multilingual-e5-small` and 384; those are constants in that file. The
default build does not compile this module (`vectors_enabled` is false unless `embed` is on).

Three reasons. SQLite stays stock: no loadable extension has to be built, shipped or registered
on each connection. The query's filters run in SQL first, so the scan reads only the eligible
chunks' BLOBs. And a plain table keyed by `(chunk_hash, embed_model)` lets the vectors of two
models coexist and makes cleanup an ordinary `DELETE`. The cost is a scan that is linear in the
eligible chunks, with no approximate index: it is sized for one person's Vault, not for millions
of chunks.

### What ties the files together

The Vault id is a UUID written once at `<git-common-dir>/second-brain-vault-id`. Opening
`state.sqlite`, `search.sqlite` or `vectors.sqlite` refuses `vault_mismatch` unless `meta`
holds that id, and refuses `schema_version` unless `meta.schema_version` is `"1"`
(`SCHEMA_VERSION` in `crates/sb-core/src/storage/mod.rs`). There is no upgrade of an older
schema. `doctor` opens each of the four files that already exists, read-only, and reports
whether that open succeeds. It also checks that every `request_ledger` row names a commit a ref
can reach, which is the same history check as `backup --verify-restore`.

### What the split costs

Nothing wraps a Git commit and two database files in one transaction. The steps in
`crates/sb-core/src/turn/mod.rs` are the consistency protocol.

The commit point is step 8. `commit-tree` writes the commit, its tree is compared with the change
set (Git's index drops an entry that stands in the way of a new one without a word), then
`update-ref` moves the branch
from the expected old OID. After that succeeds the turn returns `committed`, including when a
later step fails. The `pending` list on the receipt names what is left for recovery. Order after
the commit:

1. Step 9 aligns the person's Git index, publishes the working tree by atomic exchange and advances
   `refs/second-brain/published`. A path that cannot be published is held and stops nothing else. A
   person's commit that took the write out of `HEAD` meanwhile is reported on the receipt.
2. Step 10 updates `search.sqlite` and sets `indexed_commit` to the new commit.
3. Step 11 settles `state.sqlite` in one transaction (ledger row, proposal state, followups,
   `settled_commit`) and advances `refs/second-brain/settled`.
4. Step 12 increments `metrics.sqlite`. A failure here is dropped, not rolled back.

`state.sqlite` is written earlier for a refusal (a followup) and for `propose` (the pending
manifest). Those writes happen before step 8 and are not the commit point of a successful write.
The ledger row for a committed request is inserted at step 11, after the Git commit.

`recover` (turn step 2, and `second-brain recover`) finishes a crash. Under the writer lock it
settles a publish journal left mid-swap, aligns the Git index, publishes Core commits that are not
yet published, removes stray staging files whose bytes Git already has, brings
`search.sqlite` to `HEAD`, then runs step 11 from the commit trailers. When a commit made after the
crash took an unfinished write out of `HEAD` again, its text becomes a held save, and the replay of
the request and `health` say so. The explicit command also tries the held paths again that could
not be published. What waits for one folder that Core may not change stands in `waiting` and stops no
write. If `unfinished` is not empty, `recover` exits 1 with `"status": "incomplete"` and writes
refuse `busy` until a later `recover` finishes.

A lagging index is `index_stale`. The index-only view sets it when the commit `HEAD` names in
the Git files differs from `meta.indexed_commit`, or when the index holds rows another build
projected (the projection stamp, below). A live read tries the writer lock once, without
waiting, and refreshes `search.sqlite` only when the lock is free and `HEAD` is settled (or only
ordinary commits sit past a settled Core history). Otherwise it leaves the index and sets
`index_stale`. Search copies that flag onto the response (`crates/sb-search/src/service.rs`).

`search.sqlite` also has `index_epoch` and `index_generation`. Vector garbage collection refuses
to delete BLOBs when either value changed during the scan, so an `index --rebuild` between the
scan and the delete leaves vectors in place.

`search.sqlite` carries a projection stamp. An incremental sync projects a document again only
when its file, a link target, its findings or its standing changed, so a build that derives
other rows from the same bytes would leave the rows of the earlier build in place. Every index
write therefore records the version of its projection (`PROJECTION_VERSION` in
`crates/sb-core/src/index/sync.rs`) and the `index_generation` it wrote, as
`meta.projection_version` and `meta.projection_generation`. An index whose stamp names another
version, or a generation other than its own, holds rows another build projected. Release 1
writes no stamp and raises `index_generation` on every write, so an index it built, or wrote
into after a newer build, is one. Such an index is rebuilt in place by the first `index`, write
or live read, wherever a sync would have run. An older search index gains the derived
`note_evidence` table on writable open. Projection 7 fills it from the Markdown, including
unchanged notes. A read-only view of an older index reports it stale rather than changing it.
The schema version is unchanged and `state.sqlite` is not touched.

## The record check

What it is for and how its gates behave is in [hooks.md](hooks.md#the-record-check). This is
where its facts live.

**The trailer.** A Core commit that changes a document under an owner carries one line when
its writer works in a repository that owner's hub lists (once the commit is applied, and only
while the hub is `active` or `planned`): the working directory of the writing process lies in
a Git work tree of that repository on this machine.

```
Acknowledged: <commit> <digest> <path>
```

`<commit>` is the full id of that checkout's `HEAD`. `<digest>` is `clean`, `unknown` or 64
hex digits: the SHA-256 of the tracked paths that differ from `HEAD` and of what the work tree
holds at each, so it names content, not staging and not Git's patch text. `<path>` is the
repository as the hub lists it and runs to the end of the line, so a path with spaces reads
back; a path that starts with `"`, begins or ends with a space or holds a control character is
written as a JSON string. A line with the digest `unknown` also names the newest of the commits that
the writing session made in another work tree of the repository. From a linked work tree the line names that work tree's `HEAD`,
under the repository's path, or under the work tree's own path when the hub lists it.
`project add --repo` names the repositories it registers and carries a line for each. The
commit of `record skip` carries the same line and `Record-Skip: <owner>`. A write from any
other directory, an approval, and paths that Core itself rewrites for a moved link
acknowledge nothing, and the Vault is never a repository of its own hubs.

Reading a repository is `git rev-parse` for `HEAD` and `git status --porcelain` for the
tracked paths that differ from it, under `GIT_OPTIONAL_LOCKS=0`, so the repository's index is
never written. Both are bounded: 2 seconds for a checkout and 5 seconds for a whole turn. A
checkout that has no commit is left out; one that fails or is late is left out and named in a
`repository_unread` advisory; a digest that could not be read in time
is `unknown`. A write never fails because of a repository.

**The cache.** `state.sqlite.acknowledgements` holds one row for each trailer, in the order of
the history, and `meta.acknowledged_through` names the Vault commit the rows are complete
through. Step 11 inserts the rows of its commit in the transaction that writes the ledger row.
Recovery brings the cache to `HEAD` before anything else: nothing when the checkpoint is
`HEAD`, the trailers of the commits past it when it is an ancestor of `HEAD`, and a rebuild
from the whole first-parent history otherwise and on every explicit `recover`. The schema
version stays `1`: an earlier build opens such a state, ignores the table and writes commits
that acknowledge nothing; this build then finds the checkpoint behind `HEAD` and catches up. A
state an earlier build wrote gets the table at its first writable open and its rows at the
first recovery.

**Recorded or not.** The unrecorded commits of a checkout are those `git rev-list <HEAD> --not
<every acknowledged commit of the repository>` lists; an acknowledged commit the repository no
longer holds is ignored. Every acknowledgement counts, not only the newest, so two branches or
two work trees never make each other unrecorded. Edits are unrecorded when their digest is
known, not `clean`, and no acknowledgement of exactly `HEAD` carries it (an `unknown` digest on
either side holds nothing against the checkout). That is the checkout's standing, which `record
status` shows; the push gate judges commits alone.

**Whose commit.** `<state_path>/authors/<repository>.jsonl` holds one line for each note:
`made` (a commit and its session, from `post-commit` and `post-merge`), `rewrote` (a commit and the
one it replaced, from `post-rewrite`) and `acknowledged` (a commit, the Vault commit that
acknowledges it and the session that wrote it, from the write itself). The name is the digest of the
Git common directory, so all work trees share it. Git also pairs a commit made while a rebase stops
with the commit it stopped at; `rewrote` leaves out a pair whose new commit stands on the old one or
on what replaced that.

A session is a digest of the client's session id, of the client's outermost process (boot id, pid
and start time, from `/proc`) and of the T3 Code thread. Two are one session when a process that
holds one session at a time is the same, else when their ids agree, else when neither the threads
nor the processes differ. A process that can hold several sessions says nothing when only one of the
two names its own. The commits a session owes are those surely its own, that a ref or a work tree
still holds, that no counting acknowledgement reaches and that replaced none it reaches. An
acknowledgement counts for a session unless another one is known to have made it. The file is a
local aid: without it the stop gate judges the checkout, and the trailer stays the record.

**How a gate reads.** `hook stop`, `hook pre-push` and `record status` take no lock. They read
the hubs from a read-only `search.sqlite` and the acknowledgements from a read-only
`state.sqlite` (busy timeout 250 ms) when `acknowledged_through` is the Vault's `HEAD`.
Otherwise one bounded `git log` of the Vault supplies the trailers past the checkpoint, or all
of them when the cache is absent or its checkpoint left the history. A commit that is not
settled yet, a hand-made commit on top and a state another build wrote therefore read
exactly.

## Write path

A write, an approval, `index` and `recover` take an exclusive `flock` on
`<git-common-dir>/second-brain-writer.lock` and wait up to 30 seconds (`WRITER_WAIT`). After
that the command refuses `busy`.

Under the lock the turn checks the SQLite floor and the Vault id, runs `recover`, replays a
known `request_id` or refuses `request_conflict`, then refuses a dirty or unreadable target and a
path where no document can stand or be published.
It judges the change set (schema, wikilinks and their heading or block anchors, size limits,
the plan gate) and refuses
`approval_required` for a gated change. The publication steps, the atomic exchange and the
filesystems it was verified on are in [filesystem-support.md](filesystem-support.md). The commit,
the index update and the settlement are the steps in the previous section.

## Read path

`hook session-start` uses the index-only view: read-only `search.sqlite` and `state.sqlite`,
`HEAD` from the Git files (the Vault's, and the checkout's for the record check's sentence),
no `git` invocation, no Vault walk, no writer lock and no metrics write. The registration rules, the output formats and the latency gate are in
[hooks.md](hooks.md).

`search` ranks one eligible set on three axes and fuses them. Axis 1 is four BM25 lanes over
FTS5 (notes, chunks, prefix, exact). Axis 2 is Personalized PageRank on the wikilink graph,
seeded by the top lexical documents. Axis 3, only with `embed` and a query vector, is cosine
over the eligible chunks' BLOBs. Fusion is weighted reciprocal rank,
`score = sum of weight / (60 + rank)`, with the weights in `crates/sb-search/src/fuse.rs`.
The dated-claim lane can reorder existing candidates, not add a note. It matches query
tokens to property keys and gives an extra vote to sources asserting a value on `as_of`.
It treats both sides of a conflict alike. Query wording, note summaries and link direction
never set the date or decide whether a claim still holds.

The fused order then gives way in one respect. A record of a day (a day in its file name, such as a
log) often repeats the words of a question more often than the document that owns the answer now,
so at most two of the first five results are such records unless the request asks for them. It is a
rule on places, not on scores: no lane weight tells a record from a present document.

The Markdown reader owns the fence boundaries used by validation, approval and indexing.
One [timeline](evidence.md) classifies the selected sources for one calendar day (UTC today
by default). Search includes eligible peers of a candidate's claims even if they did not
rank. Evidence lookup compares before paging. Health compares within the requested owner
or across the Vault, and the audit uses those findings. Changing the scope can therefore
change a verdict; changing the order of the sources cannot.
`pull` (and `read`) then reads the chosen document from disk, not from the index body. A
revision that does not match the file refuses `stale`. Its optional navigation map and
within-note picture come from those same bytes. A prose overview is a navigation hint,
not a claim. Logs and finished sources cannot supply current claims.

Ranking is checked as an outcome, not only lane by lane. `crates/sb-search/tests/accuracy.rs`
holds natural questions with the note that answers each: 30 must rank that note first, two
questions with no answer must return nothing, and one paraphrase that the lexical lanes rank
fourth stays in the file with that rank. A second set puts six dated logs about each topic beside
the note that owns its present state and counts how many owners are among the first five. Fused
scores are rank-based, so they do not say how strong a match is, and there is no relevance floor:
words shared with an unrelated note are enough for it to be returned. What an answer does say is
whether any searched document holds every word of the query (`partial`).

A live `health` or `context` may refresh `search.sqlite` under the rule in "What the split
costs". It never writes `state.sqlite`.

## Workspace layout

Five crates. Dependencies point in one direction:

`sb-core` ← `sb-search` ← `sb-ui` ← `second-brain`

`second-brain` also depends on `sb-core` and `sb-search` directly. `sb-testkit` is a
dev-dependency of the other crates and is not a dependency of the binary.

`sb-core` does not depend on `sb-search` or `sb-ui`, so the crate that commits cannot call
search or the viewer. `fastembed` is an optional dependency of `sb-search` behind the `embed`
feature. `axum` and `tokio` are optional dependencies of `sb-ui` behind the `server` feature,
which the binary's default `ui` feature turns on. Test support stays in `sb-testkit` and is not
linked into `second-brain`.

## Limits

Atomic publication is verified on Linux ext4 and tmpfs, and on macOS APFS through
`renamex_np(RENAME_SWAP)`. Other filesystems are not verified by the suite. The tiers and the
runtime probe are in [filesystem-support.md](filesystem-support.md). A failed probe refuses
`unsupported_filesystem` unless the configuration opts into the non-atomic fallback.

The schema check refuses a database whose `schema_version` is not `"1"`. This build does not
migrate one.
