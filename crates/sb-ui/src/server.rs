//! The loopback HTTP server (`server` feature). See the crate documentation for its contract.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::OsString;
use std::io::{self, Read};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Form, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use sb_core::audit::{self, AuditRunRequest};
use sb_core::config::Config;
use sb_core::metrics::{CallOutcome, Client, Metrics, Transport};
use sb_core::organize;
use sb_core::proposals;
use sb_core::turn::{ApprovedVia, Core, CoreOptions, Outcome};
use serde::Deserialize;

use crate::{health, html, status};

/// The fallback loopback address (and the only one outside Linux).
pub const BIND_HOST: &str = "127.0.0.1";

/// The session cookie's name.
pub const SESSION_COOKIE: &str = "sb-ui-session";

/// The Content-Security-Policy of every response.
pub const CSP: &str = "default-src 'none'; style-src 'self'; script-src 'self'; font-src 'self'; \
    img-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'";

const EMPTY_GRACE: Duration = Duration::from_secs(5);
/// How long a window may take to close after SIGTERM before it is killed: a browser saves its
/// profile on the way out, and a killed one may offer to restore its pages on the next start.
const WINDOW_GRACE: Duration = Duration::from_secs(5);

const FONT: &[u8] = include_bytes!("../assets/courier-prime-400.woff2");
const LOGO: &[u8] = include_bytes!("../../../assets/logo.svg");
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
    config_path: Option<PathBuf>,
    git_env: Vec<(OsString, OsString)>,
    audit_env: audit::AuditEnv,
    audit_admission: tokio::sync::Mutex<()>,
    audit_in_flight: Arc<AtomicBool>,
    audit_worker: Mutex<Option<tokio::task::JoinHandle<()>>>,
    last_audit_error: Mutex<Option<String>>,
    host: String,
    port: u16,
    empty_grace: Option<Duration>,
    deadline: Mutex<Option<Instant>>,
    queue_check: tokio::sync::Mutex<()>,
    notices: Mutex<VecDeque<(String, html::Notice)>>,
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
                config_path: None,
                git_env: Vec::new(),
                audit_env: audit::AuditEnv::from_process(),
                audit_admission: tokio::sync::Mutex::new(()),
                audit_in_flight: Arc::new(AtomicBool::new(false)),
                audit_worker: Mutex::new(None),
                last_audit_error: Mutex::new(None),
                host: host.to_owned(),
                port,
                empty_grace: None,
                deadline: Mutex::new(None),
                queue_check: tokio::sync::Mutex::new(()),
                notices: Mutex::default(),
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

    /// The same, with an isolated provider-discovery environment (tests).
    #[doc(hidden)]
    pub fn with_audit_env(
        config: Config,
        port: u16,
        git_env: Vec<(OsString, OsString)>,
        audit_env: audit::AuditEnv,
    ) -> std::io::Result<(Arc<Ui>, String)> {
        let (ui, token) = Ui::with_git_env(config, port, git_env)?;
        let mut ui = Arc::try_unwrap(ui).unwrap_or_else(|_| unreachable!("fresh Arc"));
        ui.audit_env = audit_env;
        Ok((Arc::new(ui), token))
    }

    /// Enable automatic shutdown after this grace period with an empty approval queue.
    pub fn until_empty(&mut self, grace: Duration) {
        self.empty_grace = Some(grace);
    }

    /// The configuration file audits pass to their provider subprocess, when one was loaded.
    pub fn set_config_path(&mut self, path: Option<PathBuf>) {
        self.config_path = path;
    }

    fn audit_running(&self) -> bool {
        self.audit_in_flight.load(Ordering::Acquire)
            || sb_core::audit::is_running(&self.config.state_path)
    }

    fn tracked_audit_active(&self) -> bool {
        let mut worker = self
            .audit_worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if worker.as_ref().is_some_and(|handle| handle.is_finished()) {
            *worker = None;
        }
        worker.is_some()
    }

    fn take_audit_worker(&self) -> Option<tokio::task::JoinHandle<()>> {
        self.audit_worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    fn cancel_deadline(&self) {
        *self.deadline.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    fn countdown(&self) -> html::Countdown {
        if self.empty_grace.is_none() {
            return html::Countdown::Disabled;
        }
        match *self.deadline.lock().unwrap_or_else(PoisonError::into_inner) {
            None => html::Countdown::Waiting,
            Some(end) => html::Countdown::Closing(
                end.saturating_duration_since(Instant::now()).as_millis() as u64,
            ),
        }
    }

    async fn refresh_deadline(self: &Arc<Self>) -> Option<Instant> {
        let grace = self.empty_grace?;
        let ui = self.clone();
        // Serialize checks without holding the rendering lock during disk access.
        let _check = self.queue_check.lock().await;
        let _admission = self.audit_admission.lock().await;
        blocking(move || {
            let pending = ui.options().and_then(|opts| {
                let core = Core::open(opts).map_err(|e| e.to_string())?;
                proposals::list_proposals(&core, true).map_err(|e| e.to_string())
            });
            let audit_running = ui.audit_running();
            let queue_empty = pending.is_ok_and(|queue| queue.is_empty());
            let mut deadline = ui.deadline.lock().unwrap_or_else(PoisonError::into_inner);
            if !audit_running && queue_empty && !ui.audit_running() {
                deadline.get_or_insert_with(|| Instant::now() + grace);
            } else {
                *deadline = None;
            }
            *deadline
        })
        .await
        .flatten()
    }

    async fn wait_until_empty(self: Arc<Self>, mut deadline: Option<Instant>) {
        loop {
            let poll = Duration::from_secs(1);
            let delay = match deadline {
                Some(end) => {
                    let left = end.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        let _admission = self.audit_admission.lock().await;
                        let ui = self.clone();
                        let running = blocking(move || ui.audit_running()).await.unwrap_or(false);
                        if !running {
                            return;
                        }
                        deadline = None;
                        continue;
                    }
                    left.min(poll)
                }
                None => poll,
            };
            tokio::time::sleep(delay).await;
            deadline = self.refresh_deadline().await;
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    /// The one-time URL for the terminal or the configured opener.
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
            let outcome = if ok {
                CallOutcome::Ok
            } else {
                CallOutcome::Error(String::new())
            };
            m.record_call(Transport::Ui, Client::Ui, tool, &outcome, began.elapsed());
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

#[derive(Deserialize)]
struct ReviewQuery {
    notice: Option<String>,
    #[serde(default)]
    missing: bool,
}

async fn proposals_page(
    State(ui): State<Arc<Ui>>,
    headers: HeaderMap,
    Query(query): Query<ReviewQuery>,
) -> Response {
    review(ui, headers, None, query).await
}

async fn proposal_page(
    State(ui): State<Arc<Ui>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(query): Query<ReviewQuery>,
) -> Response {
    review(ui, headers, Some(id), query).await
}

async fn review(
    ui: Arc<Ui>,
    headers: HeaderMap,
    id: Option<String>,
    query: ReviewQuery,
) -> Response {
    let Some(csrf) = ui.session(&headers) else {
        return forbidden();
    };
    let began = Instant::now();
    let worker = ui.clone();
    let loaded = blocking(move || -> Result<_, String> {
        let core = Core::open(worker.options()?).map_err(|e| e.to_string())?;
        let mut queue = proposals::list_proposals(&core, true).map_err(|e| e.to_string())?;
        let mut index = None;
        let marked = |list: &mut [proposals::Proposal]| {
            proposals::mark_outdated(&core, list).map_err(|e| e.to_string())
        };
        if let Some(id) = id {
            let Some(i) = queue.iter().position(|p| p.request_id == id) else {
                return Ok(None);
            };
            match proposals::get_proposal(&core, &id).map_err(|e| e.to_string())? {
                Ok(p) if p.state == "pending" && p.request_id == id => queue[i] = p,
                _ => return Ok(None),
            }
            marked(&mut queue[i..=i])?;
            index = Some(i);
        } else {
            marked(&mut queue)?;
        }
        Ok(Some((queue, index)))
    })
    .await
    .unwrap_or_else(|| Err("the worker failed".into()));
    ui.record("proposals", loaded.is_ok(), began);
    match loaded {
        Ok(Some((queue, index))) => {
            let notices = ui.notices.lock().unwrap_or_else(PoisonError::into_inner);
            let notice = notices
                .iter()
                .find(|(key, _)| Some(key) == query.notice.as_ref())
                .map(|(_, n)| n);
            let now = sb_core::session::now();
            let body = match index {
                Some(i) => html::proposal_page(&queue, i, &csrf, now, notice, ui.countdown()),
                None => html::proposals_page(&queue, now, notice, query.missing, ui.countdown()),
            };
            html(StatusCode::OK, body)
        }
        Ok(None) => {
            let destination = query.notice.and_then(|key| {
                ui.notices
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .any(|(k, _)| k == &key)
                    .then(|| format!("/proposals?notice={key}&missing=true"))
            });
            see_other(destination.as_deref().unwrap_or("/proposals?missing=true"))
        }
        Err(e) => html(
            StatusCode::INTERNAL_SERVER_ERROR,
            html::result_page("Proposals unavailable", false, &e, ui.countdown()),
        ),
    }
}

async fn status_page(State(ui): State<Arc<Ui>>, headers: HeaderMap) -> Response {
    if ui.session(&headers).is_none() {
        return forbidden();
    }
    let began = Instant::now();
    let worker = ui.clone();
    let now = sb_core::session::now();
    let report = blocking(move || -> Result<status::StatusReport, String> {
        let opts = worker.options()?;
        status::collect(&worker.config, &opts, now).map_err(|e| e.to_string())
    })
    .await;
    match report {
        Some(Ok(report)) => {
            ui.record("status", true, began);
            html(
                StatusCode::OK,
                html::status_page(&report, now, ui.countdown()),
            )
        }
        Some(Err(e)) => {
            ui.record("status", false, began);
            html(
                StatusCode::INTERNAL_SERVER_ERROR,
                html::result_page("Status unavailable", false, &e, ui.countdown()),
            )
        }
        None => html(
            StatusCode::INTERNAL_SERVER_ERROR,
            html::result_page(
                "Status unavailable",
                false,
                "the worker failed",
                ui.countdown(),
            ),
        ),
    }
}

#[derive(Deserialize)]
struct HealthQuery {
    severity: Option<String>,
    kind: Option<String>,
    q: Option<String>,
    page: Option<String>,
}

/// `GET /health`: the findings of the index-only view. Like `GET /audit` it writes nothing, so
/// it records no usage either. A query that cannot be read shows the whole list.
async fn health_page(
    State(ui): State<Arc<Ui>>,
    headers: HeaderMap,
    query: Result<Query<HealthQuery>, QueryRejection>,
) -> Response {
    if ui.session(&headers).is_none() {
        return forbidden();
    }
    let filter = match &query {
        Ok(Query(q)) => health::Filter::parse(
            q.severity.as_deref(),
            q.kind.as_deref(),
            q.q.as_deref(),
            q.page.as_deref(),
        ),
        Err(_) => health::Filter::parse(None, None, None, None),
    };
    let worker = ui.clone();
    let now = sb_core::session::now();
    let page = blocking(move || -> Result<health::HealthPage, String> {
        let opts = worker.options()?;
        health::collect(&worker.config, &opts, filter, now).map_err(|e| e.to_string())
    })
    .await
    .unwrap_or_else(|| Err("the worker failed".into()));
    match page {
        Ok(page) => html(StatusCode::OK, html::health_page(&page, ui.countdown())),
        Err(e) => html(
            StatusCode::INTERNAL_SERVER_ERROR,
            html::health_unavailable_page(&e, ui.countdown()),
        ),
    }
}

#[derive(Deserialize)]
struct AuditQuery {
    notice: Option<String>,
    page: Option<String>,
    models: Option<String>,
}

async fn audit_page(
    State(ui): State<Arc<Ui>>,
    headers: HeaderMap,
    Query(query): Query<AuditQuery>,
) -> Response {
    let Some(csrf) = ui.session(&headers) else {
        return forbidden();
    };
    let page = query
        .page
        .as_deref()
        .and_then(|n| n.parse().ok())
        .unwrap_or(1);
    let worker = ui.clone();
    let loaded = blocking(move || -> Result<_, String> {
        let settings =
            audit::load_settings(&worker.config.state_path).map_err(|e| e.to_string())?;
        let detected = audit::detect_providers_with_env(&worker.config, &worker.audit_env);
        let active_providers = audit::active_providers(&worker.config, &settings, &detected);
        let models_cache = audit::load_models_cache(&worker.config.state_path).unwrap_or_default();
        let catalogs = audit::discover_provider_catalogs_with_cache_and_env(
            &worker.config,
            &settings,
            &detected,
            &models_cache,
            &worker.audit_env,
        );
        let (effective, auto_target) =
            audit::resolve_display_settings(&worker.config, &settings, &detected);
        let watermark =
            audit::load_watermark(&worker.config.state_path).map_err(|e| e.to_string())?;
        let history = audit::load_run_history(&worker.config.state_path, usize::MAX)
            .map_err(|e| e.to_string())?;
        let view = sb_core::view::open_index_only(
            &worker.config.vault_path,
            &worker.config.state_path,
            Default::default(),
        )
        .map_err(|e| e.to_string())?;
        let mut proposal_states = BTreeMap::new();
        if let Some(state) = &view.state {
            let visible = html::RunPage::new(&history.runs, page);
            for id in visible.rows.iter().flat_map(|run| &run.proposals_created) {
                if let Some(status) = proposals::state_of(state, id).map_err(|e| e.to_string())? {
                    proposal_states.insert(id.clone(), status);
                }
            }
        }
        let running = worker.audit_running();
        let settings_for_index = sb_core::view::Settings::from_config(&worker.config);
        let organize_report = view.search().ok().and_then(|search| {
            organize::analyze_vault(
                search,
                organize::OrganizeOptions::from_settings(&settings_for_index),
                None,
            )
            .ok()
        });
        Ok((
            detected,
            settings,
            effective,
            active_providers,
            catalogs,
            models_cache.refreshed_at,
            auto_target,
            watermark,
            history,
            proposal_states,
            running,
            organize_report,
        ))
    })
    .await
    .unwrap_or_else(|| Err("the worker failed".into()));
    match loaded {
        Ok((
            detected,
            settings,
            effective,
            active_providers,
            catalogs,
            models_refreshed_at,
            auto_target,
            watermark,
            history,
            proposal_states,
            running,
            organize_report,
        )) => {
            let notices = ui.notices.lock().unwrap_or_else(PoisonError::into_inner);
            let notice = notices
                .iter()
                .find(|(key, _)| Some(key) == query.notice.as_ref())
                .map(|(_, n)| n);
            let body = html::audit_page(html::AuditView {
                csrf: &csrf,
                notice,
                detected: &detected,
                overrides: &settings,
                effective: &effective,
                active_providers: &active_providers,
                catalogs: &catalogs,
                show_all_models: query.models.as_deref() == Some("all"),
                models_refreshed_at: models_refreshed_at.as_deref(),
                auto_target: auto_target.as_deref(),
                configured_model: ui.config.audit.model.as_deref(),
                configured_effort: ui.config.audit.effort.as_deref(),
                configured_fast: ui.config.audit.fast,
                configured_ultracode: ui.config.audit.ultracode,
                configured_providers: &ui.config.audit.providers,
                configured_enabled_providers: ui.config.audit.enabled_providers.is_some(),
                configured_organize: ui.config.audit.organize,
                watermark: &watermark,
                runs: html::RunPage::new(&history.runs, page),
                unreadable_runs: &history.unreadable,
                last_error: ui
                    .last_audit_error
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone(),
                proposal_states: &proposal_states,
                organize_report,
                running,
                countdown: ui.countdown(),
            });
            html(StatusCode::OK, body)
        }
        Err(e) => html(
            StatusCode::INTERNAL_SERVER_ERROR,
            html::result_page("Audit unavailable", false, &e, ui.countdown()),
        ),
    }
}

fn store_notice(ui: &Ui, notice: html::Notice) -> Option<String> {
    let key = random_token().ok()?;
    let mut notices = ui.notices.lock().unwrap_or_else(PoisonError::into_inner);
    if notices.len() == 64 {
        notices.pop_front();
    }
    notices.push_back((key.clone(), notice));
    Some(key)
}

fn redirect_with_notice(ui: &Ui, path: &str, notice: html::Notice) -> Response {
    let Some(key) = store_notice(ui, notice) else {
        return html(
            StatusCode::INTERNAL_SERVER_ERROR,
            html::result_page(
                "Audit unavailable",
                false,
                "Could not prepare the confirmation.",
                ui.countdown(),
            ),
        );
    };
    see_other(&format!("{path}?notice={key}"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuditSettingsForm {
    #[serde(default)]
    csrf: String,
    displayed: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    custom_model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    fast: Option<String>,
    #[serde(default)]
    ultracode: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    organize: Option<String>,
}

fn nonempty_trimmed(text: &str) -> Option<String> {
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn merge_field<T: PartialEq>(
    current: &mut Option<T>,
    submitted: Option<Option<T>>,
    displayed: Option<&Option<T>>,
) -> bool {
    let Some(value) = submitted else {
        return false;
    };
    let changed = displayed != Some(&value);
    if changed {
        *current = value;
    }
    changed
}

fn parse_tristate_form(name: &str, value: Option<String>) -> Result<Option<Option<bool>>, String> {
    match value.as_deref() {
        None => Ok(None),
        Some("") => Ok(Some(None)),
        Some("true") | Some("on") => Ok(Some(Some(true))),
        Some("false") | Some("off") => Ok(Some(Some(false))),
        Some(other) => Err(format!(
            "{name} must be true, on, false, off, or empty, not {other:?}"
        )),
    }
}

fn clear_top_level_after_concrete_save<T: PartialEq>(
    current: &mut Option<T>,
    displayed: Option<&Option<T>>,
    changed: bool,
    provider_transition: bool,
) {
    if changed
        || (provider_transition
            && displayed.is_some_and(|displayed| current.as_ref() == displayed.as_ref()))
    {
        *current = None;
    }
}

async fn audit_settings(
    State(ui): State<Arc<Ui>>,
    headers: HeaderMap,
    Form(form): Form<AuditSettingsForm>,
) -> Response {
    if !post_allowed(&ui, &headers, &form.csrf) {
        return forbidden();
    }
    let began = Instant::now();
    let AuditSettingsForm {
        displayed,
        provider,
        model,
        custom_model,
        effort,
        fast,
        ultracode,
        scope,
        organize,
        ..
    } = form;
    let parsed = (|| {
        let model_override = if model.as_deref().map(str::trim) == Some("__custom__") {
            let Some(custom) = custom_model.as_deref().and_then(nonempty_trimmed) else {
                return Err("Custom model ID cannot be empty.".to_owned());
            };
            Some(Some(custom))
        } else {
            model.as_deref().map(nonempty_trimmed)
        };
        Ok((
            model_override,
            effort.as_deref().map(nonempty_trimmed),
            parse_tristate_form("fast", fast)?,
            parse_tristate_form("ultracode", ultracode)?,
            parse_tristate_form("organize", organize)?,
        ))
    })();
    let (model_override, effort_override, fast_override, ultracode_override, organize_override) =
        match parsed {
            Ok(values) => values,
            Err(message) => {
                ui.record("audit_settings", false, began);
                return redirect_with_notice(
                    &ui,
                    "/audit",
                    html::Notice {
                        ok: false,
                        message: format!("Could not save audit settings. {message}"),
                    },
                );
            }
        };
    let submitted_provider = provider.as_deref().map(str::trim).map(str::to_owned);
    let worker = ui.clone();
    let saved = blocking(move || {
        let displayed = displayed
            .as_deref()
            .map(serde_json::from_str::<audit::AuditSettings>)
            .transpose()
            .map_err(|e| format!("Invalid displayed settings. {e}"))?;
        let displayed = displayed.as_ref();
        audit::update_settings(&worker.config.state_path, &worker.config, |settings| {
            let displayed_provider = displayed.and_then(|settings| settings.provider.as_deref());
            let form_provider = submitted_provider
                .as_deref()
                .or(displayed_provider)
                .unwrap_or(&worker.config.audit.provider)
                .to_owned();
            let provider_transition = submitted_provider
                .as_deref()
                .is_some_and(|submitted| Some(submitted) != displayed_provider);
            merge_field(
                &mut settings.provider,
                submitted_provider.clone().map(Some),
                displayed.map(|s| &s.provider),
            );
            merge_field(
                &mut settings.scope,
                scope.map(|s| Some(s.trim().to_owned())),
                displayed.map(|s| &s.scope),
            );
            merge_field(
                &mut settings.organize,
                organize_override,
                displayed.map(|s| &s.organize),
            );
            if form_provider == "auto" {
                merge_field(
                    &mut settings.model,
                    model_override,
                    displayed.map(|s| &s.model),
                );
                merge_field(
                    &mut settings.effort,
                    effort_override,
                    displayed.map(|s| &s.effort),
                );
                merge_field(
                    &mut settings.fast,
                    fast_override,
                    displayed.map(|s| &s.fast),
                );
                merge_field(
                    &mut settings.ultracode,
                    ultracode_override,
                    displayed.map(|s| &s.ultracode),
                );
            } else {
                let empty_provider_settings = audit::ProviderSettings::default();
                let displayed_for_provider = displayed.map(|settings| {
                    settings
                        .provider_settings
                        .get(&form_provider)
                        .unwrap_or(&empty_provider_settings)
                });
                let (model_changed, effort_changed, fast_changed, ultracode_changed);
                {
                    let entry = settings
                        .provider_settings
                        .entry(form_provider.clone())
                        .or_default();
                    model_changed = merge_field(
                        &mut entry.model,
                        model_override,
                        displayed_for_provider.map(|s| &s.model),
                    );
                    effort_changed = merge_field(
                        &mut entry.effort,
                        effort_override,
                        displayed_for_provider.map(|s| &s.effort),
                    );
                    fast_changed = merge_field(
                        &mut entry.fast,
                        fast_override,
                        displayed_for_provider.map(|s| &s.fast),
                    );
                    ultracode_changed = merge_field(
                        &mut entry.ultracode,
                        ultracode_override,
                        displayed_for_provider.map(|s| &s.ultracode),
                    );
                }
                clear_top_level_after_concrete_save(
                    &mut settings.model,
                    displayed.map(|settings| &settings.model),
                    model_changed,
                    provider_transition,
                );
                clear_top_level_after_concrete_save(
                    &mut settings.effort,
                    displayed.map(|settings| &settings.effort),
                    effort_changed,
                    provider_transition,
                );
                clear_top_level_after_concrete_save(
                    &mut settings.fast,
                    displayed.map(|settings| &settings.fast),
                    fast_changed,
                    provider_transition,
                );
                clear_top_level_after_concrete_save(
                    &mut settings.ultracode,
                    displayed.map(|settings| &settings.ultracode),
                    ultracode_changed,
                    provider_transition,
                );
            }
        })
        .map_err(|e| e.to_string())
    })
    .await
    .unwrap_or_else(|| Err("the worker failed".into()));
    let notice = match saved {
        Ok(_) => html::Notice {
            ok: true,
            message: "Audit settings saved.".to_owned(),
        },
        Err(error) => html::Notice {
            ok: false,
            message: format!(
                "Could not save audit settings. {}",
                audit::redact_home_paths(&error)
            ),
        },
    };
    ui.record("audit_settings", notice.ok, began);
    redirect_with_notice(&ui, "/audit", notice)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuditProviderForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    provider: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuditProviderMoveForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    direction: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuditProviderActionForm {
    #[serde(default)]
    csrf: String,
}

async fn audit_provider_action(
    ui: Arc<Ui>,
    tool: &'static str,
    began: Instant,
    success: &'static str,
    failure: &'static str,
    action: impl FnOnce() -> Result<Option<String>, String> + Send + 'static,
) -> Response {
    let outcome = blocking(action)
        .await
        .unwrap_or_else(|| Err("the worker failed".to_owned()));
    let notice = match outcome {
        Ok(warning) => html::Notice {
            ok: true,
            message: warning.unwrap_or_else(|| success.to_owned()),
        },
        Err(error) => html::Notice {
            ok: false,
            message: format!("{failure} {}", audit::redact_home_paths(&error)),
        },
    };
    ui.record(tool, notice.ok, began);
    redirect_with_notice(&ui, "/audit", notice)
}

async fn audit_provider_add(
    State(ui): State<Arc<Ui>>,
    headers: HeaderMap,
    Form(form): Form<AuditProviderForm>,
) -> Response {
    if !post_allowed(&ui, &headers, &form.csrf) {
        return forbidden();
    }
    let began = Instant::now();
    let provider = form.provider.trim().to_owned();
    let worker = ui.clone();
    audit_provider_action(
        ui,
        "audit_provider_add",
        began,
        "Audit provider added.",
        "Could not add audit provider.",
        move || {
            audit::add_enabled_provider(&worker.config.state_path, &worker.config, &provider)
                .map(|_| None)
                .map_err(|e| e.to_string())
        },
    )
    .await
}

async fn audit_provider_remove(
    State(ui): State<Arc<Ui>>,
    headers: HeaderMap,
    Form(form): Form<AuditProviderForm>,
) -> Response {
    if !post_allowed(&ui, &headers, &form.csrf) {
        return forbidden();
    }
    let began = Instant::now();
    let provider = form.provider.trim().to_owned();
    let worker = ui.clone();
    audit_provider_action(
        ui,
        "audit_provider_remove",
        began,
        "Audit provider removed.",
        "Could not remove audit provider.",
        move || {
            audit::remove_enabled_provider(&worker.config.state_path, &worker.config, &provider)
                .map(|_| None)
                .map_err(|e| e.to_string())
        },
    )
    .await
}

async fn audit_provider_move(
    State(ui): State<Arc<Ui>>,
    headers: HeaderMap,
    Form(form): Form<AuditProviderMoveForm>,
) -> Response {
    if !post_allowed(&ui, &headers, &form.csrf) {
        return forbidden();
    }
    let began = Instant::now();
    let provider = form.provider.trim().to_owned();
    let direction = form.direction.trim().to_owned();
    let up = match direction.as_str() {
        "up" => true,
        "down" => false,
        other => {
            ui.record("audit_provider_move", false, began);
            return redirect_with_notice(
                &ui,
                "/audit",
                html::Notice {
                    ok: false,
                    message: format!(
                        "Could not move audit provider. direction must be up or down, not {other:?}"
                    ),
                },
            );
        }
    };
    let worker = ui.clone();
    audit_provider_action(
        ui,
        "audit_provider_move",
        began,
        "Audit provider moved.",
        "Could not move audit provider.",
        move || {
            audit::move_enabled_provider(&worker.config.state_path, &worker.config, &provider, up)
                .map(|_| None)
                .map_err(|e| e.to_string())
        },
    )
    .await
}

async fn audit_provider_reset(
    State(ui): State<Arc<Ui>>,
    headers: HeaderMap,
    Form(form): Form<AuditProviderActionForm>,
) -> Response {
    if !post_allowed(&ui, &headers, &form.csrf) {
        return forbidden();
    }
    let began = Instant::now();
    let worker = ui.clone();
    audit_provider_action(
        ui,
        "audit_provider_reset",
        began,
        "Audit providers reset to automatic detection.",
        "Could not reset audit providers.",
        move || {
            audit::reset_enabled_providers(&worker.config.state_path, &worker.config)
                .map(|_| None)
                .map_err(|e| e.to_string())
        },
    )
    .await
}

async fn audit_provider_refresh(
    State(ui): State<Arc<Ui>>,
    headers: HeaderMap,
    Form(form): Form<AuditProviderActionForm>,
) -> Response {
    if !post_allowed(&ui, &headers, &form.csrf) {
        return forbidden();
    }
    let began = Instant::now();
    let worker = ui.clone();
    audit_provider_action(
        ui,
        "audit_provider_refresh",
        began,
        "Provider model cache refreshed.",
        "Could not refresh provider models.",
        move || {
            audit::refresh_models_cache_report_with_env(
                &worker.config.state_path,
                &worker.config,
                &worker.audit_env,
            )
            .map_err(|e| e.to_string())
            .map(|outcome| {
                (!outcome.failed_providers.is_empty()).then(|| {
                    format!(
                        "Model catalog refreshed with warnings: retained previous cache for {}.",
                        outcome.failed_providers.join(", ")
                    )
                })
            })
        },
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuditRunForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    force: Option<String>,
}

struct AuditInFlightGuard(Arc<AtomicBool>);

impl Drop for AuditInFlightGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn spawn_audit(
    ui: Arc<Ui>,
    forced: bool,
    lock: audit::AuditLock,
    guard: AuditInFlightGuard,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let worker = ui.clone();
        let joined = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let mut request = AuditRunRequest::new("ui");
            request.forced = forced;
            request.config_path = worker.config_path.clone();
            if let Err(error) = audit::run_with_lock(&worker.config, &request, lock) {
                let message = audit::redact_home_paths(&error.to_string());
                *worker
                    .last_audit_error
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(message);
            }
        })
        .await;
        if joined.is_err() {
            let mut last_error = ui
                .last_audit_error
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if last_error.is_none() {
                *last_error = Some("the audit worker failed unexpectedly".to_owned());
            }
        }
        ui.refresh_deadline().await;
    })
}

enum AuditAdmission {
    Started,
    AlreadyRunning,
    Failed(String),
}

async fn audit_run(
    State(ui): State<Arc<Ui>>,
    headers: HeaderMap,
    Form(form): Form<AuditRunForm>,
) -> Response {
    if !post_allowed(&ui, &headers, &form.csrf) {
        return forbidden();
    }
    let began = Instant::now();
    let forced = matches!(
        form.force.as_deref().map(str::trim),
        Some("1") | Some("true")
    );
    let outcome = {
        let _admission = ui.audit_admission.lock().await;
        if ui.audit_in_flight.load(Ordering::Acquire) || ui.tracked_audit_active() {
            AuditAdmission::AlreadyRunning
        } else {
            let state_path = ui.config.state_path.clone();
            let locked = match blocking(move || audit::try_lock(&state_path)).await {
                Some(result) => result.map_err(|error| error.to_string()),
                None => Err("the worker failed".to_owned()),
            };
            match locked {
                Ok(None) => AuditAdmission::AlreadyRunning,
                Err(error) => AuditAdmission::Failed(error),
                Ok(Some(lock)) => {
                    ui.audit_in_flight.store(true, Ordering::Release);
                    let guard = AuditInFlightGuard(ui.audit_in_flight.clone());
                    *ui.last_audit_error
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner) = None;
                    ui.cancel_deadline();
                    let handle = spawn_audit(ui.clone(), forced, lock, guard);
                    *ui.audit_worker
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner) = Some(handle);
                    AuditAdmission::Started
                }
            }
        }
    };
    let (started, notice) = match outcome {
        AuditAdmission::Started => (
            true,
            html::Notice {
                ok: true,
                message: "Audit started in the background. Refresh this page to check progress, or open Proposals once complete.".to_owned(),
            },
        ),
        AuditAdmission::AlreadyRunning => (
            false,
            html::Notice {
                ok: false,
                message: "An audit is already running.".to_owned(),
            },
        ),
        AuditAdmission::Failed(error) => (
            false,
            html::Notice {
                ok: false,
                message: format!(
                    "Could not start the audit. {}",
                    audit::redact_home_paths(&error)
                ),
            },
        ),
    };
    ui.record("audit_run", started, began);
    redirect_with_notice(&ui, "/audit", notice)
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
    decide(ui, id, None).await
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
    decide(ui, id, Some(form.reason)).await
}

async fn decide(ui: Arc<Ui>, id: String, rejection: Option<String>) -> Response {
    let began = Instant::now();
    let Ok(key) = random_token() else {
        return html(
            StatusCode::INTERNAL_SERVER_ERROR,
            html::result_page(
                "Decision unavailable",
                false,
                "Could not prepare the confirmation.",
                ui.countdown(),
            ),
        );
    };
    let worker = ui.clone();
    let action = if rejection.is_some() {
        "reject"
    } else {
        "approve"
    };
    let done = blocking(move || -> Result<_, String> {
        let core = Core::open(worker.options()?).map_err(|e| e.to_string())?;
        let before = proposals::list_proposals(&core, true).map_err(|e| e.to_string())?;
        let Some(index) = before.iter().position(|p| p.request_id == id) else {
            return Err("That proposal is no longer pending or does not exist.".into());
        };
        let outcome = if let Some(reason) = rejection {
            match proposals::reject_proposal(&core, &id, &reason) {
                Err(e) => Err(e.to_string()),
                Ok(Ok(_)) => Ok(format!("Rejected proposal {id}.")),
                Ok(Err(r)) => Err(format!("{}: {}", r.code.as_str(), r.detail)),
            }
        } else {
            match proposals::approve_proposal(&core, &id, ApprovedVia::Ui) {
                Err(e) => Err(e.to_string()),
                Ok(Outcome::Committed(r)) => Ok(format!(
                    "Approved proposal {id}, committed as {} ({}).",
                    r.commit_sha,
                    html::count(r.changed_paths.len(), "path", "paths")
                )),
                Ok(Outcome::Refused(r)) => {
                    Err(format!("{}: {} {}", r.code.as_str(), r.detail, r.next_step))
                }
            }
        };
        let notice = match outcome {
            Ok(message) => html::Notice { ok: true, message },
            Err(detail) => html::Notice {
                ok: false,
                message: format!("Could not {action} proposal {id}. {detail}"),
            },
        };
        // Newly arrived proposals follow the reviewed one. Wrap to older entries at the end.
        let remaining = proposals::list_proposals(&core, true);
        let next = remaining
            .as_ref()
            .ok()
            .and_then(|queue| {
                let earlier: std::collections::HashSet<_> =
                    before[..=index].iter().map(|p| &p.request_id).collect();
                queue
                    .iter()
                    .find(|p| !earlier.contains(&p.request_id))
                    .or(queue.first())
            })
            .map(html::proposal_url);
        Ok((notice, next))
    })
    .await
    .unwrap_or_else(|| Err("the worker failed".into()));
    let (notice, next) = done.unwrap_or_else(|message| (html::Notice { ok: false, message }, None));
    ui.record(action, notice.ok, began);
    {
        // Keep recent confirmations available on refresh and independent across browser tabs.
        let mut notices = ui.notices.lock().unwrap_or_else(PoisonError::into_inner);
        if notices.len() == 64 {
            notices.pop_front();
        }
        notices.push_back((key.clone(), notice));
    }
    ui.refresh_deadline().await;
    see_other(&format!(
        "{}?notice={key}",
        next.as_deref().unwrap_or("/proposals")
    ))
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

// An authenticated, same-origin script can update open pages under the viewer's CSP.
async fn countdown_script(State(ui): State<Arc<Ui>>, headers: HeaderMap) -> Response {
    if ui.session(&headers).is_none()
        || headers
            .get("sec-fetch-site")
            .is_none_or(|site| site != "same-origin")
    {
        return forbidden();
    }
    let millis = match ui.countdown() {
        html::Countdown::Closing(ms) => ms.to_string(),
        _ => "null".to_owned(),
    };
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        format!("window.updateViewerCountdown({millis});"),
    )
        .into_response()
}

/// The viewer's routes.
pub fn router(ui: Arc<Ui>) -> Router {
    let mut routes = Router::new();
    if ui.empty_grace.is_some() {
        routes = routes.route("/countdown.js", get(countdown_script));
    }
    routes
        .route("/", get(index))
        .route("/auth", get(auth))
        .route("/proposals", get(proposals_page))
        .route("/proposals/{id}", get(proposal_page))
        .route("/status", get(status_page))
        .route("/health", get(health_page))
        .route("/audit", get(audit_page))
        .route("/audit/settings", post(audit_settings))
        .route("/audit/providers/add", post(audit_provider_add))
        .route("/audit/providers/remove", post(audit_provider_remove))
        .route("/audit/providers/move", post(audit_provider_move))
        .route("/audit/providers/reset", post(audit_provider_reset))
        .route("/audit/providers/refresh", post(audit_provider_refresh))
        .route("/audit/run", post(audit_run))
        .route("/proposals/{id}/approve", post(approve))
        .route("/proposals/{id}/reject", post(reject))
        .route(
            "/static/logo.svg",
            // Axum also dispatches HEAD to GET unless the route handles it explicitly.
            get(|| async { asset("image/svg+xml", LOGO) })
                .head(|| async { StatusCode::METHOD_NOT_ALLOWED }),
        )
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
    let monitor = ui.clone();
    let worker = ui.clone();
    let result = if monitor.empty_grace.is_some() {
        let deadline = monitor.refresh_deadline().await;
        axum::serve(listener, router(ui))
            .with_graceful_shutdown(async move {
                tokio::select! { _ = shutdown => (), _ = monitor.wait_until_empty(deadline) => () }
            })
            .await
    } else {
        axum::serve(listener, router(ui))
            .with_graceful_shutdown(shutdown)
            .await
    };
    if let Some(handle) = worker.take_audit_worker() {
        let _ = handle.await;
    }
    result
}

fn open_link(settings: &sb_core::config::UiConfig, url: &str) -> io::Result<tokio::process::Child> {
    let mut command = if let Some((program, args)) = settings.open.split_first() {
        let mut command = tokio::process::Command::new(program);
        command.args(args.iter().map(|arg| arg.replace("{url}", url)));
        command
    } else {
        let program = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let mut command = tokio::process::Command::new(program);
        command.arg(url);
        command
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

async fn close_window(child: &mut tokio::process::Child) -> io::Result<()> {
    if let Some(id) = child.id() {
        // SAFETY: this handle owns the unreaped child, so its PID cannot be reused.
        unsafe { libc::kill(id as libc::pid_t, libc::SIGTERM) };
        match tokio::time::timeout(WINDOW_GRACE, child.wait()).await {
            Ok(status) => {
                status?;
            }
            Err(_) => child.kill().await?, // Tokio waits for the killed child.
        }
    }
    Ok(())
}

/// How one viewer process binds, opens and shuts down.
#[derive(Debug, Clone, Copy)]
pub struct RunOptions<'a> {
    /// Fixed loopback host, or `None` for the per-launch address.
    pub bind_host: Option<&'a str>,
    /// Port to bind; zero asks the operating system.
    pub port: u16,
    /// Send the one-time link to the configured opener.
    pub open: bool,
    /// Whether the interactive-terminal guard passed.
    pub terminal: bool,
    /// Close after the approval queue has stayed empty for its grace period.
    pub until_empty: bool,
}

/// Bind the viewer, deliver its bootstrap link and serve until shutdown.
pub fn run(
    config: Config,
    config_path: Option<PathBuf>,
    options: RunOptions<'_>,
    out: &mut dyn std::io::Write,
) -> Result<(), UiError> {
    let RunOptions {
        bind_host,
        port,
        open,
        terminal,
        until_empty,
    } = options;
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
    let (mut ui, token) = Ui::on_host(config, &host, port)?;
    Arc::get_mut(&mut ui)
        .expect("fresh Arc")
        .set_config_path(config_path);
    if until_empty {
        Arc::get_mut(&mut ui)
            .expect("fresh Arc")
            .until_empty(EMPTY_GRACE);
    }
    let url = ui.bootstrap_url(&token);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        use tokio::signal::unix::{SignalKind, signal};
        // Install both handlers before a window can be started or a link delivered.
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        if terminal {
            writeln!(
                out,
                "Second Brain viewer on http://{host}:{port}\nOpen this one-time link (it works once):\n{url}\nPress Ctrl-C to stop."
            )?;
            out.flush()?;
        }
        let mut window = None;
        if open || !terminal {
            match open_link(&ui.config.ui, &url) {
                Ok(child) if ui.config.ui.window => window = Some(child),
                Ok(mut child) => {
                    tokio::spawn(async move { child.wait().await });
                }
                // A terminal user can still follow the printed link.
                Err(_) if terminal => (),
                Err(error) => return Err(error),
            }
        }
        let serving = async {
            if !terminal {
                writeln!(out, "Second Brain viewer on http://{host}:{port}. One-time link sent to opener.")?;
                out.flush()?;
            }
            let (closed, window_closed) = tokio::sync::oneshot::channel::<()>();
            let server = serve(listener, ui, async move {
                tokio::select! {
                    _ = interrupt.recv() => (),
                    _ = terminate.recv() => (),
                    _ = window_closed => (),
                }
            });
            tokio::pin!(server);
            if let Some(child) = window.as_mut() {
                tokio::select! {
                    result = &mut server => return result,
                    status = child.wait() => { status?; }
                }
                let _ = closed.send(());
            }
            server.await
        }.await;
        if let Some(mut child) = window {
            close_window(&mut child).await?;
        }
        serving
    })?;
    runtime.shutdown_timeout(Duration::from_secs(2));
    Ok(())
}
