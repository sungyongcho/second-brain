#!/bin/sh
# Clean-room walkthrough of a built `second-brain` binary, run outside any checkout.
#
#   tests/smoke/walkthrough.sh [<path-to-second-brain>]
#
# Everything happens under a fresh temporary directory with its own HOME and no inherited Git
# configuration: init-vault, index, project add, write, search, pull, hook session-start, the
# record check (record status, hook stop, record skip, hook install), status, doctor, backup
# --verify-restore, recover and health. It needs only a POSIX shell, git
# and the binary (no jq), so it also runs inside the minimal container image.
set -eu

SB=${1:-second-brain}
case "$SB" in
    */*) SB=$(cd "$(dirname "$SB")" && pwd)/$(basename "$SB") ;;
esac

WORK=$(mktemp -d "${TMPDIR:-/tmp}/sb-smoke.XXXXXX")
trap 'rm -rf "$WORK"' EXIT
export HOME="$WORK/home"
export XDG_CONFIG_HOME="$HOME/.config"
export XDG_STATE_HOME="$HOME/.local/state"
export GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL=/dev/null
export GIT_AUTHOR_NAME="Smoke Test" GIT_AUTHOR_EMAIL="smoke@example.invalid"
export GIT_COMMITTER_NAME="Smoke Test" GIT_COMMITTER_EMAIL="smoke@example.invalid"
unset SECOND_BRAIN_CONFIG
mkdir -p "$HOME"
cd "$WORK"

steps=0
step() { steps=$((steps + 1)); printf '[%02d] %s\n' "$steps" "$*"; }
fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
# expect <file> <fixed string>: the output must contain the string.
expect() { grep -qF -- "$2" "$1" || { cat "$1" >&2; fail "expected '$2'"; }; }
revision() { sed -n 's/^  "revision": "\([0-9a-f]\{64\}\)",$/\1/p' "$1" | head -n 1; }

step "version"
"$SB" --version > out.txt
expect out.txt "second-brain "

step "init-vault"
"$SB" init-vault "$HOME/vault" --write-config "$XDG_CONFIG_HOME/second-brain/config.toml" > out.txt
expect out.txt '"status": "initialized"'

step "index"
"$SB" index > out.txt
expect out.txt '"clean": true'

step "project add"
mkdir -p "$HOME/src/smoke-app"
git -C "$HOME/src/smoke-app" init -q -b main
git -C "$HOME/src/smoke-app" commit -q --allow-empty -m "Initial commit"
"$SB" project add smoke-app --title "Smoke App" --repo "$HOME/src/smoke-app" > out.txt
expect out.txt '"status": "committed"'

step "pull (revision of the hub)"
"$SB" pull Projects/smoke-app/smoke-app.md > out.txt
expect out.txt '"status": "ok"'
HUB_REV=$(revision out.txt)
[ -n "$HUB_REV" ] || fail "no revision in pull output"

step "write (new note)"
cat > change.json <<'JSON'
{
  "request_id": "smoke-runbook-1",
  "reason": "Add the smoke-test runbook",
  "changes": [
    {
      "kind": "put",
      "path": "Projects/smoke-app/runbook.md",
      "revision": null,
      "text": "# Runbook\n\nHow to restart the [[Projects/smoke-app/smoke-app|Smoke App]] worker after a failed deploy.\n\n## Restart\n\nDrain the queue, restart the worker, then confirm the health endpoint answers.\n"
    }
  ]
}
JSON
"$SB" write - < change.json > out.txt
expect out.txt '"status": "committed"'

step "write replay is idempotent"
"$SB" write - < change.json > out.txt
expect out.txt '"replayed": true'

step "search"
"$SB" search restart the worker after a failed deploy --limit 3 > out.txt
expect out.txt '"path": "Projects/smoke-app/runbook.md"'

step "pull (section)"
"$SB" pull Projects/smoke-app/runbook.md --section "Runbook > Restart" > out.txt
expect out.txt "Drain the queue"

step "hook session-start (inside the registered repository)"
(cd "$HOME/src/smoke-app" && "$SB" hook session-start --format text) > out.txt
expect out.txt "smoke-app"

step "hook session-start (elsewhere prints nothing)"
"$SB" hook session-start > out.txt
[ ! -s out.txt ] || fail "hook printed outside a registered repository"

step "record status (a commit nothing acknowledges)"
git -C "$HOME/src/smoke-app" commit -q --allow-empty -m "Add the worker"
(cd "$HOME/src/smoke-app" && "$SB" record status) > out.txt
expect out.txt '"recorded": false'
expect out.txt '"subject": "Add the worker"'

step "hook stop (sends the agent back once, then lets the turn end)"
code=0
(cd "$HOME/src/smoke-app" && "$SB" --session smoke hook stop --format text) \
    < /dev/null > out.txt 2> err.txt || code=$?
[ "$code" -eq 2 ] || { cat err.txt >&2; fail "hook stop exited $code, not 2"; }
expect err.txt "holds 1 commit that no record and no reason acknowledges"
(cd "$HOME/src/smoke-app" && "$SB" --session smoke hook stop --format text) \
    < /dev/null > out.txt 2> err.txt || fail "hook stop refused the same state twice"

step "record skip (one line of reason)"
(cd "$HOME/src/smoke-app" && "$SB" record skip --reason "An empty commit of the smoke test") > out.txt
expect out.txt '"status": "committed"'
(cd "$HOME/src/smoke-app" && "$SB" record status) > out.txt
expect out.txt '"recorded": true'
expect out.txt '"by": "reason"'

step "hook install (the commit hooks note whose commit it is)"
"$SB" hook install --repo "$HOME/src/smoke-app" > out.txt
expect out.txt '"name": "post-commit"'
SECOND_BRAIN_SESSION=smoke git -C "$HOME/src/smoke-app" commit -q --allow-empty -m "Add the queue"
(cd "$HOME/src/smoke-app" && "$SB" --session smoke record status) > out.txt
expect out.txt '"by": "author"'
expect out.txt '"count": 1'
(cd "$HOME/src/smoke-app" && "$SB" --session smoke record skip --reason "Another empty commit of the smoke test") > out.txt
expect out.txt '"status": "committed"'
(cd "$HOME/src/smoke-app" && "$SB" --session smoke hook stop --format text) \
    < /dev/null > out.txt 2> err.txt || fail "hook stop asked for a commit with a reason"

step "status"
"$SB" status > out.txt
expect out.txt "smoke-app"

step "doctor"
"$SB" doctor --json > out.txt
expect out.txt '"name":"sqlite_version"'
expect out.txt '"status":"ok"'
if grep -qF '"level":"error"' out.txt; then cat out.txt >&2; fail "doctor reported an error"; fi

step "backup --verify-restore"
"$SB" backup --verify-restore > out.txt
expect out.txt '"restore_verified": true'

step "recover"
"$SB" recover > out.txt
expect out.txt '"status"'

step "health"
"$SB" health > out.txt
expect out.txt '"errors": []'

printf 'walkthrough: PASS (%d steps)\n' "$steps"
