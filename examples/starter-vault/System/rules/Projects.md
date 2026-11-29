# Projects Rules

How project owners are laid out under `Projects/`.

## Layout

Each project owns `Projects/<project>/` with a hub named after the folder, a `RULES.md`, a `TODO.md`, plans, dated logs and knowledge notes.

## Hub

The hub carries `status` and, optionally, `repositories` with the absolute Git roots whose work it records. A Git root belongs to at most one hub.

## Recording

After changing code in a listed repository, commit, then write what the project needs to remember under its owner: a dated log, a note, a slice or the hub. Written from the repository, such a write acknowledges its `HEAD`. When a change needs no record, or its record was written from elsewhere, `second-brain record skip --reason` puts one line of reason in the Vault's history instead.

## Logs

Logs are named `logs/YYYY-MM-DD-<slug>.md` and end with an `Outcome` section. A committed log changes only through an approved proposal.
