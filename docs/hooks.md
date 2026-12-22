# Hooks

Three hooks, all `second-brain hook <name>`: `session-start` gives an agent its project's
context, and `stop` and `pre-push` are the two gates of the [record check](#the-record-check).

## Session start

`second-brain hook session-start` gives a coding agent the working context of the project it is
starting in, before the first prompt. It is built to run on every session start:

- **Index-only.** It reads `search.sqlite` and `state.sqlite` through read-only connections.
  It runs no `git` command (the Git root of the working directory is found by looking for
  `.git` in the directory and its parents), walks no Vault file, takes no writer lock and writes
  no telemetry.
- **Scoped.** It prints something only when the working directory lies inside a repository that
  an `active` or `planned` project hub lists under `repositories`. Everywhere else it prints
  nothing.
- **Bounded.** The output is at most 4,000 characters: the hub, running slices, open plans in
  order, recent logs, a health summary and the next steps.
- **Never in the way.** It always exits 0. A missing configuration, an index that was never
  built or any error prints nothing (`{}` in the `antigravity` format).
- **Told where it runs.** A client may run a global hook in its own configuration folder and
  name the workspace only in the hook's JSON input. The hook reads that input from standard
  input, for at most 100 ms and no longer than it takes the JSON to be whole, so a pipe that
  stays open never holds the session: the directory is `cwd`, else the first existing absolute
  directory of `workspacePaths` (Antigravity), else the process's working directory. The
  session is `--session`, else `session_id`, else `conversationId`.
- **Fast.** On a synthetic 500-note Vault the release binary answers with a p95 under 30 ms warm
  and under 50 ms with a cold page cache. `crates/second-brain/tests/hook_latency.rs` enforces
  both bounds in an optimized build (`cargo test --release`), and CI runs it that way. A cold
  read waits behind whatever the disk is still writing, so the test first waits until the
  pending writes have reached the disk, and a round of 20 cold runs that still misses its bound
  is measured again, up to three rounds, with the best round held to the bound: a cold path
  that is slow misses in every round. A debug build measures and prints the numbers without
  holding them to the bounds.

The index is as fresh as the last write or `second-brain index`. When `HEAD` has moved past the
indexed commit, or an earlier release projected the index and nothing has rebuilt it yet, the
context says so.

The hook asks the agent to record once with `write` under the project owner when the task ends
with something the project must remember. This reminder precedes the lists that may be clipped.

The context carries one sentence of the record check, under the hub line, when no record and
no reason acknowledges the commit the repository's `HEAD` names, or when nothing acknowledges
the repository yet. Where the commit hooks
[note whose commit it is](#whose-commit-it-is) it says nothing: a session that starts owes none. The hook reads `HEAD` from the checkout's ref files and the acknowledgements
from `state.sqlite`, so it still runs no `git` command. Without Git it can neither list the
commits nor tell whether `HEAD` is an ancestor of an acknowledged commit, which is recorded
too: the sentence names `second-brain record status` for that. It says nothing while the
cached acknowledgements lag the Vault (after a hand-made commit, until the next write, `index`
or `recover`).

### Registering a repository

A project owns the repositories in its hub's `repositories` field:

```sh
second-brain project add billing --title "Billing Service" --repo ~/src/billing
```

or, for an existing hub, edit its frontmatter with a write:

```yaml
---
status: active
repositories:
  - local: /srv/src/billing
---
```

Each Git root belongs to at most one hub. A `completed` or `cancelled` project stops claiming
its repositories. A `local` path may run through a symlink: the operating system reports the
working directory with symlinks resolved, so the hook matches a registered path as written or
resolved (one `realpath` per registered repository, still without Git). A linked work tree
(`git worktree add`) of a listed repository is that repository: it is matched by the Git
directory its `.git` file names. A hub may also list a linked work tree by its own path: the
record check then keeps that work tree's acknowledgements under that path, apart from those of
the repository it belongs to.

### Output formats

| `--format` | Output | For |
|---|---|---|
| `json` (default) | `{"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": "..."}}` | Claude Code and other clients that read a JSON `SessionStart` hook response |
| `text` | The context as plain text | Clients that inject a hook's standard output verbatim |
| `antigravity` | `{"injectSteps": [{"systemMessage": {"systemMessage": "<second-brain-context>\n...</second-brain-context>"}}]}`, with `&`, `<` and `>` in the context written as `&amp;`, `&lt;` and `&gt;`; `{}` when there is no context to give | Antigravity's `SessionStart` hook |

Every format respects the 4,000-character bound, wrapper included. Vault text is data: in the
`antigravity` format it is escaped, so a note can neither close the element nor open another.

### Configuration lookup

The hook finds the Vault the same way every command does: `--config <path>`, else
`$SECOND_BRAIN_CONFIG`, else `$XDG_CONFIG_HOME/second-brain/config.toml` (usually
`~/.config/second-brain/config.toml`). Pass `--config` explicitly when the client runs hooks with
a reduced environment.

### Claude Code

In `~/.claude/settings.json`:

```json
{
  "hooks": {
    "SessionStart": [
      {
        "hooks": [
          { "type": "command", "command": "second-brain hook session-start --format json" }
        ]
      }
    ]
  }
}
```

Codex reads the same shape from `~/.codex/hooks.json`.

### Antigravity

In `~/.gemini/config/hooks.json`, a map of named hooks; a name with `"enabled": false` runs
nothing:

```json
{
  "second-brain": {
    "SessionStart": [
      { "type": "command", "command": "second-brain hook session-start --format antigravity" }
    ],
    "Stop": [
      { "type": "command", "command": "second-brain hook stop --format antigravity" }
    ]
  }
}
```

The hook runs in `~/.gemini/config/`, and both commands take the workspace from the JSON input
(`workspacePaths`).

### Other clients

Clients without a session-start hook still get the same context on demand: the `context` MCP
tool with the owner (for example `Projects/billing`) returns the full working set, and the
agent instructions in [setup-agents.md](setup-agents.md) tell the agent to call it first.

`second-brain doctor` reports whether the session-start and stop hooks are configured for
Claude Code (`~/.claude/settings.json`), Codex (`~/.codex/hooks.json`), Antigravity
(`~/.gemini/config/hooks.json`) and Devin (`hooks` in `~/.config/devin/config.json`, or
`~/.config/devin/hooks.v1.json`).

## The record check

A project's hub lists the repositories whose work the project records. The record check
notices work in such a repository that nothing acknowledges. Two things acknowledge, and
nothing else does:

- a committed `write` that changes a document under the owner whose hub lists the repository,
  made by a writer that works in the repository: the working directory of the writing process
  lies in one of its checkouts, or its session made commits there. That process is the
  `second-brain mcp` server a client starts in its session's directory, or the command;
- `second-brain record skip --reason "<one line>"`: the statement that the work needs no
  record, or that its record was written from elsewhere. It is a commit of the Vault that
  changes no file and carries the reason.

A write acknowledges the checkout its writer works in, and the commits its own session made in any
other work tree of the owner's repositories. A record that another session writes from another
directory says nothing of work it neither made nor stands in, and neither does an approval, which
the owner gives at a terminal: both acknowledge nothing, whatever they say.

Either one acknowledges the commit that is the checkout's `HEAD` at that moment and its
uncommitted changes of tracked files. For a checkout as a whole, which is how `record status` and
the push gate see it, a repository is **recorded** when its `HEAD` is an
acknowledged commit or an ancestor of one, and its tracked files are as they were acknowledged
or unchanged. Commits and edits past that are unrecorded work; a repository without a commit
holds none. A repository that nothing acknowledges yet is unrecorded from its first commit:
`project add --repo` acknowledges the repository it registers, and a repository registered
any other way needs one `record skip` (or one record) to set its starting point. [cli.md](cli.md#record) has the commands and
[architecture.md](architecture.md#the-record-check) the trailer and the cache.

The check cannot tell whether a record says enough; it only sees that there is one, or a
reason. `git push --no-verify` and a client without a stop hook go around it.

### The stop gate

`second-brain hook stop` is for a client whose stop hook can send the agent back to work. In a
registered repository it asks the session for **the commits it made itself**, in every work tree of
the repository, that no record and no reason of its own acknowledges. What another session
committed, edited or acknowledged is nothing to it: a session that made no commit is never asked,
and a record of a session known to be another one does not answer for its commit. Uncommitted edits
are work in hand and are not asked about.

It asks **once for each commit** in a session, naming only the commits it did not ask for before,
and never when the client says it is already
continuing because of a stop hook (`stop_hook_active`, or Antigravity's `continuationActive`), so a
turn always ends. The message says that a turn with unfinished work may simply end again, without a
reason: the push gate asks before the commit leaves the machine. A turn that did not end on its own
is never continued either: when the input carries `terminationReason` and it is not `NO_TOOL_CALL`
(`USER_CANCELED`, `ERROR`, `MAX_INVOCATIONS`, `MAX_TOKEN_BUDGET_EXCEEDED` and any other),
the turn ends.
Everywhere else it prints nothing and exits 0.

| `--format` | A refusal | A warning | For |
|---|---|---|---|
| `json` (default) | `{"decision": "block", "reason": "..."}` on standard output, exit 0 | `{"systemMessage": "..."}`, exit 0 | Claude Code's `Stop` hook |
| `text` | The message on standard error, exit 2 | The message on standard error, exit 0 | Clients that take an exit status |
| `antigravity` | `{"decision": "continue", "reason": "..."}` on standard output, exit 0 | `{}`, the message on standard error, exit 0 | Antigravity's `Stop` hook (`{}` when it passes) |

It reads the client's JSON input from standard input when there is one, until the JSON is
whole or the input ends: `session_id` (else `conversationId`), `cwd` (else the first existing
absolute directory of `workspacePaths`), `stop_hook_active` (or `continuationActive`) and
`terminationReason`. The session is `--session`, else that session id, else
`SECOND_BRAIN_SESSION` or `CLAUDE_CODE_SESSION_ID` of the environment; calls that name none
share one. The commits a session was asked for are kept in one small file per session under
`<state_path>/stop-hook/`, removed 30 days after the last one.

In `~/.claude/settings.json`, beside the session-start hook:

```json
{
  "hooks": {
    "Stop": [
      {
        "hooks": [
          { "type": "command", "command": "second-brain hook stop" }
        ]
      }
    ]
  }
}
```

### Whose commit it is

Git names the person behind a commit and no session, so three of the Git hooks that `hook install`
writes take notes. `post-commit` notes each new commit with what identifies the session above it,
and `post-merge` does so for a merge, which Git commits without the first hook. `post-rewrite` notes
which commit an amend or a rebase replaced: what was recorded stays recorded, and a session that
rebases another's commit does not take it over. A commit made while a rebase stops is new work and
is asked for. A commit from a person's own shell belongs to no session, and Git runs none of these
hooks for one that `git am` applies: both are left to the push gate. The notes of a repository are
one file under `<state_path>/authors/`, with the older half dropped past 1 MiB; the hooks say nothing
and never fail a commit.

Git drops the replaced version of a commit after some weeks. From then on a rewritten commit counts
as recorded only when a record named exactly the version it replaced.

A session is known by the innermost client above the process, which matters when one client runs
another from its shell and the inner one inherits the variables of the outer:

| Client | In its shell | In its stop hook's input |
|---|---|---|
| Claude Code | `CLAUDE_CODE_SESSION_ID` | `session_id` |
| Codex | `CODEX_THREAD_ID` | `session_id` |
| Antigravity | `ANTIGRAVITY_ROOT_CONVERSATION_ID`, `ANTIGRAVITY_CONVERSATION_ID` | `rootConversationId`, `conversationId` |
| Devin and others | nothing | `session_id`, which the shell does not know |

Where the shell names no session, the client's outermost process stands for it, and
`T3CODE_THREAD_ID` tells the threads of T3 Code apart. A terminal you open in T3 Code can carry the
variable of its thread as well; what you do there belongs to no session. Claude Code runs one
session in a process and gives it a new id at `/clear`, which its running MCP servers do not learn:
there the process decides before the ids. `SECOND_BRAIN_SESSION` in the environment of the client
goes before all of them. Every part is kept as a digest.

A process of Codex or Antigravity can hold several conversations, and the MCP server below it does
not say which one it writes for. Such a write acknowledges the checkout it stands in and claims no
commit in another work tree. When the stop gate then asks for one, `second-brain record skip` in
that work tree, from the client's shell, answers it.

A repository without these notes, because `hook install` never ran in it, is asked about as a
checkout: any session that ends a turn there is asked for its unrecorded commits, whoever made them,
and the message names the command that changes it.

### The push gate

`second-brain hook pre-push` is Git's `pre-push` hook. It refuses a push that would add a
commit nothing acknowledges: it names those commits for each pushed ref, and the same two ways
out. It asks for the repository, whoever made the commits, and any acknowledgement counts. A
deletion passes; a tag passes when its commit is acknowledged; commits that a branch of the remote
already holds, as far as the remote-tracking refs say, are not counted, also when the pushed branch
is new there. A linked work tree pushes as its repository. Outside a registered repository it exits
0 silently.

```sh
second-brain hook install [--repo <path>]
```

writes the check's four Git hooks (`pre-push`, `post-commit`, `post-merge`, `post-rewrite`) into a
registered repository, in the directory Git runs hooks from (so `core.hooksPath` is honoured), and lists each
under `hooks`. It never overwrites a hook somebody else wrote: it answers `hook_exists` with the
line to add to it, installs the others all the same, and says `already_installed` when that hook
runs the check already. Each script runs the binary that installed it, by its absolute path, with the
`--config` (or `--vault` and `--state`) the installing command was given, and never looks a
program up by name. Only the check's own refusal, exit status 1, stops a push: a binary that
is gone and a check that ends any other way print a warning and let the push pass, and the
line for another hook behaves the same. Run `hook install` again after the binary moved: it
rewrites a script it wrote itself (`updated`), and leaves one that was changed by hand as it
is.

### Settings

```toml
[record]
stop = "refuse"        # refuse | warn | off
pre_push = "refuse"    # refuse | warn | off
```

Both gates refuse by default: a gate acts only where its hook was installed, so installing is
the decision. `warn` prints the message and lets the turn end or the push pass; `off` does
nothing.

### A gate never locks you out

A gate takes no lock and writes nothing to the Vault or the databases. Whatever keeps it from
checking ends as a warning while the turn ends and the push passes: no configuration, an index
that was never built, a database another process holds, `git` missing or not answering in time
(2 seconds for a checkout's state, 5 seconds for the whole check), standard input that never
ends, a command line that does not parse, a gate that crashes or is killed, the installed
binary gone.

`second-brain doctor` says, for each registered repository, whether each of the three Git hooks is
installed and whether the stop hook of Claude Code, Codex, Antigravity and Devin is
configured ([cli.md](cli.md#doctor)).
