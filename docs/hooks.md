# Session hooks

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
  built or any error prints nothing.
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

## Registering a repository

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
resolved (one `realpath` per registered repository, still without Git).

## Output formats

| `--format` | Output | For |
|---|---|---|
| `json` (default) | `{"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": "..."}}` | Claude Code and other clients that read a JSON `SessionStart` hook response |
| `text` | The context as plain text | Clients that inject a hook's standard output verbatim |
| `antigravity` | The context wrapped in `<second-brain-context>` ... `</second-brain-context>`, with `&`, `<` and `>` written as `&amp;`, `&lt;` and `&gt;` | Antigravity and clients that splice a tagged block into the prompt |

Every format respects the 4,000-character bound, wrapper included. Vault text is data: in the
`antigravity` format it is escaped, so a note can neither close the element nor open another.

## Configuration lookup

The hook finds the Vault the same way every command does: `--config <path>`, else
`$SECOND_BRAIN_CONFIG`, else `$XDG_CONFIG_HOME/second-brain/config.toml` (usually
`~/.config/second-brain/config.toml`). Pass `--config` explicitly when the client runs hooks with
a reduced environment.

## Claude Code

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

## Other clients

Clients without a session-start hook still get the same context on demand: the `context` MCP
tool with the owner (for example `Projects/billing`) returns the full working set, and the
agent instructions in [setup-agents.md](setup-agents.md) tell the agent to call it first.

`second-brain doctor` reports whether the Claude Code hook is configured.
