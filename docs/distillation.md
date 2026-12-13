# Distillation

A folder of meeting notes, agreements or exported pages holds facts that no single passage
states: what a value was, when it changed, where two files disagree and what nobody answered.
[`scripts/distill.py`](../scripts/distill.py) turns such a folder into a change request for new
`Notes/` documents in which every statement names the file and lines it came from, opposing
values stay side by side, and open questions stay open.

The scripts use the Python 3 standard library and optionally `pdftotext` for PDF. They call
no model, network service or `second-brain`. The last output is a request file for you to
review and send.
The reading itself is done by any agent you choose, or by the offline route for lines that are
already structured.

## The stages

| Stage | Command | What it does |
|---|---|---|
| Plan | `plan` | Lists the `.txt` and `.md` files, cuts them into batches at line boundaries and writes one work packet per batch. |
| Extract | an agent, or `extract` | Answers each packet with dated facts and open questions, each with a verbatim quote. |
| Resolve | `resolve`, then an agent or `--offline` | Investigates open questions and competing claims. Only a cited passage can close a period. |
| Check | `check` | Rechecks the plan and every reply against the files as they are now. |
| Organize and request | `request` | Merges, flags opposing values and writes the request for linked new notes. |

Every command takes the corpus directory and `--work`. Keep the work directory separate from
both the corpus and the originals. Every stage checks the work, packet and reply directories,
and `request` checks `--out` too. None may be inside a Vault or a Git worktree: the same
[output rules](source-formats.md) apply after resolving symlinks. A `.git` file counts, as
does a `.git` directory in your home directory. In that case set `TMPDIR` to a directory
outside the worktree before `mktemp -d`. Use a private directory; newly created work, packet
and reply directories are owner-only. The script does not change existing permissions.

## Start with PDF, Office or email

Use [source normalization](source-formats.md) to convert the originals to numbered text.
Keep the originals, normalized directory and private work directory separate. For example:

```sh
RAW=$HOME/inbox
WORK=$(mktemp -d)
TEXT=$WORK/text
python3 scripts/normalize_sources.py "$RAW" --out "$TEXT"
python3 scripts/distill.py plan "$TEXT" --originals "$RAW" --work "$WORK/packets-work"
```

Read `normalization.json` for skipped files, omitted content and tool versions. Complete
the packets as in the walkthrough, using `"$TEXT" --originals "$RAW"` instead of the
example corpus and `--work "$WORK/packets-work"` throughout. Every stage repeats the
conversion and checks its manifest and output against the originals. The plan pins both
hashes, so even a new original producing identical text needs a new plan. Keep the
conversion and manifest with the sources so another reader can locate a passage.

For `orders.pdf.txt:24-26 (page 3) sha256:... original-sha256:...`, remove the last `.txt` for
the original path. The lines and first digest name the normalized text. The unit comes from
the verified conversion, even when a batch starts halfway through a page. Cite only source
lines within one unit, not a generated heading. The second digest identifies the original bytes. The
same rule applies to the source of a resolution. Never treat skipped contents as absent.

## Walk through a prose corpus

[`tests/distill/corpus/`](../tests/distill/corpus) holds two synthetic files of ordinary prose:
a summary of a supply agreement and the notes of a review meeting. Run this from the repository
root with Python 3.9 or newer.

```sh
WORK=$(mktemp -d)
python3 scripts/distill.py plan tests/distill/corpus --work "$WORK"
python3 scripts/distill.py check tests/distill/corpus --work "$WORK"
```

`plan` writes `manifest.json` and `packets/extract-<id>.json`. `check` now exits 1 and names the
packet that has no reply. Give each packet file to an agent as it is: the packet carries its own
instructions, the numbered source lines and the reply format, and it names the file to save the
reply in, `replies/extract-<id>.json`. An agent needs no tool and no access to the Vault for
this; a chat window that returns JSON is enough.

The replies an agent could give for this corpus are in
[`tests/distill/replies/`](../tests/distill/replies). Copy the extract reply as if an agent had
written it, then ask for the open questions:

```sh
cp tests/distill/replies/extract-*.json "$WORK/replies/"
python3 scripts/distill.py check tests/distill/corpus --work "$WORK"
python3 scripts/distill.py resolve tests/distill/corpus --work "$WORK"
```

`resolve` writes `packets/resolve-<id>.json` for two questions and two competing open
claims. Hand those to an agent the same way. In the sample replies, one question is
answered from the follow-up paragraph of the meeting notes. The renewal question and
both competing claims stay open: the documents do not settle them.

```sh
cp tests/distill/replies/resolve-*.json "$WORK/replies/"
python3 scripts/distill.py check tests/distill/corpus --work "$WORK"
python3 scripts/distill.py request tests/distill/corpus --work "$WORK" \
    --slug supply-agreement --title "Supply Agreement"
```

`check` ends with `7 fact(s), 2 question(s) of which 1 resolved, 0 problem(s)`. `request` writes
`$WORK/request.json` with three new documents and prints the two commands for the next step. It
sends nothing.

### Review, then propose

Open `request.json` and read the notes in it, the `Queue` sections first. When you are satisfied
with them, read the rules for the target paths and send the request for the owner's review:

```sh
second-brain rules Notes/supply-agreement.md Notes/supply-agreement-contract.md Notes/supply-agreement-delivery.md
second-brain propose --manual-review - < "$WORK/request.json"
```

`--manual-review` makes even these routine new notes wait as a proposal
([governance.md](governance.md)); the owner approves it with `second-brain approve <id>` in a
terminal or in the viewer. The request uses the format of every other write
([cli.md](cli.md)): `request_id`, `reason` and one `put` with `"revision": null` per new note, so
it fails instead of overwriting when a note of that name already exists. Choose another `--slug`
in that case.

To try this without touching your own Vault, create the synthetic one that
[answer-evaluation.md](answer-evaluation.md#set-up-the-synthetic-vault) describes and export its
`SECOND_BRAIN_CONFIG` first.

## What the notes hold

`request` writes an overview note `Notes/<slug>.md` and one note per topic,
`Notes/<slug>-<topic>.md`, where the topic is the part of a key before its first dot. The
overview links every topic note, lists the source files with the start of their hashes and
repeats which topics have something queued. Each topic note links back and has four sections:

| Section | Contents |
|---|---|
| `Dated Claims` | One line per statement: key, value, period, kind and the number of source lines; answered questions with their answer. |
| `Source Lines` | One line per source of each statement and question: `file:lines` and the quote. |
| `Queue` | Overlapping disagreements, open questions and source-local absences to review. |
| `Evidence` | A fenced `sb-evidence` block with one JSON record per line. |

A fact record holds `key`, `value`, `source`, `valid_from`, an optional exclusive `valid_to` and
a `kind`. A question record holds `key`, `question`, `source` and `valid_from`; an answered one
also holds `valid_to`, `resolution` and `resolved_source`, always the three together. `source`
is `<file>:<line>` or `<file>:<first>-<last>`, a space and `sha256:` with the hash of the whole
file:

````text
```sb-evidence
{"key":"contract.unit-price","value":"44.00","source":"supply-agreement.md:4 sha256:548b...","valid_from":"2024-05-13","valid_to":"2024-09-09","kind":"decision"}
{"key":"contract.renewal-date","question":"When does the agreement renew?","source":"supply-agreement.md:6 sha256:548b...","valid_from":"2024-05-13"}
```
````

The overview and each topic mark a section for [navigation](cli.md). They never freeze a
list of values as "current": the review queue includes overlaps at any time. After approval
use [evidence](evidence.md) with `--as-of` for the claims and queue effective on a day.

- Facts that state the same literal value (including case) for the same key, period, kind
  and resolution become one statement. Every
  source keeps its own line under `Source Lines` and its own evidence record.
- Two statements of one key with different values and overlapping periods are opposing values.
  Both stay in `Dated Claims`, marked, and the pair is written out in `Queue`. A period with
  `valid_to` does not overlap one that starts on that day, which is how a replaced value is
  told from a contradicted one: in the sample, 44.00 until 2024-09-09 and 46.50 from that day
  stand without a flag, and the 45.00 a meeting reported in between opposes both neighbours.
- A fact of kind `absence` records that a source itself reports something missing. It is shown
  with that warning, opposes nothing and closes no question.
- A question without an accepted answer stays in `Queue`, with no `valid_to`.
- Every text taken from a source or a reply is escaped, so a wikilink, a tag, HTML or a code
  span in it is shown as text and links nothing. Inside the evidence block it stands unchanged
  as JSON.

A topic that would exceed `--max-note-chars` (12,000 by default, at most the 16,000 a new
document may hold) or 128 evidence records continues in `Notes/<slug>-<topic>-part-2.md` and so
on. `--link Notes/topic` adds a `Related` section to the overview that links one document
already in your Vault; the write is refused when that document does not exist.

## Packets and replies

An extract packet holds `packet`, `stage`, `digest`, `instructions`, `reply_path`,
`reply_format` and `segments`; a segment names a `source`, its hash, the applicable
`units` and original hash when present, and its lines as `[number, text]` pairs.
The reply is one JSON object:

```json
{
  "packet": "extract-b5a714c21e6d8718",
  "digest": "b5a714c21e6d871848acf567a2b4abc1cc9afe9fe13d7ab0c81ce2b06d4f8668",
  "facts": [
    {"key": "contract.unit-price", "value": "44.00", "valid_from": "2024-05-13", "valid_to": "2024-09-09",
     "kind": "decision", "source": "supply-agreement.md", "lines": [4, 4],
     "quote": "The parties agreed a unit price of 44.00 for the first term."}
  ],
  "questions": [
    {"key": "contract.renewal-date", "question": "When does the agreement renew?", "valid_from": "2024-05-13",
     "source": "supply-agreement.md", "lines": [6, 6], "quote": "does not name a renewal date"}
  ]
}
```

- `packet` and `digest` repeat the packet's values. `facts` and `questions` are both required
  and may be empty; no other field is accepted, at any level.
- `key` starts with a lowercase letter or digit and holds at most 128 of `a-z 0-9 . _ -`.
- `value`, `question` and `quote` are texts of 1 to 512 characters. Runs of white space are
  read as one space; a control character or a bidirectional override is refused.
- `valid_from` is a calendar day `YYYY-MM-DD`. `valid_to` is optional or `null`, exclusive and
  later than `valid_from`.
- `kind` is `observation` (the default), `decision`, `inference` or `absence`.
- `lines` is the first and last line of at most 20 lines inside the packet, and `quote` must
  stand in those lines of the file, white space aside. The `value` of an observation or a
  decision must appear literally in its quote, in the same letter case. A value the source does not state
  literally is an `inference`.
- The order of the items in a reply does not matter, and an item repeated word for word counts
  once: the same items give the same resolve packets, in the same order, and the same request.

A resolve packet holds either the `question` and the quotes it was `asked_in`, or one open
`claim` that disagrees with an overlapping claim. `related` gives the checked facts with
the same key. `where_to_look` has the same two fields in every packet, whatever the size of
the corpus: `plan` names `manifest.json`, and `packets` gives the name pattern
`packets/extract-<id>.json`. Each entry of the plan's `batches` holds an `id` and the source
line ranges whose numbered text stands in the packet of that `id`, so give the agent the
manifest and the extract packets with the resolve packet. Its digest
binds the source snapshot, subject and related claims. Cite a passage from any source,
or leave the question or claim open:

```json
{"packet": "resolve-0704264b55806b95", "digest": "0704...", "resolved": true,
 "resolution": "the second warehouse uses the dock at 12 Quay Road.", "valid_to": "2024-06-03",
 "source": "meetings/review-meeting.txt", "lines": [8, 10],
 "quote": "Harbor Sample Co confirmed that the second warehouse uses the dock at 12 Quay Road."}
```

```json
{"packet": "resolve-84bb68e488b14d2a", "digest": "84bb...", "resolved": false}
```

Use the full packet digest. Copy `resolution` from the cited `quote` verbatim, apart from
white space. A paraphrase cannot close a period. `valid_to` is the day a question was settled or the first day
the specific claim no longer applies. It must be later than `valid_from`. The original record
stays in the note with the new end, resolution and resolution source. Other claims keep
their own periods. A missing reply or `resolved: false` leaves a period open.

## The offline route

For lines that already follow a fixed form, no agent is needed. `extract` answers each batch
that holds at least one such line, and `resolve --offline` answers a question when exactly one
answer line fits:

```text
2024-05-13..2024-09-09 decision contract.price = 44.00
2024-09-09 decision contract.price = 46.50
2024-05-20 contract.price = 45.00
- 2024-05-13 absence contract.renewal = no renewal clause
2024-05-13 contract.owner ? Who signs for the buyer?
2024-06-01 contract.owner ! The procurement lead signs for the buyer.
```

```sh
python3 scripts/distill.py plan ~/ledger --work "$WORK"
python3 scripts/distill.py extract ~/ledger --work "$WORK"
python3 scripts/distill.py resolve ~/ledger --work "$WORK" --offline
python3 scripts/distill.py request ~/ledger --work "$WORK" --slug ledger --title "Ledger"
```

- `DATE key = value` is a fact from that day. `DATE..DATE` gives the period, the second day
  exclusive. The word `observation`, `decision`, `inference` or `absence` before the key sets
  the kind. A leading `- ` or `* ` is allowed.
- `DATE key ? text` is an open question from that day.
- `DATE key ! text` is an answer line. It closes a question only when there is one question
  for the key and exactly one later answer line. It never closes a competing claim.

Any other line is ignored, including one with an impossible date or a text over 512 characters.
A batch without a structured line gets no reply and still needs one from an agent; `--empty`
answers such batches as holding nothing, which is right only for a corpus you know to be fully
structured. A batch this route answers counts as done, so hand a batch that mixes structured
lines with prose to an agent instead. `--limit N` (default 20) bounds how many packets one run
of `extract` or `resolve` works; run it again for the rest. An existing reply is never
overwritten: delete the file to have it written again. A batch with more than 500 structured
lines stops `extract` before it writes a reply that `check` would refuse; plan again with a
smaller `--max-lines`.

## What `check` verifies

`check` trusts nothing stored. It reads the corpus again, rebuilds the plan and reads every
reply as untrusted text. `request` runs the same check and writes nothing unless it passes.

| Problem | Meaning | What to do |
|---|---|---|
| `missing` | A batch has no reply. | Work the packet, or run `extract`. |
| `invalid` | A reply is not the documented JSON, names another packet, cites lines outside its packet, quotes what the file does not say, or states a value its quote does not hold. | Correct the reply; the message names the item. |
| `stale` | A source file changed, appeared or disappeared since `plan`, or a reply answers a batch or question that no longer exists. | Run `plan` again, then remove the replies it names. |

The exit status is 0 when there is no problem, 1 when there is one, and 2 when the input itself
is refused: a corpus that is no directory, a file that is not UTF-8, a work directory in the
wrong place, a line too long for a batch, or replies that together hold more than one request
can ([Bounds](#bounds)). `--json` prints the counts and problems for other tools. The detail of
one problem is printed up to 2,000 characters, followed by the number of characters left out.

A batch is named by a digest of its files' hashes and line spans. After `plan` runs again on a
changed corpus the extract replies to unchanged batches stay valid. Resolution packets can
cite any file, so a changed plan invalidates all of their replies.

## What it reads and what it leaves alone

- Only regular files ending in `.txt` or `.md`, in path order. Other files and every name that
  starts with a dot are passed over. Both input stages use the same bounded walk: a symlink
  to a file or a directory, a non-regular entry or more than 5,000 entries stops the run.
- A file that is not valid UTF-8, a path longer than 300 characters or with a control
  character or unusual white space, a file over `--max-file-bytes` (2,000,000) and more than `--max-files` (200) files
  stop `plan` with an error instead of being left out silently. The total limits are
  64,000,000 text bytes, 500,000 lines and 10,000 batches. Split larger corpora.
- A line ends at a line feed; a carriage return before it and a byte order mark at the start of
  the file are dropped. Lines are numbered from 1. A batch holds at most `--max-lines` (200)
  lines and `--max-chars` (12,000) characters, from one file or several. A larger file continues
  in the next batch at the next line, so every line is in exactly one batch. A line counts its
  characters and one more for its end. A line that does not fit `--max-chars` stops `plan`
  with the file and line number: no line is cut or left out, because a citation names whole
  lines. Plan again with a larger `--max-chars` (at most 1,000,000), break the line in the
  source, or leave the file out.
- The corpus is opened for reading only. The paths in the manifest, the packets and the notes
  are relative to the corpus, so no directory name of your machine reaches an agent or the Vault.

## Bounds

One request to Core holds at most 100 changes; a new note holds at most 16,000 characters and
128 evidence records. A distillation is one request: the overview and at most 99 topic notes.
Every stage is held to what that request can represent, and stops with exit status 2 and a
message that names the bound as soon as it is exceeded. Nothing is cut or left out to fit.

| What | Bound | Stopped by |
|---|---|---|
| One source line | `--max-chars` with its line end; `--max-chars` is at most 1,000,000 | `plan`, and every later stage when the corpus changed |
| One batch | `--max-lines` lines and `--max-chars` characters of source text | `plan`; the packet adds only JSON around the lines |
| The plan | 10,000 batches, 500,000 lines, 64,000,000 bytes of text, a `manifest.json` of 50,000,000 bytes | `plan` |
| The source files | Their lines in the overview fit one note of 16,000 characters: the path and about 40 characters per file | `plan` |
| One reply | 1,000,000 bytes and 500 facts and questions | `check` reports it as `invalid` |
| One key | 128 facts and question sources, and 16,000 characters of note text | `extract`, `resolve`, `check`, `request` |
| All replies | 12,672 facts and question sources (99 notes of 128), 99 topics, and 1,584,000 characters of note text (99 notes of 16,000) | `extract`, `resolve`, `check`, `request` |
| One resolve packet | At most 128 `related` facts and 128 `asked_in` quotes; `where_to_look` has a fixed size | by construction |

A question source is one cited passage of a question; a question asked in three places counts
three. The bounds on a key and on all replies are checked while the replies are read, before
`resolve` writes a packet, so no agent works on what `request` would refuse. They use Core's
limits; `request` then applies `--max-note-chars`, which may be lower. When a bound stops a
stage, distill a narrower folder; for one key or too many topics, having the agent use more
specific keys or fewer topics also helps. Replies to batches that did not change stay valid.

## Limits

- The checks are mechanical. A verified quote proves that the file holds those words on those
  lines. It does not prove that the key fits, that an `inference` is sound, or that a
  `resolution` follows from its quote. That is what the review before `propose` is for.
- Dates are not checked against the text. A source that writes "13 May 2024" does not hold
  `2024-05-13` literally, so an agent can date a fact wrongly without `check` noticing.
- Keys come from the agent. Two batches that name one thing differently produce two keys, and
  no opposition is found between them. Read the overview for near-duplicate keys, and give the
  agent a list of keys to reuse when the corpus is large.
- An extractor sees one batch. `resolve` can cite another batch to close a period, but
  neither a later date nor a different value automatically supersedes a claim.
- The script does not look for secrets. The packet tells the agent not to copy any, and nothing
  enforces it: keep credentials out of the corpus.
- One request holds at most 100 notes, and all the evidence of one key must fit one note
  ([Bounds](#bounds)).
- Only new notes are written. Distilling the same folder again under the same `--slug` is
  refused by the Vault once the first notes exist; updating existing notes is left to the usual
  write path.

## Maintain it

The checks run without a binary and without a Vault, on synthetic text only:

```sh
python3 -B -m unittest discover -s tests/answers -p test_distill.py -v
```

They fail when a file under `tests/distill/corpus/` changes without its sample replies, because
the replies then answer a batch that no longer exists. Plan the corpus again, rename the replies
to the new packet ids and update their `packet` and `digest` in the same change.

## Background

The stages follow the knowledge wiki example in Anthropic's
[claude-quickstarts](https://github.com/anthropics/claude-quickstarts/tree/main/managed-agents/knowledge-wiki):
read each batch once, work the gaps the readers flagged, check what was filed against the
documents, then organize while keeping every source, every dated value and every conflict. This
script keeps that method and leaves out the provider: the agents are whatever you hand the
packets to, and the store is a change request the Vault's owner approves.
