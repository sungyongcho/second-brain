//! The `second-brain audit` command group.

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use sb_core::audit::{
    AuditError, AuditRunRequest, detect_providers, effective_settings, is_running,
    load_run_history, load_settings, load_watermark, run as run_audit,
};
use sb_core::config::Config;
use serde_json::{Value as Json, json};

use crate::tools::{Failure, Output};
use crate::{Cli, Printed};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum AuditTrigger {
    #[default]
    #[value(name = "cli")]
    Cli,
    #[value(name = "timer")]
    Timer,
}

impl AuditTrigger {
    fn as_str(self) -> &'static str {
        match self {
            AuditTrigger::Cli => "cli",
            AuditTrigger::Timer => "timer",
        }
    }
}

/// Flags shared by `audit` with no subcommand and `audit run`.
#[derive(Debug, Clone, Default, Args)]
pub struct RunArgs {
    /// Run even when the Vault, registered repositories and health are unchanged.
    #[arg(long)]
    pub force: bool,
    /// Audit the full recent history instead of the incremental baseline.
    #[arg(long)]
    pub full: bool,
    /// Override the configured provider for this run.
    #[arg(long, value_name = "ID")]
    pub provider: Option<String>,
    /// Override the configured model for this run.
    #[arg(long, value_name = "MODEL", allow_hyphen_values = true)]
    pub model: Option<String>,
    /// Override the configured effort for this run.
    #[arg(long, value_name = "LEVEL")]
    pub effort: Option<String>,
    /// Include structural split and grouping candidates in this run.
    #[arg(long, conflicts_with = "no_organize")]
    pub organize: bool,
    /// Restrict this run to factual semantic drift.
    #[arg(long, conflicts_with = "organize")]
    pub no_organize: bool,
    /// Print the prompt and change counts without invoking a provider or exposing sensitive arguments.
    #[arg(long)]
    pub dry_run: bool,
    /// What started this run.
    #[arg(long, value_enum, default_value_t)]
    pub trigger: AuditTrigger,
}

#[derive(Debug, Subcommand)]
pub enum AuditAction {
    /// Run one semantic drift audit (also the default when no subcommand is given).
    Run {
        #[command(flatten)]
        args: RunArgs,
    },
    /// Show detected providers and the effective audit configuration.
    Providers,
    /// Show the lock, watermark and recent audit runs.
    Status {
        /// Number of recent runs to print.
        #[arg(long, default_value_t = 10, value_name = "N")]
        limit: usize,
    },
    /// Validate and save UI-level audit settings in <state>/audit/settings.json.
    Configure {
        /// Provider id: auto, a built-in provider, or custom.
        #[arg(long, value_name = "ID")]
        provider: Option<String>,
        /// Model override.
        #[arg(
            long,
            value_name = "MODEL",
            conflicts_with = "clear_model",
            allow_hyphen_values = true
        )]
        model: Option<String>,
        /// Remove the saved model override.
        #[arg(long)]
        clear_model: bool,
        /// Effort override.
        #[arg(long, value_name = "LEVEL", conflicts_with = "clear_effort")]
        effort: Option<String>,
        /// Remove the saved effort override.
        #[arg(long)]
        clear_effort: bool,
        /// Audit scope override.
        #[arg(long, value_name = "SCOPE")]
        scope: Option<String>,
        /// Include structural split and grouping candidates.
        #[arg(long, value_name = "true|false")]
        organize: Option<bool>,
    },
}

fn failure(error: AuditError) -> Failure {
    Failure::new(
        error.code(),
        sb_core::audit::redact_home_paths(&error.to_string()),
    )
}

fn yn(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

fn effective_json(effective: &sb_core::audit::PublicAuditSettings) -> Json {
    serde_json::to_value(effective).expect("public audit settings serialize")
}

fn providers(config: &Config, json_output: bool) -> Result<Printed, Failure> {
    let settings = load_settings(&config.state_path).map_err(failure)?;
    let effective = effective_settings(config, &settings).public();
    let providers = detect_providers(config);
    if json_output {
        return Ok(Output::Done(json!({
            "status": "ok",
            "effective": effective_json(&effective),
            "providers": providers,
        }))
        .into());
    }
    let mut out = format!(
        "{:<13} {:<9} {:<7} {:<10} {:<10} {}\n",
        "provider", "available", "binary", "config", "selectable", "note"
    );
    for p in &providers {
        out.push_str(&format!(
            "{:<13} {:<9} {:<7} {:<10} {:<10} {}\n",
            p.id,
            yn(p.available),
            yn(p.binary_found),
            yn(p.config_found),
            yn(p.selectable),
            p.note
        ));
    }
    out.push_str(&format!(
        "\nEffective: provider={} scope={} organize={} timeout={}s max_history={}",
        effective.provider,
        effective.scope,
        if effective.organize { "on" } else { "off" },
        effective.timeout_secs,
        effective.max_history
    ));
    if let Some(model) = &effective.model {
        out.push_str(&format!(" model={model}"));
    }
    if let Some(effort) = &effective.effort {
        out.push_str(&format!(" effort={effort}"));
    }
    out.push('\n');
    Ok(Printed::Text(out))
}

fn status(config: &Config, limit: usize, json_output: bool) -> Result<Printed, Failure> {
    let settings = load_settings(&config.state_path).map_err(failure)?;
    let effective = effective_settings(config, &settings).public();
    let watermark = load_watermark(&config.state_path).map_err(failure)?;
    let history = load_run_history(&config.state_path, limit).map_err(failure)?;
    let runs = history.runs;
    let unreadable = history.unreadable;
    let running = is_running(&config.state_path);
    if json_output {
        return Ok(Output::Done(json!({
            "status": "ok",
            "running": running,
            "effective": effective_json(&effective),
            "watermark": watermark,
            "runs": runs,
            "unreadable_runs": unreadable,
        }))
        .into());
    }
    let mut out = format!(
        "Audit: {}\nProvider: {}  Scope: {}  organize={}  Timeout: {}s  History: {}\nWatermark: {}\n",
        if running { "running" } else { "idle" },
        effective.provider,
        effective.scope,
        if effective.organize { "on" } else { "off" },
        effective.timeout_secs,
        effective.max_history,
        watermark.last_completed_at.as_deref().unwrap_or("none")
    );
    if !unreadable.is_empty() {
        out.push_str(&format!(
            "Unreadable run files skipped: {}\n",
            unreadable.join(", ")
        ));
    }
    if runs.is_empty() {
        out.push_str("No audit runs recorded.\n");
    } else {
        out.push_str("\nRecent runs:\n");
        for run in &runs {
            let mut candidates = String::new();
            if run.split_candidates > 0 {
                candidates.push_str(&format!(" split_candidates={}", run.split_candidates));
            }
            if run.group_candidates > 0 {
                candidates.push_str(&format!(" group_candidates={}", run.group_candidates));
            }
            out.push_str(&format!(
                "{}  {:<17}  {:<12}  provider={} changes={} repos={}{} proposals={}  {}\n",
                run.started_at,
                run.id,
                run.status.as_str(),
                run.provider,
                run.changed_vault_files,
                run.changed_repos,
                candidates,
                run.proposals_created.len(),
                run.summary.lines().next().unwrap_or("")
            ));
        }
    }
    Ok(Printed::Text(out))
}

struct ConfigureInput<'a> {
    provider: &'a Option<String>,
    model: &'a Option<String>,
    clear_model: bool,
    effort: &'a Option<String>,
    clear_effort: bool,
    scope: &'a Option<String>,
    organize: Option<bool>,
    json_output: bool,
}

fn configure(config: &Config, input: ConfigureInput<'_>) -> Result<Printed, Failure> {
    let settings = sb_core::audit::update_settings(&config.state_path, config, |settings| {
        if let Some(provider) = input.provider {
            settings.provider = Some(provider.clone());
        }
        if input.clear_model {
            settings.model = None;
        } else if let Some(model) = input.model {
            settings.model = Some(model.clone());
        }
        if input.clear_effort {
            settings.effort = None;
        } else if let Some(effort) = input.effort {
            settings.effort = Some(effort.clone());
        }
        if let Some(scope) = input.scope {
            settings.scope = Some(scope.clone());
        }
        if let Some(organize) = input.organize {
            settings.organize = Some(organize);
        }
    })
    .map_err(failure)?;
    let effective = effective_settings(config, &settings).public();
    let value = json!({
        "status": "configured",
        "settings": settings,
        "effective": effective_json(&effective),
    });
    if input.json_output {
        Ok(Output::Done(value).into())
    } else {
        Ok(Printed::Text(format!(
            "Audit settings saved: provider={} scope={} organize={}\n",
            effective.provider,
            effective.scope,
            if effective.organize { "on" } else { "off" }
        )))
    }
}

fn run_request(args: &RunArgs, cli: &Cli) -> Result<AuditRunRequest, Failure> {
    let mut request = AuditRunRequest::new(args.trigger.as_str());
    request.forced = args.force;
    request.scope = args.full.then(|| "full".to_owned());
    request.organize = if args.organize {
        Some(true)
    } else if args.no_organize {
        Some(false)
    } else {
        None
    };
    request.provider = args.provider.clone();
    request.model = args.model.clone();
    request.effort = args.effort.clone();
    request.dry_run = args.dry_run;
    request.config_path = config_file(cli)?;
    Ok(request)
}

pub(crate) fn config_file(cli: &Cli) -> Result<Option<PathBuf>, Failure> {
    if let Some(path) = &cli.config {
        return crate::absolute(path).map(Some);
    }
    if cli.vault.is_none()
        && let Some(path) = crate::default_config_path().filter(|p| p.is_file())
    {
        return Ok(Some(path));
    }
    Ok(None)
}

fn run(config: &Config, args: &RunArgs, cli: &Cli) -> Result<Printed, Failure> {
    let request = run_request(args, cli)?;
    let outcome = run_audit(config, &request).map_err(failure)?;
    if args.trigger == AuditTrigger::Timer {
        let compact = json!({
            "status": outcome.run.status.as_str(),
            "run_id": outcome.run.id,
            "proposals_count": outcome.run.proposals_created.len(),
            "would_skip": outcome.would_skip,
        });
        return if outcome.run.status == sb_core::audit::AuditStatus::Failed {
            Ok(Output::Refused(compact).into())
        } else {
            Ok(Output::Done(compact).into())
        };
    }
    let mut value = json!({
        "status": if outcome.dry_run {
            "dry_run"
        } else {
            outcome.run.status.as_str()
        },
        "dry_run": outcome.dry_run,
        "would_skip": outcome.would_skip,
        "run": outcome.run,
        "effective": effective_json(&outcome.effective),
        "provider": outcome.provider,
    });
    if outcome.dry_run {
        value["prompt"] = json!(outcome.prompt);
    }
    if outcome.run.status == sb_core::audit::AuditStatus::Failed {
        Ok(Output::Refused(value).into())
    } else {
        Ok(Output::Done(value).into())
    }
}

/// Executes the audit command group. `parent_args` are the flags accepted by bare
/// `second-brain audit`, whose default action is `run`.
pub fn execute(
    config: &Config,
    cli: &Cli,
    action: Option<&AuditAction>,
    parent_args: &RunArgs,
) -> Result<Printed, Failure> {
    match action {
        None => run(config, parent_args, cli),
        Some(AuditAction::Run { args }) => run(config, args, cli),
        Some(AuditAction::Providers) => providers(config, cli.json),
        Some(AuditAction::Status { limit }) => status(config, *limit, cli.json),
        Some(AuditAction::Configure {
            provider,
            model,
            clear_model,
            effort,
            clear_effort,
            scope,
            organize,
        }) => configure(
            config,
            ConfigureInput {
                provider,
                model,
                clear_model: *clear_model,
                effort,
                clear_effort: *clear_effort,
                scope,
                organize: *organize,
                json_output: cli.json,
            },
        ),
    }
}
