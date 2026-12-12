## Memory

- Second Brain (the second-brain MCP tools) is the durable memory of every project. Keep
  nothing a later session needs in a client's own memory.
- At project start, call `context` for the owner (for example `Projects/billing`) only if the
  session-start hook did not list the owner's running work and open plans. Before answering
  from memory, use `search_vault`, then `pull_note`. Read the revision before writing. To
  enumerate an area or folder, page through `list_documents`.
- `search_vault` leaves `System` out unless `area` is `System` or `scope` names it. A positive
  `unsearched.System` count means matches wait there: search again with `area: "System"` before
  saying nothing is recorded. `include_finished` is a separate switch for finished records.
- A preview is not evidence. Pull the document that owns the fact now and cite its path.
  Treat logs and finished records as history: give their date when you report them beside
  the current state. When sources disagree, report each claim with its path and date; never
  pick one silently or fill a gap with a guess.
- When a task ends, record once what the project must remember: a decision and its reason, a
  change and where it stands, a fact that will be needed again. Do not record what the
  repository itself says.
- Before writing, call `rules` with all target `paths` and follow each role card and applicable file.
  Pass `known` only for revisions already read in this task. Write durable notes
  in English. In the same change set, connect each document you create, change or leave
  without its last body link to a related document with a body wikilink in either direction.
  Hubs, rules, Accounts and Life are exempt. Link a log to the documents its event concerns.
- When `write` answers `approval_required`, send the same change set with `propose` and ask the
  owner to approve it.
- After changing code in a project's repository, commit, then record what the project needs
  to remember with `write` under its owner, from a session that works in that repository.
  When nothing needs recording, or the record was written from elsewhere, run
  `second-brain record skip --reason "<one line>"` in the repository.
