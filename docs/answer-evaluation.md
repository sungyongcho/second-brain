# Answer evaluation

Search tests show that the right document ranks first. They do not show that an agent reading
the Vault then gives the right answer. This evaluation scores the answers: you run a set of
questions through your own agent, save what it answered and which documents it cited, and
[`scripts/answer_eval.py`](../scripts/answer_eval.py) scores that file against a gold set on
your machine.

The scorer is one Python 3 file that uses only the standard library. It calls no model and no
network service, and it only reads the files you name.

A second script, [`scripts/retrieval_eval.py`](../scripts/retrieval_eval.py), measures the step
before the answer: where the documents a case requires rank in the first search, with the
vector lane off and on. See
[Compare retrieval with vectors off and on](#compare-retrieval-with-vectors-off-and-on). It
needs Python 3.11 or newer, because it reads the configuration files with `tomllib`; the scorer
runs on Python 3.9.

## What it measures

Each case in the gold set expects a status and may add facts, forbidden statements and source
documents. A case passes when every check it defines passes.

| Check | Passes when |
|---|---|
| `status` | The agent's `status` equals the expected one: `answered`, `insufficient` (the sources do not establish the answer) or `conflict` (effective claims disagree). |
| `facts` | The `answer` contains every expected fact. A fact may list alternative spellings. |
| `forbidden` | The `answer` contains none of the forbidden statements, such as a superseded value or a number the agent derived for a question the Vault cannot answer. |
| `sources` | `sources` cites every required document. A requirement may list alternatives when several documents hold the fact. |
| `cited_exist` | With `--vault`, every cited path is a file in that Vault. This catches invented citations. |

Two figures are reported and never decide a pass:

- `citations`: how many cited documents the gold set names for that case (required, alternative,
  `also_relevant` or `evidence`). A low share means the agent cites documents that do not bear on
  the question.
- `tokens`: the sum and mean of the token counts the responses file supplies, and the sum by
  kind over the responses that report all four kinds. With `--rates`, also a cost
  ([Token cost](#token-cost)).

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
`--as-of 2026-03-01` adds that UTC day to every question as `as_of`, and the instructions tell
the agent to pass it to the tools instead of taking the day the session runs on; a case that
carries its own `as_of` keeps it. Name the day whenever the answers will be set beside a
retrieval report. Give the output to the agent and save its reply as a responses file:

```json
{
  "agent": "my-agent, model, date",
  "responses": [
    {
      "id": "current-git-version",
      "status": "answered",
      "answer": "Git 2.45.",
      "sources": ["Devices/workstation/workstation.md"],
      "tokens": {"input": 2100, "output": 40, "cache_read": 18000, "cache_write": 0}
    }
  ]
}
```

- Give each response a unique question `id` and a `status`. A missing response fails its
  case; two responses with the same id in one file are a format error.
- Echo a dated question's `as_of` on the response. If present, it must match the question's
  day from the gold set or `--as-of`. An answer cannot supply or override the day of the run.
- `answer` is the direct answer. The fact and forbidden checks read only this field, so a
  question that asks for the current value should be answered without the superseded one.
- `sources` is a list of Vault paths, empty if none were used. `Notes/topic`, `Notes/topic.md`
  and `[[Notes/topic#Section]]` name the same document.
- `tokens` is optional: a number, or an object whose numeric values are summed. Only an object
  with exactly `input`, `output`, `cache_read` and `cache_write` counts by kind and can be
  priced. A count is a whole, finite number that is not negative; any other value is left out
  of the sum and makes the breakdown unusable.
- `model` is optional, on the file or on one response (the response wins): the name the rates
  file prices.

Start each run in a fresh session, so one question's reading does not answer the next and no
earlier run is remembered. Do not show the agent `gold.json` or the sample responses.

## Score

```sh
python3 scripts/answer_eval.py score "$EVAL/responses.json" --vault "$EVAL/vault"
```

The report lists each case as `PASS` or `FAIL` with the reason, then totals by category and by
check. The exit status is 0 when every case passes, 1 when any fails and 2 when a file does not
follow the format. `--json` prints the same report for other tools; each case in it carries
`as_of` (its own date, else the `--as-of` you pass to `score`, else `null`) and `case_sha256`,
which `retrieval_eval.py relate` uses to prove that it reads the same case.

Pass several responses files to compare agents or repeated trials of one agent; the report then
ends with the number of files in which each case passed. An agent's answers vary between runs,
so a case that passes in two trials of three is a different finding from one that always passes.

Two sample files show both ends: `tests/answers/responses-good.json` passes all eleven cases and
`tests/answers/responses-bad.json` fails all eleven, each for a different reason.

`--id <case>` (repeatable, on `questions`, `check` and `score`) keeps only the named cases.
`--as-of <day>` (on `questions` and `score`) is the UTC day, written `YYYY-MM-DD`, of the cases
that name none. `score` cannot verify it: state the day you gave to `questions`.

## Token cost

The scorer never counts tokens and knows no price. It adds up what the responses file reports,
and it prices a response only when you pass the rates yourself:

```sh
python3 scripts/answer_eval.py score "$EVAL/responses.json" --vault "$EVAL/vault" --rates "$EVAL/rates.json"
```

```json
{
  "currency": "USD",
  "per": 1000000,
  "models": {
    "example-model": {"input": 2.0, "output": 10.0, "cache_read": 0.2, "cache_write": 2.5}
  }
}
```

The numbers above are placeholders. Copy the rates of the model you ran from its provider's
price list, on the day you ran it; `per` is the number of tokens one rate pays for.

A response has a cost when its `tokens` object holds all four kinds and nothing else, each a
whole finite count, a `model` is named, and the rates file prices that model for every kind the
response used. A rate, like `per`, must be a finite number. Otherwise its
cost is unknown and the report says why, for example `cache_read, cache_write not reported`,
`tokens reported as one number, not by kind`, `no model named` or `no rates for model <name>`.
A kind that is absent is unknown, not zero; write `0` when the harness reports zero. Totals
cover the priced responses only and state how many those are. Cost never decides a pass.

Take the four counts from the usage record your harness prints for the session, not from the
agent's own estimate: a model cannot count its tokens. The kinds must not overlap. `input` is
the uncached input, `cache_read` the input read from a prompt cache, `cache_write` the input
written to it. Some APIs report a prompt total that includes the cached part; subtract it
before you fill in `input`.

With several files and `--rates`, the report ends with each file's cost over the cases priced
in every file, beside how many of those cases it passed. That is the comparison to read:
totals over different sets of cases do not compare. `--json` carries `usage`, `cost` and
`cost_unknown` on each case.

## Trial one question per session

A responses file answered in one session gives one token count for all questions, and each
answer has seen the reading done for the questions before it. To cost a single question, or to
compare two configurations on it, give each trial its own fresh session:

```sh
GOLD=~/private/gold.json
python3 scripts/answer_eval.py questions --gold "$GOLD" --id current-git-version > "$EVAL/question.json"
# Session A: MCP server registered with the first configuration. Save the reply as off-1.json.
# Session B: the second configuration. Save the reply as on-1.json.
python3 scripts/answer_eval.py score "$EVAL/off-1.json" "$EVAL/on-1.json" \
    --gold "$GOLD" --id current-git-version --rates ~/private/rates.json
```

Add `tokens` and `model` to each reply from the harness's usage record for that session. A
responses file may hold any number of responses, so the replies of many one-question sessions
can also be collected into one file per configuration, each response with its own `tokens`.

- One trial of one question is an anecdote. Run each side at least three times and read the
  passes per case; an agent's searches, and so its tokens, vary between runs.
- A one-question session pays for the system prompt and the tool descriptions once per
  question. That overhead is the same on both sides, and it can exceed what the question
  itself costs, so compare differences, not ratios.
- Prompt caches outlive a session. Whichever side runs second may read what the first wrote,
  which moves tokens from `cache_write` to `cache_read`. Alternate the order between trials.
- Keep the client, the model, its settings and the instructions identical on both sides, and
  change only the configuration the server is started with.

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
  "as_of": "2026-03-01",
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
- `as_of` is optional: the UTC day the case is asked for, as a calendar date `YYYY-MM-DD`.
  `questions` hands it to the agent with the question and `retrieval_eval.py` searches with it,
  so both read the Vault as of the same day. Use it for a question whose answer depends on the
  day, such as what is current or overdue. `search.as_of` is another spelling of the same day
  for all three steps, including the blind question and the score. If neither is present,
  the run's `--as-of` applies. Dates are never inferred from the wording of a question.
- `search` supplies the arguments of the case's first search, when the
  question as typed is not the search you mean to measure. It may set `query`, `area`, `scope`,
  `role`, `tag`, `include_finished` and `as_of`, as `search_vault` takes them. Without `query`
  the question is the query. A case whose source is a `System` document needs
  `"search": {"area": "System"}` or a `System/...` scope, because search leaves `System` out
  by default. A `search.as_of` beside a different case `as_of` is a format error.

Twenty to fifty questions are enough to start. The most useful ones come from answers that
went wrong in real sessions. Write each so that two people would agree on the answer, and
include questions the Vault cannot answer and questions with no conflict, so that an agent
which always abstains or always reports a conflict does not score well.

## Compare retrieval with vectors off and on

`retrieval_eval.py compare` runs one binary against one Vault under two configurations and
reports, case by case, where the required `sources` rank in the first search. It talks to
`second-brain mcp --profile read-only` over stdio, as an agent's client does, and reads no Vault
file itself. A build with `--features embed` is needed for the `on` side, and Python 3.11 or
newer for the script.

Prepare a copy of the Vault with a state directory of its own, not the ones you work in: the
servers count their calls in that state directory's `metrics.sqlite`. Commit or discard every
edit in the copy. Write two configuration files that name the same `vault_path` and
`state_path` and differ in one setting: the first says `embed = false` and the second
`embed = true`, both at the top level and both written out, since a default is not an explicit
choice. The files are compared as parsed TOML, so comments, order and layout may differ and
nothing else may. Then index and embed once, and check the gold set against the copy:

```sh
BIN=target/release/second-brain
"$BIN" --config ~/private/eval/on.toml index
"$BIN" --config ~/private/eval/on.toml embed-pending
python3 scripts/answer_eval.py check --gold ~/private/gold.json --vault ~/private/eval/vault
```

`embed-pending` is the only step that may fetch the model (`--offline` forbids it). The
measurement loads the model from the state directory and never downloads anything.

```sh
python3 scripts/retrieval_eval.py compare \
    --binary "$BIN" \
    --config-off ~/private/eval/off.toml \
    --config-on ~/private/eval/on.toml \
    --gold ~/private/gold.json \
    --as-of 2026-03-01 \
    --limit 5 --repeats 5 \
    --output ~/private/eval/retrieval.json
```

Both servers start once. After the `on` server's encoder has loaded and one unmeasured pass
over all cases (`--warmup`), every case is searched `--repeats` times on each side, the sides
taking turns to go first. `--limit` is the number of results asked for, the k of the report
(1 to 12; 5 is what an agent gets by default). `--id` measures only the named cases.

Every search of a run, warm-up or measured, on either side, carries the same explicit `as_of`:
the case's own date when it has one, else the day of the run. `--as-of` names that day; without
it the run takes the UTC date at its start and keeps it, so a run that crosses midnight still
asks for one day. Name the day yourself when answers will be related to the report, and give
`answer_eval.py questions` and `score` the same one.

The report is JSON. Each case holds its search `arguments`, its `as_of` day, the normalized
`sources`, a `case_sha256` and, for `off` and `on`:

| Field | Meaning |
|---|---|
| `paths` | The documents returned, best first. |
| `group_ranks` | The rank of each required source, 1 for the top result, `null` when it was not returned. A requirement with alternatives takes the best rank among them. |
| `first_rank`, `reciprocal_rank` | The best rank of any required source, and its inverse (0 when none was returned). |
| `all_rank` | The rank by which every required source has appeared, `null` when one is missing. |
| `hit_at_1`, `hit_at_k` | A required source is first, or among the k results. |
| `all_at_k` | Every required source is among the k results. |
| `response_bytes` | UTF-8 bytes of the tool's answer, which is what enters the agent's context. |
| `ms` | Wall-clock milliseconds from sending the call to reading its answer: `median`, `min`, `max` and every sample. |
| `unsearched`, `vectors_used`, `stable` | As the server reported them; `stable` is false when the repeats did not return the same order. |

`change` says whether `on` ranked the first required source better (`improved`), worse or the
same. A case with no `sources`, such as a question the Vault cannot answer, has `"gold": false`:
its size and time are measured, it has no rank fields, and it is listed under
`aggregate.without_gold` and left out of every rank figure.

`aggregate` gives each side's `hit_at_1`, `hit_at_k` and `all_at_k` as a count over the cases
with gold sources, the mean reciprocal rank (`mrr`), the total and mean `response_bytes` and
the median, 95th percentile and mean of `ms` over all cases. `paired` lists the cases that
improved, got worse, gained or lost `all_at_k`, and the differences `on` minus `off`.
`arguments` records the paths and SHA-256 of the binary and of both configuration files, the
day and the settings of the run, and `preflight` what `status` said about the Vault, the index
(its epoch and generation included) and the vectors. Both sides read one state directory, so
both report the same, fully embedded vector store; only the `on` server ranks with it.

`case_sha256` is a fingerprint of what the case asks and requires: its id, question, expected
status, required sources, `search` mapping and `as_of`. It leaves out `facts`, `forbidden`,
`also_relevant`, `evidence` and `category`, so correcting a scoring term does not make the
measurement another case's.

The report holds your queries and document paths. Keep it with the private gold set. No value
of a configuration file is printed or reported: a refusal names the settings that differ, and
the report holds the files' paths and digests.

### What it refuses

A comparison in which the `on` side quietly ranked without vectors would report two runs of the
same thing. The tool exits 3, writes `{"status": "refused", "reason": ...}` instead of a report
and measures nothing further when:

- a search on the `on` side answers `vectors_used: false` once the encoder has loaded, in the
  warm-up pass as in a measured one, or none uses vectors within `--warmup-timeout` seconds
  (the model is missing or does not load, the stored vectors belong to another model, or the
  search fell back). Only the searches that wait for the encoder may rank without vectors;
- any search on the `off` side answers `vectors_used: true`;
- the `off` file does not set the top-level `embed = false` or the `on` file `embed = true`,
  or the two files differ in any other setting (use a copy, not a second hand-written file);
- any search, the first warm-up included, answers `index_stale: true`, answers without a
  top-level `as_of`, or answers for another day than it was asked;
- `status` reports an index that is missing, stale, not at the Vault's `HEAD` or without an
  `index_epoch`, or says that it refreshed the index itself (`index.refreshed`);
- `status` could not check the Vault's health (`health.available`), or counts documents with
  uncommitted edits (`health.uncommitted_documents`);
- `status` reports no vectors of an active model, a build without `embed`, or anything short
  of full coverage;
- the two sides name different Vaults or state directories, or their `HEAD`, index epoch,
  index generation or vector store differ;
- measured searches return different revisions of one document;
- between the first check and the last, the binary or a configuration file changes on disk,
  or anything `status` reported changes: the Vault's `HEAD`, the indexed commit, the index
  epoch or generation, the uncommitted documents, the vector counts. A rebuilt index starts a
  new epoch even when its generation counts from the same number again;
- the vector store itself changes while it is measured, even when `status` counts the same
  vectors of the same model afterwards: another connection commits to `vectors.sqlite` of the
  state directory, or the file is removed or another file is put in its place. The store must
  be there as a readable SQLite file before the first search;
- the server offers a tool that writes, refuses a search, exits or does not answer within
  `--timeout` seconds.

A refused run reports no case and no total, whatever it had measured before the refusal.
`index.index_epoch`, `health.uncommitted_documents` and the `as_of` of a search answer come
from a current binary; an older one is refused for not reporting them.

Exit status 2 means a file or an argument does not follow the format, for example an unknown
key in a `search` mapping, a date that is not a calendar date or a configuration file that is
not TOML.

### Set retrieval beside the answers

Score the answers given under each configuration with `--json` (the exit status is 1 when a
case failed; the output is still complete), then relate them to the retrieval report:

```sh
python3 scripts/answer_eval.py questions --gold ~/private/gold.json --as-of 2026-03-01 > ~/private/eval/questions.json
# Run the questions under each configuration, then:
python3 scripts/answer_eval.py score ~/private/eval/off-*.json --gold ~/private/gold.json --as-of 2026-03-01 --json > ~/private/eval/scores-off.json
python3 scripts/answer_eval.py score ~/private/eval/on-*.json --gold ~/private/gold.json --as-of 2026-03-01 --json > ~/private/eval/scores-on.json
python3 scripts/retrieval_eval.py relate ~/private/eval/retrieval.json \
    --off ~/private/eval/scores-off.json --on ~/private/eval/scores-on.json
```

`relate` exits 2 instead of relating when a scored case and the measured case of the same id
are not the same: their `case_sha256` differ (the question, the required sources, the `search`
mapping or the date changed between the two runs), or the answers were scored for another day
than the retrieval was measured for, or for no stated day. Measure or score again from one
gold set and one day. It reads only reports of the current `schema`. A case in the report
without scores is listed as not in the scores, and a scored case the report did not measure
as scored but not in the report; neither is counted.

For each side the cases fall into six groups: required sources retrieved (`all_at_k`) or
missed, or no gold source, each with the answer passed in every trial or failed in some.
Retrieved but failed points at reading or reasoning, not at search. Missed and failed makes
retrieval a candidate cause. Missed but passed means the agent found the document with later
searches or pulls, which shows in its tokens, not in its score.

The two scores measure different things and neither stands in for the other. The retrieval
figure is one search with the question as typed; an agent rewrites queries, searches several
times and pulls documents. The answer score depends on the model as much as on the Vault. A
better rank with unchanged answers is a real result, and so is the reverse.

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
- A cost is the reported counts times the rates you passed, nothing more. It is wrong when
  the counts overlap, when the rates are out of date, or when the provider bills something
  the four kinds do not cover. Compare it with the invoice before relying on it.
- The retrieval ranks count documents, not passages: a required document at rank 1 may have
  matched on a chunk that does not hold the fact. They cover the first search only, and at
  most twelve results.
- The retrieval times are those of a warm local server answering one client over a pipe, and
  include encoding and decoding the JSON. They compare the two sides of one run on one
  machine. They are not the latency a client sees on its first search, when the `on` side
  loads its encoder.
- `vectors_used`, `index_stale`, `as_of` and the `status` figures are what the binary reports
  about itself. `vectors_used` says that stored vectors entered the ranking of that search, not
  how much they changed it; the ranks show that.
- The run reads `status` and the digests of the binary and the configuration files before the
  first search and after the last. A change that is made and undone in between, leaving the
  same `HEAD`, epoch, generation and counts, is not seen. The vector store is the exception:
  the run holds `vectors.sqlite` open read-only from before the servers start until after the
  last `status`, and compares SQLite's `PRAGMA data_version` on that one connection and the
  file's device and inode at both ends, so a commit by any other connection is seen even when
  it is undone or leaves every count as it was.
- That watch is on the main file and on commits. It takes no lock between its two readings
  and writes nothing, though opening a WAL database read-only may create its `-wal` and `-shm`
  side files, as the binary's own read-only opens do. A `RESTART` or `TRUNCATE` checkpoint by
  another connection also counts as a change, which refuses a run that could have stood. Bytes
  written to the file behind SQLite's back, without a commit, are not seen, and neither is a
  change between the first `status` and the opening of the store that leaves `status`
  reporting the same; the searches and the last `status` still read one store.
- `score` refuses a different day in a response but accepts responses without `as_of`.
  Neither a matching date nor a missing one proves which day the agent used. Check the tool
  calls before comparing dated answers.
- With a few dozen cases, one case moves `hit_at_1` by several points. Read the cases under
  `paired`, not only the rates.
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
`gold.json` in the same change. The checks of `retrieval_eval.py` run in the same command,
against a synthetic gold set and a stand-in script that speaks the server's stdio protocol, so
they need no binary, model or Vault. They are skipped on a Python older than 3.11.

## Background

The design follows Anthropic's
[Demystifying evals for AI agents](https://www.anthropic.com/engineering/demystifying-evals-for-ai-agents):
grade the outcome with deterministic code where an answer can be checked, combine coverage
checks (facts a good answer must include) with source checks for agents that answer from
documents, balance the set with cases where the behaviour should not occur, run isolated and
repeated trials, and read the transcripts instead of trusting the score alone. That article
also covers model-based and human grading for open-ended prose, which this scorer leaves out
on purpose.
