//! The loopback HTTP server (`server` feature). See the crate documentation for its contract.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::{Form, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use sb_core::config::Config;
use sb_core::metrics::{Client, Metrics, Transport};
use sb_core::proposals;
use sb_core::turn::{ApprovedVia, Core, CoreOptions, Outcome};
use serde::Deserialize;

use crate::{html, status};

/// The fallback loopback address (and the only one outside Linux).
pub const BIND_HOST: &str = "127.0.0.1";

/// The session cookie's name.
pub const SESSION_COOKIE: &str = "sb-ui-session";

/// The Content-Security-Policy of every response.
pub const CSP: &str = "default-src 'none'; style-src 'self'; script-src 'self'; font-src 'self'; \
    img-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'";

const FONT: &[u8] = include_bytes!("../assets/courier-prime-400.woff2");
const CSS: &[u8] = include_bytes!("../assets/app.css");
const JS: &[u8] = include_bytes!("../assets/app.js");
const FONT_LICENSE: &[u8] = include_bytes!("../assets/OFL.txt");

/// Why the viewer cannot start.
#[derive(Debug, thiserror::Error)]
pub enum UiError {
    #[error("the viewer binds a 127.0.0.0/8 loopback address only; refusing {0}")]
    NotLoopback(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// 256 random bits as 64 lower-case hex digits.
pub fn random_token() -> std::io::Result<String> {
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// The loopback address of one launch: on Linux a random `127.x.y.z` (never `127.0.0.1`), so the
/// browser's cookie jar keys the session to an address of this launch alone; elsewhere
/// [`BIND_HOST`].
pub fn launch_host() -> String {
    if !cfg!(target_os = "linux") {
        return BIND_HOST.to_owned();
    }
    let mut bytes = [0u8; 3];
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_err()
    {
        return BIND_HOST.to_owned();
    }
    // 127.1.0.1 to 127.254.255.254: off 127.0.0.0/16 and never a network or broadcast address.
    let a = 1 + bytes[0] % 254;
    let c = 1 + bytes[2] % 254;
    format!("127.{a}.{}.{c}", bytes[1])
}

/// Binds `host:port`, refusing anything outside `127.0.0.0/8` (port `0` picks a free port).
pub fn bind(host: &str, port: u16) -> Result<TcpListener, UiError> {
    let ip: Ipv4Addr = host
        .parse()
        .map_err(|_| UiError::NotLoopback(host.to_owned()))?;
    let octets = ip.octets();
    if !ip.is_loopback() || octets[1..] == [0, 0, 0] || octets[1..] == [255, 255, 255] {
        return Err(UiError::NotLoopback(host.to_owned()));
    }
    let listener = TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(ip, port)))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// The viewer's per-process state.
pub struct Ui {
    config: Config,
    git_env: Vec<(OsString, OsString)>,
    host: String,
    port: u16,
    bootstrap: Mutex<Option<String>>,
    /// Session token to CSRF token.
    sessions: Mutex<HashMap<String, String>>,
}

impl Ui {
    /// The state for a server on `127.0.0.1:<port>`, with its bootstrap token.
    pub fn new(config: Config, port: u16) -> std::io::Result<(Arc<Ui>, String)> {
        Ui::on_host(config, BIND_HOST, port)
    }

    /// The state for a server on `<host>:<port>`, with its bootstrap token.
    pub fn on_host(config: Config, host: &str, port: u16) -> std::io::Result<(Arc<Ui>, String)> {
        let token = random_token()?;
        Ok((
            Arc::new(Ui {
                config,
                git_env: Vec::new(),
                host: host.to_owned(),
                port,
                bootstrap: Mutex::new(Some(token.clone())),
                sessions: Mutex::new(HashMap::new()),
            }),
            token,
        ))
    }

    /// The same, with variables added to every Git command (tests).
    pub fn with_git_env(
        config: Config,
        port: u16,
        git_env: Vec<(OsString, OsString)>,
    ) -> std::io::Result<(Arc<Ui>, String)> {
        let (ui, token) = Ui::new(config, port)?;
        let mut ui = Arc::try_unwrap(ui).unwrap_or_else(|_| unreachable!("fresh Arc"));
        ui.git_env = git_env;
        Ok((Arc::new(ui), token))
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    /// The one-time URL printed at start.
    pub fn bootstrap_url(&self, token: &str) -> String {
        format!("http://{}:{}/auth?bootstrap={token}", self.host, self.port)
    }

    fn options(&self) -> Result<CoreOptions, String> {
        let mut opts = CoreOptions::from_config(&self.config).map_err(|e| e.to_string())?;
        opts.git_env = self.git_env.clone();
        Ok(opts)
    }

    /// The `Host` values this server answers: its own address, plus `localhost` when that
    /// address is `127.0.0.1`.
    fn hosts(&self) -> Vec<String> {
        let mut hosts = vec![format!("{}:{}", self.host, self.port)];
        if self.host == BIND_HOST {
            hosts.push(format!("localhost:{}", self.port));
        }
        hosts
    }

    fn origins(&self) -> Vec<String> {
        self.hosts()
            .into_iter()
            .map(|h| format!("http://{h}"))
            .collect()
    }

    /// The CSRF token of the request's session, if it names one this process issued.
    fn session(&self, headers: &HeaderMap) -> Option<String> {
        let sessions = self.sessions.lock().ok()?;
        for value in headers.get_all(header::COOKIE) {
            let Ok(text) = value.to_str() else { continue };
            for pair in text.split(';') {
                if let Some((name, token)) = pair.trim().split_once('=')
                    && name == SESSION_COOKIE
                    && let Some((_, csrf)) = sessions.iter().find(|(k, _)| same(k, token))
                {
                    return Some(csrf.clone());
                }
            }
        }
        None
    }

    fn record(&self, tool: &str, ok: bool, began: Instant) {
        if let Some(m) = Metrics::for_vault(&self.config.state_path, &self.config.vault_path) {
            m.record_call(Transport::Ui, Client::Ui, tool, ok, began.elapsed());
        }
    }
}

fn forbidden() -> Response {
    (
        StatusCode::FORBIDDEN,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "Forbidden\n",
    )
        .into_response()
}

fn html(status: StatusCode, body: String) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        body,
    )
        .into_response()
}

fn see_other(location: &str) -> Response {
    (StatusCode::SEE_OTHER, [(header::LOCATION, location)]).into_response()
}

/// Exact `Host` on every route, then the security headers on every response.
async fn guard(State(ui): State<Arc<Ui>>, request: Request, next: Next) -> Response {
    let host_ok = request
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|h| ui.hosts().iter().any(|want| want == h));
    let mut response = if host_ok {
        next.run(request).await
    } else {
        forbidden()
    };
    let h = response.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    // `same-origin`, not `no-referrer`: under `no-referrer` a browser sends `Origin: null` with
    // a form `POST` (Fetch, "append a request `Origin` header"), which the exact `Origin` check
    // of `post_allowed` refuses. Neither policy sends a referrer to another origin.
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    response
}

#[derive(Deserialize)]
struct AuthQuery {
    bootstrap: Option<String>,
}

async fn auth(State(ui): State<Arc<Ui>>, Query(q): Query<AuthQuery>) -> Response {
    let Some(given) = q.bootstrap else {
        return forbidden();
    };
    let consumed = {
        let Ok(mut slot) = ui.bootstrap.lock() else {
            return forbidden();
        };
        match slot.as_deref() {
            Some(token) if same(token, &given) => slot.take().is_some(),
            _ => false,
        }
    };
    if !consumed {
        return forbidden();
    }
    let (Ok(session), Ok(csrf)) = (random_token(), random_token()) else {
        return forbidden();
    };
    if let Ok(mut sessions) = ui.sessions.lock() {
        sessions.insert(session.clone(), csrf);
    } else {
        return forbidden();
    }
    let mut response = see_other("/proposals");
    if let Ok(cookie) = HeaderValue::from_str(&format!(
        "{SESSION_COOKIE}={session}; HttpOnly; SameSite=Strict; Path=/"
    )) {
        response.headers_mut().insert(header::SET_COOKIE, cookie);
    }
    response
}

async fn index(State(ui): State<Arc<Ui>>, headers: HeaderMap) -> Response {
    match ui.session(&headers) {
        Some(_) => see_other("/proposals"),
        None => forbidden(),
    }
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(work).await.ok()
}

async fn proposals_page(State(ui): State<Arc<Ui>>, headers: HeaderMap) -> Response {
    let Some(csrf) = ui.session(&headers) else {
        return forbidden();
    };
    let began = Instant::now();
    let worker = ui.clone();
    let listed = blocking(move || -> Result<Vec<proposals::Proposal>, String> {
        let core = Core::open(worker.options()?).map_err(|e| e.to_string())?;
        let ids = proposals::list_proposals(&core, true).map_err(|e| e.to_string())?;
        let mut full = Vec::new();
        for p in ids {
            if let Ok(Ok(found)) = proposals::get_proposal(&core, &p.request_id) {
                full.push(found);
            }
        }
        Ok(full)
    })
    .await;
    let now = sb_core::session::now();
    match listed {
        Some(Ok(list)) => {
            ui.record("proposals", true, began);
            html(StatusCode::OK, html::proposals_page(&list, &csrf, now))
        }
        Some(Err(e)) => {
            ui.record("proposals", false, began);
            html(
                StatusCode::INTERNAL_SERVER_ERROR,
                html::result_page("Proposals unavailable", false, &e),
            )
        }
        None => html(
            StatusCode::INTERNAL_SERVER_ERROR,
            html::result_page("Proposals unavailable", false, "the worker failed"),
        ),
    }
}

async fn status_page(State(ui): State<Arc<Ui>>, headers: HeaderMap) -> Response {
    if ui.session(&headers).is_none() {
        return forbidden();
    }
    let began = Instant::now();
    let worker = ui.clone();
    let report = blocking(move || -> Result<status::StatusReport, String> {
        let opts = worker.options()?;
        status::collect(&worker.config, &opts, sb_core::session::now()).map_err(|e| e.to_string())
    })
    .await;
    match report {
        Some(Ok(report)) => {
            ui.record("status", true, began);
            html(StatusCode::OK, html::status_page(&report))
        }
        Some(Err(e)) => {
            ui.record("status", false, began);
            html(
                StatusCode::INTERNAL_SERVER_ERROR,
                html::result_page("Status unavailable", false, &e),
            )
        }
        None => html(
            StatusCode::INTERNAL_SERVER_ERROR,
            html::result_page("Status unavailable", false, "the worker failed"),
        ),
    }
}

/// The session's CSRF token when the request is an authenticated `POST` from an allowed origin.
fn post_allowed(ui: &Ui, headers: &HeaderMap, form_csrf: &str) -> bool {
    let origin_ok = headers
        .get(header::ORIGIN)
        .and_then(|o| o.to_str().ok())
        .is_some_and(|o| ui.origins().iter().any(|want| want == o));
    origin_ok
        && ui
            .session(headers)
            .is_some_and(|csrf| same(&csrf, form_csrf))
}

#[derive(Deserialize)]
struct ApproveForm {
    #[serde(default)]
    csrf: String,
}

#[derive(Deserialize)]
struct RejectForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    reason: String,
}

async fn approve(
    State(ui): State<Arc<Ui>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Form(form): Form<ApproveForm>,
) -> Response {
    if !post_allowed(&ui, &headers, &form.csrf) {
        return forbidden();
    }
    let began = Instant::now();
    let worker = ui.clone();
    let done = blocking(move || -> Result<Outcome, String> {
        let core = Core::open(worker.options()?).map_err(|e| e.to_string())?;
        proposals::approve_proposal(&core, &id, ApprovedVia::Ui).map_err(|e| e.to_string())
    })
    .await;
    match done {
        Some(Ok(Outcome::Committed(r))) => {
            ui.record("approve", true, began);
            html(
                StatusCode::OK,
                html::result_page(
                    "Approved",
                    true,
                    &format!(
                        "Proposal {} committed as {} ({}).",
                        r.request_id,
                        r.commit_sha,
                        html::count(r.changed_paths.len(), "path", "paths")
                    ),
                ),
            )
        }
        Some(Ok(Outcome::Refused(r))) => {
            ui.record("approve", false, began);
            html(
                StatusCode::CONFLICT,
                html::result_page(
                    "Not approved",
                    false,
                    &format!("{}: {} {}", r.code.as_str(), r.detail, r.next_step),
                ),
            )
        }
        Some(Err(e)) => {
            ui.record("approve", false, began);
            html(
                StatusCode::INTERNAL_SERVER_ERROR,
                html::result_page("Not approved", false, &e),
            )
        }
        None => html(
            StatusCode::INTERNAL_SERVER_ERROR,
            html::result_page("Not approved", false, "the worker failed"),
        ),
    }
}

async fn reject(
    State(ui): State<Arc<Ui>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Form(form): Form<RejectForm>,
) -> Response {
    if !post_allowed(&ui, &headers, &form.csrf) {
        return forbidden();
    }
    let began = Instant::now();
    let worker = ui.clone();
    let reason = form.reason;
    let done = blocking(
        move || -> Result<Result<proposals::Proposal, String>, String> {
            let core = Core::open(worker.options()?).map_err(|e| e.to_string())?;
            match proposals::reject_proposal(&core, &id, &reason) {
                Ok(Ok(p)) => Ok(Ok(p)),
                Ok(Err(r)) => Ok(Err(format!("{}: {}", r.code.as_str(), r.detail))),
                Err(e) => Ok(Err(e.to_string())),
            }
        },
    )
    .await;
    match done {
        Some(Ok(Ok(p))) => {
            ui.record("reject", true, began);
            html(
                StatusCode::OK,
                html::result_page(
                    "Rejected",
                    true,
                    &format!("Proposal {} was rejected.", p.request_id),
                ),
            )
        }
        Some(Ok(Err(detail))) | Some(Err(detail)) => {
            ui.record("reject", false, began);
            html(
                StatusCode::CONFLICT,
                html::result_page("Not rejected", false, &detail),
            )
        }
        None => html(
            StatusCode::INTERNAL_SERVER_ERROR,
            html::result_page("Not rejected", false, "the worker failed"),
        ),
    }
}

fn asset(content_type: &'static str, bytes: &'static [u8]) -> Response {
    ([(header::CONTENT_TYPE, content_type)], Body::from(bytes)).into_response()
}

async fn fallback(method: Method) -> Response {
    if method == Method::GET || method == Method::HEAD {
        (StatusCode::NOT_FOUND, "Not found\n").into_response()
    } else {
        forbidden()
    }
}

/// The viewer's routes.
pub fn router(ui: Arc<Ui>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/auth", get(auth))
        .route("/proposals", get(proposals_page))
        .route("/status", get(status_page))
        .route("/proposals/{id}/approve", post(approve))
        .route("/proposals/{id}/reject", post(reject))
        .route(
            "/static/app.css",
            get(|| async { asset("text/css; charset=utf-8", CSS) }),
        )
        .route(
            "/static/app.js",
            get(|| async { asset("text/javascript; charset=utf-8", JS) }),
        )
        .route(
            "/static/courier-prime-400.woff2",
            get(|| async { asset("font/woff2", FONT) }),
        )
        .route(
            "/static/OFL.txt",
            get(|| async { asset("text/plain; charset=utf-8", FONT_LICENSE) }),
        )
        .fallback(fallback)
        .layer(middleware::from_fn_with_state(ui.clone(), guard))
        .with_state(ui)
}

/// Serves on `listener` until Ctrl-C (or `shutdown` resolves).
pub async fn serve(
    listener: TcpListener,
    ui: Arc<Ui>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::from_std(listener)?;
    axum::serve(listener, router(ui))
        .with_graceful_shutdown(shutdown)
        .await
}

/// Binds the per-launch loopback address ([`launch_host`], or `bind_host` when given; falling
/// back to `127.0.0.1` when the per-launch address cannot be bound), prints the one-time URL to
/// `out`, optionally opens it, and serves until Ctrl-C.
pub fn run(
    config: Config,
    bind_host: Option<&str>,
    port: u16,
    open: bool,
    out: &mut dyn std::io::Write,
) -> Result<(), UiError> {
    let (host, listener) = match bind_host {
        Some(host) => (host.to_owned(), bind(host, port)?),
        None => {
            let host = launch_host();
            match bind(&host, port) {
                Ok(listener) => (host, listener),
                Err(UiError::Io(_)) if host != BIND_HOST => {
                    (BIND_HOST.to_owned(), bind(BIND_HOST, port)?)
                }
                Err(e) => return Err(e),
            }
        }
    };
    let port = listener.local_addr()?.port();
    let (ui, token) = Ui::on_host(config, &host, port)?;
    let url = ui.bootstrap_url(&token);
    writeln!(
        out,
        "Second Brain viewer on http://{host}:{port}\nOpen this one-time link (it works once):\n{url}\nPress Ctrl-C to stop."
    )?;
    out.flush()?;
    if open {
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let _ = std::process::Command::new(opener)
            .arg(&url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(serve(listener, ui, async {
        let _ = tokio::signal::ctrl_c().await;
    }))?;
    // Let in-flight blocking work finish briefly.
    runtime.shutdown_timeout(Duration::from_secs(2));
    Ok(())
}
