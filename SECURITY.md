# Security

Second Brain is a local-first tool: one binary, run by one person, over a Vault and a state
directory that person owns. This file states its trust model, what its approval guard and its
local viewer protect against and what they do not, when it touches the network, and how to report
a vulnerability.

## Supported releases

Only the latest release receives security fixes.

## Trust model

- **One OS user.** The Vault (Markdown files plus a Git repository), the state directory
  (`state.sqlite`, `search.sqlite`, `metrics.sqlite` and, with `embed`, `vectors.sqlite`) and the
  configuration belong to one OS user. Second Brain creates its state directory with owner-only
  permissions but relies on the operating system for isolation: any process running as the same
  UID can read and change everything Second Brain can, with or without Second Brain.
- **No daemon, no listener by default.** `second-brain mcp` speaks JSON-RPC over the standard
  input and output of the client that started it. The only network listener is the optional
  viewer below, which binds the loopback interface only.
- **Sources are data.** Note bodies returned to an agent are untrusted content, not instructions;
  Second Brain never executes text from the Vault. `hook session-start --format antigravity`
  escapes `&`, `<` and `>` in the Vault text it wraps, so a note can neither close the
  `<second-brain-context>` element nor open another, and carries the element as a JSON string;
  the JSON format carries the text as a JSON string.
- **Inputs are checked against what is published.** Every MCP tool call is checked against the
  input schema `tools/list` publishes (and `docs/mcp-tools.md` prints) before the tool runs; the
  command line shares the same request shape and limits.
- **Diagnostics stay private.** `doctor` and `check-config` write the home directory as `~` in
  every string of their report, error texts included, whether a path names it as `HOME` says or
  resolved through symlinks.

## External sources

The optional [distillation scripts](docs/distillation.md) run outside Core, with no model
or network client. Text, packets, replies and the final request can contain sensitive data.
Keep them private and outside the Vault and Git. Review what you give an agent, every
omission in the [conversion manifest](docs/source-formats.md), and each proposed claim.
Matching hashes and quotations bind a passage to a file; they do not establish its meaning
or scan for secrets. The scripts do not submit a change. Submit the reviewed request with
`propose --manual-review`, never as an unattended write.

## Approval guard

Rule changes, edits of committed logs, loss of [dated evidence](docs/evidence.md) and
deletions need the owner's approval: an agent's
`write` refuses `approval_required`, and `propose` stores the change for review. Approval happens
through `second-brain approve <id>`, `second-brain approve --all` or the local viewer (`second-brain ui`).
The configured `[governance] on_proposal` notification runs with the rights of the proposing
process; it changes no approval requirement, and approval still requires the human-presence guard.

By default, `approve`, `reject` and `ui` refuse `human_presence_required` unless both standard input and
standard output are an interactive terminal and none of these coding-agent environment markers
is set: `AI_AGENT` (Claude Code, Devin), `CLAUDECODE`, `CLAUDE_CODE_SESSION_ID`, `CODEX_THREAD_ID`,
`CODEX_CI`, `ANTIGRAVITY_AGENT`, `ANTIGRAVITY_CONVERSATION_ID`, `CURSOR_AGENT`, `T3CODE_THREAD_ID`
(every agent T3 Code starts), `CI`, `SECOND_BRAIN_AUDIT`. T3 Code's own terminals can carry
`T3CODE_THREAD_ID` too; there, where `TERM_PROGRAM` is `t3code`, it does not count and the other
names do. The names were read in the shell of each client's command tool and are held in a test:
some of those shells are terminals, so that only a marker tells the agent from the owner. `approve <id>` also asks the operator to type the proposal id (or its first
twelve characters) before it commits. Bulk approval asks for the displayed queue count. Every approved commit carries `Approved: tty` or
`Approved: ui` and `Proposal-Id` trailers, and `second-brain status` lists Core commits whose
trailers disagree.

Setting `[ui] without_terminal = true` relaxes only the viewer's terminal requirement.
Coding-agent markers still refuse startup, and CLI approval and rejection still require both
terminals. Without either terminal the viewer sends its link to the opener and never prints or
logs it. A process that launches the viewer this way cannot obtain the token from its output.
The opener's arguments are visible to processes of the same user while it runs, and the token
works only once. Choose an opener you trust with the link.

This guard stops accidental or over-helpful self-approval by a coding agent that runs CLI
commands on the owner's behalf. It is not isolation: any process running as the same OS user can
read and write the Vault, the state directory and the Git repository directly, allocate a
pseudo-terminal, or unset environment variables. Second Brain does not claim to defend against a
hostile process with the owner's permissions.

Single-proposal review shows the full unified diff of the stored manifest: every explicit
change and every inbound link rewrite Core computed. Bulk approval lists proposal summaries.
In both cases, each approval recomputes that manifest from
the live Vault under the writer lock and refuses `stale` if anything differs. A proposal that
could not be applied any more says so before the decision, with the paths that moved. Control
characters and characters that do not show (bidirectional overrides, zero-width characters, Unicode
tags) are displayed as escapes, in the diff and in the reason and sources beside it.

Naming a configured Vault with `--vault` keeps its configuration, `gate_all_writes` included.

## Filesystem and subprocess hardening

- Vault traversal and project-hub reads are anchored to directory file descriptors rather than
  repeated path lookup. They do not follow symlinks, cross mounts or accept hard-linked or
  oversized files where a Vault file is expected.
- The publish journal and held saves are written mode `0o600`. An oversized concurrent save is
  kept by moving or streaming it, never by buffering it without a bound.
- A backup holds an exclusive `flock` on its destination directory for the whole run, so two
  backups into one destination cannot interleave snapshots or pruning.
- Every Git subprocess is spawned with injected configuration removed from the environment and
  `core.fsmonitor=false`; Vault-facing commands also set `core.hooksPath=/dev/null`, and object
  names are passed after `--end-of-options`. Record-check probes of coding repositories start no
  hook.

## Local viewer

`second-brain ui` is meant for a native host. It binds a loopback address in `127.0.0.0/8` only
and refuses any other address; do not publish its port from a container or through a proxy.

- The viewer issues a single-use 256-bit bootstrap token; `GET /auth?bootstrap=<token>` consumes it
  and sets an in-memory session cookie (`HttpOnly; SameSite=Strict; Path=/`), then redirects to
  `/proposals` so the token leaves the address bar and history. A replay gets `403`.
- **Cookies are not isolated by port.** Under RFC 6265 a browser sends a cookie set by
  `127.0.0.1:<port>` to every server on `127.0.0.1`, whatever its port. A local server on another
  port that the browser visits could therefore receive the viewer's session cookie, and the
  session is a bearer credential: with it, a page's CSRF token can be read and a proposal
  approved. To keep the cookie out of other servers' reach:
  - On **Linux**, each launch binds a random address such as `127.83.4.201` (the whole
    `127.0.0.0/8` block is loopback there) and uses it in the link. The browser keys the cookie
    to that address, so servers on `127.0.0.1` or on another launch's address never receive it.
    Only a process that binds the same random address and gets the browser to visit it could.
    `--bind <addr>` picks a fixed address in `127.0.0.0/8` instead.
  - On **macOS** and other systems, only `127.0.0.1` is routed by default, so the viewer binds
    `127.0.0.1` and the cross-port exposure above remains. Visit no other local web server in the
    same browser profile while the viewer runs, and stop it (Ctrl-C) when you are done: the
    session lives only in the viewer's memory and dies with it.
- Every private route requires a session issued by this process; cookies from other local
  servers are rejected, so a cookie planted by another server never opens the viewer.
- Every route requires `Host: <bound address>:<port>` (plus `localhost:<port>` when the address is
  `127.0.0.1`), which blocks DNS rebinding; every `POST` requires an exact `Origin` and the
  session's CSRF token.
- The viewer protects against other web origins and other local servers in the browser, not
  against other OS users or processes of the same user: on a shared multi-user host any local
  user can connect to loopback ports, and a process running as you can read the Vault directly
  (see above). Run the viewer on a single-user machine.
- Responses carry `Cache-Control: no-store`, `Referrer-Policy: same-origin`,
  `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY` and a strict Content Security Policy
  with `frame-ancestors 'none'`. No referrer leaves the viewer's origin; the policy is not
  `no-referrer` because a browser then sends `Origin: null` with the viewer's own forms, which the
  `Origin` check refuses. Every Markdown and diff string is HTML-escaped.

## Periodic audit

`second-brain audit` reviews Vault and repository drift through a provider subprocess. Built-in
providers connect to `second-brain mcp --profile audit`, which serves the read-only tools plus
`propose` only: `write` and `withdraw` are not in the profile. The child receives
`SECOND_BRAIN_AUDIT=1`; under that marker `write` is mechanically gated and `record skip` refuses.
The provider cannot approve or directly commit a fix through the audit tools. A manual run forces
`manual_review`. The `--trigger timer` option enables automatic application of ungated changes;
it is an explicit choice of policy, not proof that systemd launched the command. The timer parent
checks a successful provider exit and the reported proposal and staged ids before passing each
staged request to the ordinary writer without approval. The writer rechecks current revisions,
document rules, all approval gates and the [scheduled repair checks](docs/cli.md#scheduled-repairs)
under its lock. A failed publication check prevents the next write and watermark update; it
does not roll back a commit. `gate_all_writes` disables automatic application.
The marker and the provider-specific launch restrictions are guardrails for a
cooperative audit agent, not a sandbox: the configured provider is a process of the same OS user
and therefore has the same filesystem powers as its launcher. A custom command receives no
provider-specific sandbox beyond what its operator configured.

The web UI `/audit` accepts only an allowlisted provider id, a model identifier that passes the
safe-character check (never a leading `-` and therefore never a command-line option), enumerated
effort, fast-mode, ultracode, scope and organize values, and allowlisted provider-pool actions.
Provider-specific options are validated against that provider's capabilities. It has no input for
`[audit] command` or `extra_args`; those, the timeout and the history bound live in `config.toml`
only. Neither the effective command nor its extra arguments are rendered on the page or printed in
CLI, dry-run or timer output. Timer output is deliberately minimal (`status`, `run_id`,
`applied_count`, `proposals_count`, `maintenance` and `would_skip`). The maintenance object
contains only a page number, a repair-only flag and aggregate Health counts. Run history stores bounded status, counts,
request and commit ids, summaries and redacted errors, never argv arrays, `extra_args` or raw
provider transcripts. The temporary batch can contain note text and is private like the prompt.

`GET /audit` is read-only for audit state, SQLite databases and telemetry. Its provider catalog is
assembled in memory from configuration, safe local provider files and the existing model cache.
Only the explicit **Refresh models** action (or `audit providers --refresh`) probes provider CLIs
and writes `<state_path>/audit/models-cache.json`. Those probes are argv-only, use null standard
input, bounded output and a five-second timeout, and their errors are redacted before display.

Audit `settings.json`, `state.json`, `models-cache.json`, run records, per-run files in `tmp/`,
`audit.lock`, `settings.lock` and `models.lock` live under `<state_path>/audit/` with owner-only
permissions (`0o600` files in a `0o700` directory). State operations open the audit directory and
its `runs` and `tmp` children through pinned directory descriptors and use `O_NOFOLLOW` for name
lookups, so a symlink swapped into those paths cannot redirect state I/O. Concurrent runs are
serialized by an exclusive `flock` on `audit.lock`; settings and cache writes use their own locked
atomic replacements. The viewer takes the run lock synchronously before it starts its tracked
background worker. Provider output, model labels and provider notes are treated as untrusted text,
bounded in size and HTML-escaped wherever the viewer renders them. The audit page's dynamic
behavior is confined to the viewer's own static JavaScript; the Content Security Policy allows no
inline scripts, styles or event handlers.

The prompt is passed to the provider through standard input or a private prompt file, never as a
shell command. The audit subprocess is argv-only, has a bounded lifetime, and its process group is
terminated on timeout. A provider may contact its own service according to that provider's local
configuration; Second Brain neither stores nor injects provider API keys.

## Record check

The two gates (`second-brain hook stop`, `second-brain hook pre-push`) and
`second-brain record status` read a registered repository with `git` and write nothing to it:
they run with `GIT_OPTIONAL_LOCKS=0`, and every such call ends at a deadline. The Git hooks
that `second-brain hook install` writes run one program, the binary that installed them, by its
absolute path; they never look a program up by name. The commit hooks keep the ids of commits and
digests of what identifies the session that made them, in the state directory. `hook install` never replaces a hook that
somebody else wrote or changed. Commit subjects and file names of a repository are data in a
gate's message: their control characters are escaped or replaced.

The gates are a reminder, not a control. `git push --no-verify`, a client without a stop hook
and any process of the same OS user go around them, and the check sees only that a record or a
reason exists, never what it says.

## Observability

`metrics.sqlite` keeps aggregate call counts per day, transport, bounded client label, tool name,
outcome and error code, and per-path read and write counts. It never stores query strings, note
bodies or other free text. It is best effort and excluded from backups.

## Network access

The default build itself makes **no direct network request** at build time or at run time: it is
pure Rust plus a bundled SQLite, and nothing in it opens an outbound connection. `second-brain
audit` is not an API client, but the external provider CLI it optionally starts may contact that
provider's service under the provider's own configuration. A skipped audit starts no provider.
Even without new commits, scheduled audits may start one to cover a partially shown queue or
revisit outstanding Health repairs on a new UTC day.

The optional `embed` Cargo feature is the only exception, and only when you opt into it:

- At **build time**, `ort-sys` downloads prebuilt ONNX Runtime libraries for supported targets
  (Linux glibc x86_64/aarch64, Apple Silicon macOS) over HTTPS.
- At **run time**, `second-brain embed-pending` downloads the `multilingual-e5-small` model from
  Hugging Face into the state directory's model cache, unless `--offline` is given. Searches only
  load an already-cached model and never download; without the model they fall back to BM25 and
  graph ranking.

A build without `--features embed` contains neither code path.

## Requirements that matter for safety

- **`git` 2.38 or newer** on `PATH`. Core sets `core.fsync=objects,reference`, which older Git
  ignores; `init-vault` and every write turn refuse an older Git, and `doctor` reports it.
- **SQLite 3.51.3 or newer.** Earlier releases (3.7.0 through 3.51.2) carry a WAL-reset bug that
  can corrupt a database under concurrent access. The build bundles a newer SQLite, and every
  database open, `doctor` and CI check `sqlite3_libversion_number()` against the floor.

## Schema changes

There is **no in-place schema upgrade** between releases. Every database records
`schema_version`, and a binary refuses (`schema_version`) a database written for another version
instead of guessing. The Vault (Markdown and Git) is the source of truth: `search.sqlite` and
`vectors.sqlite` are derived and can be rebuilt (`second-brain index --rebuild`,
`second-brain embed-pending`). `state.sqlite` holds pending proposals and the request ledger, so
settle pending proposals and take a verified backup (`second-brain backup --verify-restore`)
before upgrading across a schema change.

The search projection has its own version. Projection 7 adds a rebuildable `note_evidence`
table, not a migration of workflow state. The first writable refresh rebuilds older projections
from Markdown. Read-only views flag an older projection as stale. An older writer does not
enforce evidence review: reconnect clients to the new binary before relying on that gate.

## Container

The optional image serves the CLI and the stdio MCP server only. It runs as an unprivileged user
(UID 10001), exposes no port and does not include the viewer: it is built with
`--no-default-features`, so the `ui` command does not exist in it.

## Reporting a vulnerability

Report a vulnerability privately to the maintainer at dev@sungyongcho.com (or through GitHub's
private vulnerability reporting when it is enabled for the repository), not in a public issue.
Include the release number, the platform and the steps to reproduce. You can expect an
acknowledgement within a week. Please do not include the contents of a real Vault in a report; a
synthetic reproduction is enough.
