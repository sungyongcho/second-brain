# Dated claims and open questions

Git tells you when a file changed. A contract can take effect on a different day. For facts
that change, put the effective dates and the source next to the claim in the owning note.
Plain Markdown still works: there are no required new fields, and an empty lookup says
nothing about what is in the prose.

## Choose the owning document

The path selects the role. A dated block is optional body content, not another frontmatter
schema. `rules` returns the exact card for the path. The existing role checks still apply:

| Role | Fields and sections | Where a claim belongs |
|---|---|---|
| Hub | Optional owner `status` and `repositories`. | Keep the owner's current picture and links here. A claim does not register a repository. |
| Rules | A manifest can list Markdown `parts` in reading order. | Keep policy in the rule text. An evidence record neither creates an exception nor removes the approval requirement. |
| Todo | `order` links unfinished plans in dependency order; `## Order` is optional. | Track the owner's priorities. An open question in a note does not schedule a plan. |
| Note | Optional `verified` and `kept_whole`. No prescribed section name. | Keep facts that outlive the work here. `verified` dates a check of the document, not a claim. |
| Account | Optional `login_method`, `auth_account`, `distinct_from` and `verified`. | Keep account relationships in their typed fields. Never copy credentials into a source or a claim. |
| Log | Dated filename and `## Outcome`. | Record what happened. Even an open-ended record in a log is historical. Editing a committed log still needs review. |
| Plan | Optional `depends_on` links to plans of the same owner. | The plan is finished once it has at least one slice and all are completed or cancelled. Its records then become historical too. |
| Slice | Required `state`, optional `depends_on` links to slices of the same owner, `## Scope` and `## Done When`. After planning, append to `## State Changes` on each transition. | Keep work-specific claims here. Move continuing facts to their owner before or when finishing. An evidence line is not a state transition. |

Keep the title and lead. Use body wikilinks for relationships; a `source` string inside
a code fence neither connects two documents nor satisfies a dependency. The overview
marker described in [the CLI guide](cli.md) helps readers navigate in any language; it
does not replace a required heading. No existing note needs rewriting.

## Record a disagreement

Suppose a signed agreement sets a price of 44.00 and minutes record 45.00. Until a source
establishes a change, keep both. In a note with a title, a lead and its usual links, add a
top-level fenced block like this:

````text
```sb-evidence
{"key":"relay.unit-price","value":"44.00","kind":"decision","source":"Agreement p. 4","valid_from":"2024-05-13"}
{"key":"relay.unit-price","value":"45.00","source":"Minutes p. 2","valid_from":"2024-05-20","observed_at":"2024-05-23"}
{"key":"relay.unit-price","question":"Was the change signed?","source":"Minutes p. 2","valid_from":"2024-05-20"}
{"key":"relay.renewal","value":"No date in the appendix","kind":"absence","source":"Appendix A","valid_from":"2024-05-20"}
```
````

Use one strict JSON object per non-blank line. Start both fences at the left margin. The
opening fence takes just `sb-evidence` as its info string. A quoted, indented or nested
example does not declare a fact. The normal [write checks](governance.md) apply to the note,
including links **outside** the code block.

| Field | Meaning |
|---|---|
| `key` | A single-valued property. Use the same key in every source. Start with a lower-case ASCII letter or digit; continue with those characters or `.`, `_`, `-`. At most 128 characters. |
| `value` or `question` | Exactly one string. Preserve units and spelling. Values are compared literally; normalize units before recording them. |
| `kind` | Facts only. `observation` (default), `decision`, `inference` or `absence`. An inference is a deduction, not a quote. An absence describes only the cited source, never a failed search. |
| `source` | Required. Identify the specific source and passage, not the agent that found it. The reader must be able to locate the original. |
| `valid_from`, `valid_to` | Required first day and optional **exclusive** end day. Without an end the period is open. |
| `observed_at` | Optional day someone observed the fact. It changes neither its period nor the note's verification date. |
| `resolution`, `resolved_source` | What settled the question or claim and the passage that establishes it. Supply both together with `valid_to`. |

Dates are calendar days written `YYYY-MM-DD`; an end must be later than the start. Text
fields other than `key` hold at most 512 characters, without surrounding spaces or control
characters. A null optional field is omitted. Unknown or repeated fields, malformed records
and more than 128 records across a note's blocks are document problems. The checks validate
the record, not the truth of its source. A malformed line is reported as `field_invalid`
on `sb-evidence` with its line number. The writer refuses new or worsened faults, including
on proposals. Unrelated edits can leave an existing fault in place; the index projects valid
records among the first 128 nonblank lines, not the faulty ones.

## Read the sources

```sh
second-brain evidence relay.unit-price --as-of 2024-05-19
second-brain evidence relay.unit-price --as-of 2024-05-20 --view queue
second-brain evidence relay.unit-price --view timeline --include-finished
second-brain evidence --view queue --area System
second-brain search relay.unit-price --as-of 2024-05-20
second-brain pull Notes/relay.md --map --as-of 2024-05-20
```

On May 19 the first value stands alone. On May 20 both values are `conflict` and the
question is `open`. A later start, edit or verification date never selects a winner.
Distinct sources for the same value are not a conflict. `inferred` can disagree with
another value; `absence` cannot settle or contradict one.

- `current` (default) returns the entries effective on `as_of`, including uncertainty.
  The default day is today in UTC. `queue` keeps conflicts, open questions and absences.
  `timeline` also shows historical, resolved and future entries. Logs are historical
  sources, as are finished records included with `include_finished`.
- The CLI and MCP `evidence` tool use search's eligibility rules **before** comparing
  claims and page **after** comparing them. A narrow scope may show only one side.
  `System` is separate. If `unsearched.System` is positive, repeat with `area: "System"`,
  removing incompatible filters. Compare the sources in both results. Even a zero count
  cannot establish absence: try other terms and read the owning document.
- Follow `next_offset` until null. Pull each relevant `path` with the returned `revision`
  and `line` as both `start_line` and `end_line`. Read the surrounding section and the
  cited passage as needed. A `stale` refusal means the lines moved or the content changed:
  refresh the lookup. Never treat an `index_stale` result as a complete inventory.
- `search_vault` shows **hints** that account for other eligible sources. A `pull_note`
  whole-note map shows only records **within that note**. Pass the same `as_of` to both
  and to `evidence` for the same effective day. A map can show a claim as current while
  search warns of a conflict with a second note. The map omits dated claims when the
  Markdown structure is disputed or a plan's standing cannot be established. Cite the
  path, date and source of each conflicting value, not the snippet or the rank.

## Close a period without erasing it

If an amendment confirms 45.00 from May 20, retain the minutes and change the original
claim and question in place. For example, if the signature was confirmed on May 23:

```jsonl
{"key":"relay.unit-price","value":"44.00","kind":"decision","source":"Agreement p. 4","valid_from":"2024-05-13","valid_to":"2024-05-20","resolution":"The amendment sets 45.00 from May 20.","resolved_source":"Amendment p. 1"}
{"key":"relay.unit-price","question":"Was the change signed?","source":"Minutes p. 2","valid_from":"2024-05-20","valid_to":"2024-05-23","resolution":"Both parties signed.","resolved_source":"Amendment p. 3"}
```

The earlier price remains visible in the timeline and on May 19. A fact may be recorded
with an already known end. Closing an existing open fact without a sourced resolution,
removing a record or rewriting its original evidence requires owner review
(`evidence_loss`). A question cannot close without a sourced resolution at all.

A split or move can change a record's path and line. It must preserve the source's
standing and visibility: moving the only copy into a log, crossing the `System` search
boundary, or finishing a slice that makes its plan's records historical requires review.
The judge evaluates the whole change set against both snapshots, not the current index.

For an [unattended repair](cli.md#scheduled-repairs), include the exact `resolved_source`
in the request's `sources` and the day of the check in `observed`. An automatic edit can move
existing records intact or close them, not introduce new evidence. Submit new records separately
for review. Even if only one value is on file, the timer cannot end its period by citing a
replacement in the same request. It needs a
committed observation or decision for the key, effective on the old claim's end date, that
survives the edit as the unambiguous answer. An open question or absence likewise needs
independent support effective by the day it closes. The agent must still read the cited
passage: matching a source label cannot establish what the passage means.

Use `rules`, `pull_note` and a revision-checked `write`; submit the same request with
`propose` on `approval_required`. [Health](health.md) reports unresolved items as
advisories. The audit can investigate them; a finding is not permission to pick a value.
For a folder of external documents, [distillation](distillation.md) prepares linked notes
and source citations for review without writing to the Vault.
