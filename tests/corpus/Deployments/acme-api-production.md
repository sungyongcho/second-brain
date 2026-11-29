# Acme API Production

Production deployment of [[Projects/acme-api/acme-api|the Acme API]] on a single container host.

## Runtime

The container runs the release binary behind a reverse proxy on port 8443.

## Recovery

Rebuild the search index from the Vault when the container restarts on a new volume.
