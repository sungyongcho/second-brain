#!/usr/bin/env python3
"""Offline scorer for answers an agent gave from a Second Brain Vault.

    answer_eval.py questions [--gold FILE] [--as-of DAY]   # what to hand to an agent
    answer_eval.py check --vault DIR [--gold FILE]         # is the gold set still true?
    answer_eval.py score RESPONSES... [--gold FILE] [--vault DIR] [--rates FILE] [--as-of DAY] [--json]

Each command takes --id ID (repeatable) to work on only those cases. Python 3.9 or newer,
standard library only; no network. Formats and limits: docs/answer-evaluation.md.
"""

import argparse
import datetime
import hashlib
import json
import math
from pathlib import Path
import re
import sys

DEFAULT_GOLD = Path(__file__).resolve().parent.parent / "tests" / "answers" / "gold.json"
STATUSES = ("answered", "insufficient", "conflict")
CHECKS = ("status", "facts", "forbidden", "sources", "cited_exist")
TOKEN_KINDS = ("input", "output", "cache_read", "cache_write")
DAY = re.compile(r"[0-9]{4}-[0-9]{2}-[0-9]{2}")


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


def is_day(value):
    """True for a calendar date written YYYY-MM-DD. Nothing else is read as a date."""
    if not isinstance(value, str) or not DAY.fullmatch(value):
        return False
    try:
        datetime.date(int(value[:4]), int(value[5:7]), int(value[8:]))
    except ValueError:
        return False
    return True


def run_day(value):
    """The `--as-of` of a run, or None when it was not given."""
    if value is not None and not is_day(value):
        raise Invalid(f"--as-of must be a calendar date (YYYY-MM-DD), not {value!r}")
    return value


def case_day(case, fallback=None):
    """One effective day for the question, the retrieval query and the scored answer."""
    search = case.get("search", {})
    if not isinstance(search, dict):
        raise Invalid(f"case {case['id']}: 'search' must be an object")
    for item in (case, search):
        if "as_of" in item and not is_day(item["as_of"]):
            raise Invalid(f"case {case['id']}: 'as_of' must be a calendar date (YYYY-MM-DD)")
    if "as_of" in search and "as_of" in case and search["as_of"] != case["as_of"]:
        raise Invalid(f"case {case['id']}: 'search' as_of and the case's 'as_of' name different days")
    return case.get("as_of", search.get("as_of", fallback))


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
        case_day(case)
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


def select(gold, ids):
    """The gold set cut down to the cases `--id` names, in the gold set's order."""
    if not ids:
        return gold
    known = {c["id"] for c in gold["cases"]}
    missing = [i for i in ids if i not in known]
    if missing:
        raise Invalid(f"no case with id {missing[0]!r} in the gold set")
    return {**gold, "cases": [c for c in gold["cases"] if c["id"] in ids]}


def is_count(value):
    """A finite number that is not negative: a rate, or a count that may still be fractional."""
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return False
    return value >= 0 and (isinstance(value, int) or math.isfinite(value))


def is_tokens(value):
    """A whole, finite number of tokens."""
    return is_count(value) and value == int(value)


def load_rates(path):
    """Prices per token kind for each model, as the caller states them; nothing is assumed."""
    rates = load_json(path)
    if not isinstance(rates, dict) or not nonempty(rates.get("currency")) or not isinstance(rates.get("models"), dict):
        raise Invalid(f"{path}: expected an object with 'currency', 'per' and 'models'")
    if not is_count(rates.get("per")) or not rates["per"]:
        raise Invalid(f"{path}: 'per' must be the positive number of tokens a rate pays for")
    for model, table in rates["models"].items():
        if not isinstance(table, dict) or not table or set(table) - set(TOKEN_KINDS) or not all(map(is_count, table.values())):
            raise Invalid(f"{path}: model {model!r}: expected non-negative rates for some of {', '.join(TOKEN_KINDS)}")
    return rates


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


def source_groups(case):
    """The required sources of a case: one sorted list of normalized alternatives per requirement."""
    return [sorted({norm_path(p) for p in as_group(g)}) for g in case.get("sources", [])]


def case_key(case):
    """SHA-256 of what a case asks and requires: id, question, status, sources, search and date.

    Two reports that carry the same key for an id were made from the same case. The key leaves
    out the facts, so the scoring terms of a case can be corrected without a new measurement.
    """
    identity = {
        "id": case["id"],
        "question": case["question"],
        "status": case["status"],
        "sources": source_groups(case),
        "search": case.get("search", {}),
        "as_of": case.get("as_of"),
    }
    text = json.dumps(identity, sort_keys=True, ensure_ascii=True, separators=(",", ":"))
    return hashlib.sha256(text.encode("ascii")).hexdigest()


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
        tokens = sum(v for v in tokens.values() if is_tokens(v))
    return tokens if is_tokens(tokens) and tokens > 0 else None


def usage_of(response):
    """({kind: count}, None) when the response reports exactly the four token kinds, else (None, why).

    A kind that is absent is unknown, never zero, and a kind this scorer cannot price makes the
    breakdown unusable: both leave the cost of that response unknown.
    """
    tokens = (response or {}).get("tokens")
    if tokens is None:
        return None, "tokens not reported"
    if not isinstance(tokens, dict):
        return None, "tokens reported as one number, not by kind"
    extra = sorted(set(tokens) - set(TOKEN_KINDS))
    if extra:
        return None, f"unrecognized token kind {', '.join(extra)}"
    missing = [k for k in TOKEN_KINDS if k not in tokens]
    if missing:
        return None, f"{', '.join(missing)} not reported"
    invalid = [k for k in TOKEN_KINDS if not is_tokens(tokens[k])]
    if invalid:
        return None, f"{', '.join(invalid)} is not a count"
    return {k: tokens[k] for k in TOKEN_KINDS}, None


def cost_of(usage, model, rates):
    """(cost, None) at the given rates, or (None, why) when the model or one of its rates is missing."""
    if not nonempty(model):
        return None, "no model named"
    table = rates["models"].get(model)
    if table is None:
        return None, f"no rates for model {model}"
    unrated = [k for k in TOKEN_KINDS if usage[k] and k not in table]
    if unrated:
        return None, f"no {', '.join(unrated)} rate for model {model}"
    return sum(usage[k] * table[k] for k in TOKEN_KINDS if usage[k]) / rates["per"], None


def score_file(gold, path, vault=None, rates=None, known=None, day=None):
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
        if "as_of" in row and not is_day(row["as_of"]):
            raise Invalid(f"{path}: response {cid}: 'as_of' must be a calendar date (YYYY-MM-DD)")
        sources = row.get("sources")
        if not isinstance(sources, list) or not all(map(nonempty, sources)):
            raise Invalid(f"{path}: response {cid}: 'sources' must list document paths")
        by_id[cid] = row
    known = known or {c["id"] for c in gold["cases"]}
    file_model = data.get("model") if isinstance(data, dict) else None
    results, tokens, relevant, cited_total = [], [], 0, 0
    for case in gold["cases"]:
        response = by_id.get(case["id"])
        effective = case_day(case, day)
        if response and "as_of" in response and response["as_of"] != effective:
            expected = effective or "no stated day (supply --as-of)"
            raise Invalid(f"{path}: response {case['id']}: answered as of {response['as_of']}, expected {expected}")
        checks, notes, (hit, cited) = score_case(case, response, vault)
        relevant, cited_total = relevant + hit, cited_total + cited
        count = token_count(response)
        if count is not None:
            tokens.append(count)
        usage, unknown = usage_of(response)
        cost = None
        if rates is not None and usage is not None:
            cost, unknown = cost_of(usage, (response or {}).get("model") or file_model, rates)
        results.append({
            "id": case["id"],
            "category": case.get("category", "uncategorized"),
            "as_of": effective,
            "case_sha256": case_key(case),
            "passed": all(v is not False for v in checks.values()),
            "checks": checks,
            "notes": notes,
            "usage": usage,
            "cost": cost,
            "cost_unknown": unknown if rates is not None and cost is None else None,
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
        "usage": None,
        "cost": None,
    }
    by_kind = [r["usage"] for r in results if r["usage"] is not None]
    if by_kind:
        report["usage"] = {"cases": len(by_kind)} | {k: sum(u[k] for u in by_kind) for k in TOKEN_KINDS}
    if rates is not None:
        priced = [r["cost"] for r in results if r["cost"] is not None]
        report["cost"] = {"currency": rates["currency"], "priced": len(priced), "total": sum(priced), "unknown": {}}
        for r in results:
            if r["cost"] is None:
                report["cost"]["unknown"].setdefault(r["cost_unknown"], []).append(r["id"])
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
    usage = report["usage"]
    if usage:
        kinds = ", ".join(f"{k} {usage[k]:.0f}" for k in TOKEN_KINDS)
        print(f"  by kind:     {kinds} over the {usage['cases']}/{report['total']} cases that report all four kinds")
    cost = report["cost"]
    if cost:
        if cost["priced"]:
            mean = cost["total"] / cost["priced"]
            print(f"  cost:        {cost['total']:.4f} {cost['currency']} over {cost['priced']}/{report['total']} cases at the given rates, mean {mean:.4f} (from self-reported tokens)")
        else:
            print("  cost:        unknown for every case")
        for reason, ids in cost["unknown"].items():
            print(f"        cost unknown for {len(ids)} case(s): {reason}")
    if report["unknown_ids"]:
        print(f"  ignored ids not in the gold set: {', '.join(report['unknown_ids'])}")


def print_comparison(reports, key, label, render):
    """Totals over the cases that carry `key` in every file, the only ones that compare fairly."""
    count = len(reports[0]["cases"])
    common = [i for i in range(count) if all(r["cases"][i][key] is not None for r in reports)]
    if not common:
        print(f"{label}: no case has it in every file, so the files are not comparable")
        return
    print(f"{label} over the {len(common)}/{count} cases that have it in every file:")
    for r in reports:
        passed = sum(r["cases"][i]["passed"] for i in common)
        print(f"  {render([r['cases'][i][key] for i in common])}  {passed}/{len(common)} passed  {r['file']}")


def cmd_questions(args):
    day = run_day(args.as_of)
    gold = select(load_gold(args.gold), args.ids)
    questions = []
    for case in gold["cases"]:
        asked = {"id": case["id"], "question": case["question"]}
        effective = case_day(case, day)
        if effective:
            asked["as_of"] = effective
        questions.append(asked)
    out = {
        "instructions": (
            "Answer each question only from the Second Brain Vault you can reach through its tools. "
            "Return one JSON object {\"agent\": <label>, \"responses\": [...]} with one entry per question: "
            "{\"id\", \"status\", \"answer\", \"sources\", \"tokens\"}. "
            "status is \"answered\", \"insufficient\" when the sources do not establish the answer (do not guess or "
            "treat a search miss as proof of absence), or \"conflict\" when effective claims disagree "
            "(then give each competing value and its source). "
            "answer is the direct answer in one or two sentences; when asked for a current value, leave "
            "superseded values out. sources lists the Vault paths of the documents the answer rests on. "
            "A question that carries as_of is asked as of that UTC day: pass it as as_of to every tool that "
            "takes one and repeat it as as_of in the response. Omit as_of for undated questions. "
            "tokens is optional: the tokens your harness reports for this question, as "
            "{\"input\", \"output\", \"cache_read\", \"cache_write\"} when it reports them separately; "
            "leave out what it does not report and never estimate a count. "
            "model is optional: the model that answered."
        ),
        "questions": questions,
    }
    print(json.dumps(out, indent=2))
    return 0


def cmd_check(args):
    gold = select(load_gold(args.gold), args.ids)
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
    full = load_gold(args.gold)
    gold = select(full, args.ids)
    rates = load_rates(args.rates) if args.rates else None
    known = {c["id"] for c in full["cases"]}
    day = run_day(args.as_of)
    reports = [score_file(gold, path, args.vault, rates, known, day) for path in args.responses]
    if args.json:
        print(json.dumps(reports, indent=2))
    else:
        for report in reports:
            print_report(report)
        if len(reports) > 1:
            print("passes per case across the files:")
            for i, case in enumerate(gold["cases"]):
                print(f"  {sum(r['cases'][i]['passed'] for r in reports)}/{len(reports)}  {case['id']}")
            if any(r["usage"] for r in reports):
                print_comparison(reports, "usage", "tokens by kind", lambda rows: ", ".join(
                    f"{k} {sum(u[k] for u in rows):.0f}" for k in TOKEN_KINDS))
            if rates is not None:
                print_comparison(reports, "cost", f"cost in {rates['currency']}", lambda rows: f"{sum(rows):.4f}")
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
        cmd.add_argument("--id", action="append", dest="ids", metavar="ID", help="only this case; repeat for several")
        if name == "check":
            cmd.add_argument("--vault", required=True, help="Vault directory, read only")
        else:
            cmd.add_argument("--as-of", metavar="DAY", help="the UTC day (YYYY-MM-DD) of cases that name no 'as_of'")
        if name == "score":
            cmd.add_argument("responses", nargs="+", help="responses file(s), one per agent or trial")
            cmd.add_argument("--vault", help="Vault directory; also checks that cited documents exist")
            cmd.add_argument("--rates", help="token rates per model; adds a cost to responses that report all four token kinds")
            cmd.add_argument("--json", action="store_true", help="print the full report as JSON")
    args = parser.parse_args(argv)
    try:
        return args.func(args)
    except Invalid as err:
        print(f"error: {err}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
