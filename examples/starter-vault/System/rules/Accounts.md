# Accounts Rules

How service accounts are recorded under `Accounts/`.

## Layout

Each account lives at `Accounts/<category>/<service>/<identifier>/account.md`.

## Sign-in

`login_method` describes how the account signs in. When it signs in through another provider, such as GitHub, Google, Apple ID or X, link that provider's account in `auth_account`.

## Secrets

Accounts name where credentials are kept and never hold the credentials themselves.
