# Contributing

Thanks for your interest in Second Brain. Issues and pull requests are welcome. For security
problems, follow [SECURITY.md](SECURITY.md) instead of opening a public issue.

## Development setup

- Rust **1.89** or newer (the workspace MSRV, set in `Cargo.toml`).
- `git` **2.38** or newer on `PATH`.
- Nothing else: SQLite is bundled, and the default build needs no network access after the crates
  are fetched.

```sh
git clone https://github.com/sungyongcho/second-brain.git
cd second-brain
cargo build --locked
```

## Before you open a pull request

Run the same checks as CI:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo clippy --workspace --all-targets --no-default-features --locked -- -D warnings
cargo test --workspace --locked
cargo test --workspace --locked --features embed   # synthetic 384-dimension vectors, offline
cargo test --workspace --locked --no-default-features   # the container build, without `ui`
python3 -B -m unittest discover -s tests/answers -v
cargo build --release --locked -p second-brain
python3 -B tests/smoke/distill.py "$PWD/target/release/second-brain"
```

The `embed` tests use a deterministic in-process encoder and never download a model; the build
itself fetches ONNX Runtime binaries through `ort-sys` (see [SECURITY.md](SECURITY.md#network-access)).

If you change the MCP tool registry, regenerate the pinned reference:

```sh
cargo run -p second-brain -- mcp-docs --output docs/mcp-tools.md
```

If you change `examples/starter-vault/`, the binary embeds it at build time, and
`cargo test` checks that the embedded copy matches the checkout byte for byte. Use Python
3.11+ for the full standard-library suite (the paired retrieval comparison reads TOML).
The [answer evaluation](docs/answer-evaluation.md) checks the same starter documents. The
[distillation](docs/distillation.md) smoke test submits synthetic notes to a temporary
Vault for manual review and checks that the proposal stays pending. The conversion and
distillation tests need a temporary directory outside any Vault or Git worktree. If your
usual temporary directory is inside one, set `TMPDIR` to a directory outside it first.

If you change the rows a document projects to in `search.sqlite` without changing the schema
(chunks, edges, evidence, paragraph hashes: `project` in `crates/sb-core/src/index/sync.rs`), raise
`PROJECTION_VERSION` in that file. An index stamped with another version is rebuilt on its next
refresh; without the change, it keeps the rows the earlier build wrote for every document that
stays as it is.

Tests never touch a real Vault or user configuration: Git fixtures run under a temporary `HOME`
with explicit author and committer identities. A test runs the binary it built by its path and
never looks `second-brain` up on `PATH`, where another installation may stand. CI runs six jobs: lint, default tests, `embed`
tests, the default tests on macOS, a secret scan of the history (gitleaks) and a release build
with the latency gate and an outside-checkout smoke test
([.github/workflows/ci.yml](.github/workflows/ci.yml)). A tag `r<N>` runs
[.github/workflows/release.yml](.github/workflows/release.yml), which builds, smoke-tests and
publishes the binaries of Release N.

## Refresh the viewer screenshots

From the repository root, run `node scripts/capture-viewer.mjs` with Node.js 24 and the
locked Rust dependencies cached locally. Set `CHROME` to a Chromium executable if Google
Chrome is installed somewhere other than `/usr/bin/google-chrome`. The script starts a
temporary starter Vault, opens a fresh headless browser profile and writes four PNGs to
`assets/`. All three proposals stay pending.

## Test data policy

Tests and fixtures are **synthetic only**.

- Never commit, copy or reference a real Vault, a real configuration, real account names, host
  names, user names, home directory paths, e-mail addresses (other than reserved example domains
  such as `example.com` and `example.invalid`), tokens or keys.
- Tests must not read `~/.config/second-brain/` or any real Vault. Git fixtures run under a
  temporary `HOME` with explicit `GIT_AUTHOR_*` and `GIT_COMMITTER_*` identities; use the helpers in
  `crates/sb-testkit`.
- Fixtures, docs and the starter Vault are written in English. The only exception is
  `tests/fixtures/utf8_neutrality.md`, which exercises non-ASCII text on purpose.
- Screenshots and recordings must come from the synthetic `examples/starter-vault/`, with image
  metadata stripped.

Reviewers check these rules on every pull request, and CI scans the history for secrets.

## Pull requests

- Keep each pull request to one logical change, with tests for new behavior.
- Write commit messages in English, in the imperative mood ("Add ...", "Fix ...").
- Do not add generated files other than `docs/mcp-tools.md`.
- By contributing, you agree that your contribution is licensed under the [MIT License](LICENSE).

## Repository layout

| Path | Purpose |
|---|---|
| `crates/sb-core` | Single-writer core: documents, plan gate, Git turns, SQLite storage |
| `crates/sb-search` | Hybrid search (BM25 lanes, structural graph PPR, optional vectors) |
| `crates/sb-ui` | Optional native-only loopback viewer |
| `crates/second-brain` | The `second-brain` binary |
| `crates/sb-testkit` | Test support: temp-Vault Git materializer and fixture loaders |
| `tests/golden/` | Pinned expectations for the document judge, the plan gate and the input digest, as plain JSON |
| `tests/corpus/` | Synthetic English Vault with an independent `manifest.json` |
| `tests/fixtures/` | Focused fixtures (UTF-8 neutrality) |
| `tests/answers/`, `tests/distill/` | Offline evaluation and source conversion tests, synthetic sources and replies |
| `scripts/` | Offline source conversion, distillation, answer and retrieval evaluation, viewer captures |
| `examples/starter-vault/` | The English starter Vault, embedded in the binary for `init-vault` |
| `docs/` | [architecture.md](docs/architecture.md), [cli.md](docs/cli.md), [filesystem-support.md](docs/filesystem-support.md), [governance.md](docs/governance.md), [hooks.md](docs/hooks.md), [install.md](docs/install.md), [mcp-tools.md](docs/mcp-tools.md), [setup-agents.md](docs/setup-agents.md) and [releases/](docs/releases/) |
| `assets/` | The mark, the architecture picture, and the screenshots and the demo recording captured from the starter Vault |
| `.github/workflows/` | The six CI jobs and the release workflow |
| `deploy/` | Optional systemd user units for a daily verified backup |
| `Dockerfile` | Optional CLI and stdio MCP image (no viewer, no exposed port) |
| `config.example.toml` | Every configuration key with its default |
