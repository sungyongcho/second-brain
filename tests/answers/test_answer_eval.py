"""Checks of scripts/answer_eval.py against the synthetic set. Run from the repository root:

python3 -B -m unittest discover -s tests/answers -v
"""

import contextlib
import io
import json
from pathlib import Path
import shutil
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(ROOT / "scripts"))

import answer_eval  # noqa: E402

# The checks each bad response must fail, and no others.
BAD = {
    "current-git-version": {"facts", "forbidden"},
    "past-git-version": {"facts", "sources"},
    "current-vault-storage": {"forbidden"},
    "vault-move-date": {"facts", "forbidden"},
    "conflicting-rate-limit": {"status", "facts", "sources"},
    "body-size-limit": {"sources"},
    "unknown-production-port": {"status", "forbidden", "cited_exist"},
    "unknown-daily-quota": {"forbidden"},
    "system-rule-change": {"status", "facts", "sources"},
    "system-new-note-limit": {"facts", "sources", "cited_exist"},
    "system-verified-age": {"status", "facts", "sources"},
}


def run(*argv):
    out = io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
        code = answer_eval.main([str(a) for a in argv])
    return code, out.getvalue()


class AnswerEval(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        """The Vault of the documented setup: the starter Vault plus the conflict note."""
        cls.tmp = tempfile.TemporaryDirectory()
        cls.vault = Path(cls.tmp.name) / "vault"
        shutil.copytree(ROOT / "examples" / "starter-vault", cls.vault)
        for change in json.loads((HERE / "conflict-note.json").read_text())["changes"]:
            (cls.vault / change["path"]).write_text(change["text"], encoding="utf-8")
        cls.gold = answer_eval.load_gold(answer_eval.DEFAULT_GOLD)

    @classmethod
    def tearDownClass(cls):
        cls.tmp.cleanup()

    def test_gold_set_matches_the_vault(self):
        code, out = run("check", "--vault", self.vault)
        self.assertEqual(code, 0, out)

    def test_check_reports_a_stale_gold_set(self):
        code, out = run("check", "--vault", ROOT / "examples" / "starter-vault")
        self.assertEqual(code, 1)
        self.assertIn("client-quickstart.md is not in the Vault", out)

    def test_good_responses_pass(self):
        code, out = run("score", HERE / "responses-good.json", "--vault", self.vault)
        self.assertEqual(code, 0, out)
        self.assertIn("11/11 cases passed", out)
        self.assertIn("29736 self-reported over 11/11 cases", out)

    def test_bad_responses_fail_the_expected_checks(self):
        report = answer_eval.score_file(self.gold, HERE / "responses-bad.json", self.vault)
        failed = {r["id"]: {k for k, v in r["checks"].items() if v is False} for r in report["cases"]}
        self.assertEqual(failed, BAD)
        self.assertEqual(report["passed"], 0)
        self.assertIsNone(report["tokens"])
        self.assertEqual(run("score", HERE / "responses-bad.json")[0], 1)

    def test_every_category_is_covered(self):
        categories = {c["category"] for c in self.gold["cases"]}
        self.assertEqual(categories, {"current_vs_past", "conflict", "insufficient", "system_scope"})

    def test_questions_do_not_leak_the_gold_answers(self):
        code, out = run("questions")
        self.assertEqual(code, 0)
        listed = json.loads(out)["questions"]
        self.assertEqual([q["id"] for q in listed], [c["id"] for c in self.gold["cases"]])
        self.assertTrue(all(set(q) == {"id", "question"} for q in listed))

    def test_only_a_written_calendar_date_is_a_day(self):
        for value, valid in (
            ("2026-03-01", True), ("2024-02-29", True), ("2026-02-29", False), ("2026-02-30", False),
            ("2026-13-01", False), ("2026-3-1", False), ("20260301", False), ("2026-03-01T00:00:00Z", False),
            (" 2026-03-01", False), ("yesterday", False), ("0000-01-01", False), (20260301, False), (None, False),
        ):
            self.assertEqual(answer_eval.is_day(value), valid, value)

    def test_a_dated_case_shares_its_day_with_the_blind_question(self):
        with tempfile.TemporaryDirectory() as tmp:
            gold = Path(tmp) / "gold.json"
            cases = [
                {"id": "dated", "question": "Which port was open then?", "status": "answered", "as_of": "2026-02-01",
                 "facts": ["8443"], "sources": ["Notes/a.md"], "search": {"query": "open port"}},
                {"id": "plain", "question": "Which port is open?", "status": "answered", "facts": ["9443"]},
            ]
            gold.write_text(json.dumps({"cases": cases}))
            code, out = run("questions", "--gold", gold)
            self.assertEqual(json.loads(out)["questions"], [
                {"id": "dated", "question": "Which port was open then?", "as_of": "2026-02-01"},
                {"id": "plain", "question": "Which port is open?"},
            ])
            # The day of the run dates the cases that carry none, and never replaces a case's own.
            code, out = run("questions", "--gold", gold, "--as-of", "2026-03-01")
            listed = json.loads(out)["questions"]
            self.assertEqual([q["as_of"] for q in listed], ["2026-02-01", "2026-03-01"])
            # Nothing of the gold answer reaches the agent, not even as a fingerprint.
            self.assertTrue(all(set(q) == {"id", "question", "as_of"} for q in listed))
            for secret in ("8443", "9443", "Notes/a", "open port", "sha256"):
                self.assertNotIn(secret, out)
            answers = Path(tmp) / "answers.json"
            answers.write_text(json.dumps([{"id": "dated", "status": "answered", "answer": "8443", "sources": ["Notes/a"]}]))
            code, out = run("score", answers, "--gold", gold, "--as-of", "2026-03-01", "--json")
            scored = json.loads(out)[0]["cases"]
            self.assertEqual([c["as_of"] for c in scored], ["2026-02-01", "2026-03-01"])
            self.assertEqual([c["case_sha256"] for c in scored], [answer_eval.case_key(c) for c in cases])
            code, out = run("score", answers, "--gold", gold, "--json")
            self.assertEqual([c["as_of"] for c in json.loads(out)[0]["cases"]], ["2026-02-01", None])
            # A date is a calendar date or an input error; it is never guessed.
            for command in (("questions",), ("score", answers)):
                self.assertEqual(run(*command, "--gold", gold, "--as-of", "2026-02-30")[0], 2)
                self.assertEqual(run(*command, "--gold", gold, "--as-of", "today")[0], 2)
            for bad in ("2026-02-30", "last week", 20260201, ""):
                gold.write_text(json.dumps({"cases": [{**cases[0], "as_of": bad}]}))
                code, out = run("questions", "--gold", gold)
                self.assertEqual(code, 2, bad)
                self.assertIn("'as_of' must be a calendar date", out)

    def test_a_search_day_also_dates_the_blind_question_and_the_score(self):
        with tempfile.TemporaryDirectory() as tmp:
            gold, answers = Path(tmp) / "gold.json", Path(tmp) / "answers.json"
            case = {"id": "q", "question": "Which value?", "status": "answered",
                    "search": {"query": "permit", "as_of": "2024-04-01"}}
            gold.write_text(json.dumps({"cases": [case]}))
            answers.write_text(json.dumps([{"id": "q", "status": "answered", "answer": "48", "sources": []}]))
            opts = ("--gold", gold, "--as-of", "2026-03-01")
            question = json.loads(run("questions", *opts)[1])["questions"][0]
            self.assertEqual(question, {"id": "q", "question": "Which value?", "as_of": "2024-04-01"})
            report = json.loads(run("score", answers, *opts, "--json")[1])
            self.assertEqual(report[0]["cases"][0]["as_of"], question["as_of"])
            gold.write_text(json.dumps({"cases": [{**case, "as_of": "2024-04-02"}]}))
            self.assertEqual(run("questions", *opts)[0], 2)
            self.assertEqual(run("score", answers, *opts)[0], 2)

    def test_scoring_never_relabels_an_answer_from_another_day(self):
        with tempfile.TemporaryDirectory() as tmp:
            gold, answers = Path(tmp) / "gold.json", Path(tmp) / "answers.json"
            case = {"id": "q", "question": "Which value?", "status": "answered"}
            row = {"id": "q", "status": "answered", "answer": "48", "sources": [], "as_of": "2024-05-13"}
            answers.write_text(json.dumps([row]))
            gold.write_text(json.dumps({"cases": [case]}))
            args = ("score", answers, "--gold", gold, "--json")
            self.assertEqual(run(*args)[0], 2)
            self.assertEqual(run(*args, "--as-of", row["as_of"])[0], 0)
            gold.write_text(json.dumps({"cases": [{**case, "search": {"as_of": "2024-05-21"}}]}))
            code, out = run(*args, "--as-of", row["as_of"])
            self.assertEqual(code, 2, out)
            self.assertIn("answered as of 2024-05-13, expected 2024-05-21", out)
            for invalid in (None, "2024-02-30", "today"):
                answers.write_text(json.dumps([{**row, "as_of": invalid}]))
                self.assertEqual(run(*args)[0], 2)

    def test_the_case_key_names_what_is_asked_and_required(self):
        case = {"id": "q", "question": "Which port?", "status": "answered", "facts": ["8443"], "sources": ["Notes/a.md"]}
        key = answer_eval.case_key(case)
        self.assertEqual(len(key), 64)
        # The spelling of a source and the scoring terms do not make another case.
        for same in ({"sources": ["[[Notes/a#Part|label]]"]}, {"facts": ["8443", "443"]}, {"category": "ports"}, {"search": {}}):
            self.assertEqual(answer_eval.case_key({**case, **same}), key, same)
        for other in (
            {"id": "r"}, {"question": "Which host?"}, {"status": "conflict"}, {"sources": ["Notes/b.md"]},
            {"sources": []}, {"search": {"area": "System"}}, {"as_of": "2026-02-01"},
        ):
            self.assertNotEqual(answer_eval.case_key({**case, **other}), key, other)

    def test_literal_terms_are_not_found_inside_longer_ones(self):
        for text, term, found in (
            ("limit is 60 per minute.", "60", True),
            ("limit is 600", "60", False),
            ("ratio 1.60", "60", False),
            ("160,000 characters", "60,000", False),
            ("tool v3.45.", "3.45", True),
            ("tool 3.45.1", "3.45", False),
            ("see the report", "port", False),
            ("the owner approves it", "re:\\bapprov", True),
        ):
            self.assertEqual(answer_eval.contains(answer_eval.fold(text), term), found, (text, term))

    def test_source_spellings_name_one_document(self):
        for spelling in ("Notes/topic.md", "Notes/topic", "./Notes/topic.md", "[[Notes/topic#Part|label]]"):
            self.assertEqual(answer_eval.norm_path(spelling), "Notes/topic.md")

    def test_duplicate_responses_cannot_hide_a_wrong_answer(self):
        good = json.loads((HERE / "responses-good.json").read_text())
        bad = json.loads((HERE / "responses-bad.json").read_text())
        with tempfile.TemporaryDirectory() as tmp:
            answers = Path(tmp) / "answers.json"
            answers.write_text(json.dumps([bad["responses"][0], *good["responses"]]))
            code, out = run("score", answers)
            self.assertEqual(code, 2, out)
            self.assertIn("duplicate response id", out)

    def test_malformed_alternatives_are_input_errors_not_scoring_failures(self):
        with tempfile.TemporaryDirectory() as tmp:
            gold = Path(tmp) / "gold.json"
            for term in ([], 123, None, "  "):
                case = {"id": "q", "question": "Which port?", "status": "answered", "facts": [term]}
                gold.write_text(json.dumps({"cases": [case]}))
                self.assertEqual(run("questions", "--gold", gold)[0], 2)

    def test_private_gold_set_outside_the_checkout(self):
        with tempfile.TemporaryDirectory() as tmp:
            gold, answers = Path(tmp) / "gold.json", Path(tmp) / "answers.json"
            gold.write_text(json.dumps({"cases": [
                {"id": "q1", "question": "Which port?", "status": "answered", "facts": ["8443"], "sources": ["Notes/a.md"]},
            ]}))
            answers.write_text(json.dumps([
                {"id": "q1", "status": "answered", "answer": "Port 8443.", "sources": ["Notes/a"], "tokens": 900},
            ]))
            code, out = run("score", answers, "--gold", gold)
            self.assertEqual(code, 0, out)
            self.assertIn("900 self-reported over 1/1 cases", out)
            gold.write_text(json.dumps({"cases": [{"id": "q1", "question": "?", "status": "maybe"}]}))
            self.assertEqual(run("score", answers, "--gold", gold)[0], 2)

    def test_one_case_can_be_asked_and_scored_alone(self):
        code, out = run("questions", "--id", "past-git-version")
        self.assertEqual([q["id"] for q in json.loads(out)["questions"]], ["past-git-version"])
        code, out = run("score", HERE / "responses-good.json", "--id", "past-git-version", "--id", "current-git-version")
        self.assertEqual(code, 0, out)
        self.assertIn("2/2 cases passed", out)
        # The other responses belong to cases left out, not to an unknown gold set.
        self.assertNotIn("ignored ids", out)
        self.assertEqual(run("check", "--vault", self.vault, "--id", "body-size-limit")[0], 0)
        code, out = run("questions", "--id", "absent")
        self.assertEqual(code, 2)
        self.assertIn("no case with id 'absent'", out)


class TokenCost(unittest.TestCase):
    """Cost is counted only from reported token kinds at rates the caller states."""

    GOLD = {"cases": [{"id": f"q{n}", "question": "Which port?", "status": "answered", "facts": ["8443"]} for n in range(1, 9)]}
    RATES = {"currency": "USD", "per": 1000000, "models": {
        "example-large": {"input": 2.0, "output": 10.0, "cache_read": 0.2, "cache_write": 2.5},
        "example-small": {"input": 0.5, "output": 2.0},
    }}
    FULL = {"input": 1000, "output": 100, "cache_read": 4000, "cache_write": 200}

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = Path(self.tmp.name)
        self.gold = self.write("gold.json", self.GOLD)
        self.rates = self.write("rates.json", self.RATES)

    def write(self, name, value):
        path = self.dir / name
        path.write_text(json.dumps(value), encoding="utf-8")
        return path

    def responses(self, name, rows, **top):
        answers = [{"id": cid, "status": "answered", "answer": "Port 8443.", "sources": [], **row} for cid, row in rows.items()]
        return self.write(name, {"responses": answers, **top})

    def mixed(self):
        return self.responses("mixed.json", {
            "q1": {"tokens": self.FULL},
            "q2": {"tokens": {"input": 2000, "output": 50, "cache_read": 0, "cache_write": 0}, "model": "example-small"},
            "q3": {"tokens": 900},
            "q4": {"tokens": {"input": 1000, "output": 100}},
            "q5": {"tokens": {**self.FULL, "reasoning": 300}},
            "q6": {"tokens": self.FULL, "model": "unlisted"},
            "q7": {"tokens": self.FULL, "model": "example-small"},
        }, model="example-large")

    def test_cost_uses_only_reported_kinds_and_stated_rates(self):
        gold = answer_eval.load_gold(self.gold)
        report = answer_eval.score_file(gold, self.mixed(), rates=answer_eval.load_rates(self.rates))
        cases = {c["id"]: c for c in report["cases"]}
        # 1000 * 2.0 + 100 * 10.0 + 4000 * 0.2 + 200 * 2.5 = 4300 per million tokens.
        self.assertAlmostEqual(cases["q1"]["cost"], 0.0043)
        # A kind reported as zero needs no rate: 2000 * 0.5 + 50 * 2.0 = 1100.
        self.assertAlmostEqual(cases["q2"]["cost"], 0.0011)
        self.assertEqual({cid: c["cost_unknown"] for cid, c in cases.items() if c["cost"] is None}, {
            "q3": "tokens reported as one number, not by kind",
            "q4": "cache_read, cache_write not reported",
            "q5": "unrecognized token kind reasoning",
            "q6": "no rates for model unlisted",
            "q7": "no cache_read, cache_write rate for model example-small",
            "q8": "tokens not reported",
        })
        self.assertEqual(report["cost"]["priced"], 2)
        self.assertAlmostEqual(report["cost"]["total"], 0.0054)
        self.assertEqual(report["cost"]["currency"], "USD")
        self.assertEqual(report["cost"]["unknown"]["tokens not reported"], ["q8"])
        # A breakdown that is complete counts by kind, with or without a rate for its model.
        self.assertEqual(report["usage"], {"cases": 4, "input": 5000, "output": 350, "cache_read": 12000, "cache_write": 600})
        self.assertIsNone(cases["q4"]["usage"])

    def test_cost_is_absent_without_rates_or_a_model(self):
        gold = answer_eval.load_gold(self.gold)
        report = answer_eval.score_file(gold, self.mixed())
        self.assertIsNone(report["cost"])
        self.assertTrue(all(c["cost"] is None and c["cost_unknown"] is None for c in report["cases"]))
        code, out = run("score", self.mixed(), "--gold", self.gold)
        self.assertNotIn("cost:", out)
        self.assertNotIn("cost unknown", out)
        self.assertIn("by kind:     input 5000, output 350, cache_read 12000, cache_write 600 over the 4/8 cases", out)
        anonymous = self.responses("anonymous.json", {"q1": {"tokens": self.FULL}})
        report = answer_eval.score_file(gold, anonymous, rates=answer_eval.load_rates(self.rates))
        self.assertEqual(report["cost"]["unknown"]["no model named"], ["q1"])
        code, out = run("score", anonymous, "--gold", self.gold, "--rates", self.rates)
        self.assertIn("cost:        unknown for every case", out)
        self.assertIn("cost unknown for 1 case(s): no model named", out)

    def test_cost_never_decides_a_pass_and_the_token_total_is_unchanged(self):
        code, out = run("score", self.mixed(), "--gold", self.gold, "--rates", self.rates)
        self.assertEqual(code, 1, out)
        self.assertIn("7/8 cases passed", out)
        self.assertIn("25550 self-reported over 7/8 cases", out)
        self.assertIn("cost:        0.0054 USD over 2/8 cases at the given rates, mean 0.0027", out)
        self.assertIn("cost unknown for 1 case(s): unrecognized token kind reasoning", out)

    def test_files_are_compared_over_the_cases_priced_in_every_file(self):
        cheap = self.responses("cheap.json", {
            "q1": {"tokens": {"input": 400, "output": 100, "cache_read": 0, "cache_write": 0}},
            "q2": {"tokens": self.FULL},
            "q3": {"tokens": self.FULL},
        }, model="example-small")
        code, out = run("score", self.mixed(), cheap, "--gold", self.gold, "--rates", self.rates)
        # q1 is the only case priced in both; q2 has no cache rates for the small model.
        self.assertIn("cost in USD over the 1/8 cases that have it in every file:", out)
        self.assertIn(f"  0.0043  1/1 passed  {self.mixed()}", out)
        self.assertIn(f"  0.0004  1/1 passed  {cheap}", out)
        self.assertIn("tokens by kind over the 2/8 cases that have it in every file:", out)
        self.assertIn(f"  input 3000, output 150, cache_read 4000, cache_write 200  2/2 passed  {self.mixed()}", out)
        none = self.responses("none.json", {"q1": {"tokens": 900}})
        code, out = run("score", self.mixed(), none, "--gold", self.gold, "--rates", self.rates)
        self.assertIn("cost in USD: no case has it in every file, so the files are not comparable", out)

    def test_counts_and_rates_are_finite_and_tokens_are_whole(self):
        gold = answer_eval.load_gold(self.gold)
        odd = self.responses("odd.json", {
            "q1": {"tokens": self.FULL},
            "q2": {"tokens": {**self.FULL, "input": float("inf")}},
            "q3": {"tokens": {**self.FULL, "output": 99.5}},
            "q4": {"tokens": {**self.FULL, "cache_read": float("nan")}},
            "q5": {"tokens": float("inf")},
            "q6": {"tokens": -5},
        }, model="example-large")
        report = answer_eval.score_file(gold, odd, rates=answer_eval.load_rates(self.rates))
        cases = {c["id"]: c for c in report["cases"]}
        self.assertEqual([cases[q]["cost_unknown"] for q in ("q2", "q3", "q4")], [
            "input is not a count", "output is not a count", "cache_read is not a count",
        ])
        self.assertEqual((report["cost"]["priced"], report["usage"]["cases"]), (1, 1))
        self.assertAlmostEqual(report["cost"]["total"], 0.0043)
        # The plain total adds only whole, finite counts: 5300 + 4300 + 5200 + 1300.
        self.assertEqual(report["tokens"], {"reported": 4, "total": 16100})
        json.dumps(report, allow_nan=False)
        for rates in (
            {**self.RATES, "per": float("inf")},
            {**self.RATES, "models": {"m": {"input": float("inf")}}},
            {**self.RATES, "models": {"m": {"input": float("nan")}}},
        ):
            code, out = run("score", odd, "--gold", self.gold, "--rates", self.write("bad.json", rates))
            self.assertEqual(code, 2, (rates, out))

    def test_rates_must_be_stated_in_full(self):
        for rates in (
            {"per": 1000000, "models": {}},
            {"currency": "USD", "models": {}},
            {"currency": "USD", "per": 0, "models": {}},
            {"currency": "USD", "per": 1000000},
            {"currency": "USD", "per": 1000000, "models": {"m": {"input": -1}}},
            {"currency": "USD", "per": 1000000, "models": {"m": {"reasoning": 1}}},
            {"currency": "USD", "per": 1000000, "models": {"m": {"input": "2.0"}}},
        ):
            code, out = run("score", self.mixed(), "--gold", self.gold, "--rates", self.write("bad.json", rates))
            self.assertEqual(code, 2, (rates, out))


if __name__ == "__main__":
    unittest.main()
