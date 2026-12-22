# Governance

Routine creations and updates of notes, hubs, todos, plans, slices, accounts and new dated logs
commit directly. Four kinds of change need the owner's approval and refuse `approval_required`
on `write`:

- `rule_change`: `PRINCIPAL.md`; the named rule files under `System/rules/` (`shared.md`,
  `plans.md`, `Projects.md`, `Accounts.md`, `Deployments.md`, `Devices.md`, `Life.md`,
  `Notes.md` and `System.md`); `<owner>/RULES.md`; and the Markdown parts those files list
  (a brand-new `<owner>/RULES.md` holding exactly the embedded starter template is exempt for
  `project add`);
- `log_change`: an edit of an existing committed log;
- `evidence_loss`: removing or changing a [dated record](evidence.md) without keeping the
  original in the same search partition and standing in the change set. A closure that keeps the original fields and adds `valid_to`,
  `resolution` and `resolved_source` preserves the record;
- `deletion`: deleting any document, or blanking a non-empty file to empty or whitespace
  (finished slices can never be deleted). A blank payload is still judged as text: a forbidden
  character or a bare CR refuses `judged` (`text_invalid`).

A few decisions are the owner's although Core commits them without asking: cancelling or holding a
slice, adding one to a completed plan, and moving a plan in a TODO's `order`. The role cards of a
slice and a TODO name them under **Needs the owner's word**, so that an agent makes them only when
the owner said so and quotes the words.

A rule file can continue in Markdown parts. Its optional `parts` frontmatter lists
full Vault paths in reading order. For example, `System/rules/shared.md` can declare

```yaml
parts:
  - System/rules/shared/format.md
  - System/rules/shared/links.md
```

Each part lives directly in the sibling folder named for the rule file's lowercase stem.
Use `principal/` for `PRINCIPAL.md`, `System/rules/projects/` for the Projects area
and `Projects/<project>/rules/` for a project's `RULES.md`. The System owner's
`RULES.md` uses `System/rules/owner/` because `System/rules/` already holds the
Vault-wide rule files. Every file in a parts folder must appear exactly once in its
parent's list. A part whose rules concern some documents only can say so in its frontmatter:

```yaml
roles: [plan, slice]
```

`rules` then sends it for documents of those roles and names it in `left_out` for the others. The
roles are `hub`, `rules`, `todo`, `plan`, `slice`, `log`, `account` and `note`. Without `roles` a part
serves every document its rule file applies to. A part has an H1 and a lead and cannot declare `parts`. It has the same
approval requirement, isolation exemption and size policy as its parent. Propose the
parent list and any new parts together.

Both `write` and `propose` refuse `judged` with an `orphan_note` problem for each document
the change creates, edits or strands without a resolved body wikilink in either direction.
Connect it to its owner's hub, plan, slice, topic or preceding record in the same change set.
A blanked file still exists and is checked for isolation.
Self-links and frontmatter links do not count. Hubs, rules, Accounts and Life are exempt.
Health reports existing isolated documents as advisories. They block a write only when edited.

Both also refuse `judged` with a `broken_anchor` problem for each wikilink heading or block
anchor (`[[Note#Heading]]`, `[[Note#A#B]]`, `[[Note#^block-id]]`, `[[#Heading]]`) the change set
breaks: a new or edited link to an anchor its target does not have, a renamed or removed heading
or `^block-id` that another document, logs included, still links to, and one more occurrence of
an anchor that is already broken. Update every caller in the same change set, or drop the
anchor. A link to a file that is no document, such as a `.base` view, has no anchor to break.
Broken anchors a person left in the Vault block nothing: `health` reports them as
`broken_anchor` advisories, and on an edited document they stand as existing problems.

With `[governance] gate_all_writes = true` in `config.toml`, every write needs `manual_review`.
`second-brain record skip` is not a change of a document and is never gated: its reason stands
in the Vault's history, and `status` lists the reasons of the last 7 days
([hooks.md](hooks.md#the-record-check)).

Successful writes store a concise size notice for replay. Run `second-brain organize` for a
full split plan. Replays of older receipts retain any split plans they originally contained.

`propose` judges the change set like a write and stores a versioned diff manifest in
`state.sqlite`: every explicit change, every inbound wikilink rewrite Core computed, the affected
paths and the approval kinds of each. It refuses `approval_not_needed` when nothing is gated,
unless the caller explicitly asks for review with `second-brain propose --manual-review` or the
MCP `propose` argument `manual_review: true`; the manifest then carries `manual_review` and even
a routine change waits for the owner.

`second-brain mcp --profile audit` serves the read tools plus `propose`, never `write` or
`withdraw`. A manual audit, a standalone audit profile or strict mode forces `manual_review`.
During `audit run --trigger timer`, the same gates as `write` apply to the whole request,
including computed rewrites. One gated change keeps the entire request in review. A routine
request returns `staged`, not a proposal. It does not start `on_proposal`. Only after the
provider exits successfully and reports exactly the submitted ids does the timer recheck and
commit routine requests through the normal writer. It never approves a proposal. A scheduled
change that fails a maintenance check is refused, not turned into a new task for the owner: Core
keeps the finding for the next run and for the next session that reads it.
See [scheduled repairs](cli.md#scheduled-repairs) for the extra checks on corrections,
consolidation, claim closure and document size.

A proposal made for an audit run carries that run's id as `audit_run_id` in its diff manifest.
Replaying the same request id and
input digest is a replay only when the stored `manual_review` flag and `audit_run_id` also match;
a mismatch refuses `request_conflict` instead of silently reusing a proposal routed differently.
`approve` (terminal) and the viewer recompute the manifest under the writer lock and refuse
`stale` on any drift; the commit carries `Approved: tty|ui` and `Proposal-Id` trailers and
settles the proposal, the request ledger and the followups in one `state.sqlite` transaction.
A final refusal such as `stale` marks the proposal `refused` and closes its followups in the
same transaction, using the session recorded on the proposal. Each write turn also closes any
open followups left behind for that session and a settled proposal, recording `settled`.
A session can withdraw its own refused write by full request ID and give a one-line reason
that is recorded on each open followup it closes. A transient refusal leaves the proposal pending and its followups open.
`approve`, `reject` and `ui` refuse `human_presence_required` when a [coding-agent marker](../SECURITY.md#approval-guard)
is set. All three require terminals on stdin and stdout by default.
Only the viewer can opt out with `[ui] without_terminal`. The `approve` command also asks for the proposal
id for a single approval. With `approve --all`, review the list and type its count. Each
proposal gets its own decision, oldest first. An earlier commit can make a later proposal
stale, and the batch continues after a refusal. See [SECURITY.md](../SECURITY.md) for what this guard does and does not protect against.

## Proposal notifications

Set `[governance] on_proposal` to a program followed by its arguments. A newly stored
proposal starts it asynchronously with the inherited environment, the request id in
`SECOND_BRAIN_PROPOSAL_ID`, and all three standard streams disconnected. The empty list `[]`
is the default and runs nothing; a non-empty list whose program name is empty or whitespace
makes the configuration invalid. A replay or refusal skips the notification. A launch error
leaves the proposal pending.

To open the viewer from a graphical session, configure the notification and allow a
terminal-free viewer in the owner's `config.toml`:

```toml
[governance]
on_proposal = ["systemctl", "--user", "start", "second-brain-approvals.service"]

[ui]
without_terminal = true
```

Save the following unit as `~/.config/systemd/user/second-brain-approvals.service`, then run
`systemctl --user daemon-reload`. It opens the one-time link with the desktop opener. The user
manager needs access to the graphical session. The `PATH` covers the default install locations
(`~/.local/bin` and `~/.cargo/bin`) as well as system locations.

```ini
[Unit]
Description=Review pending Second Brain proposals

[Service]
Environment=PATH=%h/.local/bin:%h/.cargo/bin:/usr/local/bin:/usr/bin:/bin
ExecStart=/usr/bin/env second-brain ui --until-empty
```

## Viewer

`second-brain ui` binds a loopback address only (port `0` by default) and prints a one-time link
when stdin and stdout are terminals. With `[ui] without_terminal = true`, a launch without
either terminal sends the link directly to the opener and prints only a token-free notice.
`ui --open` also opens the link on a terminal. Set `[ui] open` to a program followed by
arguments, such as `["firefox", "--new-window", "{url}"]`. The viewer substitutes the URL
wherever `{url}` appears in an argument and executes the command directly.

Set `window = true` only with an opener whose process stays alive for the lifetime of the
window. Closing that process stops the viewer. When the viewer stops on Ctrl-C, SIGTERM or
an empty queue, it terminates and reaps that process. The default `window = false` lets a
desktop opener hand the link to an existing browser and exit independently.

On Linux each launch picks a random address in `127.0.0.0/8`, so the session cookie never reaches
servers on `127.0.0.1`; on macOS it binds `127.0.0.1`, where cookies are shared across ports
(`--bind` picks a fixed loopback address). See [SECURITY.md](../SECURITY.md#local-viewer). The
link's bootstrap token works once and is exchanged for an `HttpOnly; SameSite=Strict` session
cookie and a `303` redirect to `/proposals`. Every private page needs that session; every route
checks `Host`; every `POST` checks `Origin` and a per-session CSRF token. The overview at `/proposals` lists pending proposals oldest first. Select **Review oldest proposal**
or open an individual request. At `/proposals/{id}`, **What changes** lists the actions, paths,
line counts and affected sections. Each row links to that file in the full diff. **Why review
is needed** explains the approval kinds and paths. The same summary precedes the diff in
`second-brain proposals show <id>`.

**Approve** applies the reviewed changes. **Reject...** opens a form without making a decision.
Choose a suggested reason and edit it if needed, or write your own (one line, up to 500
characters). **Confirm rejection** records the reason and closes the proposal without applying
the changes. **Cancel** or Escape returns to the review without sending the reason.

A decision redirects to the next pending
request, wrapping to the oldest when needed. The destination shows the outcome, including Core's
reason for a refusal. When the queue is empty, the redirect opens the overview and
`--until-empty` starts its five-second countdown. A running audit pauses that countdown; when the
audit finishes, the empty queue's countdown starts or resumes from a fresh check.

`/status` is a dashboard of the Vault. Its first row says what waits for a decision, the health
counts, the graph and whether the settled ref and the index are at `HEAD`. A 7- or 30-day window
then shows who calls Second Brain (calls, failures and latency by client and transport) and a
tool-by-client heat map that can also rank tools by latency. Pending proposals, health findings
(documents over the soft limit drawn against the new-document cap and the grace ceiling), the
most-read and never-read notes, and a change journal follow. The journal merges recent vault
commits with the reasons given by `record skip` over the last day. The markup carries no inline
style, so it works under the viewer's `style-src 'self'`, and the viewer shows times in the
reader's time zone.

`/audit` shows semantic-drift provider discovery, the resolved provider, model, effort, fast-mode
and ultracode state, scope, organization toggle and timeout, the last completed audit baseline,
safe settings a browser may write, provider-pool and model-catalog controls, a live read-only
preview of structural organization candidates, and five recent runs per page. Use **Older** and
**Newer** to browse retained runs; the latest status stays at the top. `GET /audit` is read-only:
it does not create or rewrite `settings.json`, `models-cache.json`, any SQLite database or
telemetry. Unreadable run files are skipped with a warning instead of breaking the page.

The page says when no provider can run an audit. A run that failed before it could start, such as a
scheduled one without a usable provider or a current index, stands in the history as failed with
its redacted reason, and so does one whose process ended under it. A manual one also leaves an
error banner. With an incremental scope the page shows **Run incremental audit** and **Force run**; with a full
scope it shows **Run full audit**. `POST /audit/run` serializes admission, takes `audit.lock`
synchronously before its redirect and spawns no worker when the lock is already held. The worker
is tracked while it runs, and viewer shutdown waits for it rather than abandoning the lock and
run record.

Expand **Audit settings** to choose a provider, model and coverage. The short list keeps the
saved model even if discovery no longer returns it. **Show all models** reveals older versions
and aliases; a custom model id is also accepted. The form shows the effort, fast-mode and
ultracode controls the provider supports, plus any unsupported saved values for clearing.
In automatic mode those options save as global overrides; with a concrete provider they
save under that provider. Concurrent writers are respected by merging only fields changed from
the rendered snapshot under `settings.lock`. The provider card can refresh the model cache,
add, remove, reprioritize or reset the automatic provider pool. Refresh is the only one of those
actions that writes `models-cache.json`; all writes use owner-only files. The organize selector
inherits its configured default until an explicit override is saved. Custom commands,
`extra_args` and timeouts remain in `config.toml` only. Expand split or grouping candidates to
inspect the affected paths and link callers. Factual fixes and structural work use separate
requests. Each run shows its automatically applied request and commit ids separately, the verified
findings it could not fix with the rule that refused each, and
links each pending proposal id to its review page. A settled proposal id is labeled with its
final state (`committed`, `withdrawn` or `refused`) without a dead review link. The page never
edits a provider command or reveals its arguments. A daily systemd user timer can run the same
audit outside the viewer; install
[`deploy/second-brain-audit.service`](../deploy/second-brain-audit.service) and
[`deploy/second-brain-audit.timer`](../deploy/second-brain-audit.timer). A timer run shows
the before/after Health counts and links to [Health](health.md). An unchanged incremental run
skips the provider unless some work remains uncovered or a repair is due on a new UTC day.

Every page uses the README mark in its header and as its icon. The viewer serves it without
a session at `GET /static/logo.svg`, under the same host check and cache policy as its
stylesheet. Next to **Theme**, use the zoom buttons to resize the content or select the
percentage to reset to 100%. The browser remembers the zoom for that origin.

Long diff lines wrap by default. Select **Scroll long lines** to scroll all diffs horizontally
or **Wrap long lines** to restore wrapping.

The viewer is for native hosts only, not containers: it is the default `ui` Cargo feature, and a build with
`--no-default-features` has no `ui` command.
