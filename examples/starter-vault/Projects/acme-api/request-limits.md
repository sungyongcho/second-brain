# Request Limits

Rate and size limits the Acme API enforces on every client.

## Rate

Each API key may send 60 requests per minute; bursts above that receive HTTP 429 with a `Retry-After` header.

## Size

Request bodies over 1 MiB are refused with HTTP 413 before they reach the handler.
