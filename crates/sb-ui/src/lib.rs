//! Optional native-only loopback viewer (`second-brain ui`).
//!
//! Security contract:
//!
//! - The server binds a loopback address only ([`bind`] refuses anything outside
//!   `127.0.0.0/8`). On Linux each launch picks a random `127.x.y.z` ([`launch_host`]), so the
//!   browser keys the session cookie to an address no other local server uses: cookies carry no
//!   port (RFC 6265), and a cookie set for `127.0.0.1` reaches every server on `127.0.0.1`
//!   whatever its port. Elsewhere (macOS routes only `127.0.0.1` by default) the viewer binds
//!   `127.0.0.1` and that cross-port boundary remains, as `SECURITY.md` documents. Every route
//!   requires an exact `Host` of `<address>:<port>` (plus `localhost:<port>` on `127.0.0.1`).
//! - A single-use 256-bit bootstrap token is printed on a terminal or passed privately to the opener. `GET /auth?bootstrap=<token>`
//!   consumes it atomically (a replay gets `403`), sets an in-memory session cookie
//!   (`sb-ui-session`, `HttpOnly; SameSite=Strict; Path=/`) and answers `303 See Other` to
//!   `/proposals`, so the token leaves the address bar and the history.
//! - Every private route (`/`, `/proposals`, `/proposals/{id}`, `/status`, `/health`, `/audit`,
//!   `POST /proposals/{id}/approve`, `POST /proposals/{id}/reject`, `POST /audit/settings` and
//!   `POST /audit/run`) requires a session this process issued; unknown cookies, including those
//!   of other ports, get `403`.
//! - Every `POST` also requires an exact `Origin` and the session's CSRF token in the form.
//! - Every response carries `Cache-Control: no-store`, `Referrer-Policy: same-origin`,
//!   `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY` and a strict
//!   `Content-Security-Policy` with `frame-ancestors 'none'`; every dynamic string is
//!   HTML-escaped. No referrer leaves the viewer's origin. The policy is not `no-referrer`
//!   because a browser then sends `Origin: null` with the viewer's own forms, which the `Origin`
//!   check refuses.
//! - Approve and reject call the same Core proposal engine as the CLI (`Approved: ui`).
//! - `/health` lists every finding of `health` from the index-only view and writes nothing. Its
//!   query narrows the list (severity, kind, text, page) and never names a document; the lines
//!   it shows around a shared paragraph come from the index, for the places a finding of the
//!   same report names, as escaped plain text ([`health`]).
//! - `/audit` renders provider detection, safe audit settings, provider-pool controls and recent
//!   runs. `POST /audit/settings` accepts provider, model, effort, fast-mode, ultracode, scope and
//!   organize overrides; the provider routes manage the priority pool and model cache. Commands,
//!   extra arguments, timeouts and paths stay in `config.toml`. `POST /audit/run` starts one
//!   serialized background audit and holds off an `--until-empty` shutdown while it runs.
//!
//! The server lives behind the `server` feature (on by default). Without it the crate offers only
//! [`status`], [`health`] and [`html`], which the CLI's `status` command uses, and pulls in no
//! HTTP stack.

mod dashboard;
pub mod health;
pub mod html;
pub mod status;

#[cfg(feature = "server")]
mod server;
#[cfg(feature = "server")]
pub use server::*;
