//! The `second-brain audit` command group.

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use sb_core::audit::{
    AuditError, AuditRunRequest, active_providers, apply_remove_enabled_provider, detect_providers,
    discover_provider_catalogs_with_cache, is_running, load_models_cache, load_run_history,
    load_settings, load_watermark, refresh_models_cache_report, resolve_display_settings,
    run as run_audit,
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
    /// Enable the provider's fast mode for this run when supported.
    #[arg(long, conflicts_with = "no_fast")]
    pub fast: bool,
    /// Disable the provider's fast mode for this run when supported.
    #[arg(long, conflicts_with = "fast")]
    pub no_fast: bool,
    /// Enable ultracode for this run when supported.
    #[arg(long, conflicts_with = "no_ultracode")]
    pub ultracode: bool,
    /// Disable ultracode for this run when supported.
    #[arg(long, conflicts_with = "ultracode")]
    pub no_ultracode: bool,
    /// Include structural split and grouping candidates in this run.
    #[arg(long, conflicts_with = "no_organize")]
    pub organize: bool,
    /// Restrict this run to factual semantic drift.
    #[arg(long, conflicts_with = "organize")]
    pub no_organize: bool,
    /// Print the prompt and change counts without invoking a provider or exposing sensitive arguments.
    #[arg(long)]
    pub dry_run: bool,
    /// Manual runs require review. Timer runs can apply ungated fixes after validation.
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
    /// Show detected providers, model catalogs and the effective audit configuration.
    Providers {
        /// Refresh the provider model cache before displaying catalogs.
        #[arg(long)]
        refresh: bool,
    },
    /// Show the lock, watermark and recent audit runs.
    Status {
        /// Number of recent runs to print.
        #[arg(long, default_value_t = 10, value_name = "N")]
        limit: usize,
    },
    /// Close a finding whose fix was refused, when the note was right after all.
    Dismiss {
        /// The request id `audit status` and `health` show with the finding.
        #[arg(value_name = "ID")]
        id: String,
        /// One line: why the finding does not hold.
        #[arg(long, value_name = "TEXT")]
        reason: String,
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
        /// Write model, effort, fast mode and ultracode to one provider's settings.
        #[arg(long, value_name = "ID")]
        for_provider: Option<String>,
        /// Save a fast mode override.
        #[arg(long, value_name = "true|false", conflicts_with = "clear_fast")]
        fast: Option<bool>,
        /// Remove the saved fast mode override.
        #[arg(long)]
        clear_fast: bool,
        /// Save an ultracode override.
        #[arg(long, value_name = "true|false", conflicts_with = "clear_ultracode")]
        ultracode: Option<bool>,
        /// Remove the saved ultracode override.
        #[arg(long)]
        clear_ultracode: bool,
        /// Enable a provider in the automatic selection priority pool.
        #[arg(long, value_name = "ID")]
        enable_provider: Vec<String>,
        /// Disable a provider in the automatic selection priority pool.
        #[arg(long, value_name = "ID")]
        disable_provider: Vec<String>,
        /// Return automatic selection to the detected provider pool.
        #[arg(long, conflicts_with_all = ["enable_provider", "disable_provider"])]
        reset_providers: bool,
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

fn provider_options_text(capabilities: &sb_core::audit::ProviderCapabilities) -> String {
    let mut parts = Vec::new();
    if capabilities.effort_levels.is_empty() {
        parts.push("effort:no".to_owned());
    } else {
        parts.push(format!("effort:{}", capabilities.effort_levels.join("|")));
    }
    parts.push(if capabilities.supports_fast {
        "fast:yes".to_owned()
    } else {
        "fast:no".to_owned()
    });
    parts.push(if capabilities.supports_ultracode {
        "ultracode:yes".to_owned()
    } else {
        "ultracode:no".to_owned()
    });
    parts.join(",")
}

fn providers(config: &Config, refresh: bool, json_output: bool) -> Result<Printed, Failure> {
    let settings = load_settings(&config.state_path).map_err(failure)?;
    let providers = detect_providers(config);
    let (effective, _) = resolve_display_settings(config, &settings, &providers);
    let active = active_providers(config, &settings, &providers);
    let cache = if refresh {
        refresh_models_cache_report(&config.state_path, config)
            .map_err(failure)?
            .cache
    } else {
        load_models_cache(&config.state_path).map_err(failure)?
    };
    let catalogs = discover_provider_catalogs_with_cache(config, &settings, &providers, &cache);
    if json_output {
        return Ok(Output::Done(json!({
            "status": "ok",
            "effective": effective_json(&effective),
            "providers": providers,
            "active_providers": active,
            "catalogs": catalogs,
            "models_refreshed_at": cache.refreshed_at,
        }))
        .into());
    }
    let mut out = format!(
        "Active provider priority: {}\nModel cache refreshed: {}\n\n{:<13} {:<8} {:<9} {:<7} {:<10} {:<10} {:<6} {} {}\n",
        if active.is_empty() {
            "none".to_owned()
        } else {
            active.join(" > ")
        },
        cache.refreshed_at.as_deref().unwrap_or("never"),
        "provider",
        "priority",
        "available",
        "binary",
        "config",
        "selectable",
        "models",
        "supported options",
        "note"
    );
    for p in &providers {
        let priority = active
            .iter()
            .position(|id| id == &p.id)
            .map(|index| (index + 1).to_string())
            .unwrap_or_else(|| "-".to_owned());
        let (model_count, options) = catalogs
            .get(&p.id)
            .map(|catalog| {
                (
                    catalog.models.len().to_string(),
                    provider_options_text(&catalog.capabilities),
                )
            })
            .unwrap_or_else(|| ("0".to_owned(), "-".to_owned()));
        out.push_str(&format!(
            "{:<13} {:<8} {:<9} {:<7} {:<10} {:<10} {:<6} {} {}\n",
            p.id,
            priority,
            yn(p.available),
            yn(p.binary_found),
            yn(p.config_found),
            yn(p.selectable),
            model_count,
            options,
            p.note
        ));
        if let Some(catalog) = catalogs.get(&p.id)
            && let Some(note) = &catalog.note
        {
            out.push_str(&format!("  note: {note}\n"));
        }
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
    if let Some(fast) = effective.fast {
        out.push_str(&format!(" fast={fast}"));
    }
    if let Some(ultracode) = effective.ultracode {
        out.push_str(&format!(" ultracode={ultracode}"));
    }
    if let Some(enabled) = &effective.enabled_providers {
        out.push_str(&format!(" enabled_providers={}", enabled.join(",")));
    }
    out.push('\n');
    Ok(Printed::Text(out))
}

fn status(config: &Config, limit: usize, json_output: bool) -> Result<Printed, Failure> {
    let settings = load_settings(&config.state_path).map_err(failure)?;
    let detected = detect_providers(config);
    let (effective, _) = resolve_display_settings(config, &settings, &detected);
    let watermark = load_watermark(&config.state_path).map_err(failure)?;
    let history = load_run_history(&config.state_path, limit).map_err(failure)?;
    let runs = history.runs;
    let unreadable = history.unreadable;
    let running = is_running(&config.state_path);
    let open = sb_core::audit::refused::load_open(&config.state_path).map_err(failure)?;
    if json_output {
        return Ok(Output::Done(json!({
            "status": "ok",
            "running": running,
            "effective": effective_json(&effective),
            "watermark": watermark,
            "runs": runs,
            "unreadable_runs": unreadable,
            "open_refused": open,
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
    if !open.is_empty() {
        out.push_str("\nVerified findings without a fix (`second-brain audit dismiss <id> --reason ...` closes one that does not hold):\n");
        for fix in &open {
            out.push_str(&refused_line(fix));
        }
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
                "{}  {:<17}  {:<12}  provider={} changes={} repos={}{} applied={} proposals={} refused={}  {}\n",
                run.started_at,
                run.id,
                run.status.as_str(),
                run.provider,
                run.changed_vault_files,
                run.changed_repos,
                candidates,
                run.applied.len(),
                run.proposals_created.len(),
                run.refused.len(),
                run.summary.lines().next().unwrap_or("")
            ));
            for fix in &run.refused {
                out.push_str(&refused_line(fix));
            }
            if let Some(measured) = run.maintenance.as_ref().and_then(|m| m.summary()) {
                out.push_str(&format!("  {measured}\n"));
            }
        }
    }
    Ok(Printed::Text(out))
}

/// One refused fix: its id and day, the notes, what is wrong there and the rule that refused it.
fn refused_line(fix: &sb_core::audit::RefusedFix) -> String {
    let shown = sb_core::proposals::escape_controls;
    format!(
        "  refused {} since {}  {}\n    {}\n    rule {}: {}\n",
        fix.request_id,
        fix.since,
        shown(&fix.note_paths().join(", ")),
        shown(&fix.finding),
        fix.rule,
        shown(&fix.reason),
    )
}

fn dismiss(config: &Config, id: &str, reason: &str) -> Result<Printed, Failure> {
    sb_core::proposals::check_decision_reason(reason).map_err(|e| Failure::new("invalid", e))?;
    match sb_core::audit::dismiss_refused(&config.state_path, id).map_err(failure)? {
        Some(fix) => Ok(Output::Done(json!({
            "status": "dismissed",
            "request_id": fix.request_id,
            "paths": fix.note_paths(),
            "finding": fix.finding,
            "reason": reason.trim(),
        }))
        .into()),
        None => Err(Failure::new(
            "not_found",
            format!("no open finding has the id {id}; `second-brain audit status` lists them"),
        )),
    }
}

struct ConfigureInput<'a> {
    provider: &'a Option<String>,
    model: &'a Option<String>,
    clear_model: bool,
    effort: &'a Option<String>,
    clear_effort: bool,
    for_provider: &'a Option<String>,
    fast: Option<bool>,
    clear_fast: bool,
    ultracode: Option<bool>,
    clear_ultracode: bool,
    enable_provider: &'a [String],
    disable_provider: &'a [String],
    reset_providers: bool,
    scope: &'a Option<String>,
    organize: Option<bool>,
    json_output: bool,
}

fn concrete_or_failure(provider: &str) -> Result<(), Failure> {
    sb_core::audit::validate_concrete_audit_provider(provider)
        .map_err(AuditError::Invalid)
        .map_err(failure)
}

fn configure(config: &Config, input: ConfigureInput<'_>) -> Result<Printed, Failure> {
    if let Some(target) = input.for_provider {
        concrete_or_failure(target)?;
        if target == "custom" && config.audit.command.is_empty() {
            return Err(failure(AuditError::Invalid(
                "provider custom needs [audit] command in config.toml".to_owned(),
            )));
        }
    }
    for provider in input
        .enable_provider
        .iter()
        .chain(input.disable_provider.iter())
    {
        concrete_or_failure(provider)?;
    }
    if input
        .enable_provider
        .iter()
        .any(|provider| provider == "custom")
        && config.audit.command.is_empty()
    {
        return Err(failure(AuditError::Invalid(
            "provider custom needs [audit] command in config.toml".to_owned(),
        )));
    }

    let settings = sb_core::audit::update_settings(&config.state_path, config, |settings| {
        if let Some(provider) = input.provider {
            settings.provider = Some(provider.clone());
        }

        if let Some(target) = input.for_provider {
            let mut options = settings
                .provider_settings
                .remove(target)
                .unwrap_or_default();
            if input.clear_model {
                options.model = None;
            } else if let Some(model) = input.model {
                options.model = Some(model.clone());
            }
            if input.clear_effort {
                options.effort = None;
            } else if let Some(effort) = input.effort {
                options.effort = Some(effort.clone());
            }
            if input.clear_fast {
                options.fast = None;
            } else if let Some(fast) = input.fast {
                options.fast = Some(fast);
            }
            if input.clear_ultracode {
                options.ultracode = None;
            } else if let Some(ultracode) = input.ultracode {
                options.ultracode = Some(ultracode);
            }
            if !options.is_empty() {
                settings.provider_settings.insert(target.clone(), options);
            }
        } else {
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
            if input.clear_fast {
                settings.fast = None;
            } else if let Some(fast) = input.fast {
                settings.fast = Some(fast);
            }
            if input.clear_ultracode {
                settings.ultracode = None;
            } else if let Some(ultracode) = input.ultracode {
                settings.ultracode = Some(ultracode);
            }
        }

        if input.reset_providers {
            settings.enabled_providers = None;
        } else if !input.enable_provider.is_empty() || !input.disable_provider.is_empty() {
            if settings.enabled_providers.is_none() {
                let detected = detect_providers(config);
                let initialized = active_providers(config, settings, &detected);
                settings.enabled_providers = Some(initialized);
            }
            if let Some(enabled) = &mut settings.enabled_providers {
                for provider in input.enable_provider {
                    if !enabled.iter().any(|known| known == provider) {
                        enabled.push(provider.clone());
                    }
                }
                for provider in input.disable_provider {
                    enabled.retain(|known| known != provider);
                }
            }
            for provider in input.disable_provider {
                apply_remove_enabled_provider(config, settings, provider);
            }
        }

        if let Some(scope) = input.scope {
            settings.scope = Some(scope.clone());
        }
        if let Some(organize) = input.organize {
            settings.organize = Some(organize);
        }
    })
    .map_err(failure)?;
    let detected = detect_providers(config);
    let (effective, _) = resolve_display_settings(config, &settings, &detected);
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
    request.fast = if args.fast {
        Some(true)
    } else if args.no_fast {
        Some(false)
    } else {
        None
    };
    request.ultracode = if args.ultracode {
        Some(true)
    } else if args.no_ultracode {
        Some(false)
    } else {
        None
    };
    request.dry_run = args.dry_run;
    request.config_path = config_file(cli)?;
    Ok(request)
}

pub(crate) fn config_file(cli: &Cli) -> Result<Option<PathBuf>, Failure> {
    if let Some(path) = &cli.config {
        return crate::absolute(path).map(Some);
    }
    let Some(vault) = &cli.vault else {
        return Ok(crate::default_config_path().filter(|p| p.is_file()));
    };
    let env = sb_core::config::Environment::from_process();
    Ok(crate::configured_vault(&crate::absolute(vault)?, &env)?.map(|(path, _)| path))
}

fn run(config: &Config, args: &RunArgs, cli: &Cli) -> Result<Printed, Failure> {
    let request = run_request(args, cli)?;
    let outcome = run_audit(config, &request).map_err(failure)?;
    if args.trigger == AuditTrigger::Timer {
        let compact = json!({
            "status": outcome.run.status.as_str(),
            "run_id": outcome.run.id,
            "applied_count": outcome.run.applied.len(),
            "proposals_count": outcome.run.proposals_created.len(),
            "refused_count": outcome.run.refused.len(),
            "maintenance": outcome.run.maintenance,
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
        Some(AuditAction::Providers { refresh }) => providers(config, *refresh, cli.json),
        Some(AuditAction::Status { limit }) => status(config, *limit, cli.json),
        Some(AuditAction::Dismiss { id, reason }) => dismiss(config, id, reason),
        Some(AuditAction::Configure {
            provider,
            model,
            clear_model,
            effort,
            clear_effort,
            for_provider,
            fast,
            clear_fast,
            ultracode,
            clear_ultracode,
            enable_provider,
            disable_provider,
            reset_providers,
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
                for_provider,
                fast: *fast,
                clear_fast: *clear_fast,
                ultracode: *ultracode,
                clear_ultracode: *clear_ultracode,
                enable_provider,
                disable_provider,
                reset_providers: *reset_providers,
                scope,
                organize: *organize,
                json_output: cli.json,
            },
        ),
    }
}
