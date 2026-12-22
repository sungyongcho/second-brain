//! The tools shared by the CLI and the MCP server. Each call opens its own connections and
//! closes them before it returns.

use sb_core::config::Config;
use sb_core::documents::time::{Date, parse_date};
use sb_core::metrics::{CallOutcome, Client, Metrics, Transport};
use sb_core::proposals::{self, ProposeOutcome};
use sb_core::record::Caller;
use sb_core::turn::{Core, CoreOptions, TurnContext, WriteRequest};
use sb_core::view::Settings;
use sb_core::{audit, context, health, history, rules, session};
use sb_search::{PullOutcome, PullRequest, SearchRequest, Services};
use serde_json::{Value as Json, json};

/// Whether this process is an audit subprocess. A truthy value is non-empty, not `0`, and not
/// ASCII case-insensitive `false`.
pub fn audit_mode_env() -> bool {
    std::env::var("SECOND_BRAIN_AUDIT")
        .is_ok_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"))
}

/// The audit run id exported to an audit subprocess, when it has the safe run-id shape.
pub fn audit_run_id_env() -> Option<String> {
    std::env::var("SECOND_BRAIN_AUDIT_RUN_ID")
        .ok()
        .filter(|id| valid_run_id(id))
}

/// Whether `id` is safe to use as an audit run id (`^[A-Za-z0-9._-]{1,80}$`).
pub fn valid_run_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// What a command produced.
pub enum Output {
    Done(Json),
    Refused(Json),
}

impl Output {
    /// What the call counter keeps of this answer.
    pub fn outcome(&self) -> CallOutcome {
        match self {
            Output::Done(value) if found_nothing(value) => CallOutcome::Empty,
            Output::Done(_) => CallOutcome::Ok,
            Output::Refused(value) => {
                CallOutcome::Refused(value["code"].as_str().unwrap_or_default().to_owned())
            }
        }
    }
}

/// Whether an answer is a lookup's empty page, and not a page past the last match.
fn found_nothing(value: &Json) -> bool {
    ["results", "documents"]
        .iter()
        .any(|rows| value[*rows].as_array().is_some_and(Vec::is_empty))
        && value["total"].as_u64().unwrap_or(0) == 0
}

/// A command that failed.
#[derive(Debug)]
pub struct Failure {
    pub code: String,
    pub detail: String,
}

impl Failure {
    pub fn new(code: &str, detail: impl ToString) -> Failure {
        Failure {
            code: code.to_owned(),
            detail: detail.to_string(),
        }
    }

    pub fn to_json(&self) -> Json {
        json!({ "status": "error", "code": self.code, "detail": self.detail })
    }

    /// What the call counter keeps of this failure.
    pub fn outcome(&self) -> CallOutcome {
        CallOutcome::Error(self.code.clone())
    }
}

impl From<sb_core::view::QueryError> for Failure {
    fn from(e: sb_core::view::QueryError) -> Failure {
        Failure::new(e.code(), e)
    }
}

impl From<sb_core::turn::CoreError> for Failure {
    fn from(e: sb_core::turn::CoreError) -> Failure {
        let code = match &e {
            sb_core::turn::CoreError::InvalidRequest(_) => "invalid_request",
            sb_core::turn::CoreError::Storage(s) => s.code(),
            _ => "error",
        };
        Failure::new(code, e)
    }
}

impl From<sb_core::config::ConfigError> for Failure {
    fn from(e: sb_core::config::ConfigError) -> Failure {
        Failure::new("config", e)
    }
}

impl From<sb_search::SearchError> for Failure {
    fn from(e: sb_search::SearchError) -> Failure {
        Failure::new(e.code(), e)
    }
}

pub fn to_json(value: impl serde::Serialize) -> Json {
    serde_json::to_value(value).expect("a report serializes")
}

pub fn with_status(status: &str, value: Json) -> Json {
    match value {
        Json::Object(mut map) => {
            map.insert("status".to_owned(), json!(status));
            Json::Object(map)
        }
        other => json!({ "status": status, "result": other }),
    }
}

/// What every tool call needs: the configuration, the session, the serving state and the
/// telemetry labels.
pub struct Ctx {
    pub config: Config,
    pub session: Option<String>,
    pub services: Services,
    pub transport: Transport,
    pub client: Client,
    /// Audit subprocesses may submit changes but never commit them.
    pub audit_mode: bool,
    /// The audit run this process belongs to, when the provider launched one.
    pub audit_run_id: Option<String>,
}

impl Ctx {
    pub fn new(config: Config, session: Option<String>) -> Ctx {
        Ctx {
            config,
            session,
            services: Services::new(),
            transport: Transport::Cli,
            client: Client::Cli,
            audit_mode: audit_mode_env(),
            audit_run_id: audit_run_id_env(),
        }
    }

    /// This Vault's `metrics.sqlite`, when the Vault has an id.
    pub fn metrics(&self) -> Option<Metrics> {
        Metrics::for_vault(&self.config.state_path, &self.config.vault_path)
    }

    fn core(&self) -> Result<Core, Failure> {
        Ok(Core::open(self.options()?)?)
    }

    /// The context of a write this process makes: its session and its working directory, so
    /// that a write from a linked work tree acknowledges that work tree.
    pub fn turn_context(&self) -> TurnContext {
        TurnContext::from_workdir(
            session::current(self.session.as_deref()),
            std::env::current_dir().ok(),
            Caller::current(self.session.as_deref()),
        )
    }

    pub fn options(&self) -> Result<CoreOptions, Failure> {
        let mut opts = CoreOptions::from_config(&self.config)?;
        if self.audit_mode {
            opts.gate_all_writes = true;
        }
        Ok(opts)
    }

    pub fn settings(&self) -> Settings {
        Settings::from_config(&self.config)
    }
}

/// Parse once at the CLI/MCP boundary. No reader derives a date from query words.
pub fn as_of(value: Option<&str>) -> Result<Option<Date>, Failure> {
    value
        .map(|s| {
            parse_date(s).ok_or_else(|| {
                Failure::new(
                    "invalid_request",
                    "as_of must be a calendar date (YYYY-MM-DD)",
                )
            })
        })
        .transpose()
}

pub fn search(ctx: &Ctx, req: &SearchRequest) -> Result<Output, Failure> {
    let found = sb_search::search_vault(&ctx.config, &ctx.options()?, req, &ctx.services)?;
    Ok(search_output(to_json(found)))
}

pub fn evidence(ctx: &Ctx, req: &sb_search::evidence::Request) -> Result<Output, Failure> {
    let page = sb_search::evidence::lookup(&ctx.options()?, req)?;
    Ok(search_output(to_json(page)))
}

fn search_output(mut value: Json) -> Output {
    if value["unsearched"]["System"]
        .as_u64()
        .is_some_and(|count| count > 0)
    {
        value["scope_hint"] = json!(
            "Matches in System were not searched. Retry with area System before reporting a gap."
        );
    }
    Output::Done(with_status("ok", value))
}

pub fn list(
    ctx: &Ctx,
    prefix: &str,
    role: Option<&str>,
    offset: usize,
    limit: Option<usize>,
) -> Result<Output, Failure> {
    let page = sb_search::list::list_documents(&ctx.options()?, prefix, role, offset, limit)?;
    Ok(Output::Done(with_status("ok", to_json(page))))
}

fn normalized_pull_paths(reqs: &[PullRequest]) -> Result<Vec<String>, Failure> {
    let mut paths = Vec::new();
    for req in reqs {
        let path = sb_search::pull::normalize_path(&req.path)?;
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    Ok(paths)
}

fn attach_rules(
    ctx: &Ctx,
    output: &mut Output,
    reqs: &[PullRequest],
    include_rules: bool,
    known_rules: &[String],
) -> Result<(), Failure> {
    if !include_rules {
        return Ok(());
    }
    let paths = normalized_pull_paths(reqs)?;
    let answer = rules::rules(&ctx.config, &paths, known_rules)?;
    let rules = to_json(answer);
    match output {
        Output::Done(value) | Output::Refused(value) => {
            value["rules"] = rules;
        }
    }
    Ok(())
}

pub fn pull(ctx: &Ctx, req: &PullRequest) -> Result<Output, Failure> {
    pull_with_rules(ctx, req, false, &[])
}

pub fn pull_with_rules(
    ctx: &Ctx,
    req: &PullRequest,
    include_rules: bool,
    known_rules: &[String],
) -> Result<Output, Failure> {
    let mut output = match sb_search::pull_note(&ctx.options()?, req)? {
        PullOutcome::Pulled(p) => {
            if let Some(metrics) = ctx.metrics() {
                metrics.record_reads(std::slice::from_ref(&p.path));
            }
            Output::Done(with_status("ok", to_json(p)))
        }
        PullOutcome::Refused(r) => Output::Refused(with_status("refused", to_json(r))),
    };
    attach_rules(
        ctx,
        &mut output,
        std::slice::from_ref(req),
        include_rules,
        known_rules,
    )?;
    Ok(output)
}

pub fn pull_batch(
    ctx: &Ctx,
    reqs: &[PullRequest],
    include_rules: bool,
    known_rules: &[String],
) -> Result<Output, Failure> {
    let batch = sb_search::pull_notes(&ctx.options()?, reqs)?;
    let mut pulled_paths = Vec::new();
    for item in &batch.results {
        if let sb_search::PullBatchItem::Ok(p) = item
            && !pulled_paths.contains(&p.path)
        {
            pulled_paths.push(p.path.clone());
        }
    }
    if let Some(metrics) = ctx.metrics() {
        metrics.record_reads(&pulled_paths);
    }
    let mut output = Output::Done(with_status("ok", to_json(batch)));
    attach_rules(ctx, &mut output, reqs, include_rules, known_rules)?;
    Ok(output)
}

pub fn context(ctx: &Ctx, owner: Option<&str>, index_only: bool) -> Result<Output, Failure> {
    let who = session::current(ctx.session.as_deref());
    let found = context::context_with(
        &ctx.options()?,
        &ctx.settings(),
        owner,
        Some(&who.session),
        index_only,
        session::now(),
    )?;
    Ok(Output::Done(with_status("ok", to_json(found))))
}

pub fn health(ctx: &Ctx, owner: Option<&str>) -> Result<Output, Failure> {
    let report = health::health_with(&ctx.options()?, &ctx.settings(), owner, session::now())?;
    Ok(Output::Done(with_status("ok", to_json(report))))
}

pub fn history(ctx: &Ctx, path: &str, limit: usize) -> Result<Output, Failure> {
    if !(1..=history::MAX_LIMIT).contains(&limit) {
        return Err(Failure::new(
            "invalid_request",
            format!(
                "limit must be between 1 and {}, not {limit}",
                history::MAX_LIMIT
            ),
        ));
    }
    let report = history::history_with(&ctx.options()?, path, limit)?;
    Ok(Output::Done(with_status("ok", to_json(report))))
}

pub fn rules(ctx: &Ctx, paths: &[String], known: &[String]) -> Result<Output, Failure> {
    let answer = rules::rules(&ctx.config, paths, known)?;
    Ok(Output::Done(with_status("ok", to_json(answer))))
}

/// Parses a write or propose request.
pub fn parse_request(value: Json) -> Result<WriteRequest, Failure> {
    serde_json::from_value(value).map_err(|e| Failure::new("invalid_request", e))
}

pub fn write(ctx: &Ctx, request: &WriteRequest) -> Result<Output, Failure> {
    let outcome = ctx.core()?.write(request, &ctx.turn_context())?;
    Ok(if outcome.committed().is_some() {
        Output::Done(outcome.to_json())
    } else {
        Output::Refused(outcome.to_json())
    })
}

#[allow(dead_code)] // Kept as the ordinary public helper; audit-aware callers use propose_with.
pub fn propose(ctx: &Ctx, request: &WriteRequest) -> Result<Output, Failure> {
    propose_with(ctx, request, false)
}

/// Audit submissions use configured governance for classification. The separate `write`
/// tool and every other writing command still use the process-wide audit gate.
pub fn propose_with(
    ctx: &Ctx,
    request: &WriteRequest,
    manual_review: bool,
) -> Result<Output, Failure> {
    let who = session::current(ctx.session.as_deref());
    let outcome = if ctx.audit_mode {
        let core = Core::open(CoreOptions::from_config(&ctx.config)?)?;
        audit::submit_fix(
            &core,
            request,
            &who,
            ctx.audit_run_id.as_deref(),
            manual_review,
        )
        .map_err(|error| match error {
            audit::AuditError::Core(error) => error.into(),
            other => Failure::new(other.code(), other),
        })?
    } else {
        proposals::propose_with_audit(&ctx.core()?, request, &who, manual_review, None)?
    };
    Ok(proposal_output(&ctx.config, outcome))
}

pub fn proposal_output(config: &Config, outcome: ProposeOutcome) -> Output {
    let mut json = outcome.to_json();
    let receipt = match outcome {
        ProposeOutcome::Staged { .. } => return Output::Done(json),
        ProposeOutcome::Refused(_) => return Output::Refused(json),
        ProposeOutcome::Proposed(receipt) => receipt,
    };
    if !receipt.replayed
        && let Some((program, args)) = config.governance.on_proposal.split_first()
    {
        let status = match start_notification(program, args, &receipt.request_id) {
            Ok(()) => "started".to_owned(),
            Err(error) => format!("not started: {error}"),
        };
        json["on_proposal"] = status.into();
    }
    Output::Done(json)
}

fn start_notification(program: &str, args: &[String], id: &str) -> std::io::Result<()> {
    use std::process::{Child, Command, Stdio};
    // Reserve the waiter before spawning so thread exhaustion cannot orphan a child.
    let (sender, receiver) = std::sync::mpsc::channel::<Child>();
    std::thread::Builder::new().spawn(move || {
        if let Ok(mut child) = receiver.recv() {
            let _ = child.wait();
        }
    })?;
    let child = Command::new(program)
        .args(args)
        .env("SECOND_BRAIN_PROPOSAL_ID", id)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let _ = sender.send(child);
    Ok(())
}

pub fn withdraw(ctx: &Ctx, id: &str, reason: &str) -> Result<Output, Failure> {
    // The caller's session, resolved exactly as `propose` resolves it.
    let who = session::current(ctx.session.as_deref());
    Ok(
        match proposals::withdraw_request(&ctx.core()?, id, reason, &who.session)? {
            Ok(decision) => Output::Done(decision),
            Err(refusal) => Output::Refused(refusal.to_json()),
        },
    )
}
