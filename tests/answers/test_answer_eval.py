"""Checks of scripts/answer_eval.py against the synthetic set. Run from the repository root:

    python3 -B -m unittest discover -s tests/answers -v
"""

import contextlib
import io
import json
import shutil
import sys
import tempfile
import unittest
from pathlib import Path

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


if __name__ == "__main__":
    unittest.main()
