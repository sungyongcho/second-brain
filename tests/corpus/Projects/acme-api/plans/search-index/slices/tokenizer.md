---
state: in_progress
---
# Tokenizer

Slice that builds the tokenizer feeding the Acme API search index.

## Scope

Split text into lowercase tokens, strip diacritics and apply Porter stemming.

## Done When

Unit tests prove that stemmed and prefix queries both find the expected rows.

## State Changes

Started after the plan was posted, because ranking depends on tokens.
