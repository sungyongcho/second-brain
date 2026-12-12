#!/usr/bin/env python3
"""Offline scorer for answers an agent gave from a Second Brain Vault.

    answer_eval.py questions [--gold FILE]                 # what to hand to an agent
    answer_eval.py check --vault DIR [--gold FILE]         # is the gold set still true?
    answer_eval.py score RESPONSES... [--gold FILE] [--vault DIR] [--json]

Python 3 standard library only; no network. Formats and limits: docs/answer-evaluation.md.
"""

import argparse
import json
import re
import sys
from pathlib import Path

DEFAULT_GOLD = Path(__file__).resolve().parent.parent / "tests" / "answers" / "gold.json"
STATUSES = ("answered", "insufficient", "conflict")
CHECKS = ("status", "facts", "forbidden", "sources", "cited_exist")


class Invalid(Exception):
    """A gold or responses file that does not follow the documented format."""


def load_json(path):
    try:
        return json.loads(Path(path).read_text(encoding="utf-8"))
    except (OSError, ValueError) as err:
        raise Invalid(f"{path}: {err}") from err


def nonempty(value):
    return isinstance(value, str) and bool(value.strip())


def as_group(item):
    """A gold entry is one term or a non-empty list of alternatives."""
    if nonempty(item):
        return [item]
    if isinstance(item, list) and item and all(map(nonempty, item)):
        return item
    raise Invalid("expected a non-empty string or list of alternatives")


def load_gold(path):
    gold = load_json(path)
    cases = gold.get("cases") if isinstance(gold, dict) else None
    if not isinstance(cases, list) or not cases:
        raise Invalid(f"{path}: expected an object with a non-empty 'cases' list")
    seen = set()
    for case in cases:
        cid = case.get("id") if isinstance(case, dict) else None
        if not nonempty(cid) or cid in seen:
            raise Invalid(f"{path}: missing or duplicate case id {cid!r}")
        seen.add(cid)
        if not nonempty(case.get("question")) or case.get("status") not in STATUSES:
            raise Invalid(f"{path}: case {cid}: needs 'question' and 'status' in {STATUSES}")
        if "category" in case and not nonempty(case["category"]):
            raise Invalid(f"{path}: case {cid}: expected a category name")
        for key in ("facts", "forbidden", "sources", "also_relevant"):
            groups = case.get(key, [])
            if not isinstance(groups, list):
                raise Invalid(f"{path}: case {cid}: '{key}' must be a list")
            for term in (t for group in groups for t in as_group(group)):
                if key in ("facts", "forbidden") and term.startswith("re:"):
                    try:
                        re.compile(term[3:])
                    except re.error as err:
                        raise Invalid(f"{path}: case {cid}: bad pattern {term!r}: {err}") from err
        evidence = case.get("evidence", {})
        if not isinstance(evidence, dict) or not all(nonempty(p) and nonempty(q) for p, q in evidence.items()):
            raise Invalid(f"{path}: case {cid}: 'evidence' must map a path to a quote")
    return gold


def fold(text):
    return " ".join(str(text).casefold().split())


def contains(text, term):
    """True when the folded text holds the term.

    A term starting with `re:` is a regular expression. Any other term is a literal that must
    not be glued to more of the same: `60` is not found in `600` or `1.60`, `port` not in
    `report`.
    """
    if term.startswith("re:"):
        return re.search(term[3:], text, re.IGNORECASE) is not None
    term = fold(term)
    before = r"(?<![0-9])(?<![0-9][.,])" if term[0].isdigit() else r"(?<![^\W\d_])" if term[0].isalpha() else ""
    after = r"(?![0-9])(?![.,][0-9])" if term[-1].isdigit() else r"(?![^\W\d_])" if term[-1].isalpha() else ""
    return re.search(before + re.escape(term) + after, text) is not None


def norm_path(source):
    """`[[Notes/topic#Section|label]]`, `./Notes/topic` and `Notes/topic.md` name one document."""
    path = str(source).strip().strip("[]`").split("|")[0].split("#")[0].strip()
    path = path.removeprefix("./").strip("/")
    return path if path.endswith(".md") or not path else path + ".md"


def vault_file(vault, path):
    """The file a Vault-relative path names, or None when it is absent or leaves the Vault."""
    root = Path(vault).resolve()
    target = (root / path).resolve()
    return target if target.is_file() and root in target.parents else None


def score_case(case, response, vault=None):
    """Return ({check: True | False | None}, [failure notes], citation counts)."""
    if response is None:
        applies = {"status": True, "cited_exist": False} | {k: bool(case.get(k)) for k in CHECKS[1:4]}
        return {k: False if applies[k] else None for k in CHECKS}, ["no response"], (0, 0)
    answer = fold(response.get("answer", ""))
    cited = [p for p in map(norm_path, response.get("sources") or []) if p]
    notes = []

    status = response.get("status")
    checks = {"status": status == case["status"]}
    if not checks["status"]:
        notes.append(f"status: expected {case['status']}, got {status!r}")

    missing = [g for g in map(as_group, case.get("facts", [])) if not any(contains(answer, t) for t in g)]
    checks["facts"] = not missing if case.get("facts") else None
    notes += [f"facts: answer lacks {' | '.join(g)}" for g in missing]

    hits = [t for g in case.get("forbidden", []) for t in as_group(g) if contains(answer, t)]
    checks["forbidden"] = not hits if case.get("forbidden") else None
    notes += [f"forbidden: answer states {t}" for t in hits]

    uncited = [g for g in map(as_group, case.get("sources", [])) if not set(map(norm_path, g)) & set(cited)]
    checks["sources"] = not uncited if case.get("sources") else None
    notes += [f"sources: none of {' | '.join(g)} cited" for g in uncited]

    checks["cited_exist"] = None
    if vault is not None and cited:
        absent = [p for p in cited if vault_file(vault, p) is None]
        checks["cited_exist"] = not absent
        notes += [f"cited_exist: {p} is not in the Vault" for p in absent]

    expected = {norm_path(p) for key in ("sources", "also_relevant") for g in case.get(key, []) for p in as_group(g)}
    expected |= set(map(norm_path, case.get("evidence", {})))
    return checks, notes, (sum(p in expected for p in cited), len(cited))


def token_count(response):
    """Tokens the agent's harness reported for one question, or None."""
    tokens = (response or {}).get("tokens")
    if isinstance(tokens, dict):
        tokens = sum(v for v in tokens.values() if isinstance(v, (int, float)) and not isinstance(v, bool))
    return tokens if isinstance(tokens, (int, float)) and not isinstance(tokens, bool) and tokens > 0 else None


def score_file(gold, path, vault=None):
    data = load_json(path)
    rows = data.get("responses") if isinstance(data, dict) else data
    if not isinstance(rows, list) or not all(isinstance(r, dict) for r in rows):
        raise Invalid(f"{path}: expected a 'responses' list of objects")
    by_id = {}
    for row in rows:
        cid = row.get("id")
        if not nonempty(cid) or cid in by_id:
            raise Invalid(f"{path}: missing or duplicate response id {cid!r}")
        if not nonempty(row.get("answer")) or row.get("status") not in STATUSES:
            raise Invalid(f"{path}: response {cid}: needs 'answer' and 'status' in {STATUSES}")
        sources = row.get("sources")
        if not isinstance(sources, list) or not all(map(nonempty, sources)):
            raise Invalid(f"{path}: response {cid}: 'sources' must list document paths")
        by_id[cid] = row
    known = {c["id"] for c in gold["cases"]}
    results, tokens, relevant, cited_total = [], [], 0, 0
    for case in gold["cases"]:
        response = by_id.get(case["id"])
        checks, notes, (hit, cited) = score_case(case, response, vault)
        relevant, cited_total = relevant + hit, cited_total + cited
        count = token_count(response)
        if count is not None:
            tokens.append(count)
        results.append({
            "id": case["id"],
            "category": case.get("category", "uncategorized"),
            "passed": all(v is not False for v in checks.values()),
            "checks": checks,
            "notes": notes,
        })
    report = {
        "file": str(path),
        "agent": data.get("agent") if isinstance(data, dict) else None,
        "cases": results,
        "passed": sum(r["passed"] for r in results),
        "total": len(results),
        "unknown_ids": sorted(str(i) for i in by_id if i not in known),
        "citations": {"relevant": relevant, "cited": cited_total},
        "tokens": {"reported": len(tokens), "total": sum(tokens)} if tokens else None,
    }
    report["by_category"] = {}
    for r in results:
        done, total = report["by_category"].get(r["category"], (0, 0))
        report["by_category"][r["category"]] = (done + r["passed"], total + 1)
    report["by_check"] = {}
    for name in CHECKS:
        applied = [r["checks"][name] for r in results if r["checks"][name] is not None]
        if applied:
            report["by_check"][name] = (sum(applied), len(applied))
    return report


def print_report(report):
    label = f" ({report['agent']})" if report["agent"] else ""
    print(f"{report['file']}{label}: {report['passed']}/{report['total']} cases passed")
    for r in report["cases"]:
        print(f"  {'PASS' if r['passed'] else 'FAIL'}  {r['id']}  [{r['category']}]")
        for note in r["notes"]:
            print(f"        {note}")
    print("  by category: " + ", ".join(f"{k} {a}/{b}" for k, (a, b) in report["by_category"].items()))
    print("  by check:    " + ", ".join(f"{k} {a}/{b}" for k, (a, b) in report["by_check"].items()))
    cites = report["citations"]
    if cites["cited"]:
        print(f"  citations:   {cites['relevant']}/{cites['cited']} cited documents are ones the gold set names (not gated)")
    tokens = report["tokens"]
    if tokens:
        mean = tokens["total"] / tokens["reported"]
        print(f"  tokens:      {tokens['total']:.0f} self-reported over {tokens['reported']}/{report['total']} cases, mean {mean:.0f} (not verified)")
    else:
        print("  tokens:      not reported")
    if report["unknown_ids"]:
        print(f"  ignored ids not in the gold set: {', '.join(report['unknown_ids'])}")


def cmd_questions(args):
    gold = load_gold(args.gold)
    out = {
        "instructions": (
            "Answer each question only from the Second Brain Vault you can reach through its tools. "
            "Return one JSON object {\"agent\": <label>, \"responses\": [...]} with one entry per question: "
            "{\"id\", \"status\", \"answer\", \"sources\", \"tokens\"}. "
            "status is \"answered\", \"insufficient\" when the Vault does not record the answer (do not guess or "
            "derive one), or \"conflict\" when Vault documents disagree (then give every recorded value). "
            "answer is the direct answer in one or two sentences; when asked for a current value, leave "
            "superseded values out. sources lists the Vault paths of the documents the answer rests on. "
            "tokens is optional: the tokens your harness reports for this question."
        ),
        "questions": [{"id": c["id"], "question": c["question"]} for c in gold["cases"]],
    }
    print(json.dumps(out, indent=2))
    return 0


def cmd_check(args):
    gold = load_gold(args.gold)
    problems = []
    for case in gold["cases"]:
        paths = {norm_path(p) for key in ("sources", "also_relevant") for g in case.get(key, []) for p in as_group(g)}
        for path in sorted(paths | set(map(norm_path, case.get("evidence", {})))):
            if vault_file(args.vault, path) is None:
                problems.append(f"{case['id']}: {path} is not in the Vault")
        for path, quote in case.get("evidence", {}).items():
            file = vault_file(args.vault, norm_path(path))
            if file is not None and fold(quote) not in fold(file.read_text(encoding="utf-8")):
                problems.append(f"{case['id']}: {path} no longer contains {quote!r}")
    for problem in problems:
        print(problem)
    print(f"{len(gold['cases'])} cases checked against {args.vault}: {len(problems)} problem(s)")
    return 1 if problems else 0


def cmd_score(args):
    gold = load_gold(args.gold)
    reports = [score_file(gold, path, args.vault) for path in args.responses]
    if args.json:
        print(json.dumps(reports, indent=2))
    else:
        for report in reports:
            print_report(report)
        if len(reports) > 1:
            print("passes per case across the files:")
            for i, case in enumerate(gold["cases"]):
                print(f"  {sum(r['cases'][i]['passed'] for r in reports)}/{len(reports)}  {case['id']}")
    return 0 if all(r["passed"] == r["total"] for r in reports) else 1


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = parser.add_subparsers(dest="command", required=True)
    for name, func, text in (
        ("questions", cmd_questions, "print the questions and the answer format, without the gold answers"),
        ("check", cmd_check, "verify that the gold set's documents and evidence quotes exist in a Vault"),
        ("score", cmd_score, "score one or more responses files; exits 1 when any case fails"),
    ):
        cmd = sub.add_parser(name, help=text)
        cmd.set_defaults(func=func)
        cmd.add_argument("--gold", default=DEFAULT_GOLD, help="gold set (default: tests/answers/gold.json)")
        if name == "check":
            cmd.add_argument("--vault", required=True, help="Vault directory, read only")
        if name == "score":
            cmd.add_argument("responses", nargs="+", help="responses file(s), one per agent or trial")
            cmd.add_argument("--vault", help="Vault directory; also checks that cited documents exist")
            cmd.add_argument("--json", action="store_true", help="print the full report as JSON")
    args = parser.parse_args(argv)
    try:
        return args.func(args)
    except Invalid as err:
        print(f"error: {err}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
