<p align="center">
  <img src="assets/logo.svg" width="128" height="128" alt="The Second Brain mark: the outline of a brain behind the figure 2nd">
</p>

<h1 align="center">Second Brain</h1>

<p align="center">
  <b>My take on a second brain: local-first, governed memory for coding agents.</b>
</p>

<p align="center">
  <a href="https://github.com/sungyongcho/second-brain/actions/workflows/ci.yml"><img src="https://github.com/sungyongcho/second-brain/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="License: MIT"></a>
</p>

One Rust binary, `second-brain`, keeps an agent-readable knowledge base as plain Markdown in a
Git repository, indexes it in SQLite for hybrid search, and serves it to every agent you use
through one stdio MCP server, a CLI and a session hook. Agents can read and write routine notes;
rule changes and deletions wait for a human to approve the exact diff.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/ui-proposal-dark.png">
  <img src="assets/ui-proposal-light.png" alt="Proposal 1 of 3: what changes, why the rule needs review, the exact diff and the Approve and Reject buttons.">
</picture>

> [Release 12](docs/releases/r12.md) keeps a write from dropping or blocking another document, lets
> a scheduled audit correct a line without cutting the note, and shows the document that owns the
> present before the dated records about it. Existing notes need no conversion.
>
> **Upgrading?** Run `second-brain hook install` again in every registered repository, and approve
> from your own terminal: the shells of coding agents are recognised now. Read the
> [upgrade notes](docs/install.md#upgrading) before replacing the binary.

## Why agent memory rots

Give coding agents a shared notes folder and it works for a week. Then it decays, in the same
ways every time:

| How memory rots in practice | What Second Brain does about it |
|---|---|
| **Junk-drawer drift.** Every session appends another `notes-final-2.md`. Duplicates, stale facts and 40 KB walls of text pile up until nothing can be trusted. | Every write checks the Vault schema, frontmatter and wikilinks. The default size limits are 8,000 characters for review, 16,000 for new documents and 20,000 for growth of existing documents. `health` reports stale verification, stale slices, orphans and broken anchors, while deterministic graph-aware analysis suggests splits, subfolder clusters and fragment consolidation. |
| **Concurrent write collisions.** Two agents and an Obsidian window save the same file; one edit silently wins. | One **writer lock**, revision-checked change sets and atomic file exchange (`renameat2(RENAME_EXCHANGE)` / `renamex_np(RENAME_SWAP)`). If a person saves while Core is publishing, the person's bytes stay and Core's are kept as a held save. Every turn is one Git commit; `recover` finishes an interrupted turn. |
| **Tool silos.** Claude Code, Codex, Cursor, Devin, Antigravity and OpenCode each keep a private memory that the others never see. | **One Vault, one stdio MCP server** with eleven tools, plus a CLI and a session-start hook. Any MCP client reads and writes the same Markdown and Git history. |
| **Conflicting answers.** Two sources give different values and the newest file wins by accident. | Optional [dated records](docs/evidence.md) keep each value, period and source in the Markdown. `evidence --view queue` and [Health](docs/health.md) show conflicts and open questions. `pull --map` locates the current picture and the lines to read in a long note. |
| **Context bloat.** "Just load the whole memory" burns the context window on irrelevant notes. | **Two-stage retrieval**: `search_vault` returns compact previews with bounded winning-chunk excerpts, and `pull_note` reads one or several notes, sections or line spans in one call (optionally with their rules). Search fuses three axes: BM25 lanes, structural graph Personalized PageRank over wikilinks, and optional pure-Rust cosine over local embeddings. |
| **Silent, black-box neglect.** Nobody notices that an agent rewrote the rules, or that half the notes were never read. | **Human-gated governance**: rule edits, log edits, evidence loss and deletions become proposals with a full unified diff, approved only at an interactive terminal or in the loopback viewer, and committed with `Approved:` and `Proposal-Id:` trailers. **Local observability** (`metrics.sqlite`, `status`, `/status`) shows activity per client and tool, top-read and never-read notes, without storing queries or note text. |

The service ships as a **single binary** with bundled SQLite. The optional offline
[distillation](docs/distillation.md) and [evaluation](docs/answer-evaluation.md) scripts
run separately from a source checkout. The default build itself makes
no direct network request and downloads no model; it needs only `git` 2.38 or newer. An audit's
external provider CLI, when configured and invoked, uses that provider's own connection.

## Quick start

### 1. Install

Download the binary for your platform into a directory on your `PATH` (`~/.local/bin` below).
It needs `git` 2.38 or newer and nothing else.

Linux x86_64 (static, any distribution):

```sh
mkdir -p ~/.local/bin
curl -fsSL https://github.com/sungyongcho/second-brain/releases/latest/download/second-brain-linux-x86_64.tar.gz \
  | tar -xz -C ~/.local/bin second-brain
```

macOS on Apple Silicon:

```sh
mkdir -p ~/.local/bin
curl -fsSL https://github.com/sungyongcho/second-brain/releases/latest/download/second-brain-macos-arm64.tar.gz \
  | tar -xz -C ~/.local/bin second-brain
```

Or compile it from source with Rust 1.89 or newer:

```sh
cargo install --git https://github.com/sungyongcho/second-brain --locked second-brain
```

From a checkout, `cargo install --path crates/second-brain --locked` installs the same binary.
[docs/install.md](docs/install.md) covers checking a download, an archive downloaded in a
browser on macOS, and removing Second Brain.

### 2. Create a Vault

```sh
second-brain init-vault ~/vault --write-config ~/.config/second-brain/config.toml
second-brain index
second-brain project add my-app --repo ~/src/my-app    # a Git repository of yours
second-brain search slow search queries
second-brain doctor
```

`init-vault` extracts the English starter Vault embedded in the binary
([examples/starter-vault/](examples/starter-vault/)), makes it a Git repository with one commit
and writes a configuration. On that Vault, `search slow search queries` lists
`Projects/acme-api/logs/2026-03-12-slow-search-queries.md` first.

### 3. Connect your agent

Run the line for each client you use:

```sh
claude mcp add --scope user second-brain -- second-brain mcp --client claude-code
codex mcp add second-brain -- second-brain mcp --client codex
devin mcp add --scope user second-brain -- second-brain mcp --client devin
agy mcp add second-brain -- second-brain mcp --client antigravity
opencode mcp add --global second-brain -- second-brain mcp --client opencode
```

Cursor takes a configuration file. Its entry, the files these commands write and the
session-start hook are in [docs/setup-agents.md](docs/setup-agents.md) and
[docs/hooks.md](docs/hooks.md). `second-brain doctor` then lists Claude Code, Codex,
Antigravity, Devin, OpenCode and Cursor as `configured` when their files are correct.

Or paste this into a coding agent and let it do the three steps:

```text
Set up Second Brain (https://github.com/sungyongcho/second-brain) and connect yourself to it.

1. Install the binary for this platform from the latest release of that repository (Linux
   x86_64 or macOS on Apple Silicon; git 2.38 or newer is required), or build it:
   cargo install --git https://github.com/sungyongcho/second-brain --locked second-brain
2. Create a Vault and register the repository you are working in:
   second-brain init-vault ~/vault --write-config ~/.config/second-brain/config.toml
   second-brain index
   second-brain project add <short-name> --repo "$(git rev-parse --show-toplevel)"
3. Register the MCP server `second-brain mcp --client <your client name>` in your own
   configuration, following docs/setup-agents.md of that repository.
4. Install the session-start and stop hooks your client supports, following docs/setup-agents.md
   and docs/hooks.md. Run `second-brain hook install` in the registered repository.
5. Append the output of `second-brain agent-instructions` to the instruction file every agent
   reads unless the block is already there.
6. Run `second-brain doctor` and tell me which of Claude Code, Codex, Antigravity, Devin,
   OpenCode and Cursor it reports as configured.
```

### Docker (CLI and stdio MCP only)

```sh
docker build -t second-brain https://github.com/sungyongcho/second-brain.git
docker volume create sb-data
docker run --rm -v sb-data:/data second-brain init-vault /data/vault
docker run --rm -v sb-data:/data second-brain index
docker run --rm -i -v sb-data:/data second-brain mcp      # point your MCP client at this
```

The image has no viewer and exposes no port; see [docs/cli.md](docs/cli.md#container).

### Troubleshooting

- If the shell cannot find `second-brain`, put `~/.local/bin` on `PATH` or use the binary's
  absolute path.
- If a write refuses `manual_edit` after an edit in Obsidian or another editor, commit or
  restore that edit in Git, rebuild the change on the committed revision and write again.
- If reads report `index_stale`, run `second-brain index`; a new binary may rebuild the
  projection once on its first write or live read.

## How it works

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/architecture-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="assets/architecture-light.svg">
    <img src="assets/architecture-light.svg" width="960" alt="How Second Brain works. Coding agents reach one second-brain binary through its stdio MCP server and its session-start hook; the owner approves at a terminal with the CLI and reviews diffs in the loopback viewer. Inside the binary, hybrid search and the Core serve those interfaces. On your disk the Core makes one Git commit per write in the Vault, the source of truth, and keeps proposals and the ledger in state.sqlite; search.sqlite and vectors.sqlite are derived from the Vault; every call is counted in metrics.sqlite.">
  </picture>
</p>

- **Markdown + Git is the single source of truth.** Every database is derived from the Vault or
  holds workflow state; `index --rebuild` recreates the search index from the files.
- **Three SQLite files in WAL mode, and a fourth with `embed`,** split by what losing each one
  costs. `state.sqlite` (proposals, request ledger, followups) cannot be rebuilt: it alone uses
  `synchronous=FULL` and is the file `backup` copies. `search.sqlite` (FTS5, the link graph and dated records)
  is rebuilt from the Vault. `metrics.sqlite` holds best-effort counters: every CLI, MCP and
  viewer call writes one, so they stay out of the durable file. `vectors.sqlite` (`embed` only)
  holds little-endian `f32` BLOBs scanned in pure Rust. No transaction spans the files: the Git
  commit is the point a write has landed, and `recover` finishes the index and the ledger after
  a crash. The reasons and the costs are in [docs/architecture.md](docs/architecture.md).
- **Accuracy is tested as an outcome.** CI runs a known-answer set over the synthetic test Vault
  (`crates/sb-search/tests/accuracy.rs`): 30 natural questions must each rank the note that
  answers them first, and questions with no answer must return nothing. One paraphrase that
  shares almost no word with its note ranks fourth in the default lexical build and is kept in
  the set as the measure of that limit; the optional vector lane exists for such questions.
  Search has no relevance floor yet, so a question whose words overlap an unrelated note can
  still return it.
- **A record check.** A project's hub lists the repositories whose work it records. A write
  under that project, made from a checkout of such a repository, acknowledges that checkout's
  `HEAD` in a trailer of its commit; `record skip --reason` acknowledges with one line
  instead. Two optional gates ask for what nothing acknowledges and never lock you out when they
  cannot check: a client's stop hook asks a session for the commits it made itself, and Git's
  pre-push hook asks before a commit leaves the machine. See [docs/hooks.md](docs/hooks.md#the-record-check).
- **Index-only hooks.** `hook session-start` reads only `search.sqlite` and `state.sqlite`,
  read-only: no Git, no Vault walk, no lock.
  On a synthetic 500-note Vault the release binary answers in under 10 ms (warm p95). CI holds
  the release build to a warm p95 under 30 ms and a cold p95 under 50 ms. See
  [docs/hooks.md](docs/hooks.md).

## Screenshots

The loopback viewer (`second-brain ui`) opens on the pending proposals, oldest first.
Select a proposal to see which files and sections change, why it needs approval and the full
diff before deciding whether to approve or reject it.
These pages use the synthetic [starter Vault](examples/starter-vault/).

![Pending proposals in the viewer, with a link to review the oldest first](assets/ui-proposals-light.png)

The Status page is a dashboard: what waits for a decision, health, the graph and sync, usage by
client and tool, and the latest changes.

![The Status dashboard with decision, health, graph and sync tiles, usage by client and tool, and the governance and health cards](assets/ui-status-dark.png)

## At a terminal

The same review works at a terminal. The recording follows a rule edit from the agent's
first attempt through the owner's approval and the resulting Vault commit.

![Demo: init-vault, project add, search, pull, an agent's refused rule edit, propose, terminal approval and the resulting Git commit](assets/demo.gif)

## Documentation

- [docs/architecture.md](docs/architecture.md): why the SQLite files are split, and the write path.
- [docs/cli.md](docs/cli.md): commands, exit codes, request ids, backup, audits, search and the
  container image.
- [docs/governance.md](docs/governance.md): what needs approval, the loopback viewer and audit
  review.
- [docs/setup-agents.md](docs/setup-agents.md): connect Claude Code, Codex, Cursor, Devin,
  Antigravity, OpenCode and other MCP clients.
- [docs/mcp-tools.md](docs/mcp-tools.md): the eleven MCP tools and their input schemas, generated
  from the live registry.
- [docs/evidence.md](docs/evidence.md): record sources, questions and effective dates.
- [docs/health.md](docs/health.md): investigate findings in the read-only Health view.
- [docs/distillation.md](docs/distillation.md): turn external documents into a reviewable request.
- [docs/source-formats.md](docs/source-formats.md): convert PDF, Office and email offline and verify the original files.
- [docs/answer-evaluation.md](docs/answer-evaluation.md): score answers and citations, price
  reported token usage, and compare retrieval with and without vectors.
- [docs/hooks.md](docs/hooks.md): the index-only session-start hook, and the record check
  with its stop and pre-push gates.
- [docs/filesystem-support.md](docs/filesystem-support.md): atomic publication primitives and
  the filesystems they were verified on.
- [docs/install.md](docs/install.md): checking a download, a browser download on macOS, building
  from source and removing Second Brain.
- [assets/](assets/): the mark, the architecture picture, the viewer screenshots and the terminal demo.
- [docs/releases/r11.md](docs/releases/r11.md): what Release 11 contains and its known limits; the earlier releases are in [docs/releases/](docs/releases/).
- [SECURITY.md](SECURITY.md): trust model, approval guard, viewer hardening and network use.
- [CONTRIBUTING.md](CONTRIBUTING.md) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

## Requirements

- Verified on Linux x86_64 and on macOS on Apple Silicon. Windows is not supported; other
  platforms are untested.
- `git` **2.38** or newer on `PATH` at runtime.
- To build from source: Rust **1.89** or newer (the minimum supported Rust version, set by the
  `rusqlite` dependency).
- SQLite is bundled and must be **3.51.3** or newer; the build links SQLite through
  `rusqlite` with the `bundled` feature and every database open checks the version.

The default build is pure Rust plus bundled SQLite: no direct network access and no model
downloads at build or run time. `second-brain audit` may start a locally configured provider CLI
that uses its own network connection; a skipped audit starts none. The optional
`embed` feature adds a vector lane: vectors are little-endian
`f32` BLOBs in `vectors.sqlite`, scanned in pure Rust, and the `multilingual-e5-small` encoder runs
through `fastembed` (ONNX Runtime binaries are fetched at build time on Linux glibc x86_64/aarch64
and Apple Silicon macOS). With `embed = true` in `config.toml`, interactive searches load the
query encoder (roughly 300–600 MB RSS, against about 25 MB without it); when the model or its
vectors are missing, search falls back to BM25 + graph ranking and reports `"vectors_used":
false`.

## Governance

Routine notes, hubs, todos, plans, slices, accounts and new dated logs commit directly. Rule edits,
edits of existing logs, evidence loss and deletions refuse `approval_required` until the owner approves the exact
diff at an interactive terminal or in the loopback viewer. Use `approve <id>` for one proposal
or `approve --all` to review the queue and confirm its count once. With `gate_all_writes = true`, every
write needs approval. The kinds of change, the viewer and the presence guard are in
[docs/governance.md](docs/governance.md) and [SECURITY.md](SECURITY.md).

`second-brain audit` checks for semantic drift. Manual runs send every fix for review. With
`--trigger timer`, Core verifies the provider's report, applies routine fixes and checks Health
after each commit. Only requests that need approval create proposals and notifications.
The timer asks for one linked original instead of repeated paragraphs and a dated resolution
instead of another competing claim. It revisits outstanding repairs on a new UTC day and rotates
long lists of candidates. Unchanged, fully covered inputs with no repair due skip the provider.

`second-brain organize` and the viewer's `/audit` tab expose deterministic graph-aware split and
grouping candidates. The tab starts a serialized run, edits only the safe provider, model, effort,
scope and organize settings, and shows each run's commits and proposals. See
[docs/cli.md](docs/cli.md#audit) and [docs/governance.md](docs/governance.md#viewer).

## How this was built

Second Brain was not designed up front in its current form. It evolved organically over two months
of daily use across multiple coding agents, changing structure whenever real workflow friction or
measurements showed a layer was getting in the way:

- **Markdown vault to governed core (Sep 2026).** It started as a plain Markdown vault opened in
  Obsidian and wired to coding agents. In daily use I rarely edited notes in Obsidian myself, while
  concurrent agent writes caused drift and collisions, so the design shifted to a single-writer core
  with schema checks and human approval while keeping the Markdown files Obsidian-compatible.
- **Measured cuts in retrieval (Oct 2026).** An LLM-extracted knowledge graph slowed concurrent
  work and hit rate limits, and default semantic retrieval dropped required evidence on a held-out
  question set. Both were cut in favor of lexical BM25 plus a zero-LLM structural graph
  (Personalized PageRank over wikilinks), leaving local embeddings optional.
- **Cutting over-engineering (Oct–Nov 2026).** The private Python and PostgreSQL service grew into
  a multi-phase redesign that stalled for weeks in minor review loops and remote-infrastructure
  ceremony. I stepped in directly, stripped the design back to what one machine actually needs,
  and replaced the networked stack with one local-first binary (split SQLite WAL files, stdio MCP
  and index-only hooks; see [docs/architecture.md](docs/architecture.md)).
- **Iterating from live friction (r1 to r5).** Every public release came from daily bottlenecks:
  record-check stop and pre-push hooks so sessions cannot skip memory updates, connected-graph and
  write-time anchor checks, cross-client `doctor` diagnostics, and a non-terminal approval window
  that pops up on a new proposal and closes itself once the queue is empty.

I own the problem framing, architectural pivots, governance model and verification gates; coding
agents implemented the Rust codebase under my direction. Quality is held by automated checks
rather than manual line-by-line authoring: 500+ tests across Linux and macOS, golden judge and
plan-gate fixtures, a 30-question retrieval accuracy test, a 500-note hook latency gate and
container smoke runs (see [CONTRIBUTING.md](CONTRIBUTING.md)). Because this is the memory system
I run every day, I will keep updating it and changing its structure whenever new agent workflows
or operational bottlenecks call for it.

## Development

Build and test commands are in [CONTRIBUTING.md](CONTRIBUTING.md). Tests run under a
temporary `HOME` and never touch a real Vault. CI runs the same checks.

## Security

Second Brain trusts the OS user that runs it and guards against accidental agent self-approval,
not against a hostile process with the same permissions. Report vulnerabilities privately as
described in [SECURITY.md](SECURITY.md).

## References

Second Brain was influenced by:

- [Obsidian](https://obsidian.md): the Vault, a folder of plain Markdown notes joined by
  wikilinks.
- Andrej Karpathy, [LLM Wiki](https://gist.github.com/karpathy/442a6bf555914893e9891c11519de94f):
  a persistent wiki that an LLM writes and maintains, in place of rediscovering knowledge from
  raw documents on every question.
- Yi Lu et al.,
  [Dr-DCI: Scaling Direct Corpus Interaction via Dynamic Workspace Expansion](https://arxiv.org/abs/2606.14885),
  arXiv:2606.14885, 2026 ([PDF](https://arxiv.org/pdf/2606.14885),
  [code](https://github.com/EigenTom/DR-DCI)): retrieval as an action an agent calls to pull
  documents into its workspace.

## License

[MIT](LICENSE). Copyright Sungyong Cho. Bundled and dependency licenses are listed in
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
