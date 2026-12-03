# Golden Fixtures

Pinned expectations for the document judge, the plan gate and the canonical `input_digest`, as
plain JSON over synthetic inputs. The Rust tests read them and need nothing else: a change of
behaviour shows as a changed expectation in review.

| File | Contents |
|---|---|
| `finding_codes.json` | The 29 document-judge codes (with effect: reject, block or report) and the 19 plan-gate codes, plus role models, slice states and approval kinds |
| `documents_cases.json` | Parse cases (strict YAML, text hygiene, NFC paths, roles from paths, body structure), link-rewrite cases with character and byte spans, baseline-aware size cases, corpus judge cases (links, Latin sign-in providers, duplicates, retirement, names that differ only by case) and survey cases |
| `plan_gate_cases.json` | The full 8 x 7 slice transition table, Done When and State Changes rules, held-slice start history, finished-slice immutability with the mechanical link-rewrite exemption, dependency cycles across plans and slices, and order rules |
| `digest_cases.json` | Canonical JSON and SHA-256 `input_digest` test vectors |

## Reading the Cases

- Every file is ASCII; non-ASCII text is written as JSON `\u` escapes.
- `problems` refuse a change set, `existing` are pre-existing blocking findings on written
  documents (refusing nothing), `reported` never refuse.
- `approvals` are the changes that need the owner's approval
  ([docs/governance.md](../../docs/governance.md)): a change of a rule document, a change of a
  written log, and every deletion.
- A finding quotes a text in double quotes, with `\u{...}` for a character that does not print.
- Size cases use the default limits of 16,000 characters for new documents and 20,000 for
  growth of existing documents. The 8,000-character soft advisory is recorded as `soft_advisory`.
- `body_unparsed` is listed under `not_exercised`: only an internal failure of the CommonMark
  library raises it.
