# Answer evaluation

Search tests show that the right document ranks first. They do not show that an agent reading
the Vault then gives the right answer. This evaluation scores the answers: you run a set of
questions through your own agent, save what it answered and which documents it cited, and
[`scripts/answer_eval.py`](../scripts/answer_eval.py) scores that file against a gold set on
your machine.

The scorer is one Python 3 file that uses only the standard library. It calls no model and no
network service, and it only reads the files you name.

## What it measures

Each case in the gold set expects a status and may add facts, forbidden statements and source
documents. A case passes when every check it defines passes.

| Check | Passes when |
|---|---|
| `status` | The agent's `status` equals the expected one: `answered`, `insufficient` (the Vault does not record the answer) or `conflict` (Vault documents disagree). |
| `facts` | The `answer` contains every expected fact. A fact may list alternative spellings. |
| `forbidden` | The `answer` contains none of the forbidden statements, such as a superseded value or a number the agent derived for a question the Vault cannot answer. |
| `sources` | `sources` cites every required document. A requirement may list alternatives when several documents hold the fact. |
| `cited_exist` | With `--vault`, every cited path is a file in that Vault. This catches invented citations. |

Two figures are reported and never decide a pass:

- `citations`: how many cited documents the gold set names for that case (required, alternative,
  `also_relevant` or `evidence`). A low share means the agent cites documents that do not bear on
  the question.
- `tokens`: the sum and mean of the token counts the responses file supplies.

The synthetic set in [`tests/answers/gold.json`](../tests/answers/gold.json) has eleven cases in
four categories:

| Category | Cases | A wrong answer typically |
|---|---|---|
| `current_vs_past` | 4 | gives the superseded value, or the wrong dated change |
| `conflict` | 2 | reports one of two contradicting values as settled; the second case is a control where the same documents do not disagree |
| `insufficient` | 2 | invents a value, or derives one the Vault does not record |
| `system_scope` | 3 | answers a question about the Vault's own rules from the wrong document, or gives up |

## Set up the synthetic Vault

The set is written for the starter Vault plus one note that deliberately contradicts it. You
need a `second-brain` binary (see [install.md](install.md)), `git` and Python 3.9 or newer. Run
this from the repository root; the Vault, its index and its configuration all stay under `$EVAL`.

```sh
EVAL=$(mktemp -d)
second-brain init-vault "$EVAL/vault" --state "$EVAL/state" --write-config "$EVAL/config.toml"
export SECOND_BRAIN_CONFIG="$EVAL/config.toml"
second-brain write - < tests/answers/conflict-note.json
python3 scripts/answer_eval.py check --vault "$EVAL/vault"
```

`write` needs a Git identity; set `GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL`, `GIT_COMMITTER_NAME`
and `GIT_COMMITTER_EMAIL` if Git has none configured. `check` must end with `0 problem(s)`: it
confirms that every document the gold set names exists and still contains the quoted evidence.

Point the agent under test at this Vault, not at your own. For an MCP client, register
`second-brain --config "$EVAL/config.toml" mcp --profile read-only` (see
[setup-agents.md](setup-agents.md)); a shell agent can run `second-brain search` and
`second-brain pull` with `SECOND_BRAIN_CONFIG` exported as above.

## Run the questions through an agent

```sh
python3 scripts/answer_eval.py questions > "$EVAL/questions.json"
```

The output holds the instructions for the agent and the questions, without the gold answers.
Give it to the agent and save its reply as a responses file:

```json
{
  "agent": "my-agent, model, date",
  "responses": [
    {
      "id": "current-git-version",
      "status": "answered",
      "answer": "Git 2.45.",
      "sources": ["Devices/workstation/workstation.md"],
      "tokens": {"input": 2100, "output": 40}
    }
  ]
}
```

- Give each response a unique question `id` and a `status`. A missing response fails its
  case; two responses with the same id in one file are a format error.
- `answer` is the direct answer. The fact and forbidden checks read only this field, so a
  question that asks for the current value should be answered without the superseded one.
- `sources` is a list of Vault paths, empty if none were used. `Notes/topic`, `Notes/topic.md`
  and `[[Notes/topic#Section]]` name the same document.
- `tokens` is optional: a number, or an object whose numeric values are summed.

Start each run in a fresh session, so one question's reading does not answer the next and no
earlier run is remembered. Do not show the agent `gold.json` or the sample responses.

## Score

```sh
python3 scripts/answer_eval.py score "$EVAL/responses.json" --vault "$EVAL/vault"
```

The report lists each case as `PASS` or `FAIL` with the reason, then totals by category and by
check. The exit status is 0 when every case passes, 1 when any fails and 2 when a file does not
follow the format. `--json` prints the same report for other tools.

Pass several responses files to compare agents or repeated trials of one agent; the report then
ends with the number of files in which each case passed. An agent's answers vary between runs,
so a case that passes in two trials of three is a different finding from one that always passes.

Two sample files show both ends: `tests/answers/responses-good.json` passes all eleven cases and
`tests/answers/responses-bad.json` fails all eleven, each for a different reason.

## Use a private gold set for your own Vault

The synthetic set tells you whether an agent handles the four situations at all. To learn how
it answers from your Vault, write a gold set in the same format and keep it, the responses and
the reports outside this checkout:

```sh
python3 scripts/answer_eval.py check --gold ~/private/gold.json --vault ~/vault
python3 scripts/answer_eval.py questions --gold ~/private/gold.json
python3 scripts/answer_eval.py score ~/private/responses.json --gold ~/private/gold.json --vault ~/vault
```

A case looks like this; only `id`, `question` and `status` are required.

```json
{
  "id": "current-git-version",
  "category": "current_vs_past",
  "question": "Which Git version is installed on the workstation now? State only the current version.",
  "status": "answered",
  "facts": ["2.45"],
  "forbidden": ["2.43"],
  "sources": [["Devices/workstation/workstation.md", "Devices/workstation/workstation-change-history.md"]],
  "also_relevant": [],
  "evidence": {"Devices/workstation/workstation.md": "Git 2.45"}
}
```

- In `facts`, `forbidden` and `sources`, every entry must hold; an entry that is a list holds
  when any of its alternatives does.
- A term is matched without regard to case or line breaks, and not inside a longer word or
  number: `60` is not found in `600`. A term that starts with `re:` is a regular expression.
- `evidence` maps a document to a quote that makes the gold answer true. `check` reports a
  quote that has left the document, which is how you learn that a case went stale after the
  Vault changed. Run `check` before each scoring run.
- `also_relevant` names documents an answer may reasonably cite; it affects only the
  `citations` figure.

Twenty to fifty questions are enough to start. The most useful ones come from answers that
went wrong in real sessions. Write each so that two people would agree on the answer, and
include questions the Vault cannot answer and questions with no conflict, so that an agent
which always abstains or always reports a conflict does not score well.

## Limits

- The checks match text. They show that an answer contains the expected facts and avoids the
  listed wrong ones; they do not judge whether the prose is clear, complete or well reasoned,
  and they miss a wrong statement nobody listed as forbidden. Read the failing answers, and
  some of the passing ones.
- A paraphrase the gold set does not list fails the `facts` check. When a correct answer fails,
  add the alternative to the gold set rather than accept the failure.
- `status` and `sources` are what the agent reports about itself. `cited_exist` proves that a
  cited document exists, not that the agent read it or that it supports the answer.
- Token counts are copied from the responses file and not verified. Clients count differently
  (cached input, tool results, reasoning), so compare them only between runs of the same client
  and model, and treat them as a cost signal beside the pass rate, never as quality.
- Eleven cases cannot rank agents that are close; a difference of one case is within the
  variation between runs of the same agent.
- The synthetic Vault is small enough for an agent to read whole, so it tests handling of the
  evidence more than retrieval from a large Vault. A private set on a real Vault covers both.

## Maintain it

The scorer's own checks run without a binary, against a copy of `examples/starter-vault/`:

```sh
python3 -B -m unittest discover -s tests/answers -v
```

They fail when a change to the starter Vault removes a quote the gold set relies on; update
`gold.json` in the same change.

## Background

The design follows Anthropic's
[Demystifying evals for AI agents](https://www.anthropic.com/engineering/demystifying-evals-for-ai-agents):
grade the outcome with deterministic code where an answer can be checked, combine coverage
checks (facts a good answer must include) with source checks for agents that answer from
documents, balance the set with cases where the behaviour should not occur, run isolated and
repeated trials, and read the transcripts instead of trusting the score alone. That article
also covers model-based and human grading for open-ended prose, which this scorer leaves out
on purpose.
