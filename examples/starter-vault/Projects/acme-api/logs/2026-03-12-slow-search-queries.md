# Slow Search Queries

Troubleshooting log for slow search responses on [[Projects/acme-api/acme-api|the Acme API]].

## Symptoms

Searches with a leading wildcard took several seconds once the table passed a million rows.

## Cause

The substring query scanned every row because no index can serve a leading wildcard.

## Outcome

Leading wildcards are rejected for now, and the search index plan replaces the substring query.
