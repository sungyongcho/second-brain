# Embedding Pipeline

How the Acme API turns indexed passages into embedding vectors when vectors are enabled.

## Encoding

Each passage is encoded into a 384-dimension embedding and stored as a little-endian blob.

## Fallback

When no embeddings exist yet, search falls back to lexical and graph ranking.
