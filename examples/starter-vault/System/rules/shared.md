# Shared Rules

Conventions that apply in every area of the Vault, on top of each area's own rules.

## Language

Write durable notes in English so search, links and agents work the same in every session. Converse in the owner's language and translate from English on request; do not keep a second translated copy of a note.

## Size

The soft limit is 8,000 characters per note and the hard limit is 16,000. Split a growing note by responsibility well before the hard limit, and move dated history into logs.

## Links

Link with full-path wikilinks such as [[Projects/acme-api/acme-api|the Acme API hub]], or with self-anchors such as [[#Size]]. A link to a missing note blocks the write.

## Duplication

Say each fact once and link to it from elsewhere. Two notes that share a paragraph are reported by `health` when 40 or more characters of it stand outside its wikilinks; a paragraph that only links elsewhere may repeat.

## Dates

Add a `verified` date only after checking a note against its source; `health` flags dates older than 90 days.
