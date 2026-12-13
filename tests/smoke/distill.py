#!/usr/bin/env python3
"""Acceptance check of the documented distillation path, from a source file to a pending proposal.

    python3 -B tests/smoke/distill.py <absolute path of the built second-brain>

Everything happens under one new temporary directory, outside any checkout and any Vault. The
real scripts normalize and distill a synthetic source with CRLF line ends on the offline route.
The request then goes to a new Vault with its own HOME, configuration file and Git identity,
only through `propose --manual-review -`. Nothing is approved: the proposal must stay pending and
the Vault and its index must not change. It needs Python 3.9 or newer, git and the binary.
"""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

SCRIPTS = Path(__file__).resolve().parents[2] / "scripts"
RAW = b"\r\n".join([
    b"Synthetic ledger of a pump trial.",
    b"",
    b"2025-03-03..2025-04-07 decision pump.flow-rate = 12 litres",
    b"2025-04-07 decision pump.flow-rate = 14 litres",
    b"2025-03-03 pump.vendor ? Which vendor supplies the seals?",
    b"2025-03-10 pump.vendor ! Example Seals Ltd supplies the seals.",
    b"2025-03-03 pump.warranty ? How long is the warranty?",
    b"",
])
NOTES = ["Notes/pump-trial-pump.md", "Notes/pump-trial.md"]


def need(condition, message):
    if not condition:
        sys.exit(f"FAIL: {message}")


def main():
    need(len(sys.argv) == 2 and os.path.isabs(sys.argv[1]) and os.access(sys.argv[1], os.X_OK),
         "usage: distill.py <absolute path of the built second-brain>")
    binary = sys.argv[1]
    with tempfile.TemporaryDirectory(prefix="sb-distill.") as tmp:
        root = Path(tmp).resolve()
        inside = [p for p in (root, *root.parents) if (p / ".git").exists() or (p / "PRINCIPAL.md").exists()]
        need(not inside, f"{root} lies inside a checkout or a Vault ({inside}); set TMPDIR to a place outside")
        home, raw, text, work = (root / name for name in ("home", "raw", "text", "work"))
        vault, config = home / "vault", home / "second-brain.toml"
        env = {"PATH": os.environ.get("PATH", os.defpath), "HOME": str(home), "TMPDIR": str(root),
               "XDG_CONFIG_HOME": str(home / ".config"), "XDG_STATE_HOME": str(home / ".local/state"),
               "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull}
        for role in ("AUTHOR", "COMMITTER"):
            env.update({f"GIT_{role}_NAME": "Smoke Test", f"GIT_{role}_EMAIL": "smoke@example.invalid"})

        def run(*args, stdin=None):
            done = subprocess.run([str(arg) for arg in args], env=env, cwd=root, input=stdin,
                                  capture_output=True, encoding="utf-8", timeout=300)
            need(done.returncode == 0, f"{args} exited {done.returncode}\n{done.stdout}{done.stderr}")
            return done.stdout

        def distill(stage, *more):
            return run(sys.executable, "-B", SCRIPTS / "distill.py", stage, text,
                       "--originals", raw, "--work", work, *more)

        def sb(*args, stdin=None):
            return json.loads(run(binary, "--json", "--config", config, *args, stdin=stdin))

        def files():  # every file of the Vault's working tree with its bytes
            return {str(p.relative_to(vault)): p.read_bytes() for p in vault.rglob("*")
                    if p.is_file() and ".git" not in p.relative_to(vault).parts}

        home.mkdir()
        raw.mkdir()
        (raw / "ledger.txt").write_bytes(RAW)
        normalized = RAW.replace(b"\r\n", b"\n")
        run(sys.executable, "-B", SCRIPTS / "normalize_sources.py", raw, "--out", text)
        need((text / "ledger.txt.txt").read_bytes() == normalized != RAW, "CRLF did not become LF")
        for stage in (["plan"], ["extract"], ["resolve", "--offline"]):
            distill(*stage)
        report = json.loads(distill("check", "--json"))
        need(report["ok"] and [report[k] for k in ("facts", "questions", "resolved")] == [2, 2, 1],
             f"check: {report}")
        distill("request", "--slug", "pump-trial", "--title", "Pump Trial")

        request_text = (work / "request.json").read_text(encoding="utf-8")
        request = json.loads(request_text)
        notes = {change["path"]: change["text"] for change in request["changes"]}
        need(sorted(notes) == NOTES and all(change["revision"] is None for change in request["changes"]),
             f"request: {request_text}")
        digests = [hashlib.sha256(data).hexdigest() for data in (normalized, RAW)]
        at = {n: f"ledger.txt.txt:{n} sha256:{digests[0]} original-sha256:{digests[1]}" for n in range(3, 8)}
        block = notes[NOTES[0]].split("```sb-evidence\n")[1].split("\n```")[0]
        need([json.loads(line) for line in block.splitlines()] == [
            {"key": "pump.flow-rate", "value": "12 litres", "source": at[3], "valid_from": "2025-03-03",
             "valid_to": "2025-04-07", "kind": "decision"},
            {"key": "pump.flow-rate", "value": "14 litres", "source": at[4], "valid_from": "2025-04-07",
             "kind": "decision"},
            {"key": "pump.vendor", "question": "Which vendor supplies the seals?", "source": at[5],
             "valid_from": "2025-03-03", "valid_to": "2025-03-10",
             "resolution": "Example Seals Ltd supplies the seals.", "resolved_source": at[6]},
            {"key": "pump.warranty", "question": "How long is the warranty?", "source": at[7],
             "valid_from": "2025-03-03"},
        ], f"evidence records differ:\n{block}")

        commit = json.loads(run(binary, "init-vault", vault, "--write-config", config))["commit"]
        need(sb("index")["clean"], "the new Vault did not index cleanly")
        before = files()
        waits = {path: ["manual_review"] for path in NOTES}
        proposed = sb("propose", "--manual-review", "-", stdin=request_text)
        need(proposed["status"] == "proposed" and proposed["approvals"] == waits, f"propose: {proposed}")
        pending = sb("proposals", "list")["proposals"]
        need(len(pending) == 1 and pending[0]["state"] == "pending" and pending[0]["approvals"] == waits
             and pending[0]["commit_sha"] is None, f"proposals: {pending}")
        shown = sb("proposals", "show", request["request_id"])["manifest"]["changes"]
        need({c["path"]: c["after_text"] for c in shown} == notes, "the proposal does not hold the request")
        need(files() == before, "a file of the Vault changed without approval")
        index = sb("index")
        need(index["indexed_commit"] == commit and not index["upserted"], f"the index moved: {index}")
        need(sb("list", "Notes")["total"] == 0, "a note is listed under Notes")
        evidence = sb("evidence")
        need(evidence["index_ready"] and not evidence["index_stale"] and evidence["total"] == 0,
             f"evidence: {evidence}")
    print("distill: PASS (4 evidence records, both hashes; pending for manual_review; Vault and index unchanged)")


if __name__ == "__main__":
    main()
