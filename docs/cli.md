# CLI

Most commands print one JSON document (`--json` for a single line). The `status`, `list`,
`approve --all`, `proposals list`, `proposals show`, `project list`, `organize`, `audit providers`,
`audit status`, `audit configure` and `doctor` commands print a human summary unless `--json`
is given. `version` always prints text; `agent-instructions` and
`mcp-docs` produce Markdown.
Success exits 0. A structured refusal prints on stdout and exits 1, except `hook stop`: with
`--format text` a refusal prints on stderr and exits 2, while `--format json` and
`--format antigravity` print the hook's JSON decision and exit 0. `doctor` exits 0 when its worst finding is `warn` and 1 only when it
is `fail`. An error prints `{"status": "error", ...}` on stderr and exits 1.

## Commands

```sh
second-brain version                                      # build and runtime versions
second-brain init-vault <dest> [--write-config <path>]    # needs no configuration
second-brain project list
second-brain project add <slug> [--title "..."] [--status active|planned] [--repo <abs-path> ...]
second-brain project archive <slug> [--status completed|cancelled]
second-brain project delete <slug> [--purge]
second-brain record status [--repo <path> | --all]
second-brain record skip --reason "<one line>" [--repo <path>]
second-brain hook session-start [--format json|text|antigravity]
second-brain hook stop [--format json|text|antigravity]   # a client's stop hook
second-brain hook pre-push [<remote> <url>]               # Git's pre-push hook
second-brain hook install [--repo <path>]                 # writes the check's four Git hooks
second-brain doctor [--t3] [--t3-root <dir>]
second-brain check-config
second-brain backup [--dest <dir>] [--verify-restore] [--retain N]
second-brain --vault ~/vault --state ~/.local/state/second-brain index [--rebuild]
second-brain audit [run] [--force] [--full] [--organize | --no-organize] [--dry-run] [--provider <id>] [--model <m>] [--effort <e>] [--fast | --no-fast] [--ultracode | --no-ultracode]
second-brain audit providers [--refresh]
second-brain audit status [--limit N]
second-brain audit configure [--provider <id>] [--for-provider <id>] [--model <m> | --clear-model] [--effort <e> | --clear-effort] [--fast true|false | --clear-fast] [--ultracode true|false | --clear-ultracode] [--enable-provider <id>]... [--disable-provider <id>]... [--reset-providers] [--scope incremental|full] [--organize true|false]
second-brain --vault ~/vault health [owner]
second-brain --vault ~/vault organize [owner] [--near-limit] [--min-folder-notes N]
second-brain --vault ~/vault context [owner] [--index-only]
second-brain --vault ~/vault rules <path>... [--known <revision>]...
second-brain --vault ~/vault history Notes/topic.md --limit 20
echo '{"request_id": "...", "reason": "...", "changes": [...]}' | second-brain --vault ~/vault write -
second-brain --vault ~/vault recover
second-brain --vault ~/vault search slow search queries [--scope Projects/acme] \
    [--area ...] [--role ...] [--tag ...] [--limit 5] [--include-finished] [--as-of YYYY-MM-DD]
second-brain --vault ~/vault list Devices [--role note]
second-brain --vault ~/vault evidence [key] [--as-of YYYY-MM-DD] [--view current|timeline|queue] \
    [--area ...] [--scope ...] [--include-finished] [--offset 0] [--limit 20]
second-brain --vault ~/vault pull <path>... [--map [--as-of YYYY-MM-DD]] [--include-rules] [--known-rule <rev>]...
    [--revision <sha256>] [--section "A > B" | --lines 10:20]   # selectors only with one path
echo '{"request_id": "...", "reason": "...", "changes": [...]}' | second-brain --vault ~/vault propose [--manual-review] -
second-brain --vault ~/vault proposals [list [--all] | show <id> [--no-color]]
second-brain --vault ~/vault approve (<id> | --all)       # interactive terminal only
second-brain --vault ~/vault reject <id> --reason "..."   # interactive terminal only
second-brain --vault ~/vault withdraw <id> "reason"
second-brain --vault ~/vault ui [--bind <addr>] [--port 0] [--open] [--until-empty]
second-brain --vault ~/vault status
second-brain --vault ~/vault mcp [--profile full|read-only|audit] [--audit-run-id <id>]
second-brain agent-instructions
second-brain mcp-docs [--output docs/mcp-tools.md]
second-brain --vault ~/vault embed-pending [--batch-size 32] [--max-threads N] [--offline]  # embed builds
```

Use the full request ID to withdraw a refused write. The command closes this session's open
followups for that request and stores the one-line reason on each closed row. Pending proposals
also accept a unique proposal ID prefix.

With stdin and stdout on terminals, `ui` prints its one-time link. Add `--open` to send it
to the browser too. Set `without_terminal = true` under `[ui]` to allow a desktop launch.
When either stream lacks a terminal, opening is automatic and the viewer prints only its
address and a delivery notice. Active coding-agent markers still refuse startup.

`proposals list`, `proposals show`, `approve` and the viewer say when a pending proposal can no
longer be applied, with the paths that moved since the review (`outdated` in JSON). A review shows
the observation date and the sources the commit will record, and every character that does not show
of itself as an escape such as `\u{200b}`.

The default opener is `xdg-open` on Linux and `open` on macOS. Set `[ui] open` to a program
and arguments, with `{url}` in at least one argument. Set `window = true` for a foreground
window process to stop the viewer when the window closes and close the window when the viewer
stops: SIGTERM, then SIGKILL if it is still open five seconds later. Both Ctrl-C and SIGTERM
request graceful shutdown.

With `ui --until-empty`, the viewer exits after the approval queue has been empty for five
seconds. A new pending proposal cancels the countdown.

`approve --all` lists pending proposals oldest first and asks you to type the count once.
The command processes the displayed set in order and continues after a refusal. An empty
queue succeeds without a prompt. With `--json`, stdout contains `approved` and `refused`
arrays and a status of `ok`, `partial` or `refused`. Any refusal yields exit code 1.

## Version

`version` prints the release number, the bundled SQLite version, whether vectors are enabled and
how the viewer binds (or that the build has no viewer). It always prints text, even with
`--json`, and exits 1 when the linked SQLite is below the safety floor.

## Request ids and replay

A `request_id` matches `^[A-Za-z0-9._:-]{1,128}$` and is neither `.` nor `..` (a viewer URL
segment). Vault paths are NFC and case-exact, and no segment may start with `.` or hold a
wikilink delimiter (`[ ] | # ^`, which no link can spell): a write or move onto such a name
refuses `judged` (`path_syntax`), and `health` reports files that already break the rule. A Vault
also holds no two names, files or folders, that differ only by case, so it behaves the same on a
file system that ignores case: a write or move onto such a name refuses `judged`
(`path_case_collision`), a rename that changes only the case goes through another name in two
writes, and a read finds a document only under its exact spelling.
[filesystem-support.md](filesystem-support.md#names-that-differ-only-by-case) says what happens
when a person renames by case outside Core, and what heals it. A path under a file, or a document
over a folder, refuses `judged` (`not_writable`), and so does a name longer than the file system
holds (`path_syntax`); a folder Core may not change refuses `unreadable`. `write`
and `propose` share one request-id namespace, and `propose` takes the writer lock like a write,
so it too can refuse `busy`. Resending a `request_id` with the same change set replays its
receipt (`"replayed": true`) while its commit is in the Vault history; a different change set, or
an id a proposal holds in any state, refuses `request_conflict`. A Core commit is its `Request-Id`
and `Input-Digest` trailers, not only its SHA: after a person's rebase or amend, recovery binds
the request to the rewritten commit and writes continue; after a reset discards the commit,
recovery drops the ledger row, and a resend applies the change set again as a new write.
`recover` exits 1 with `"status": "incomplete"` while `unfinished` names work it could not finish.
Writes and `index` refuse `busy` until it does, with the cause and the way out: sending the
request again does not help. Only what concerns the whole Vault is left unfinished, such as a full
disk or a lock on the Git index. An explicit `recover` also drops ledger rows a deleted
branch left behind, and a resend of such a request applies again as a new write.

A change set holds changes of four kinds. `put` writes a whole document, `move` renames one, `delete`
removes one, and `replace` changes part of one without sending the rest:

```json
{
  "request_id": "shelf-count",
  "reason": "The shelf holds 225 parts, not 223",
  "changes": [{
    "kind": "replace",
    "path": "Notes/shelf.md",
    "revision": "<the revision you read>",
    "passages": [{"old": "holds 223 parts", "new": "holds 225 parts"}]
  }]
}
```

Each `old` is copied from the document at that revision and must stand in it exactly once. A passage
that is missing, stands twice or overlaps another refuses `passage_mismatch` with the line numbers,
and an older revision refuses `stale`; nothing is written. A replacement is judged, gated and shown
to the owner as the whole document it leaves. The receipt gives the new revision of each written
document in `revisions`, so that the next change needs no read.

A **held save** is text Core wrote that its path does not hold. The receipt (also a replay's) lists
it in `held_saves`, `health` reports it as an error, and the bytes stand under
`.git/second-brain-held/`. There are three causes:

- A person saved the file while Core published it. Their save stays.
- A commit put the old text back into Git: one made while Core published, or one made after a crash
  from the files the crash left behind.
- The path could not be published after its commit, for example in a folder that lost its write
  permission. It stops no other path and no other write; a write to the path itself refuses `busy`.
  Remove the cause and run `second-brain recover`, which puts the file in place (and, for a move,
  takes the document from its old path) and drops the record. Do not commit the file before that:
  it holds the text from before the write. If someone does, the record stays and says which commit
  undid the write.

With a configured `[governance] on_proposal` program, a new proposal receipt includes
`on_proposal` with `started` or `not started: <error>`.

## Index

`index` reports `clean: true` when no path or document is rejected and no persisted finding
blocks. The index records every file that is not a note (attachments and other link targets) and
every path outside the layout, so `index` and every live read notice one that is added or removed
in the work tree: links to it re-resolve, and `health` reports an `outside_layout` Markdown file
or a `path_syntax` name (such as one that is not NFC) under its own code.

`index` updates the documents that changed; `index --rebuild` projects every document again. A
release that derives other rows from the same documents needs no `--rebuild`: the index records
the version of its projection, and the first `index`, write or live read of the new binary
rebuilds an index that an earlier release projected. Until then `index_stale` is true.

`search.sqlite` is a cache. When SQLite finds it damaged, the next write or `index` moves it to
`search.sqlite.damaged` and builds a new one; `index --rebuild` checks every page first.

## Status

`status` reports the Vault head, index state, recent commits, usage, graph counts, health
findings, pending proposals and open followups. It lists the reasons given in the last 7 days
with `record skip` (`recent_reasons`), and `doc_limits` gives the configured soft limit, the
new-document cap and the most an existing document may grow to. `status`, `health` and `context` exclude followups closed
by a final proposal decision, including a refused approval. They count open followups by one
rule: a refusal whose session or process is gone, or that outlived `followup_ttl_days`, is not
open work. Where a process cannot be inspected (macOS has no `/proc`), a refusal without a
session id ends only by its age.

`attention` lists what keeps the Vault from being called operational, one sentence each: a write
that was interrupted and waits for `recover`, an index that is missing or behind, a health error, a
Core commit of the last 90 days whose trailers do not say how the owner approved it
(`approval_anomalies`), or, where a timer runs audits, more than two days without a finished
scheduled one (`audits`) or records of them that cannot be read. The viewer shows **Operational** only while the list is empty. Commits of
the owner's own after the last write are ordinary: the next write settles them.

`usage` counts the calls of the last 7 and 30 days. A lookup that found nothing counts as answered
and again as `empty`; a refusal that Second Brain intends (a stale revision, a gate, a judged
document) counts as `refused`, and a failure as `errors`. `outcomes_7d` gives them by tool and code.
One query of `metrics.sqlite` answers the same for any window:

```sql
SELECT client = 'audit' AS audit, tool, outcome, code, sum(calls)
FROM calls WHERE day > date('now', '-7 days') GROUP BY 1, 2, 3, 4;
```

In `--json status`, use `index.index_epoch` together with `index.index_generation`
to identify the index, not just the commit: a rebuild starts a new epoch. Check
`index.refreshed` to see whether this read updated it. When `health.available` is
true, `health.uncommitted_documents` counts uncommitted document findings across
the report, not just the examples shown on the dashboard.

## Health

Errors are what the Vault must not keep; advisories are hints. Health reads structure, links, dates
and states, not whether a statement is true, so a report without an error says `no structural
errors` in `verdict`. `never_checked` counts, by area, the current notes and account pages that carry
no `verified` day; `Life` is left out. Two advisories point at statements that need someone:

- `date_passed`: a document whose properties name its own day, `next_renewal` or `expires_at`, is due
  the day after it, unless its `status` is `ended`, `expired`, `cancelled` or `closed`. Such a document
  is not judged by the age of its check; every other one is, after `verified_days` (`stale_verified`).
- `refused_fix`: what a scheduled audit found wrong and could not correct, with the rule that refused
  its fix. It ends when the line is corrected in the note, or with `audit dismiss`.

[health.md](health.md) describes the viewer's page of findings.

## Document size

Above the soft limit (8,000 characters by default, including frontmatter), `health` and
write receipts report the measured size. For an editable document, review whether it holds
multiple responsibilities and move all content when splitting it. Plans and TODOs link to
detail in its owning document. For rules, propose a revision for the principal to approve
that preserves the obligations in the rule file or its listed parts and moves procedure
to the responsible topic.

Up to the new-document limit, logs, completed or cancelled slices, Life records and notes with a `kept_whole` reason appear
in `information`. Each entry gives the path, character count, soft limit and reason. A note
can record, for example, `kept_whole: Received original`. This optional field takes non-empty
YAML text. The role card describes the policy, and `status` counts advisories and information
separately. New documents are capped at `max_doc_chars` (16,000 by default). Existing documents
may grow by entering a fixed grace band above that limit. The default band is one quarter of
`max_doc_chars`, up to 4,000 extra characters. Set `grace_doc_chars` to override it, including
zero. Each write checks the resulting size. Within the band, writes and health give a split
advisory. Above the ceiling, an existing document may only stay the same size or shrink.
Independently of those character limits, the hard Vault file cap is 1,048,576 bytes: any final
document write or automatic inbound-link rewrite over it is refused before commit.

## Rules

Pass one or more Vault document paths. Each entry in `paths` gives the requested path,
role, role card and ordered list of rule file paths. Look up each rule in the shared
`files` object by path. An `included` entry carries its revision and text. Repeat
`--known <revision>` for rule revisions already read during this task. An exact match
returns `omitted` with its revision. A changed file returns its current text and revision.
A required file can be `missing` or `unreadable` (with detail). An absent optional
owner rule does not appear in the list. Each rule file is followed immediately by its
listed parts in reading order, even when the parent revision is known. The shared
`files` object includes each part on first encounter with its own status and revision.
A part can name the document roles it serves (see [governance.md](governance.md)): one that serves
none of the asked documents is not sent, and `left_out` names it.

## Context

`context <owner>` names an owner's working set: its hub, running slices and open plans, and by path
and title its notes, its newest logs (`context_max_logs`) and the deployments that link into it,
with the first health findings. It sends no text of a note or a log: `pull` reads the one that
matters. The logs, newest first, and then the notes fill the answer up to `context_max_bytes` of
JSON; `logs_truncated` and `notes_truncated` say beside the totals that some were left out. The hub,
the plans and the rest are named whatever the limit. Without an owner it lists the owners.

## History

`history` lists a document's commits newest first: merge commits whose result changed it (as
`git log <path>` shows them), its earlier life across Core moves and retirements, and never an
older file that once stood at a move's target. A `Moved` or `Retired` trailer writes a name that
holds ` -> ` (or starts with `"`) as a JSON string, so every name reads back exactly.

## Projects

`project add` scaffolds `Projects/<slug>/{<slug>.md, RULES.md, TODO.md}` in one Core write (the
new `RULES.md` holds exactly the embedded starter template, the one rule file that commits
without approval) and refuses a repository another hub already lists. `project archive` sets the
hub status; `project delete` cancels the project and lists the links that still point into it,
and `--purge` refuses finished slices and inbound links (compared case-exactly), and files that
are not Markdown documents (`non_document_files`: Core deletes documents only, so remove
attachments with Git first), then submits a `deletion` proposal for every file of the project.
`project archive` and `project delete` edit `status` in any hub Core admits (LF or CRLF, with or
without frontmatter). `hook session-start` is described in [hooks.md](hooks.md).

## Record

The record check, its two gates (`hook stop`, `hook pre-push`), `hook install` and the
`[record]` settings are described in [hooks.md](hooks.md#the-record-check).

`record status` answers for the repository of the working directory (or of `--repo`, a
directory inside it; a linked work tree is its repository, unless the hub lists that work tree
by its own path): `owner`, `repository`, `checkout`,
`recorded`, the `mark` (the newest acknowledgement: `commit`, `digest`, `when`, `by` as
`record` or `reason`, `subject` and the `vault_commit` that holds it), `head`,
`unrecorded_commits` (`count` and the newest ten as `first`), `edited` with `edited_files`
(`count`, `first`, and whether they are `unrecorded`) and the latest five `reasons`.
`asked_at_stop` is what the stop gate would ask the calling session for: `count` and `first`, with
`by` as `author`, or `checkout` where the commit hooks note nobody. `--all`
lists every repository an `active` or `planned` hub names under `repositories`, those that are
no Git work tree on this machine included (`registered: false`). Outside a registered
repository it refuses `not_registered`. It takes no lock and writes nothing: it reads what a
gate reads.

`record skip --reason` acknowledges the repository's `HEAD` and its tracked changes without a
record, or for a record that was written from elsewhere. The reason is one line of 10 to 200
characters without control characters. It is a write turn like any other (the writer lock, the request ledger, recovery) whose commit changes
no file: its subject is the reason, and it carries `Record-Skip: <owner>` and the
`Acknowledged` trailer. It also acknowledges the commits its own session made in other work trees.
When nothing is unrecorded and the session owes nothing it answers `"status": "recorded"` and
commits nothing. It refuses `not_registered` for a repository no hub claims, and it is never
gated by `[governance] gate_all_writes`: it changes no document.

A committed `write` lists what it acknowledged as `acknowledged` (`repository`, `commit`,
`digest`): the checkout its working directory lies in, when the hub of a written owner lists
that repository, and the commits its session made in other work trees of that owner's repositories.
A checkout it could not read is named in a `repository_unread` advisory. From a linked work tree it
acknowledges that work tree. A write from any other directory by a session that made no commit, and
an approval, acknowledge nothing.

## Doctor

`doctor` checks the configuration, Git (2.38 or newer), SQLite (3.51.3 or newer), the Vault
repository, the writer lock, atomic exchange, the Vault id of every database, that every request
ledger row names a commit a ref reaches (what `backup --verify-restore` checks) and the MCP and
hook configuration of Claude Code, Codex, Antigravity, Devin, OpenCode and Cursor; `--t3` also
audits T3 Code provider profiles, and `--t3-root <dir>` implies `--t3`. The hook files it reads
are `~/.claude/settings.json`, `~/.codex/hooks.json`, `~/.gemini/config/hooks.json`
(Antigravity's named hooks; a name with `"enabled": false` runs nothing),
`~/.config/devin/config.json` and `~/.config/devin/hooks.v1.json`; OpenCode's MCP entry is read
from `~/.config/opencode/opencode.jsonc` or `opencode.json`, comments allowed. A `configured`
MCP entry carries `profile`: `read-only` when it passes `--profile read-only`, else `full`. In
`--t3`, each profile's `files` also lists a `hooks.json` with its `session_start_hook` and
`stop_hook`, and a configured profile carries `mcp_profile`. It never prints a configuration
value: paths under `HOME` appear as `~`
in every string of the report, error texts included and also when a path is resolved through a
symlinked `HOME`; profiles appear as short hashes. `check-config` validates the configuration,
the Vault repository and the paths without creating anything.

For the [record check](hooks.md#the-record-check) the report says three things:

- **Each client's stop hook.** Every hook file of `clients` carries `stop_hook` beside
  `session_start_hook`. `record_check.stop_hook_read_for` names the clients whose stop hook
  `doctor` reads (`claude-code`, `codex`, `antigravity`, `devin`), and
  `record_check.stop_hooks` says for each whether its user settings configure it.
- **The gates of each repository.** `record_check.repositories` lists every repository an
  `active` or `planned` hub names, with its pre-push hook (`installed`, `other_hook`,
  `not_executable`, `missing`, or `unknown` when Git does not name the hooks directory),
  Claude Code's stop hook (`claude_code_stop_hook`: `configured` in the user settings,
  `configured_in_repository`, `not_configured`) and `stop_hooks`, the stop hook of each client
  `stop_hook_read_for` names.
- **Instructions that copy a rule.** `record_check.copies` lists every paragraph of an agent
  instruction file that stands verbatim in a rule document of the Vault, as two places (`file`
  and `line`, `rule` and `rule_line`), never as text. The instruction files are `AGENTS.md` and
  `CLAUDE.md` of each registered repository and those `[record] instruction_files` names. The
  test is the one `health` uses for a shared paragraph: a paragraph counts when 40 or more
  characters of it stand outside its wikilinks, however its lines are wrapped. A copy makes
  the report `warn` (the check `instruction_copies`).

## Backup

`backup` holds an exclusive `flock` on the destination directory for the whole run, takes the
writer lock, copies `state.sqlite` with SQLite's online backup API, bundles the Vault history
(`git bundle create --all`, recovery refs included) and writes a `manifest.json` with the Vault
id, `HEAD` and every ref, the SHA-256 of each artifact, and every uncommitted, staged or held
path. `--verify-restore` restores both artifacts into a temporary directory, checks the hashes,
runs `PRAGMA integrity_check`, checks every `request_ledger` commit against the restored history
and rebuilds `search.sqlite`.

`restore_verified` is `true` only when every check passed, the state artifact exists and nothing
was uncommitted or held. Uncommitted or held paths make the command exit 1 with
`dirty_worktree_unverified: true` and the paths the snapshot does not contain. A verification
failure on a clean worktree also exits 1, with `"status": "unverified"` and
`"dirty_worktree_unverified": false`. Snapshots go to `<state_path>/backups` by default;
`--retain N` prunes old managed snapshots and never touches other entries, which are reported as
`unmanaged_entries`.

To restore a snapshot by hand, follow the sequence `--verify-restore` uses in
[`crates/second-brain/src/backup.rs`](../crates/second-brain/src/backup.rs): create empty Vault
and state directories; copy `state.sqlite.bak` to `state/state.sqlite`; initialize the Vault with
the manifest's object format and head branch; verify `vault.bundle`; fetch it with
`+refs/*:refs/*`; reset to the manifest's head object; write the manifest's Vault id to
`.git/second-brain-vault-id`; then run `second-brain --vault <dir> --state <dir> index --rebuild`.

## Organize

`second-brain organize` is a deterministic, read-only structural organization analyzer. It uses
the existing `search.sqlite` projection: H2 sections and chunk extents, intra-document heading and
block-anchor links, inbound `#anchor` callers, tags, prefixes and the wikilink graph. Hub, todo and
rule neighbors are discounted so generic navigation links do not create false topic affinity. No
LLM or provider quota is involved, and the command does not change the Vault.

Split review covers editable documents over `soft_doc_chars`; `--near-limit` also includes editable
documents at 80% or more of that limit when they contain separable topic clusters. A split plan
keeps framing material in the parent, proposes topic groups and destination paths, and lists every
inbound heading or block link that needs updating, including occurrences in the parent. Under a
large framing section such as a device's `## Current Configuration`, direct H3 topics can move
while the heading and introduction stay. A section marked `<!-- sb-overview -->` follows
the same rule whatever its name. Role-owned sections and targets of anchors in finished
slices stay in place. Rules use their flat parts folder. Owner documents delegate detail into
`<owner>/knowledge/`, and ordinary notes extract topics within the same project or device scope.
Logs, finished slices, `Life/` records and notes with a `kept_whole` reason stay whole.

Grouping review finds editable sibling notes in flat folders. `--min-folder-notes N` sets the
minimum sibling count for subfolder cluster suggestions (default 6, minimum 3). Subfolder clusters
use corroborated direct links, shared non-hub neighbors, specific tags and filename prefixes; the
suggested operation is a set of `move` changes. Tiny compatible fragments can instead name a
successor for consolidation with `delete` plus `successor`, after which Core rewrites inbound
wikilinks automatically. A feasible consolidation takes precedence over an overlapping folder
move. Each suggestion fits one write request of at most 100 changes. Split plans count the
parent edit, extracted notes and distinct caller files.

Write receipts carry a short size notice. Run `health` for a structural next step or
`organize --json` for the full split plan, including sections, destination paths and anchor
callers. Without `--json`, `organize` prints a human summary.

## Audit

`second-brain audit` (or `audit run`) starts one semantic drift audit. The audit fingerprints the
Vault `HEAD`, the `HEAD` of every registered repository it can read, the current health
findings and, when organization review is enabled, the deterministic structural organization
candidates. With the default `incremental` scope, fully covered, unchanged inputs with no repair
due return `skipped_unchanged` without starting a provider or using its quota. `--force` runs
even when the fingerprint is unchanged; `--full` selects the full recent-history baseline rather
than the incremental one after the watermark. `[audit] organize = true` is the default. It adds
the split and grouping candidates to the prompt and fingerprint; `--no-organize` restricts one run
to factual semantic drift, while `--organize` explicitly re-enables the structural review for that
run.

Manual runs (including the viewer) send all fixes for human review. `--trigger timer` selects
scheduled behavior even if you type the command yourself: Core can commit routine changes after
the provider finishes. A rule change, edit to a committed log, evidence loss, deletion or blanking keeps the
entire request in review. `--manual-review` on a submission or `gate_all_writes = true` also
requires review. See [governance.md](governance.md) for the exact gates.

### Scheduled repairs

The timer checks Health even when no source has changed. On a new UTC day it can retry a
verified finding whose fix was refused, a shared paragraph, a conflict, an unresolved link, a
broken anchor, a missing lead, an orphan, a document problem or an over-limit note with a split
review. A question alone, a held save or a path waiting for review does not trigger a retry. An
incremental pass with unchanged Vault and repository heads is **repair only**: correct a wrong
statement, fix an existing issue or reorganize existing material, not a request to add another
note.

- **Corrections:** a wrong statement is corrected in place, in a note of any size. Every line of
  the note stays, moves to a linked note of the same scope, or is corrected: a corrected line keeps
  at least half of its words and is at most three words shorter. The values of the frontmatter are
  judged the same way among themselves. The text of a link counts as words; its target counts as one,
  and only a target that leads nowhere may be repaired without a source. The one line that may go is
  that of a finished plan in the order of a `TODO.md`. One note may lose at most 40 words
  and gain at most 40 in new lines and an eighth of the soft limit in all. The request names its
  evidence in `sources` and the day of the check in `observed` (UTC, or one day ahead for a
  provider that writes its local date). These rules cannot tell a wrong correction of similar
  length from a right one: the cited source and the list of applied fixes are what to check.

- **Duplicates:** keep one original and replace the other copies with body wikilinks to it.
  Keep the surrounding instructions, examples and references. Rewording a copy to hide it
  from Health is not a repair.
- **Conflicts:** check both sources, including `System` separately when needed. Correct the
  owning passage, not an appended erratum. A dated claim may be closed only with a sourced
  resolution, even if no other value is on file. The source must already be committed. New
  evidence belongs in a separate review. Without a clear replacement, leave both claims in
  place and explain the uncertainty in the run summary. See [evidence.md](evidence.md).
- **Size:** with organization enabled the timer considers splits of notes over the soft limit.
  Move the original material, link the parent to the destination and retarget inbound `#anchor`
  callers in the same request; the parent may gain one line for each part that says what it
  holds. Do not trim facts or mark a note `kept_whole` to clear an advisory. A note with
  `kept_whole` is corrected like any other and never split.

Submit a factual correction and structural work as separate, disjoint requests. If both touch
the same note, correct the facts first and defer the split. A scheduled run moves and groups no
notes: `second-brain organize` and a manual audit name those candidates. `delete` with a
`successor` for consolidation still requires approval. The timer accepts at most
two requests per run, counting staged fixes and proposals together. It refuses overlaps with
pending proposals, held saves and earlier staged changes, including implicit link rewrites.

A refused fix does not lose its finding. Core records the notes, the finding, the rule and the
reason, whatever the provider reports. The run lists them (`refused`), and those that still stand
open the next prompt, but not while a proposal on their notes waits for the owner: no run could fix
them then. A finding ends when the lines its fix would have replaced are gone from the note, whoever
corrected them; when a run applies another fix of one of those lines; when a later run finds it
settled; or when someone closes it:

```sh
second-brain audit status                                   # open_refused in JSON
second-brain audit dismiss <request-id> --reason "The note was right"
```

### Providers and results

The built-in provider ids are `codex`, `claude-code`, `devin`, `antigravity` and `opencode`.
The default `auto` uses the first usable provider in the active priority pool. Without a saved or
configured pool, fully configured providers win in detection order, with binary-only providers as
a fallback. `audit configure --enable-provider <id>` appends a provider to the customized pool,
`--disable-provider <id>` removes one, and `--reset-providers` returns the pool to automatic
detection. A provider is invoked as one argv-only subprocess, never through a shell, with a
private prompt file and a bounded timeout.
`provider = "custom"` uses `[audit] command` as the argv array; custom commands, `extra_args`,
`timeout_secs` and `max_history` live in `config.toml` only. The audit subprocess receives
`SECOND_BRAIN_AUDIT=1` and `SECOND_BRAIN_AUDIT_RUN_ID`; under that marker `write` is mechanically
gated, `record skip` refuses, and `propose` submits a fix without committing it. The exact
exported `SECOND_BRAIN_VAULT` and
`SECOND_BRAIN_STATE` paths are used in audit context unless the corresponding command-line flag
was passed explicitly.

Every built-in provider connects to a `second-brain mcp --profile audit` server. That profile
serves the eight read tools plus `propose`; `write` and `withdraw` are absent.
Provider isolation is provider-specific:

- Codex runs `codex exec --sandbox read-only` with configuration overrides that point its
  Second Brain MCP server at the audit profile.
- Claude Code runs `claude -p --tools Read,Grep,Glob --strict-mcp-config` with only the audit
  MCP configuration and tools.
- Devin runs `devin -p --permission-mode auto --sandbox --config <file>` with an audit-only MCP
  configuration and deny rules for writing tools. Devin rejects an `effort` override as
  unsupported.
- Antigravity runs `agy --input-format stream-json --output-format stream-json --mode plan
  --sandbox` with audit-only settings.
- OpenCode runs `opencode run --standalone --agent audit`. An effort override is encoded as
  `model#effort`; it therefore requires a `model` that does not already contain `#`.
- A custom command receives no provider-specific sandbox. It does receive
  `SECOND_BRAIN_AUDIT_MODEL`, `SECOND_BRAIN_AUDIT_EFFORT`, `SECOND_BRAIN_AUDIT_FAST` and
  `SECOND_BRAIN_AUDIT_ULTRACODE` when those values are set, in addition to the audit variables
  above.

The provider must exit successfully and end with one `SECOND_BRAIN_AUDIT_RESULT: ` line.
Use the receipt status to choose the JSON after the prefix:

- No fixes: `{"outcome":"clean","summary":"No drift found."}`.
- Staged fixes only: `{"outcome":"staged","staged":["fix-1"]}`.
- Proposals only: `{"outcome":"proposed","proposals":["review-1"]}`.
- Both: `{"outcome":"proposed","proposals":["review-1"],"staged":["fix-1"]}`.

List each request id exactly once in the matching array. A missing, repeated or mismatched report
applies nothing, leaves any proposals for review and does not advance the watermark. After verification,
the timer revalidates each staged request through the normal writer. After each commit it checks
the published paths against Git and reads Health again before trying the next fix. The final
status is `applied` for automatic fixes alone or `proposed` if there are proposals. `clean`
means the provider submitted no changes, not that every finding is gone, and `refused` that it
found something wrong and no fix passed. Other sessions may commit during the run: a staged fix is
refused only when a note it names changed or a rule now stands against it, and the other fix still
goes in. A failed recheck stops the run without advancing the watermark. Earlier independent
commits remain recorded in the run's `applied` map.

Incremental coverage is bounded so one run cannot fall permanently behind: each run covers at
most 30 Vault commits and, for each registered repository, at most 15 commits. When more commits
are pending, the watermark advances only to the last covered commit, leaving the uncovered newer
commits for the next run. The unchanged-input fingerprint is saved only when coverage reaches
the current heads and the Health and structural excerpts are complete. Each prompt shows at most
20 refused findings, 40 Health findings, six split reviews and, on request, six grouping
suggestions. On successive verified timer runs these lists rotate independently. A new candidate
revealed by a repair waits for another pass. A full audit uses the same prompt bounds. A registered
repository that cannot be read keeps its baseline, and the prompt says that its commits wait.

`--dry-run` is strictly read-only for audit state and telemetry: it invokes no provider and
writes neither `<state_path>/audit/` nor `metrics.sqlite`. Its output contains the prompt and
display-safe effective settings, never `command` or `extra_args`. `--trigger timer` prints the
minimal result object (`status`, `run_id`, `applied_count`, `proposals_count`, `refused_count`,
`maintenance` and `would_skip`), without the prompt, paths, free text or provider arguments. `maintenance`
gives the zero-based page, `repairs_only` flag and before/after counts. `after` is null without
a completed recheck. Use `audit status` or the viewer's `/audit` page for the run history.

`audit providers` shows CLI and client-configuration detection, the active priority pool,
provider capabilities and discovered model catalogs. Catalogs merge pinned `[audit.providers.<id>]
models`, safe local provider caches, `<state_path>/audit/models-cache.json` and saved model
overrides. `--refresh` probes the provider CLIs with bounded argv-only calls and atomically rewrites
that cache at mode `0600`; without `--refresh` the command only reads it. `audit status` shows the
lock, watermark and bounded run history, skipping unreadable run files with a warning.

`audit configure` writes only safe overrides: the selected provider, scope, organize toggle,
provider-pool membership, and model, effort, fast-mode and ultracode options. Without
`--for-provider`, those four options are global automatic-mode overrides. With
`--for-provider <id>`, they are stored under that concrete provider. Provider capability rules are
validated: devin accepts none of effort, fast mode or ultracode; antigravity and opencode accept
effort only; codex accepts effort and fast mode; claude-code accepts effort, fast mode and
ultracode; custom accepts all three. OpenCode effort additionally requires a model without a `#`
variant. A model override is validated as a model name, never as a leading-dash option. `propose
--manual-review` (and the MCP `propose` argument `manual_review: true`) routes even an otherwise
routine change through review. Audit state is private under `<state_path>/audit/` and does not
change the SQLite schema.

## Paths

`state_path`, `--state` and `backup --dest` are compared with the Vault as the filesystem
resolves them (symlinked ancestors followed, `..` applied), so state and snapshots never land
inside the Vault. `init-vault --write-config` validates the configuration before it creates
anything and writes the resolved paths, so its printed `next_step` works.

## List, search and pull

`second-brain list Devices` lists all readable Markdown documents below that area, sorted by path,
with each role and H1 title followed by the total. Supply a folder such as
`Devices/workstation` to narrow the list, or add `--role note`. A valid folder with no
matches has total zero. The global `--json` returns the documents and total. Listing reads the
live Vault, including readable documents with validation findings. A missing H1 gives an empty
title.

By default `search` omits `System`. A positive `unsearched.System` count means omitted
matches: repeat the search with `--area System` or `--scope System/...`. The independent
`--include-finished` switch adds finished records, not `System`. Check the current document
with `pull` before citing it; a preview alone is not evidence. A search miss proves no absence.

Use `evidence` for [dated records](evidence.md), not `history` (which lists Git commits).
The default is the current UTC day. `--view timeline` includes other periods;
`--view queue` returns active disagreements, open questions and source-local absences.
Use an exact property key or omit it to page through all eligible records. The maximum
page size is 100. `--area`, `--scope`, `--include-finished` and the `System` exclusion
work like search. `unsearched.System` here counts records matching the key before the
date and view filter. Use `next_offset` until it is null.

`--as-of` sets the same effective day for `search`, `evidence` and `pull --map` (whole
note only, not a line span). It does not select a past Git revision, change the text
returned by a pull or filter by file date. Search words never set the effective day.

`search` returns compact previews (`path`, `revision`, `best_section`, optional `evidence`
with up to three key, state and line hints, a bounded `excerpt`
from the winning chunk on the top five hits, `score`, `route`, `outbound_links`, plus
`unsearched`, `vectors_used` and `index_stale`). The top-level `as_of` gives the effective
day even when no document matches. A query keeps at most 32 distinct normalized
tokens; later ones are dropped.

A document with a day in its file name, such as a log, is a record of that day: its result carries
that day in `dated`. At most two such records stand among the first five results, so that the
document that owns the present state is not buried under the records about it; the others follow.
A search with `--role log`, or with a `--scope` that names a `logs` folder or a dated path, gets the
records as they rank. A device's change history and one dated part of a change history take at most
one place each. When no searched document holds every word of the query, `partial` says so and
names the words found nowhere (`absent`). `unindexed` names documents the search could not look at,
such as a note whose frontmatter broke; `health` says what is wrong with them.

`pull` (alias `read`) returns a whole document, one section or a
line span from disk. A span that runs past the end returns the lines there are, and `note` says where
the document ends. `links_stale: true` marks links that come from an index older than the text. It
refuses with `stale`, `ambiguous_section`, `section_not_found` or
`source_not_found` (with up to three candidate paths) instead of guessing. A whole document
longer than 64 KiB is cut after its last whole line within the bound (`truncated: true`) and
`end_line` names that line, so `--lines <end_line + 1>:<last>` continues it. When the first line
itself does not fit, the cut ends inside it and `partial_line: true` is set; then re-read
`end_line` in a single pull rather than starting at `end_line + 1`. The `frontmatter` section
runs through the closing `---`, with or without a line break after it.

`pull --map` returns a navigation map and empty `text`. A full pull of a document over
8,000 characters also carries its map. `map.previews` shows the lead and, when present,
an overview section. To select a section in any language, put `<!-- sb-overview -->`
on its own line first under a level-2 heading. Without a marker, conventional headings
such as `Current State` or `Overview` can supply this excerpt. Neither the heading nor
the excerpt asserts that the text is current. `map.within_note` summarizes up to eight dated records from that
revision only. Consult `evidence` for other sources. Use the heading spans with `--revision`
and `--lines A:B`, or `--map --lines A:B` to expand the outline inside that range. The
map lists up to 30 headings and gives continuation instructions if it omits headings.

When several paths are passed, `pull` returns a batch in request order. Every item independently
succeeds or carries its structured refusal. The text of all items shares one 64 KiB budget: a
truncated item sets the batch's `truncated` flag, and once the budget is exhausted later items
refuse `budget_exceeded`. The same `end_line` and `partial_line` continuation rules apply to a
truncated batch item. `--section`, `--lines` and `--revision` are single-path selectors, so a
batch on the command line takes whole documents or their maps; the MCP `pulls` array carries per-path selectors.
`--include-rules` adds the same rules answer that `rules` would return for the normalized,
deduplicated pull paths. A `--known-rule` revision omits that already-read rule body and requires
`--include-rules`.

## MCP server

`mcp` serves tools over stdio (JSON-RPC 2.0, one message per line): the read tools
`search_vault`, `list_documents`, `pull_note`, `context`, `rules`, `history`, `health` and `evidence`, plus
`write`, `propose` and `withdraw` under the default `full` profile (eleven tools). `--profile
read-only` serves the eight read tools. `--profile audit` serves the eight read tools plus
`propose`, never `write` or `withdraw`; `--audit-run-id <id>` attributes proposals
made through that server to the named audit run.
`agent-instructions` prints the Markdown memory block in the [agent setup guide](setup-agents.md)
without loading a configuration or opening a Vault.

[mcp-tools.md](mcp-tools.md) is generated from the live registry with `second-brain mcp-docs` and
pinned by a test. Each call is checked against the schema it publishes before the tool runs, and
the command line shares its limits: a `put` must name its `revision` (`null` for a new file),
`search --area` and `--role` take only the values the schema lists (a misspelled one is an input
error, not an empty answer), and `history --limit` runs from 1 to 1,000.

## Client labels

`--client <name>` labels calls in `metrics.sqlite` (normalized to `claude-code`, `codex`,
`antigravity`, `devin`, `cursor`, `grok`, `opencode`, `cli`, `ui` or `unknown`; `mcp` otherwise
takes the client's `clientInfo.name`). The calls of an audit's provider count as `audit`, whichever
client it is.

## Configuration

`--config <path>` reads that configuration file. Without `--config`, the default path is
`$SECOND_BRAIN_CONFIG`, else `$XDG_CONFIG_HOME/second-brain/config.toml`; when `XDG_CONFIG_HOME`
is unset or not absolute, the fallback is `$HOME/.config/second-brain/config.toml`. Passing
`--vault <dir>` without `--config` keeps that default file when it configures the same Vault, so
that naming a Vault by its path never switches off its `[governance]`, limits or state directory.
For any other Vault every other setting is at its default. A default file that does not load is an
error then, because it may configure this Vault. Passing `--config <path> --vault <dir>` overrides
`vault_path` from that file, and `--state <dir>` overrides `state_path` in either mode.

`--session <id>` names the session that owns followups; without it, `SECOND_BRAIN_SESSION`, then
`CLAUDE_CODE_SESSION_ID` (as `claude:<id>`), then the calling process supplies the identity.
`NO_COLOR` disables colored proposal diffs. [config.example.toml](../config.example.toml) lists
every key; the `[record]` table sets the two gates of the record check (`stop`, `pre_push`:
`refuse`, `warn` or `off`) and `instruction_files`. `[governance].on_proposal = []` is the
default and runs nothing; a non-empty list whose program name is empty or whitespace is invalid.

## Container

The optional [Dockerfile](../Dockerfile) builds a slim Debian image with only the `second-brain`
binary and `git`, running as an unprivileged user that owns `/data/vault` and `/data/state` (mode
`0700`). It serves the CLI and the stdio MCP server and exposes no port. It is built with
`--no-default-features`, which leaves out the `ui` feature: the viewer does not exist in the
image:

```sh
docker build -t second-brain .
docker run --rm -v sb-data:/data second-brain init-vault /data/vault
```

A bind-mounted Vault must be owned by the container user (UID 10001), or run the container with
`--user "$(id -u):$(id -g)"`. In the latter case the bind-mounted `/data/vault` and `/data/state`
must both be writable by that UID: the image creates `/data/state` mode `0700`, owned by UID
10001, and does not adjust ownership or permissions for a different runtime user.
