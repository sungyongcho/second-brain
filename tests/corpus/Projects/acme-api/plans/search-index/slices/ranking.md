---
state: planned
depends_on:
  - '[[Projects/acme-api/plans/search-index/slices/tokenizer]]'
---
# Ranking

Slice that ranks search hits once the tokenizer exists.

## Scope

Weight title, summary and body columns and break ties by path.

## Done When

A fixed query set returns hits in the documented order.
