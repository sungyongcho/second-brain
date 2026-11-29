# Configuration Files

Where tools keep their configuration and how to keep secrets out of it.

## Layout

Each tool reads one TOML configuration file from its own directory under the user config path.

## Secrets

Tokens live in a separate file with mode 0600, never inside the main configuration.
