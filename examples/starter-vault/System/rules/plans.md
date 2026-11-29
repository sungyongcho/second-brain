# Plan Rules

How plans, slices and owner TODO files describe and order work.

## Plans

A plan lives at `<owner>/plans/<plan>/<plan>.md` and is finished once every one of its slices is completed or cancelled. An owner's `TODO.md` lists every unfinished plan in its `order` field, in dependency order.

## Slices

A slice lives at `<owner>/plans/<plan>/slices/<slice>.md` with a `state` and the sections `Scope` and `Done When`. Once a slice leaves `planned`, it also records each transition under `State Changes`.

## Frozen Work

A started slice keeps its `Done When` text, and a finished slice never changes again except when Core rewrites a link to a moved note.

## Example

[[Projects/acme-api/plans/search-index/search-index|The search index plan]] has one planned slice.
