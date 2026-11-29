# Tokenizer Outage Troubleshooting

Troubleshooting log for a failed index rebuild of [[Projects/acme-api/acme-api|the Acme API]].

## Symptoms

The rebuild stopped halfway and search returned no rows for any query.

## Cause

A malformed configuration value disabled the tokenizer, so every column stayed empty.

## Outcome

The configuration loader now validates tokenizer settings before the rebuild starts.
