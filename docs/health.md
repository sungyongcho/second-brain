# Health in the viewer

`/health` is the viewer's page for the findings of `second-brain health`. `/status` shows the
counts and the first five errors and advisories; `/health` lists every finding with its exact
paths, its detail and its fix advice. Open it from **Health** in the navigation of every page,
or from **View findings** and **All findings** on `/status`.

The page is part of the optional loopback viewer (`second-brain ui`) and follows its rules: a
session, an exact `Host`, the viewer's `Content-Security-Policy` and no inline style or script.
See [governance.md](governance.md) for the viewer and [SECURITY.md](../SECURITY.md) for its
boundary.

## What the page shows

- **Counts.** Four links give the number of findings: all, errors, advisories and information.
  They are the counts of the report, whatever the other filters are.
- **Findings.** Each finding is one row: its severity, its kind (`shared_paragraph`,
  `doc_soft_limit` and so on), a plain title, and the first document with the number of others.
  Open a row for the detail `health` reports, every path in full, the code of the judge or the
  Plan Gate where there is one, and the suggested fix. When one finding matches, its row is
  already open.
- **Pages.** A page lists 50 findings. **Previous** and **Next** reach the rest and keep the
  filters, so every finding of the report is on some page.

Without an error the page says **No structural errors**, and no more: Health reads structure, links,
dates and states, not whether a statement is true. Under the counts it names, by area, how many
current notes and account pages carry no `verified` day.

An informational size notice has no kind in `health`. The page lists it as `document_size`.
To see what the last scheduled audit actually changed, open **Audit**. Its Health check
compares the counts before the run with the last completed recheck. **No fixes** means that
errors or conflicts remained and no changes were submitted. The link opens the current report,
not a saved copy of the documents. See [scheduled repairs](cli.md#scheduled-repairs).

## Filters

The address carries the filters, so a filtered list can be bookmarked or reloaded:

| Parameter | Values | Effect |
|---|---|---|
| `severity` | `error`, `advisory`, `info` | Keeps one severity. Any other value means all. |
| `kind` | a finding kind | Keeps one kind. A kind the report does not hold matches nothing. |
| `q` | up to 120 characters | Keeps findings whose kind, title, path, detail, advice or code holds the text, whatever the case. |
| `page` | a number from 1 | Chooses the page. A number past the end shows the last page. |

The kind links under the search field list the kinds of the chosen severity with their counts.
Choosing a severity starts again from every kind. **Clear filters** returns to the whole list.
A parameter the page does not know is ignored, and a query it cannot read shows the whole list.

## Shared paragraphs

A `shared_paragraph` finding names the documents that hold the same paragraph and the line where
each copy starts. Its row adds **Copies in context**: for each copy, up to two lines before the
paragraph, the paragraph, and up to two lines after it, with the line numbers. The shared lines
are marked.

The context is small on purpose:

- At most 12 lines of the paragraph are shown, and at most 240 characters of a line. A longer
  paragraph or line says so.
- At most six copies get a context. The paths list every copy.
- The lines are shown as plain text. Markdown, HTML and links in them are not rendered, and
  control characters are shown as visible escapes.

**Show an example** under the suggested fix shows the link that could replace a copy, such as
`See [[Notes/guide/part-one]].` It is an illustration. The page changes no file.

## Scheduled repair examples

The [audit integration tests](../crates/second-brain/tests/audit.rs) run the timer against
temporary Vaults with a scripted provider. They demonstrate what Core checks, not how often
a live provider finds the right fix.

- A lesson and an exercise repeat a paragraph. The exercise replaces it with
  `See [[Notes/lesson#Details]].` and retains its separate instruction. The shared paragraph
  count falls from one to zero. Adding a paraphrase beside the link or dropping the instruction
  is refused. A separate unresolved link stays visible without replaying the repair.
- An agreement and an amendment give different rates. The amendment establishes when the old
  period ends. The conflict clears, a lookup before that date still returns the old rate, and
  a question about renewal stays open. An uncited guess changes none of them.
- A guide moves its recovery section to another note. The parent links to the section's new
  owner and callers change in the same commit. Replacing instructions already in the destination
  is not a split. If a later independent fix fails, the first commit is still listed in Audit
  and the run does not advance its completion point.

## Dates and audit findings

`date_passed` names a document whose own `next_renewal` or `expires_at` is over while its `status`
does not say it ended, such as a subscription nobody looked at since its renewal. Set the next date,
or the end, and the finding is gone. A document with such a date is not listed under
`stale_verified`, however old its check is.

`refused_fix` names what a scheduled audit verified as wrong and could not fix, the day it was first
found, the refused request and the rule that refused it. It stays until the line is corrected in the
note, by anyone, or until `second-brain audit dismiss <request-id> --reason <why>` closes a finding
that was none.

## Evidence conflicts and open questions

`evidence_conflict` and `open_question` are ordinary findings on this page. Each has its own
title (**Sources disagree**, **A question is open**), appears in the kind links with its count
whenever the report holds one, and shows its detail, its suggested fix and every source path.
To see only them, choose the kind link or open `/health?kind=evidence_conflict` or
`/health?kind=open_question`. A source-local `absence` is a question to investigate, not
a contradiction or proof that a fact is missing.

Health compares claims on the current UTC day across the whole Vault, including `System`.
The CLI can limit Health to one owner. [Evidence lookup](evidence.md) compares only the
sources in the requested search scope. If the two values are on opposite sides of the
`System` boundary, neither queue alone shows the conflict. Read `evidence KEY --view current`
and `evidence KEY --view current --area System`, then pull the cited lines in both documents.
The page filters narrow an existing report; they never recalculate which claims disagree.

A kind this build has no title for still appears, under its own name, with the same detail,
paths and advice.

## What the page reads

`GET /health` is read-only. It reads the index through the index-only view: it runs no Git
command, walks no folder, takes no writer lock, writes no index row and records no usage metric.
The one thing it reads from the Vault itself is the notes a refused audit fix names, to see whether
they still say what was found wrong. It has no form that posts and no action that changes a document.

Because it reads the index as it stands, the list is as current as the last index refresh. When
`HEAD` has moved past the indexed commit, the page says that the index lags the Vault. Opening
`/status` or running `second-brain index` refreshes it. Without an index the page shows the one
finding `index_not_ready` and its fix.

The request never names a document. The filters only narrow the report's findings, so no
address makes the page open a file. The lines of a context come from the index's own copy of a
document, only for the documents and lines a `shared_paragraph` finding of the same report
names, and only when the index confirms the same paragraph at each of those lines. A finding the
index cannot confirm keeps its paths, detail and advice and gets no context.

If the index cannot be read, the page answers `500` with **Health unavailable** and the reason.
