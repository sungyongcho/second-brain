#!/usr/bin/env python3
"""Paired retrieval measurement: one Second Brain binary and one Vault, vectors off and on.

    retrieval_eval.py compare --binary BIN --config-off FILE --config-on FILE --gold FILE
                              [--as-of DAY] [--limit K] [--repeats N] [--warmup N] [--id ID]...
                              [--output FILE]
    retrieval_eval.py relate REPORT [--off SCORES] [--on SCORES] [--json]

`compare` serves each configuration with `BIN --config FILE mcp --profile read-only`, sends every
gold case's search to both servers warm, for one explicit UTC day, and reports where the required
sources rank, the response size and the time, per case and in total, as JSON. It refuses (exit 3)
instead of reporting when a search on the `on` side ran without vectors, when a search answered
for another day, when the index is stale or the Vault holds uncommitted edits, or when the files,
the Vault, the index or the vectors did not stay the same from the first check to the last. The
vector store is held open read-only meanwhile, so rows rewritten under the same counts are seen.
`relate` sets that report beside `answer_eval.py score --json` and takes only scores of the same
cases and day.

Python 3.11 or newer (`tomllib`), standard library only; no network. Formats and limits:
docs/answer-evaluation.md.
"""

import argparse
import datetime
import hashlib
import json
import math
import os
from pathlib import Path
import queue
import sqlite3
import stat
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import tomllib

sys.path.insert(0, str(Path(__file__).resolve().parent))

from answer_eval import (  # noqa: E402
    Invalid, case_day, case_key, load_gold, load_json, nonempty, norm_path, run_day, select, source_groups,
)

SIDES = ("off", "on")
SEARCH_KEYS = {
    "query": str, "area": str, "scope": str, "role": str, "tag": str, "include_finished": bool, "as_of": str,
}
PROTOCOL = "2025-06-18"
MAX_LIMIT = 12
# The report format. `relate` reads no other.
SCHEMA = 2
# Seconds between two rounds of asking the `on` server whether its encoder has loaded.
PAUSE = 1.0
# The vector store of a state directory.
VECTORS = "vectors.sqlite"


class Refused(Exception):
    """A run that would not measure what its report claims. No comparison is produced."""


def search_arguments(case, limit, day):
    """The `search_vault` arguments of a case: its `search` mapping over its question.

    Every search names its day. The case's own date comes first, then the day of the run; no date
    is read out of the wording of a question.
    """
    effective = case_day(case, day)
    search = case.get("search", {})
    for key, value in search.items():
        kind = SEARCH_KEYS.get(key)
        if kind is None:
            raise Invalid(f"case {case['id']}: 'search' takes {', '.join(SEARCH_KEYS)}, not {key!r}")
        if not isinstance(value, kind) or (kind is str and not value.strip()):
            raise Invalid(f"case {case['id']}: 'search' {key} must be a {'non-empty string' if kind is str else 'boolean'}")
    return {"query": case["question"], **search, "as_of": effective, "limit": limit}


def rank_sources(groups, paths, k):
    """Where the required sources stand in a ranked list of paths; ranks start at 1.

    Every group is one requirement and any of its alternatives meets it. `first_rank` is the best
    rank of any requirement (the reciprocal rank is its inverse, 0 when none was returned);
    `all_rank` is the rank by which every requirement has appeared.
    """
    position = {}
    for rank, path in enumerate(map(norm_path, paths), 1):
        position.setdefault(path, rank)
    ranks = [min((position[p] for p in group if p in position), default=None) for group in groups]
    found = [r for r in ranks if r is not None]
    first = min(found, default=None)
    every = max(found) if found and len(found) == len(ranks) else None
    return {
        "group_ranks": ranks,
        "first_rank": first,
        "all_rank": every,
        "hit_at_1": first == 1,
        "hit_at_k": first is not None and first <= k,
        "all_at_k": every is not None and every <= k,
        "reciprocal_rank": 1 / first if first else 0.0,
    }


def child_env():
    """The environment without the variable that names a default configuration."""
    return {k: v for k, v in os.environ.items() if k != "SECOND_BRAIN_CONFIG"}


def load_config(path):
    """(the top-level `embed`, every other setting, the SHA-256 of the file) of a configuration.

    The file is parsed as TOML, so a line inside a multi-line string or a table is not taken for
    the top-level key. No value of the file is ever printed.
    """
    try:
        raw = Path(path).read_bytes()
        settings = tomllib.loads(raw.decode("utf-8"))
    except (OSError, ValueError) as err:
        raise Invalid(f"{path}: {err}") from err
    embed = settings.pop("embed", None)
    return embed, settings, hashlib.sha256(raw).hexdigest()


def verify_configs(configs, loaded):
    """Refuse two files that are not one configuration with the explicit `embed` switched."""
    if configs["off"] == configs["on"]:
        raise Refused("--config-off and --config-on name the same file")
    for side, wanted in (("off", False), ("on", True)):
        embed = loaded[side][0]
        if embed is (not wanted):
            raise Refused(f"{side}: {configs[side]} sets `embed = {str(embed).lower()}`")
        if embed is not wanted:
            raise Refused(f"{side}: {configs[side]} must set the top-level `embed = {str(wanted).lower()}` itself")
    off, on = loaded["off"][1], loaded["on"][1]
    differing = sorted(key for key in off.keys() | on.keys() if key not in off or key not in on or off[key] != on[key])
    if differing:
        raise Refused(
            "use two copies of the same configuration with only the top-level `embed` setting changed; "
            f"these top-level settings differ: {', '.join(differing)}"
        )


def whole(value):
    return isinstance(value, int) and not isinstance(value, bool) and value >= 0


def status_of(binary, config, timeout):
    """What `status --json` says about the Vault, the index and the vectors behind a configuration."""
    command = [binary, "--config", config, "--json", "status"]
    try:
        done = subprocess.run(command, capture_output=True, timeout=timeout, env=child_env(), check=False)
    except (OSError, subprocess.TimeoutExpired) as err:
        raise Refused(f"{config}: `status` did not run: {err}") from err
    if done.returncode != 0:
        tail = done.stderr.decode("utf-8", "replace").strip()[-400:]
        raise Refused(f"{config}: `status` exited {done.returncode}: {tail}")
    try:
        report = json.loads(done.stdout)
        index, health = report["index"], report["health"]
        return {
            "release": report["versions"]["release"],
            "vectors_in_build": report["versions"]["vectors_in_build"],
            "vault": report["vault"]["path"],
            "state": report["vault"]["state_path"],
            "head": report["vault"]["head"],
            "index_ready": index["index_ready"],
            "index_epoch": index.get("index_epoch"),
            "index_generation": index["index_generation"],
            "index_stale": index["index_stale"],
            "index_refreshed": index["refreshed"],
            "indexed_commit": index["indexed_commit"],
            "health_available": health["available"],
            "uncommitted_documents": health.get("uncommitted_documents"),
            "vectors": {k: report["vectors"][k] for k in ("present", "model", "embedded_chunks", "total_chunks")},
        }
    except (ValueError, KeyError, TypeError) as err:
        raise Refused(f"{config}: `status --json` lacks an expected field ({err!r})") from err


def verify_side(side, state):
    """Refuse a side whose `status` does not show a settled Vault under a current index."""
    if state["health_available"] is not True:
        raise Refused(f"{side}: `status` could not check the Vault's health")
    if not whole(state["uncommitted_documents"]):
        raise Refused(f"{side}: `status --json` does not count health.uncommitted_documents; use a current binary")
    if state["uncommitted_documents"]:
        raise Refused(
            f"{side}: {state['uncommitted_documents']} document(s) of the Vault hold uncommitted edits; "
            "commit or discard them first"
        )
    if state["index_refreshed"] is not False:
        raise Refused(f"{side}: `status` refreshed the search index itself; run `index` and start again")
    current = state["index_ready"] is True and state["index_stale"] is False
    if not nonempty(state["head"]) or not current or state["indexed_commit"] != state["head"]:
        raise Refused(f"{side}: the search index is stale or missing; run `index` with that configuration first")
    if not nonempty(state["index_epoch"]) or not whole(state["index_generation"]):
        raise Refused(f"{side}: `status --json` names no index.index_epoch and generation; use a current binary")


def verify_pair(off, on):
    """Refuse two configurations that do not serve one settled Vault from one current, embedded index."""
    if off["vault"] != on["vault"]:
        raise Refused(f"the configurations name different Vaults: {off['vault']} and {on['vault']}")
    if off["head"] != on["head"]:
        raise Refused("the Vault's HEAD moved between the two status reads")
    for side, state in (("off", off), ("on", on)):
        verify_side(side, state)
    same = ("state", "index_epoch", "index_generation")
    if any(off[key] != on[key] for key in same):
        raise Refused("the two sides must share the same state directory, index epoch and index generation")
    vectors = on["vectors"]
    if on["vectors_in_build"] is not True:
        raise Refused("on: this binary was built without the `embed` feature")
    counted = whole(vectors["embedded_chunks"]) and whole(vectors["total_chunks"])
    if vectors["present"] is not True or not nonempty(vectors["model"]) or not counted or not vectors["total_chunks"]:
        raise Refused("on: the state directory holds no vectors of an active model; run `embed-pending` with that configuration first")
    if vectors["embedded_chunks"] != vectors["total_chunks"]:
        raise Refused(
            f"on: stale vectors, {vectors['embedded_chunks']} of {vectors['total_chunks']} chunks are embedded; "
            "run `embed-pending` with that configuration first"
        )
    # One state directory holds one vector store, whichever configuration reads it.
    differing = sorted(key for key in on if off[key] != on[key])
    if differing:
        raise Refused(f"the two status reads disagree on {', '.join(differing)}")


class VectorPin:
    """The vector store of the state directory, held open read-only while it is measured.

    `status` counts vectors, and rows rewritten for the same model leave every count as it was.
    SQLite moves `PRAGMA data_version` of a connection when any other connection commits to the
    database, whatever the rows hold afterwards, and the device and inode of the path tell a
    file that was removed or put in its place. Each reading ends its own read transaction, so
    no writer and no checkpoint waits for this connection, and it writes nothing.
    """

    def __init__(self, state, timeout):
        self.path = os.path.join(os.path.abspath(state), VECTORS)
        self.conn = None
        try:
            self.file = self._file()
            uri = f"{Path(self.path).as_uri()}?mode=ro"
            try:
                self.conn = sqlite3.connect(uri, uri=True, timeout=timeout, isolation_level=None)
            except sqlite3.Error as err:
                raise Refused(f"the vector store ({VECTORS} of the state directory) did not open: {err}") from err
            self.version = self._version()
            # The connection holds the file it opened, so its inode is not given to another.
            if self._file() != self.file:
                raise Refused(f"the vector store ({VECTORS} of the state directory) was replaced before the first search")
        except Refused:
            self.close()
            raise

    def _file(self):
        """(device, inode) of the file the path names now."""
        try:
            found = os.stat(self.path)
        except OSError as err:
            raise Refused(f"the vector store ({VECTORS} of the state directory) is not there: {err.strerror}") from err
        if not stat.S_ISREG(found.st_mode):
            raise Refused(f"the vector store ({VECTORS} of the state directory) is not a file")
        return found.st_dev, found.st_ino

    def _version(self):
        try:
            cursor = self.conn.execute("PRAGMA data_version")
            try:
                rows = cursor.fetchall()
            finally:
                cursor.close()
        except sqlite3.Error as err:
            raise Refused(f"the vector store ({VECTORS} of the state directory) could not be read: {err}") from err
        if len(rows) != 1 or not whole(rows[0][0]):
            raise Refused(f"the vector store ({VECTORS} of the state directory) reports no data version")
        return rows[0][0]

    def verify(self):
        """Refuse unless the path still names the file that was opened and nothing was committed to it."""
        try:
            same = self._file() == self.file
        except Refused as err:
            raise Refused(f"the vector store changed during the run: {err}") from err
        if not same:
            raise Refused(f"the vector store changed during the run: {VECTORS} of the state directory was replaced by another file")
        if self._version() != self.version:
            raise Refused(
                f"the vector store changed during the run: another connection committed to {VECTORS} of the state "
                "directory (the counts of `status` may be the same)"
            )

    def close(self):
        if self.conn is not None:
            self.conn.close()
            self.conn = None


class Server:
    """One `mcp --profile read-only` process, spoken to over stdio, one JSON-RPC message per line."""

    def __init__(self, side, binary, config, timeout):
        self.side, self.timeout, self.sent = side, timeout, 0
        self.stderr = tempfile.TemporaryFile()
        command = [binary, "--config", config, "mcp", "--profile", "read-only"]
        try:
            self.proc = subprocess.Popen(
                command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.stderr, env=child_env()
            )
        except OSError as err:
            self.stderr.close()
            raise Refused(f"{side}: the server did not start: {err}") from err
        self.lines = queue.Queue()
        self.pump = threading.Thread(target=self._pump, daemon=True)
        self.pump.start()

    def _pump(self):
        for line in self.proc.stdout:
            self.lines.put(line)
        self.lines.put(None)

    def _failure(self, what):
        self.stderr.seek(0)
        tail = self.stderr.read().decode("utf-8", "replace").strip()[-400:]
        return Refused(f"{self.side}: {what}" + (f": {tail}" if tail else ""))

    def _send(self, message):
        try:
            self.proc.stdin.write(json.dumps(message).encode("utf-8") + b"\n")
            self.proc.stdin.flush()
        except OSError as err:
            raise self._failure("the server closed its input") from err

    def request(self, method, params):
        """(result, bytes of the response line, milliseconds from sending to the full response)."""
        self.sent += 1
        began = time.perf_counter()
        self._send({"jsonrpc": "2.0", "id": self.sent, "method": method, "params": params})
        try:
            line = self.lines.get(timeout=self.timeout)
        except queue.Empty:
            raise self._failure(f"no answer to {method} within {self.timeout:g} s") from None
        elapsed = (time.perf_counter() - began) * 1000
        if line is None:
            raise self._failure("the server exited")
        try:
            message = json.loads(line)
        except ValueError as err:
            raise self._failure("the server sent a line that is not JSON") from err
        if not isinstance(message, dict) or message.get("id") != self.sent or not isinstance(message.get("result"), dict):
            raise self._failure(f"{method} was not answered with a result: {line[:300].decode('utf-8', 'replace')}")
        return message["result"], len(line), elapsed

    def open(self):
        """The handshake, and proof that the profile serves search and nothing that writes."""
        client = {"name": "retrieval-eval", "version": "1"}
        self.request("initialize", {"protocolVersion": PROTOCOL, "capabilities": {}, "clientInfo": client})
        self._send({"jsonrpc": "2.0", "method": "notifications/initialized"})
        listed = self.request("tools/list", {})[0].get("tools")
        names = {t.get("name") for t in listed} if isinstance(listed, list) else set()
        if "search_vault" not in names:
            raise Refused(f"{self.side}: the server does not offer search_vault")
        writers = sorted(names & {"write", "propose", "withdraw"})
        if writers:
            raise Refused(f"{self.side}: the server is not read-only, it offers {', '.join(writers)}")

    def search(self, arguments):
        """(the search response, bytes of the tool's text payload, milliseconds)."""
        result, _, elapsed = self.request("tools/call", {"name": "search_vault", "arguments": arguments})
        try:
            text = result["content"][0]["text"]
            payload = json.loads(text)
        except (KeyError, IndexError, TypeError, ValueError) as err:
            raise self._failure("search_vault answered without a JSON text payload") from err
        if result.get("isError") or not isinstance(payload, dict) or payload.get("status") != "ok":
            raise Refused(f"{self.side}: search_vault refused {json.dumps(arguments)}: {text[:300]}")
        hits = payload.get("results")
        if not isinstance(hits, list) or not all(isinstance(h, dict) and isinstance(h.get("path"), str) for h in hits):
            raise Refused(f"{self.side}: search_vault answered without a list of results")
        return payload, len(text.encode("utf-8")), elapsed

    def close(self):
        try:
            self.proc.stdin.close()
            self.proc.wait(timeout=5)
        except (OSError, subprocess.TimeoutExpired):
            self.proc.kill()
            self.proc.wait()
        self.pump.join(timeout=5)
        self.proc.stdout.close()
        self.stderr.close()


def gate(side, case_id, arguments, payload, loaded=True):
    """Refuse a search that is not what its side and its day stand for.

    `loaded` is false only while the `on` server may still be loading its encoder: such a search
    may rank without vectors, and must still be current and answer for the day it was asked.
    """
    used = payload.get("vectors_used")
    if not isinstance(used, bool) or not isinstance(payload.get("index_stale"), bool):
        raise Refused(f"{side}: case {case_id}: the response does not report vectors_used and index_stale")
    day = payload.get("as_of")
    if not isinstance(day, str):
        raise Refused(f"{side}: case {case_id}: the response does not name its as_of day; use a current binary")
    if day != arguments["as_of"]:
        raise Refused(f"{side}: case {case_id}: asked as of {arguments['as_of']}, answered as of {day[:32]!r}")
    if payload["index_stale"]:
        raise Refused(f"{side}: case {case_id}: the search ran on a stale index")
    if side == "on" and loaded and not used:
        raise Refused(f"on: case {case_id}: the search ran without vectors (skipped or fell back), so it is not an `on` result")
    if side == "off" and used:
        raise Refused(f"off: case {case_id}: the search used vectors, so it is not an `off` result")


def checked(server, case, calls, loaded=True):
    """One search of a case, refused unless it passes the gate."""
    sample = server.search(calls[case["id"]])
    gate(server.side, case["id"], calls[case["id"]], sample[0], loaded)
    return sample


def wait_for_vectors(server, cases, calls, timeout):
    """Search until the `on` server ranks with vectors: its encoder loads on the first query."""
    deadline = time.monotonic() + timeout
    while True:
        for case in cases:
            if checked(server, case, calls, loaded=False)[0]["vectors_used"]:
                return
        if time.monotonic() >= deadline:
            raise Refused(
                f"on: no search used vectors within {timeout:g} s of warm-up (skipped or fell back to BM25 and the "
                "graph); check `embed = true`, the model in the state directory and `embed-pending`"
            )
        time.sleep(PAUSE)


def measure(servers, cases, calls, repeats, warmup, warmup_timeout):
    """{side: {case id: [(response, payload bytes, ms), ...]}} over `repeats` passes.

    Every search is gated, the unmeasured ones too, and all of them carry the same arguments.
    """
    wait_for_vectors(servers["on"], cases, calls, warmup_timeout)
    for _ in range(warmup):
        for case in cases:
            for side in SIDES:
                checked(servers[side], case, calls)
    samples = {side: {c["id"]: [] for c in cases} for side in SIDES}
    for turn in range(repeats):
        # Alternate which side goes first, so neither always pays for a cold page.
        for case in cases:
            for side in SIDES if turn % 2 == 0 else SIDES[::-1]:
                samples[side][case["id"]].append(checked(servers[side], case, calls))
    return samples


def side_record(groups, limit, samples):
    ranked = [[hit["path"] for hit in payload["results"]] for payload, _, _ in samples]
    times = [ms for _, _, ms in samples]
    record = {"paths": ranked[0], "results": len(ranked[0])}
    if groups:
        record.update(rank_sources(groups, ranked[0], limit))
    record.update({
        "unsearched": samples[0][0].get("unsearched", {}),
        "vectors_used": samples[0][0]["vectors_used"],
        "response_bytes": samples[0][1],
        "stable": all(paths == ranked[0] for paths in ranked),
        "ms": {
            "median": round(statistics.median(times), 3),
            "min": round(min(times), 3),
            "max": round(max(times), 3),
            "samples": [round(ms, 3) for ms in times],
        },
    })
    return record


def case_records(cases, calls, samples, limit):
    records = []
    revisions = {}
    for case in cases:
        cid, groups = case["id"], source_groups(case)
        for side in SIDES:
            for payload, _, _ in samples[side][cid]:
                for hit in payload["results"]:
                    path, rev = hit["path"], hit.get("revision")
                    if not isinstance(rev, str) or not rev:
                        raise Refused(f"case {cid}: missing revision for {path}")
                    if revisions.setdefault(path, rev) != rev:
                        raise Refused(f"case {cid}: searches read different revisions of {path}")
        record = {
            "id": cid,
            "category": case.get("category", "uncategorized"),
            "case_sha256": case_key(case),
            "as_of": calls[cid]["as_of"],
            "arguments": calls[cid],
            "gold": bool(groups),
            "sources": groups,
            "off": side_record(groups, limit, samples["off"][cid]),
            "on": side_record(groups, limit, samples["on"][cid]),
            "change": None,
        }
        if groups:
            before, after = (record[side]["first_rank"] or float("inf") for side in SIDES)
            record["change"] = "improved" if after < before else "worse" if after > before else "same"
        records.append(record)
    return records


def percentile(values, share):
    ordered = sorted(values)
    return ordered[max(0, -(-len(ordered) * share // 100) - 1)]


def side_totals(records, side):
    gold = [r[side] for r in records if r["gold"]]
    times = [ms for r in records for ms in r[side]["ms"]["samples"]]
    sizes = [r[side]["response_bytes"] for r in records]

    def share(key):
        count = sum(g[key] for g in gold)
        return {"count": count, "of": len(gold), "rate": round(count / len(gold), 4) if gold else None}

    return {
        "hit_at_1": share("hit_at_1"),
        "hit_at_k": share("hit_at_k"),
        "all_at_k": share("all_at_k"),
        "mrr": round(statistics.mean(g["reciprocal_rank"] for g in gold), 4) if gold else None,
        "response_bytes": {"total": sum(sizes), "mean": round(statistics.mean(sizes), 1)},
        "ms": {
            "median": round(statistics.median(times), 3),
            "p95": round(percentile(times, 95), 3),
            "mean": round(statistics.mean(times), 3),
        },
        "unstable": [r["id"] for r in records if not r[side]["stable"]],
    }


def aggregate(records):
    """Totals per side and their paired differences (`on` minus `off`). Ranks count gold cases only."""
    gold = [r for r in records if r["gold"]]
    totals = {
        "cases": len(records),
        "with_gold": len(gold),
        "without_gold": [r["id"] for r in records if not r["gold"]],
        "off": side_totals(records, "off"),
        "on": side_totals(records, "on"),
    }
    off, on = totals["off"], totals["on"]
    totals["paired"] = {
        "improved": [r["id"] for r in gold if r["change"] == "improved"],
        "worse": [r["id"] for r in gold if r["change"] == "worse"],
        "same": sum(r["change"] == "same" for r in gold),
        "all_at_k_gained": [r["id"] for r in gold if r["on"]["all_at_k"] and not r["off"]["all_at_k"]],
        "all_at_k_lost": [r["id"] for r in gold if r["off"]["all_at_k"] and not r["on"]["all_at_k"]],
        "mrr_delta": round(on["mrr"] - off["mrr"], 4) if gold else None,
        "response_bytes_mean_delta": round(on["response_bytes"]["mean"] - off["response_bytes"]["mean"], 1),
        "ms_median_delta": round(on["ms"]["median"] - off["ms"]["median"], 3),
    }
    return totals


def sha256(path):
    digest = hashlib.sha256()
    try:
        with open(path, "rb") as file:
            for block in iter(lambda: file.read(1 << 20), b""):
                digest.update(block)
    except OSError as err:
        raise Invalid(f"{path}: {err}") from err
    return digest.hexdigest()


def compare(args):
    """The report of one paired run. Raises Invalid for bad input and Refused for a run not worth reporting."""
    if not 1 <= args.limit <= MAX_LIMIT or args.repeats < 1 or args.warmup < 0:
        raise Invalid(f"--limit must be 1 to {MAX_LIMIT}, --repeats at least 1 and --warmup at least 0")
    if not all(math.isfinite(t) and t > 0 for t in (args.timeout, args.warmup_timeout)):
        raise Invalid("--timeout and --warmup-timeout must be positive finite numbers")
    began = datetime.datetime.now(datetime.UTC)
    # One UTC day for the whole run, fixed before the first search, so midnight cannot split it.
    day = run_day(args.as_of) or began.date().isoformat()
    gold = select(load_gold(args.gold), args.ids)
    cases = gold["cases"]
    calls = {c["id"]: search_arguments(c, args.limit, day) for c in cases}
    binary = str(Path(args.binary).resolve())
    configs = {"off": str(Path(args.config_off).resolve()), "on": str(Path(args.config_on).resolve())}

    def files():
        """What the run executes and reads, by content."""
        return sha256(binary), {side: load_config(path) for side, path in configs.items()}

    program, loaded = files()
    report = {
        "schema": SCHEMA,
        "status": "ok",
        "measured_at": began.isoformat(timespec="seconds"),
        "arguments": {
            "binary": binary,
            "binary_sha256": program,
            "config_off": configs["off"],
            "config_off_sha256": loaded["off"][2],
            "config_on": configs["on"],
            "config_on_sha256": loaded["on"][2],
            "gold": str(args.gold),
            "ids": args.ids,
            "as_of": day,
            "limit": args.limit,
            "repeats": args.repeats,
            "warmup": args.warmup,
        },
    }
    try:
        verify_configs(configs, loaded)
        before = {side: status_of(binary, configs[side], args.timeout) for side in SIDES}
        verify_pair(before["off"], before["on"])
        # Both sides share the state directory. The store is pinned from before the servers start
        # until after the last `status`, so every search and that `status` read one vector store.
        pin = VectorPin(before["on"]["state"], args.timeout)
        try:
            servers = {}
            try:
                for side in SIDES:
                    servers[side] = Server(side, binary, configs[side], args.timeout)
                    servers[side].open()
                samples = measure(servers, cases, calls, args.repeats, args.warmup, args.warmup_timeout)
            finally:
                for server in servers.values():
                    server.close()
            try:
                kept = files() == (program, loaded)
            except Invalid:
                kept = False
            if not kept:
                raise Refused("the binary or a configuration file changed during the run")
            after = {side: status_of(binary, configs[side], args.timeout) for side in SIDES}
            moved = sorted(f"{side} {key}" for side in SIDES for key in before[side] if after[side][key] != before[side][key])
            if moved:
                raise Refused(f"the Vault, an index or the vectors changed during the run: {', '.join(moved)}")
            pin.verify()
        finally:
            pin.close()
        records = case_records(cases, calls, samples, args.limit)
        report.update({"preflight": before, "cases": records, "aggregate": aggregate(records)})
    except Refused as err:
        report["status"] = "refused"
        report["reason"] = str(err)
    return report


def summary_line(side, totals, limit):
    def share(key):
        return f"{totals[key]['count']}/{totals[key]['of']}"

    return (
        f"  {side:<3}  hit@1 {share('hit_at_1')}  hit@{limit} {share('hit_at_k')}  all@{limit} {share('all_at_k')}"
        f"  MRR {totals['mrr']}  mean {totals['response_bytes']['mean']:.0f} bytes"
        f"  median {totals['ms']['median']:.1f} ms  p95 {totals['ms']['p95']:.1f} ms"
    )


def cmd_compare(args):
    report = compare(args)
    text = json.dumps(report, indent=2)
    if args.output:
        Path(args.output).write_text(text + "\n", encoding="utf-8")
    else:
        print(text)
    if report["status"] != "ok":
        print(f"refused: {report['reason']}", file=sys.stderr)
        return 3
    totals, limit = report["aggregate"], args.limit
    lines = [f"{totals['with_gold']} cases with gold sources, {len(totals['without_gold'])} without (not ranked)"]
    lines += [summary_line(side, totals[side], limit) for side in SIDES]
    paired = totals["paired"]
    lines.append(f"  on against off: {len(paired['improved'])} improved, {len(paired['worse'])} worse, {paired['same']} same")
    print("\n".join(lines), file=sys.stdout if args.output else sys.stderr)
    return 0


def relate(report, scores, side):
    """Each case's first-search retrieval on one side beside the answers scored for that side.

    Raises Invalid when a scored case shares only its id with the measured one: the two must be the
    same gold case, asked for the same day.
    """
    measured = {case["id"]: case for case in report["cases"]}
    passes, unmeasured = {}, []
    for trial in scores:
        seen = set()
        for scored in trial["cases"]:
            cid = scored.get("id") if isinstance(scored, dict) else None
            if not nonempty(cid) or cid in seen or not isinstance(scored.get("passed"), bool):
                raise Invalid(f"a scored case has no id, no 'passed' or stands twice in one trial: {cid!r}")
            seen.add(cid)
            case = measured.get(cid)
            if case is None:
                if cid not in unmeasured:
                    unmeasured.append(cid)
                continue
            if scored.get("case_sha256") != case["case_sha256"]:
                raise Invalid(f"case {cid}: the scores and the retrieval report were not made from the same gold case")
            if scored.get("as_of") != case["as_of"]:
                raise Invalid(
                    f"case {cid}: the answers were scored for {scored.get('as_of') or 'no stated day'} and the "
                    f"retrieval was measured for {case['as_of']}; pass the day of the answers to `score --as-of`"
                )
            passes.setdefault(cid, []).append(scored["passed"])
    buckets = {f"{a}_{b}": [] for a in ("retrieved", "missed", "no_gold") for b in ("passed", "failed")}
    unscored = []
    for case in report["cases"]:
        trials = passes.get(case["id"])
        if not trials:
            unscored.append(case["id"])
            continue
        found = "no_gold" if not case["gold"] else "retrieved" if case[side]["all_at_k"] else "missed"
        buckets[f"{found}_{'passed' if all(trials) else 'failed'}"].append(
            {"id": case["id"], "first_rank": case[side].get("first_rank"), "passed": sum(trials), "trials": len(trials)}
        )
    return {
        "side": side,
        "trials": len(scores),
        "limit": report["arguments"]["limit"],
        "buckets": buckets,
        "unscored": unscored,
        "unmeasured": unmeasured,
    }


def cmd_relate(args):
    report = load_json(args.report)
    if not isinstance(report, dict) or report.get("status") != "ok" or not isinstance(report.get("cases"), list):
        raise Invalid(f"{args.report}: expected a `compare` report with status ok")
    if report.get("schema") != SCHEMA:
        raise Invalid(f"{args.report}: expected a `compare` report of schema {SCHEMA}; measure again with this version")
    if not (args.off or args.on):
        raise Invalid("name the scores of at least one side with --off or --on")
    out = []
    for side in SIDES:
        path = getattr(args, side)
        if not path:
            continue
        scores = load_json(path)
        if not isinstance(scores, list) or not all(isinstance(s, dict) and isinstance(s.get("cases"), list) for s in scores):
            raise Invalid(f"{path}: expected the output of `answer_eval.py score --json`")
        try:
            out.append({"scores": str(path), **relate(report, scores, side)})
        except (KeyError, TypeError) as err:
            raise Invalid(f"{args.report}: the report lacks an expected field ({err!r})") from err
    if args.json:
        print(json.dumps(out, indent=2))
        return 0
    labels = {
        "retrieved_passed": "sources retrieved, answer passed",
        "retrieved_failed": "sources retrieved, answer failed",
        "missed_passed": "sources missed, answer passed",
        "missed_failed": "sources missed, answer failed",
        "no_gold_passed": "no gold source, answer passed",
        "no_gold_failed": "no gold source, answer failed",
    }
    for entry in out:
        print(f"{entry['side']}: {entry['scores']}, {entry['trials']} trial(s), first search at limit {entry['limit']}")
        for key, label in labels.items():
            rows = entry["buckets"][key]
            print(f"  {len(rows):>3}  {label}")
            if key.endswith("failed") or key == "missed_passed":
                for row in rows:
                    rank = f"rank {row['first_rank']}" if row["first_rank"] else "not ranked"
                    print(f"         {row['id']}  ({rank}, passed {row['passed']}/{row['trials']})")
        if entry["unscored"]:
            print(f"  not in the scores: {', '.join(entry['unscored'])}")
        if entry["unmeasured"]:
            print(f"  scored but not in the report: {', '.join(entry['unmeasured'])}")
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = parser.add_subparsers(dest="command", required=True)
    cmd = sub.add_parser("compare", help="measure every gold case's search with vectors off and on")
    cmd.set_defaults(func=cmd_compare)
    cmd.add_argument("--binary", required=True, help="the one second-brain binary both sides run")
    cmd.add_argument("--config-off", required=True, help="configuration with `embed = false`")
    cmd.add_argument("--config-on", required=True, help="configuration with `embed = true`, same Vault")
    cmd.add_argument("--gold", required=True, help="gold set in the format of answer_eval.py")
    cmd.add_argument("--id", action="append", dest="ids", metavar="ID", help="only this case; repeat for several")
    cmd.add_argument("--as-of", metavar="DAY", help="the UTC day (YYYY-MM-DD) every search is asked for (default: today, fixed at the start)")
    cmd.add_argument("--limit", type=int, default=5, help=f"results per search, the k of hit@k (default 5, at most {MAX_LIMIT})")
    cmd.add_argument("--repeats", type=int, default=3, help="measured searches per case and side (default 3)")
    cmd.add_argument("--warmup", type=int, default=1, help="unmeasured passes over all cases before measuring (default 1)")
    cmd.add_argument("--warmup-timeout", type=float, default=90, help="seconds to wait for the `on` side to use vectors (default 90)")
    cmd.add_argument("--timeout", type=float, default=60, help="seconds to wait for one answer (default 60)")
    cmd.add_argument("--output", help="write the JSON report here instead of printing it")
    cmd = sub.add_parser("relate", help="set a compare report beside the output of `answer_eval.py score --json`")
    cmd.set_defaults(func=cmd_relate)
    cmd.add_argument("report", help="report of `compare`")
    cmd.add_argument("--off", help="scores of the answers given with the `off` configuration")
    cmd.add_argument("--on", help="scores of the answers given with the `on` configuration")
    cmd.add_argument("--json", action="store_true", help="print the buckets as JSON")
    args = parser.parse_args(argv)
    try:
        return args.func(args)
    except Invalid as err:
        print(f"error: {err}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
