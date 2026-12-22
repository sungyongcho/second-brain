# Installing Second Brain

The [quick start](../README.md#quick-start) has the install command for each platform. This page
holds what does not fit there.

## Upgrading

The notes of each release say what changes for a Vault in use; the newest are those of
[Release 12](releases/r12.md#moving-from-release-11).

1. Pause a scheduled audit and let a running one finish. Keep a private copy of
   `<state_path>/audit/state.json` if present. An older build does not understand what a newer one
   writes there: do not alternate builds on one state directory.
2. Replace the binary. Restart viewers and reconnect MCP clients before writing: a server that was
   already running keeps the old program.
3. Run `second-brain hook install` again in every registered repository. The hooks call the binary
   by its path, and a release can add one: Release 12 adds the three that note which session made a
   commit.
4. Run `second-brain index` to refresh the [search projection](../SECURITY.md#schema-changes) from
   Markdown. Check `second-brain doctor`, `second-brain health` and `second-brain audit status`
   before resuming the schedule. `second-brain audit run --trigger timer --dry-run` reports the skip
   decision and current counts without starting a provider or printing the prompt.

A scheduled audit, `audit run --trigger timer`, commits verified routine fixes since
[Release 11](releases/r11.md#moving-from-release-10) and can use provider quota for
[outstanding repairs](cli.md#scheduled-repairs) even without new commits. Omit `--trigger timer`
for review of every audit fix, or set `gate_all_writes = true` under `[governance]` to require
approval for all writes.

## Release binaries

Each release attaches one archive for each platform. An archive holds `second-brain`, `second-brain.svg`,
`LICENSE` and `THIRD_PARTY_NOTICES.md`. The binary needs `git` 2.38 or newer at run time and nothing else.

A launcher can use the bundled SVG directly. For a Linux desktop entry, copy it to
`~/.local/share/icons/hicolor/scalable/apps/second-brain.svg` and set `Icon=second-brain`.

| Platform | Archive |
|---|---|
| Linux x86_64 (static, any distribution) | `second-brain-linux-x86_64.tar.gz` |
| macOS on Apple Silicon | `second-brain-macos-arm64.tar.gz` |

`https://github.com/sungyongcho/second-brain/releases/latest/download/<archive>` is the newest
release. The [releases page](https://github.com/sungyongcho/second-brain/releases) lists every
release with its notes.

## Checking a download

`SHA256SUMS`, attached to the same release, lists the SHA-256 of both archives.

Linux x86_64:

```sh
curl -fsSLO https://github.com/sungyongcho/second-brain/releases/latest/download/SHA256SUMS
curl -fsSLO https://github.com/sungyongcho/second-brain/releases/latest/download/second-brain-linux-x86_64.tar.gz
grep second-brain-linux-x86_64.tar.gz SHA256SUMS | sha256sum -c -
mkdir -p ~/.local/bin
tar -xzf second-brain-linux-x86_64.tar.gz -C ~/.local/bin second-brain
```

macOS on Apple Silicon:

```sh
curl -fsSLO https://github.com/sungyongcho/second-brain/releases/latest/download/SHA256SUMS
curl -fsSLO https://github.com/sungyongcho/second-brain/releases/latest/download/second-brain-macos-arm64.tar.gz
grep second-brain-macos-arm64.tar.gz SHA256SUMS | shasum -a 256 -c -
mkdir -p ~/.local/bin
tar -xzf second-brain-macos-arm64.tar.gz -C ~/.local/bin second-brain
```

## macOS: an archive downloaded in a browser

The macOS binary is signed ad hoc and is not notarized. Downloaded with `curl`, as above and in
the quick start, it runs. A browser marks what it downloads as quarantined, and `tar` passes
that mark on to the binary it unpacks: macOS then shows its "Not Opened" alert and does not run
the binary. Clear the mark once:

```sh
xattr -d com.apple.quarantine ~/.local/bin/second-brain
```

## Building from source

Rust 1.89 or newer builds it:

```sh
cargo install --git https://github.com/sungyongcho/second-brain --locked second-brain
```

Add `--tag r12` to build a release instead of the newest commit. The attached binaries are the
default build; the optional vector lane needs a build with `--features embed` (see
[Requirements](../README.md#requirements)). From a checkout,
`cargo install --path crates/second-brain --locked` installs the same binary.

## Container image

`docker build` makes an image with the CLI and the stdio MCP server and without the viewer: see
the [README](../README.md#docker-cli-and-stdio-mcp-only) and [cli.md](cli.md#container).

## What it writes, and removing it

Second Brain writes in three places:

- the Vault you created with `init-vault`: ordinary Markdown in a Git repository;
- its configuration: `$XDG_CONFIG_HOME/second-brain/config.toml`, usually
  `~/.config/second-brain/config.toml`;
- its state directory: `$XDG_STATE_HOME/second-brain/`, usually `~/.local/state/second-brain/`,
  with the SQLite files and, unless you chose another place, the snapshots `backup` makes.

`second-brain hook install` writes four more files, and only where you run it: the `pre-push`,
`post-commit`, `post-merge` and `post-rewrite` hooks of that repository
([hooks.md](hooks.md#the-push-gate)).

To remove it, delete the binary, the configuration and the state directory, and take the
`second-brain` server and its hooks (session-start and stop) out of each agent's configuration
([setup-agents.md](setup-agents.md) and [hooks.md](hooks.md) name those files). Delete the
Git hooks it installed as well; `second-brain doctor` lists them. One left behind does no harm once
the binary is gone: a push passes with a warning, and a commit is not noted. The Vault stays readable without
Second Brain.
