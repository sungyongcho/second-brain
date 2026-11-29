# Connecting coding agents

Second Brain serves agents through one local stdio MCP server, `second-brain mcp`, and
optional hooks ([hooks.md](hooks.md)): the session-start context and the two gates of the
record check. Each client starts its own server process;
there is no daemon and no network listener.

Before connecting a client:

```sh
second-brain init-vault ~/vault --write-config ~/.config/second-brain/config.toml
second-brain index
second-brain doctor
```

`second-brain` must be on the `PATH` the client uses, or give the absolute path of the binary in
the configurations below. The examples rely on the default configuration file; add
`"--config", "/path/to/config.toml"` before `"mcp"` otherwise.

The `full` profile (default) serves nine tools: `search_vault`, `pull_note`, `context`, `rules`,
`history`, `health`, `write`, `propose` and `withdraw`. `--profile read-only` serves the first
six. [mcp-tools.md](mcp-tools.md) documents each tool.

Approvals never happen through MCP: an agent can `propose`, and only the owner approves, in a
terminal (`second-brain approve <id>`) or the native viewer (`second-brain ui`).

## Claude Code

```sh
claude mcp add --scope user second-brain -- second-brain mcp --client claude-code
```

This writes the server into `~/.claude.json`. Add the session-start hook from
[hooks.md](hooks.md#claude-code) to `~/.claude/settings.json` for automatic project context,
and the stop hook from [hooks.md](hooks.md#the-stop-gate) to have a turn that leaves work
unrecorded sent back once.

## Codex

```sh
codex mcp add second-brain -- second-brain mcp --client codex
```

This writes `~/.codex/config.toml`:

```toml
[mcp_servers.second-brain]
command = "second-brain"
args = ["mcp", "--client", "codex"]
```

## Antigravity

```sh
agy mcp add second-brain -- second-brain mcp --client antigravity
```

This writes `~/.gemini/config/mcp_config.json`:

```json
{
  "mcpServers": {
    "second-brain": {
      "command": "second-brain",
      "args": ["mcp", "--client", "antigravity"]
    }
  }
}
```

`second-brain doctor` reads that file. When it does not exist, doctor reads the earlier
location, `~/.gemini/antigravity/mcp_config.json`.

For a context block in Antigravity rules or workflows, `second-brain hook session-start
--format antigravity` prints the current project's context wrapped in a
`<second-brain-context>` element.

## Cursor

In `~/.cursor/mcp.json` (or `.cursor/mcp.json` in a project):

```json
{
  "mcpServers": {
    "second-brain": {
      "command": "second-brain",
      "args": ["mcp", "--client", "cursor"]
    }
  }
}
```

## Devin

```sh
devin mcp add --scope user second-brain -- second-brain mcp --client devin
```

This writes `~/.config/devin/mcp_config.json`:

```json
{
  "mcpServers": {
    "second-brain": {
      "command": "second-brain",
      "args": ["mcp", "--client", "devin"]
    }
  }
}
```

## OpenCode

```sh
opencode mcp add --global second-brain -- second-brain mcp --client opencode
```

This writes `~/.config/opencode/opencode.json`:

```json
{
  "mcp": {
    "servers": {
      "second-brain": {
        "type": "local",
        "command": ["second-brain", "mcp", "--client", "opencode"]
      }
    }
  }
}
```

## T3 Code

T3 Code runs providers such as Claude Code, Codex and Antigravity, each with its own provider
profile. Register `second-brain mcp` in the configuration each provider reads, exactly as in the
sections above, for every profile that should reach the Vault. Then audit all profiles at once:

```sh
second-brain doctor --t3                    # profiles under ~/.t3
second-brain doctor --t3 --t3-root <dir>    # another T3 Code data directory
```

For each provider profile, doctor reports whether a `second-brain` MCP server is `configured`
(its `command` and `args` run `second-brain mcp`), `disabled`, `misconfigured` (an entry named for
Second Brain that runs something else), `malformed` or `missing`. The output is redacted: profiles
appear as short hashes, and no command line, environment value or token is ever printed.

## Agent instructions

Add a short rule to the instructions every agent reads (`AGENTS.md`, `CLAUDE.md`, Cursor
rules), for example:

```markdown
## Memory

- Use the second-brain MCP tools for durable project memory.
- At the start of work on a project, call `context` with the project owner
  (for example `Projects/billing`).
- Before writing, call `rules` for the target path. Write durable notes in English.
- Read with `search_vault`, then `pull_note`; never guess a revision.
- When `write` answers `approval_required`, send the same change set with `propose` and ask the
  owner to approve it.
- After changing code in a project's repository, commit, then record what the project needs
  to remember with `write` under its owner, from a session that works in that repository.
  When nothing needs recording, or the record was written from elsewhere, run
  `second-brain record skip --reason "<one line>"` in the repository.
```

Keep such rules in one place. `second-brain doctor` reports every paragraph of `AGENTS.md` and
`CLAUDE.md` in a registered repository, and of the files `[record] instruction_files` names,
that stands verbatim in a rule document of the Vault.

## Checking the setup

`second-brain doctor` checks the runtime (Git 2.38 or newer, SQLite 3.51.3 or newer), the Vault
repository, the writer lock, atomic exchange, the Vault id of every database, the MCP and
hook configuration of Claude Code, Codex, Antigravity, Devin and Cursor, and the gates of the
record check in each registered repository. `second-brain status`
shows per-client tool usage once agents have connected.
