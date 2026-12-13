"""Checks of scripts/retrieval_eval.py against a synthetic gold set and a stand-in server.

The stand-in is a short script that speaks the stdio protocol of `second-brain mcp` and answers
`status --json` from a synthetic configuration file, so no binary, Vault or model is needed. Its
state directory is a temporary one that holds a small synthetic `vectors.sqlite`.
Python 3.11 or newer. Run from the repository root:

    python3 -B -m unittest discover -s tests/answers -p 'test_*eval.py'
"""

import contextlib
import datetime
import io
import json
import os
from pathlib import Path
import sqlite3
import sys
import tempfile
import unittest

if sys.version_info < (3, 11):
    raise unittest.SkipTest("retrieval_eval.py needs Python 3.11 or newer (tomllib)")

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))

import answer_eval  # noqa: E402
import retrieval_eval  # noqa: E402

# The day of every run that does not name another, and the date one case carries itself.
DAY, DATED = "2026-03-01", "2026-02-01"

GOLD = {"cases": [
    {"id": "single", "category": "lookup", "question": "Which port does the gateway use?", "status": "answered",
     "sources": ["Notes/gateway.md"]},
    {"id": "alternatives", "category": "lookup", "question": "Which Git version is installed?", "status": "answered",
     "as_of": DATED, "sources": [["Devices/box.md", "[[Devices/box-history#2026|history]]"]]},
    {"id": "two-required", "category": "conflict", "question": "Do the two limits agree?", "status": "conflict",
     "sources": ["Projects/a/limits.md", "Projects/a/quickstart.md"]},
    {"id": "system", "category": "system", "question": "Who may change a rule?", "status": "answered",
     "sources": ["System/RULES.md"], "search": {"query": "rule change approval", "area": "System"}},
    {"id": "no-gold", "category": "insufficient", "question": "What is the daily quota?", "status": "insufficient"},
]}

# Ranked paths per "query|area", as each side's server returns them.
OFF = {
    "Which port does the gateway use?|": ["Notes/other.md", "Notes/gateway.md"],
    "Which Git version is installed?|": ["Devices/box-history.md"],
    "Do the two limits agree?|": ["Projects/a/limits.md", "Notes/other.md"],
    "rule change approval|System": [],
    "What is the daily quota?|": ["Notes/other.md"],
}
ON = {
    "Which port does the gateway use?|": ["Notes/gateway.md", "Notes/other.md"],
    "Which Git version is installed?|": ["Notes/other.md", "Devices/box.md"],
    "Do the two limits agree?|": ["Projects/a/quickstart.md", "Projects/a/limits.md"],
    "rule change approval|System": ["System/RULES.md"],
    "What is the daily quota?|": [],
}

# Rows of the synthetic vector store, as many as the stand-in's `status` counts.
ROWS = 10


def make_store(path, fill=1):
    """A small vector store in WAL mode, as the binary keeps its own; closed, it leaves one file."""
    store = sqlite3.connect(path)
    store.execute("PRAGMA journal_mode = WAL")
    store.execute("CREATE TABLE vectors(chunk INTEGER PRIMARY KEY, vector BLOB)")
    store.executemany("INSERT INTO vectors VALUES (?, ?)", [(n, bytes([fill]) * 8) for n in range(ROWS)])
    store.commit()
    store.close()


def read_store(path):
    """The rows of a store, through a read-only connection of their own."""
    store = sqlite3.connect(f"{Path(path).as_uri()}?mode=ro", uri=True)
    try:
        return store.execute("SELECT chunk, vector FROM vectors ORDER BY chunk").fetchall()
    finally:
        store.close()


SERVER = r'''#!{python}
import json, os, sqlite3, sys
args = sys.argv[1:]
config = open(args[args.index("--config") + 1]).read()
spec = json.loads(config.split("# fake: ", 1)[1].splitlines()[0])
store = os.path.join(spec["state"], "vectors.sqlite")
def change_store():
    """What another process may do to the vector store while `status` keeps counting the same."""
    if spec["store_change"] in ("rewrite", "undone"):
        other = sqlite3.connect(store)
        other.execute("UPDATE vectors SET vector = randomblob(8)")
        other.commit()
        if spec["store_change"] == "undone":
            other.execute("UPDATE vectors SET vector = x'0101010101010101'")
            other.commit()
        other.close()
    elif spec["store_change"] == "replace":
        os.replace(store + ".next", store)
    else:
        os.unlink(store)
if "status" in args:
    ran = os.path.exists(spec["log"])
    if ran and spec["store_change_at"] == "status":
        change_store()
    def now(key):
        return spec.get(key + "_after", spec[key]) if ran else spec[key]
    index = {"index_ready": True, "index_stale": spec["status_stale"], "indexed_commit": now("head"),
             "index_generation": now("generation"), "index_epoch": now("epoch"), "refreshed": spec["refreshed"]}
    health = {"available": spec["health"], "uncommitted_documents": now("uncommitted")}
    print(json.dumps({
        "status": "ok",
        "versions": {"release": "0", "vectors_in_build": spec["vectors_in_build"]},
        "vault": {"path": spec["vault"], "state_path": spec["state"], "head": now("head")},
        "index": {k: v for k, v in index.items() if v is not None},
        "health": {k: v for k, v in health.items() if v is not None},
        "vectors": {"present": spec["store"], "model": "synthetic" if spec["store"] else None,
                    "embedded_chunks": spec["embedded"], "total_chunks": 10 if spec["store"] else 0},
    }))
    sys.exit(0)
assert args[-3:] == ["mcp", "--profile", "read-only"], args
assert "SECOND_BRAIN_CONFIG" not in os.environ
searches = 0
for line in sys.stdin:
    message = json.loads(line)
    if "id" not in message:
        continue
    if message["method"] == "initialize":
        result = {"protocolVersion": message["params"]["protocolVersion"], "capabilities": {}}
    elif message["method"] == "tools/list":
        result = {"tools": [{"name": name} for name in ["search_vault", "pull_note"] + spec["extra_tools"]]}
    else:
        searches += 1
        asked = message["params"]["arguments"]
        with open(spec["log"], "a") as log:
            log.write(json.dumps(asked, sort_keys=True) + "\n")
        if spec["append_to"]:
            with open(spec["append_to"], "a") as changed:
                changed.write("\n# later\n")
        if searches == spec["store_change_at"]:
            change_store()
        elif os.path.exists(store):
            # A server reads the store on every search, and a reader changes nothing.
            reader = sqlite3.connect("file:" + store + "?mode=ro", uri=True)
            assert reader.execute("SELECT count(*) FROM vectors").fetchone()[0] > 0
            reader.close()
        if asked["query"] in spec["errors"]:
            body, failed = {"status": "refused", "code": "invalid_request"}, True
        else:
            paths = spec["results"][asked["query"] + "|" + asked.get("area", "")][:asked["limit"]]
            body, failed = {
                "results": [{"path": path, "revision": spec["revision"]} for path in paths],
                "unsearched": {"System": 2} if "area" not in asked else {},
                "vectors_used": spec["vectors"] and spec["cold"] < searches < spec["fallback_at"],
                "index_stale": searches >= spec["stale_at"],
                "as_of": spec.get("answer_day", asked["as_of"]),
                "status": "ok",
            }, False
            if body["as_of"] is None:
                del body["as_of"]
        result = {"content": [{"type": "text", "text": json.dumps(body)}], "isError": failed}
    print(json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result}), flush=True)
'''


@unittest.skipIf(os.name == "nt", "the stand-in server is started through its shebang line")
class RetrievalEval(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = Path(self.tmp.name)
        self.binary = self.dir / "second-brain"
        self.binary.write_text(SERVER.replace("{python}", sys.executable), encoding="utf-8")
        self.binary.chmod(0o755)
        self.gold = self.dir / "gold.json"
        self.gold.write_text(json.dumps(GOLD), encoding="utf-8")
        self.state = self.dir / "state"
        self.state.mkdir()
        self.store = self.state / retrieval_eval.VECTORS
        make_store(self.store)
        pause = retrieval_eval.PAUSE
        retrieval_eval.PAUSE = 0.01
        self.addCleanup(setattr, retrieval_eval, "PAUSE", pause)

    def config(self, side, embed=None, toml=None, **changes):
        """A synthetic configuration: the TOML the tool reads, and the stand-in's behaviour in a comment.

        Every call starts a new experiment with a log of its own, so the searches of an earlier
        run never count as this one's.
        """
        self.runs = getattr(self, "runs", 0) + 1
        self.logs = {**getattr(self, "logs", {}), side: self.dir / f"{side}-{self.runs}.log"}
        spec = {
            "vault": "/synthetic/vault", "state": str(self.state), "head": "c1", "revision": "r1",
            "status_stale": False, "refreshed": False, "health": True, "uncommitted": 0, "epoch": "e1", "generation": 1,
            "vectors_in_build": True, "store": True, "embedded": 10, "vectors": side == "on", "extra_tools": [],
            "errors": [], "cold": 0, "fallback_at": 10**6, "stale_at": 10**6, "append_to": None,
            "store_change": None, "store_change_at": None,
            "results": ON if side == "on" else OFF, "log": str(self.logs[side]),
        }
        spec.update(changes)
        embed = (side == "on") if embed is None else embed
        if toml is None:
            toml = f'vault_path = "/synthetic/vault"\nembed = {str(embed).lower()}  # the vector lane\n\n[vault]\n'
        path = self.dir / f"{side}.toml"
        path.write_text(f"{toml}# fake: {json.dumps(spec)}\n", encoding="utf-8")
        return path

    def compare(self, off=None, on=None, *extra, gold=None, day=DAY):
        output = self.dir / "report.json"
        output.unlink(missing_ok=True)
        argv = [
            "compare", "--binary", self.binary, "--config-off", off or self.config("off"),
            "--config-on", on or self.config("on"), "--gold", gold or self.gold, "--limit", 3, "--repeats", 2,
            "--warmup-timeout", 0.3, "--timeout", 20, "--output", output, *(["--as-of", day] if day else []), *extra,
        ]
        printed = io.StringIO()
        with contextlib.redirect_stdout(printed), contextlib.redirect_stderr(printed):
            code = retrieval_eval.main([str(a) for a in argv])
        report = json.loads(output.read_text(encoding="utf-8")) if output.exists() else None
        return code, report, printed.getvalue()

    def refused(self, *args, **kwargs):
        code, report, printed = self.compare(*args, **kwargs)
        self.assertEqual(code, 3, printed)
        self.assertEqual(report["status"], "refused")
        self.assertNotIn("cases", report)
        self.assertNotIn("aggregate", report)
        self.assertIn(report["reason"], printed)
        return report["reason"]

    def searches(self, side):
        return [json.loads(line) for line in self.logs[side].read_text().splitlines()]

    def scores(self, name, trials, *extra, gold=None):
        """`answer_eval.py score --json` over one synthetic responses file per trial: {case id: passed}."""
        cases = {c["id"]: c for c in json.loads(Path(gold or self.gold).read_text())["cases"]}
        files = []
        for number, trial in enumerate(trials):
            rows = [{
                "id": cid, "answer": "synthetic", "sources": [g if isinstance(g, str) else g[0] for g in cases[cid].get("sources", [])],
                "status": cases[cid]["status"] if passed else "conflict" if cases[cid]["status"] != "conflict" else "answered",
            } for cid, passed in trial.items()]
            files.append(self.dir / f"{name}-{number}.json")
            files[-1].write_text(json.dumps(rows), encoding="utf-8")
        ids = [arg for cid in trials[0] for arg in ("--id", cid)]
        printed = io.StringIO()
        with contextlib.redirect_stdout(printed):
            answer_eval.main([str(a) for a in ("score", *files, "--gold", gold or self.gold, "--json", *ids, *extra)])
        path = self.dir / f"{name}.json"
        path.write_text(printed.getvalue(), encoding="utf-8")
        return path

    def relate(self, *argv):
        printed = io.StringIO()
        with contextlib.redirect_stdout(printed), contextlib.redirect_stderr(printed):
            code = retrieval_eval.main(["relate", str(self.dir / "report.json"), *map(str, argv)])
        return code, printed.getvalue()

    def test_paired_report_ranks_required_sources_on_both_sides(self):
        code, report, printed = self.compare()
        self.assertEqual(code, 0, printed)
        self.assertEqual(report["status"], "ok")
        cases = {c["id"]: c for c in report["cases"]}
        self.assertEqual(list(cases), [c["id"] for c in GOLD["cases"]])

        def ranks(cid, side):
            row = cases[cid][side]
            return row["group_ranks"], row["first_rank"], row["all_rank"], row["hit_at_1"], row["hit_at_k"], row["all_at_k"], row["reciprocal_rank"]

        self.assertEqual(ranks("single", "off"), ([2], 2, 2, False, True, True, 0.5))
        self.assertEqual(ranks("single", "on"), ([1], 1, 1, True, True, True, 1.0))
        # Either alternative meets the requirement, however the gold set spells its path.
        self.assertEqual(cases["alternatives"]["sources"], [["Devices/box-history.md", "Devices/box.md"]])
        self.assertEqual(ranks("alternatives", "off"), ([1], 1, 1, True, True, True, 1.0))
        self.assertEqual(ranks("alternatives", "on"), ([2], 2, 2, False, True, True, 0.5))
        # Two required sources: one found is a hit, and only both found is complete.
        self.assertEqual(ranks("two-required", "off"), ([1, None], 1, None, True, True, False, 1.0))
        self.assertEqual(ranks("two-required", "on"), ([2, 1], 1, 2, True, True, True, 1.0))
        self.assertEqual(ranks("system", "off"), ([None], None, None, False, False, False, 0.0))
        self.assertEqual(ranks("system", "on"), ([1], 1, 1, True, True, True, 1.0))
        self.assertEqual([cases[c]["change"] for c in cases], ["improved", "worse", "same", "improved", None])

        totals = report["aggregate"]
        self.assertEqual((totals["cases"], totals["with_gold"], totals["without_gold"]), (5, 4, ["no-gold"]))
        self.assertEqual(totals["off"]["hit_at_1"], {"count": 2, "of": 4, "rate": 0.5})
        self.assertEqual(totals["off"]["hit_at_k"], {"count": 3, "of": 4, "rate": 0.75})
        self.assertEqual(totals["off"]["all_at_k"], {"count": 2, "of": 4, "rate": 0.5})
        self.assertEqual(totals["on"]["hit_at_1"], {"count": 3, "of": 4, "rate": 0.75})
        self.assertEqual(totals["on"]["all_at_k"], {"count": 4, "of": 4, "rate": 1.0})
        self.assertEqual((totals["off"]["mrr"], totals["on"]["mrr"]), (0.625, 0.875))
        paired = totals["paired"]
        self.assertEqual((paired["improved"], paired["worse"], paired["same"]), (["single", "system"], ["alternatives"], 1))
        self.assertEqual((paired["all_at_k_gained"], paired["all_at_k_lost"]), (["two-required", "system"], []))
        self.assertEqual(paired["mrr_delta"], 0.25)
        self.assertIn("on against off: 2 improved, 1 worse, 1 same", printed)

    def test_a_case_without_gold_sources_is_measured_but_not_ranked(self):
        _, report, _ = self.compare()
        case = report["cases"][-1]
        self.assertFalse(case["gold"])
        for side in ("off", "on"):
            self.assertNotIn("first_rank", case[side])
            self.assertNotIn("reciprocal_rank", case[side])
            self.assertEqual(len(case[side]["ms"]["samples"]), 2)
        self.assertEqual((case["off"]["results"], case["on"]["results"]), (1, 0))
        self.assertEqual(case["off"]["paths"], ["Notes/other.md"])

    def test_sizes_and_times_are_reported_per_case_and_in_total(self):
        _, report, _ = self.compare()
        for case in report["cases"]:
            for side in ("off", "on"):
                row = case[side]
                self.assertGreater(row["response_bytes"], 0)
                self.assertTrue(row["stable"])
                self.assertEqual(row["vectors_used"], side == "on")
                self.assertLessEqual(row["ms"]["min"], row["ms"]["median"])
                self.assertLessEqual(row["ms"]["median"], row["ms"]["max"])
        for side in ("off", "on"):
            totals = report["aggregate"][side]
            self.assertEqual(totals["response_bytes"]["total"], sum(c[side]["response_bytes"] for c in report["cases"]))
            self.assertLessEqual(totals["ms"]["median"], totals["ms"]["p95"])
        arguments = report["arguments"]
        self.assertEqual((arguments["limit"], arguments["repeats"], arguments["warmup"]), (3, 2, 1))
        self.assertEqual(len(arguments["binary_sha256"]), 64)
        self.assertEqual(len(arguments["config_off_sha256"]), 64)
        self.assertNotEqual(arguments["config_off_sha256"], arguments["config_on_sha256"])
        self.assertEqual((report["schema"], arguments["as_of"]), (2, DAY))
        self.assertEqual(report["preflight"]["on"]["vectors"]["embedded_chunks"], 10)
        # The `off` side reads the same state directory, so it reports the same full vector store.
        self.assertEqual(report["preflight"]["off"], report["preflight"]["on"])
        self.assertEqual((report["preflight"]["on"]["index_epoch"], report["preflight"]["on"]["uncommitted_documents"]), ("e1", 0))

    def test_each_case_is_searched_with_its_own_arguments_warm(self):
        self.compare()
        off = self.searches("off")
        # One warm-up pass and two measured passes over five cases.
        self.assertEqual(len(off), 15)
        self.assertIn({"query": "rule change approval", "area": "System", "as_of": DAY, "limit": 3}, off)
        self.assertIn({"query": "What is the daily quota?", "as_of": DAY, "limit": 3}, off)
        self.assertNotIn("Who may change a rule?", {s["query"] for s in off})
        # The `on` side is asked once more, to see that its encoder has loaded.
        self.assertEqual(len(self.searches("on")), 16)

    def test_every_search_of_a_run_names_the_same_explicit_day(self):
        _, report, _ = self.compare()
        for side in ("off", "on"):
            # Warm-up and measured searches alike: the run's day, or the date the case carries.
            days = {(s["query"], s["as_of"]) for s in self.searches(side)}
            self.assertEqual(len(days), len(GOLD["cases"]))
            self.assertEqual({day for query, day in days if "Git version" in query}, {DATED})
            self.assertEqual({day for query, day in days if "Git version" not in query}, {DAY})
        self.assertEqual([c["as_of"] for c in report["cases"]], [DAY, DATED, DAY, DAY, DAY])
        self.assertEqual(report["cases"][1]["arguments"]["as_of"], DATED)
        self.assertEqual(self.compare(day="2026-02-30")[0], 2)

    def test_a_run_without_a_named_day_binds_the_utc_day_it_starts_on(self):
        today = [datetime.datetime.now(datetime.UTC).date().isoformat()]
        code, report, printed = self.compare(None, None, "--id", "single", "--id", "alternatives", day=None)
        today.append(datetime.datetime.now(datetime.UTC).date().isoformat())
        self.assertEqual(code, 0, printed)
        bound = report["arguments"]["as_of"]
        self.assertIn(bound, today)
        for side in ("off", "on"):
            self.assertEqual({s["as_of"] for s in self.searches(side)}, {bound, DATED})

    def test_refuses_an_answer_for_another_or_no_day(self):
        self.assertIn("answered as of '2026-03-02'", self.refused(None, self.config("on", answer_day="2026-03-02")))
        self.assertIn("does not name its as_of day", self.refused(self.config("off", answer_day=None)))
        # The day is checked from the first search on, while the encoder may still be cold.
        self.assertIn("answered as of", self.refused(None, self.config("on", cold=3, answer_day="2026-03-02")))

    def test_only_the_named_cases_are_measured(self):
        code, report, printed = self.compare(None, None, "--id", "system", "--id", "single")
        self.assertEqual(code, 0, printed)
        self.assertEqual([c["id"] for c in report["cases"]], ["single", "system"])
        self.assertEqual(self.compare(None, None, "--id", "absent")[0], 2)

    def test_warm_up_waits_for_the_encoder(self):
        code, report, printed = self.compare(None, self.config("on", cold=7), "--warmup-timeout", 20)
        self.assertEqual(code, 0, printed)
        self.assertTrue(all(c["on"]["vectors_used"] for c in report["cases"]))

    def test_refuses_an_on_side_that_never_uses_vectors(self):
        reason = self.refused(None, self.config("on", cold=10**6))
        self.assertIn("no search used vectors", reason)

    def test_refuses_a_fallback_in_the_middle_of_the_run(self):
        # Searches 1 to 6 are warm-up; the twelfth is a measured one.
        reason = self.refused(None, self.config("on", fallback_at=12))
        self.assertIn("ran without vectors", reason)
        # Once the encoder has loaded, a warm-up search without vectors is refused too.
        self.assertIn("ran without vectors", self.refused(None, self.config("on", cold=2, fallback_at=5), "--warmup-timeout", 20))
        self.assertEqual(len(self.searches("on")), 5)

    def test_refuses_an_off_side_that_uses_vectors(self):
        self.assertIn("used vectors", self.refused(self.config("off", vectors=True)))
        self.assertIn("sets `embed = true`", self.refused(self.config("off", embed=True)))
        self.assertIn("sets `embed = false`", self.refused(None, self.config("on", embed=False)))

    def test_refuses_a_stale_index(self):
        self.assertIn("off: the search index is stale", self.refused(self.config("off", status_stale=True)))
        self.assertIn("on: case", self.refused(None, self.config("on", stale_at=8)))
        self.assertIn("stale index", self.refused(None, self.config("on", stale_at=8)))
        # A stale answer is refused while the encoder is still cold, and on the `off` side's warm-up.
        self.assertIn("stale index", self.refused(None, self.config("on", cold=5, stale_at=2), "--warmup-timeout", 20))
        self.assertEqual(len(self.searches("on")), 2)
        self.assertIn("off: case single", self.refused(self.config("off", stale_at=1)))
        self.assertEqual(len(self.searches("off")), 1)

    def test_refuses_a_vault_that_is_not_settled(self):
        self.assertIn("1 document(s) of the Vault hold uncommitted edits", self.refused(self.config("off", uncommitted=1)))
        self.assertIn("could not check the Vault's health", self.refused(None, self.config("on", health=False)))
        self.assertIn("refreshed the search index itself", self.refused(self.config("off", refreshed=True)))
        # A binary that reports neither figure cannot prove the Vault is settled.
        self.assertIn("health.uncommitted_documents", self.refused(None, self.config("on", uncommitted=None)))
        self.assertIn("index.index_epoch", self.refused(self.config("off", epoch=None)))
        self.assertIn("index.index_epoch", self.refused(self.config("off", epoch=" ")))

    def test_refuses_missing_or_partial_vectors(self):
        self.assertIn("holds no vectors", self.refused(None, self.config("on", store=False)))
        self.assertIn("disagree on vectors", self.refused(self.config("off", store=False)))
        self.assertIn("9 of 10 chunks are embedded", self.refused(None, self.config("on", embedded=9)))
        self.assertIn("without the `embed` feature", self.refused(None, self.config("on", vectors_in_build=False)))

    def test_refuses_two_configurations_that_do_not_serve_one_vault(self):
        self.assertIn("different Vaults", self.refused(None, self.config("on", vault="/synthetic/other")))
        self.assertIn("HEAD moved", self.refused(None, self.config("on", head="c2")))
        self.assertIn("different revisions", self.refused(None, self.config("on", revision="r2")))
        self.assertIn("same state directory", self.refused(None, self.config("on", state="/synthetic/other")))
        self.assertIn("index epoch", self.refused(None, self.config("on", epoch="e2")))
        self.assertIn("same file", self.refused(self.config("on"), self.config("on")))

    def test_refuses_different_search_settings(self):
        on = self.config("on")
        on.write_text("other = true\n" + on.read_text(encoding="utf-8"), encoding="utf-8")
        self.assertIn("only the top-level `embed`", self.refused(None, on))
        # Only the names of the differing settings are reported, never a value.
        toml = 'embed = {}\n[audit]\ntoken = "{}"\n'
        code, report, printed = self.compare(
            self.config("off", toml=toml.format("false", "synthetic-secret-a")),
            self.config("on", toml=toml.format("true", "synthetic-secret-b")),
        )
        self.assertEqual(code, 3, printed)
        self.assertIn("these top-level settings differ: audit", report["reason"])
        self.assertNotIn("synthetic-secret", json.dumps(report) + printed)

    def test_configurations_are_compared_as_toml_not_as_lines(self):
        # Written differently, with a multi-line string and array, yet one configuration.
        off = 'roles = [\n  "a",\n  "b",\n]\nnote = """\nembed = true\n[ui]\n"""\n"embed" = false\n[ui]\nembed = true\n'
        on = 'embed = true\nnote = "embed = true\\n[ui]\\n"\nroles = ["a", "b"]\nui = { embed = true }\n'
        code, report, printed = self.compare(self.config("off", toml=off), self.config("on", toml=on))
        self.assertEqual((code, report["status"]), (0, "ok"), printed)
        # The switch must be written at the top level of both files: a default is not explicit.
        implicit = 'roles = ["a", "b"]\n[ui]\nembed = false\n'
        reason = self.refused(self.config("off", toml=implicit), self.config("on", toml='embed = true\nroles = ["a", "b"]\n[ui]\nembed = false\n'))
        self.assertIn("must set the top-level `embed = false` itself", reason)
        self.assertIn("must set the top-level `embed = true`", self.refused(None, self.config("on", toml='embed = "true"\n')))
        # A file that is not TOML is an input error, and nothing is measured.
        code, report, printed = self.compare(None, self.config("on", toml='embed = true\nnote = """\n'))
        self.assertEqual((code, report), (2, None), printed)

    def test_refuses_a_vault_that_changed_during_the_run(self):
        self.assertIn("changed during the run: on head", self.refused(None, self.config("on", head_after="c2")))
        self.assertIn("changed during the run: on index_generation", self.refused(None, self.config("on", generation_after=2)))
        # A rebuilt index may count its generations from the same number again: the epoch tells.
        reason = self.refused(self.config("off", epoch_after="e2"), self.config("on", epoch_after="e2"))
        self.assertIn("changed during the run: off index_epoch, on index_epoch", reason)
        self.assertIn("on uncommitted_documents", self.refused(None, self.config("on", uncommitted_after=1)))

    def test_refuses_vectors_rewritten_under_the_same_counts(self):
        rows = read_store(self.store)
        # The eleventh search of the `on` side is a measured one, and `status` reports what it did before.
        reason = self.refused(None, self.config("on", store_change="rewrite", store_change_at=11))
        self.assertIn("the vector store changed during the run: another connection committed", reason)
        after = read_store(self.store)
        self.assertEqual([chunk for chunk, _ in after], list(range(ROWS)))
        self.assertNotEqual(after, rows)
        # During warm-up, on the `off` side, and while the last `status` reads the counts.
        for side, at in (("on", 2), ("off", 4), ("on", "status")):
            configs = {side: self.config(side, store_change="rewrite", store_change_at=at)}
            self.assertIn("another connection committed", self.refused(configs.get("off"), configs.get("on")), (side, at))
            before, after = after, read_store(self.store)
            self.assertEqual((len(after), after == before), (ROWS, False), (side, at))
        # Rows put back as they were had still been other rows for some of the searches.
        reason = self.refused(None, self.config("on", store_change="undone", store_change_at=11))
        self.assertIn("another connection committed", reason)
        self.assertEqual(read_store(self.store), rows)
        # Nothing was wrong but the store: the same files measure once it is left alone.
        self.assertEqual(self.compare()[0], 0)

    def test_refuses_a_vector_store_that_was_replaced_or_removed(self):
        rows = read_store(self.store)
        # Another file with the same rows, renamed into place: no commit reaches the pinned one.
        make_store(f"{self.store}.next")
        reason = self.refused(None, self.config("on", store_change="replace", store_change_at=11))
        self.assertIn("the vector store changed during the run", reason)
        self.assertIn("was replaced by another file", reason)
        self.assertEqual(read_store(self.store), rows)
        self.assertEqual(self.compare()[0], 0)
        reason = self.refused(None, self.config("on", store_change="remove", store_change_at=11))
        self.assertIn("the vector store changed during the run", reason)
        self.assertIn("is not there", reason)
        # A store that `status` counts and the state directory does not hold cannot be pinned.
        self.assertIn("is not there", self.refused())
        self.assertFalse(self.logs["on"].exists() or self.logs["off"].exists(), "a search ran against an unpinned store")
        self.store.mkdir()
        self.assertIn("is not a file", self.refused())
        self.store.rmdir()
        self.store.write_text("not a database\n", encoding="utf-8")
        self.assertIn("could not be read", self.refused())

    def test_the_vector_pin_holds_no_lock_and_writes_nothing(self):
        before = self.store.read_bytes()
        pin = retrieval_eval.VectorPin(self.state, 5)
        self.addCleanup(pin.close)
        self.assertFalse(pin.conn.in_transaction)
        with self.assertRaises(sqlite3.OperationalError):
            pin.conn.execute("DELETE FROM vectors")
        # Readers, a write transaction that writes nothing and a checkpoint are not a change.
        self.assertEqual(len(read_store(self.store)), ROWS)
        other = sqlite3.connect(self.store, isolation_level=None)
        self.addCleanup(other.close)
        other.execute("BEGIN IMMEDIATE")
        other.execute("CREATE TABLE IF NOT EXISTS vectors(chunk INTEGER PRIMARY KEY, vector BLOB)")
        other.execute("COMMIT")
        self.assertEqual(other.execute("PRAGMA wal_checkpoint(PASSIVE)").fetchone()[0], 0)
        pin.verify()
        self.assertEqual(self.store.read_bytes(), before)
        # A commit is one, and so is every commit after it; no writer waited for the pin.
        other.execute("UPDATE vectors SET vector = zeroblob(8)")
        for _ in range(2):
            with self.assertRaisesRegex(retrieval_eval.Refused, "another connection committed"):
                pin.verify()
        self.assertEqual(other.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()[0], 0)
        pin.close()
        pin.close()

    def test_refuses_files_that_changed_during_the_run(self):
        for target in (self.binary, self.dir / "on.toml", self.dir / "off.toml"):
            reason = self.refused(None, self.config("on", append_to=str(target)))
            self.assertIn("the binary or a configuration file changed during the run", reason)
            self.binary.write_text(SERVER.replace("{python}", sys.executable), encoding="utf-8")

    def test_refuses_a_server_that_can_write_or_fails_a_search(self):
        self.assertIn("not read-only", self.refused(None, self.config("on", extra_tools=["write"])))
        reason = self.refused(self.config("off", errors=["What is the daily quota?"]))
        self.assertIn("search_vault refused", reason)
        self.assertIn("invalid_request", reason)

    def test_refuses_a_binary_that_does_not_serve(self):
        self.binary.write_text(f"#!{sys.executable}\nimport sys\nsys.exit('synthetic failure')\n", encoding="utf-8")
        self.assertIn("synthetic failure", self.refused())

    def test_a_malformed_search_mapping_is_an_input_error(self):
        gold = self.dir / "bad.json"
        for search in ("rule", {"limit": 3}, {"query": " "}, {"area": 7}, {"include_finished": "yes"}):
            case = {"id": "q", "question": "Which port?", "status": "answered", "search": search}
            gold.write_text(json.dumps({"cases": [case]}), encoding="utf-8")
            code, report, printed = self.compare(gold=gold)
            self.assertEqual((code, report), (2, None), printed)
        self.assertEqual(self.compare(None, None, "--limit", 13)[0], 2)

    def test_search_arguments_default_to_the_question(self):
        case = {"id": "q", "question": "Which port?"}
        self.assertEqual(retrieval_eval.search_arguments(case, 5, DAY), {"query": "Which port?", "as_of": DAY, "limit": 5})
        case["search"] = {"scope": "Projects/acme", "include_finished": True}
        self.assertEqual(
            retrieval_eval.search_arguments(case, 4, DAY),
            {"query": "Which port?", "scope": "Projects/acme", "include_finished": True, "as_of": DAY, "limit": 4},
        )

    def test_a_case_date_comes_before_the_day_of_the_run(self):
        case = {"id": "q", "question": "Which port was open yesterday?", "search": {"as_of": DATED}}
        self.assertEqual(retrieval_eval.search_arguments(case, 5, DAY)["as_of"], DATED)
        self.assertEqual(retrieval_eval.search_arguments({**case, "as_of": DATED}, 5, DAY)["as_of"], DATED)
        self.assertEqual(retrieval_eval.search_arguments({"id": "q", "question": "?", "as_of": DATED}, 5, DAY)["as_of"], DATED)
        for bad in ({**case, "as_of": DAY}, {**case, "search": {"as_of": "2026-02-30"}}, {**case, "search": {"as_of": "yesterday"}}):
            with self.assertRaises(retrieval_eval.Invalid):
                retrieval_eval.search_arguments(bad, 5, DAY)

    def test_ranks_count_from_one_and_stop_at_k(self):
        ranked = retrieval_eval.rank_sources([["Notes/a.md"], ["Notes/b.md", "Notes/c.md"]], ["Notes/x", "Notes/c.md", "Notes/a.md"], 2)
        self.assertEqual(ranked["group_ranks"], [3, 2])
        self.assertEqual((ranked["first_rank"], ranked["all_rank"]), (2, 3))
        self.assertEqual((ranked["hit_at_1"], ranked["hit_at_k"], ranked["all_at_k"]), (False, True, False))
        self.assertEqual(ranked["reciprocal_rank"], 0.5)

    def test_embed_setting_reads_only_the_top_level_key(self):
        path = self.dir / "config.toml"
        for text, expected in (
            ("embed = true\n", True),
            ('vault_path = "/v"\nembed=false # off\n', False),
            ('vault_path = "/v"\n', None),
            ("[ui]\nembed = true\n", None),
            ("# embed = true\n", None),
            ('note = """\nembed = true\n"""\n', None),
            ('note = """\n[ui]\n"""\nembed = false\n', False),
        ):
            path.write_text(text, encoding="utf-8")
            self.assertEqual(retrieval_eval.load_config(path)[0], expected, text)
        path.write_text('note = """\nembed = true\n[ui]\n"""\nembed = false\n[ui]\nembed = true\n', encoding="utf-8")
        self.assertEqual(retrieval_eval.load_config(path)[1], {"note": "embed = true\n[ui]\n", "ui": {"embed": True}})

    def test_relate_sets_first_search_retrieval_beside_the_scored_answers(self):
        _, report, _ = self.compare()
        answered = {"single": [True, True], "alternatives": [True, False], "two-required": [False, False], "no-gold": [True, True]}
        scores = self.scores("scores", [{cid: passes[trial] for cid, passes in answered.items()} for trial in (0, 1)], "--as-of", DAY)
        related = {r["side"]: r for r in (retrieval_eval.relate(report, json.loads(scores.read_text()), s) for s in ("off", "on"))}
        ids = {side: {k: [row["id"] for row in rows] for k, rows in r["buckets"].items()} for side, r in related.items()}
        self.assertEqual(ids["off"]["retrieved_passed"], ["single"])
        self.assertEqual(ids["off"]["retrieved_failed"], ["alternatives"])
        self.assertEqual(ids["off"]["missed_failed"], ["two-required"])
        self.assertEqual(ids["on"]["retrieved_failed"], ["alternatives", "two-required"])
        self.assertEqual(ids["on"]["no_gold_passed"], ["no-gold"])
        self.assertEqual((related["on"]["unscored"], related["on"]["unmeasured"]), (["system"], []))
        self.assertEqual(related["on"]["buckets"]["retrieved_failed"][0], {"id": "alternatives", "first_rank": 2, "passed": 1, "trials": 2})
        code, printed = self.relate("--on", scores)
        self.assertEqual((code, self.relate()[0]), (0, 2), printed)
        self.assertIn("  2  sources retrieved, answer failed", printed)
        self.assertIn("alternatives  (rank 2, passed 1/2)", printed)
        self.assertIn("not in the scores: system", printed)

    def test_relate_takes_only_scores_of_the_same_cases_and_day(self):
        self.compare(None, None, "--id", "single", "--id", "alternatives")
        trial = [{"single": True, "alternatives": True, "no-gold": True}]
        code, printed = self.relate("--on", self.scores("same", trial, "--as-of", DAY), "--json")
        self.assertEqual(code, 0, printed)
        self.assertEqual(json.loads(printed)[0]["unmeasured"], ["no-gold"])
        # Answers given for another day, or for no stated day, are not the measured cases' answers.
        code, printed = self.relate("--on", self.scores("other-day", trial, "--as-of", "2026-03-02"))
        self.assertEqual(code, 2, printed)
        self.assertIn(f"case single: the answers were scored for 2026-03-02 and the retrieval was measured for {DAY}", printed)
        code, printed = self.relate("--off", self.scores("no-day", trial))
        self.assertEqual(code, 2, printed)
        self.assertIn("scored for no stated day", printed)
        # The dated case alone relates without --as-of: its date is in the gold set.
        self.assertEqual(self.relate("--on", self.scores("dated", [{"alternatives": True}]))[0], 0)
        # Another gold set that reuses an id does not describe the measured case.
        other = self.dir / "other.json"
        for change in ({"question": "Which port does the proxy use?"}, {"sources": ["Notes/proxy.md"]}, {"search": {"area": "System"}}):
            cases = [{**c, **change} if c["id"] == "single" else c for c in GOLD["cases"]]
            other.write_text(json.dumps({"cases": cases}), encoding="utf-8")
            code, printed = self.relate("--on", self.scores("other", trial, "--as-of", DAY, gold=other))
            self.assertEqual(code, 2, (change, printed))
            self.assertIn("case single: the scores and the retrieval report were not made from the same gold case", printed)
        # A corrected scoring term leaves the measured case what it was.
        cases = [{**c, "facts": ["8443"], "category": "ports"} if c["id"] == "single" else c for c in GOLD["cases"]]
        other.write_text(json.dumps({"cases": cases}), encoding="utf-8")
        self.assertEqual(self.relate("--on", self.scores("facts", [{"single": False}], "--as-of", DAY, gold=other))[0], 0)

    def test_relate_refuses_reports_and_scores_it_cannot_bind(self):
        _, report, _ = self.compare()
        scores = self.scores("scores", [{"single": True}], "--as-of", DAY)
        rows = json.loads(scores.read_text())
        for change in ({"case_sha256": None}, {"as_of": None}, {"passed": 1}):
            scores.write_text(json.dumps([{"cases": [{**rows[0]["cases"][0], **change}]}]), encoding="utf-8")
            self.assertEqual(self.relate("--on", scores)[0], 2, change)
        scores.write_text(json.dumps([{"cases": rows[0]["cases"] * 2}]), encoding="utf-8")
        self.assertIn("stands twice in one trial", self.relate("--on", scores)[1])
        scores.write_text(json.dumps(rows), encoding="utf-8")
        (self.dir / "report.json").write_text(json.dumps({**report, "schema": 1}), encoding="utf-8")
        code, printed = self.relate("--on", scores)
        self.assertEqual(code, 2, printed)
        self.assertIn("schema 2", printed)


if __name__ == "__main__":
    unittest.main()
