//! `config.toml`: where the Vault and the state live, and the judge's and the runtime's bounds.
//!
//! ```toml
//! vault_path = "/srv/vault"            # required, absolute
//! state_path = "/srv/state"            # optional; $XDG_STATE_HOME/second-brain by default
//! soft_doc_chars = 8000
//! max_doc_chars = 16000
//! # grace_doc_chars = 4000
//!
//! [vault.sign_in_providers.Example]    # optional, added to X, Apple ID, Google and GitHub
//! login = ["Example"]                  # matched where no ASCII letter or digit touches it
//! login_anywhere = []                  # matched anywhere (scripts that join particles)
//! services = ['\bExample\b']           # the provider's own services
//!
//! [governance]                         # optional
//! gate_all_writes = false
//!
//! [audit]                              # optional: semantic drift audits
//! provider = "auto"                    # auto, a built-in provider, or custom
//! scope = "incremental"                # incremental or full
//! timeout_secs = 900
//! max_history = 30
//! organize = true
//!
//! [ui]                                 # optional: the native approval viewer
//! without_terminal = false             # open the link privately when either stream is not a tty
//! open = []                            # or a program and arguments containing {url}
//! window = false                       # couple the viewer to the opener process
//!
//! [record]                             # optional: the record check
//! stop = "refuse"                      # the stop hook: refuse, warn or off
//! pre_push = "refuse"                  # the pre-push hook: refuse, warn or off
//! instruction_files = []               # absolute paths doctor compares with the rules
//! ```
//!
//! No default names a person or a host: `vault_path` has none, and `state_path` derives from the
//! environment.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::documents::roles::{JudgeRules, PatternError, SignInProvider};

/// Why a configuration does not load.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("config.toml does not parse: {0}")]
    Parse(String),
    #[error("{key}: {detail}")]
    Invalid { key: String, detail: String },
    #[error("state_path has no default: neither XDG_STATE_HOME nor HOME is an absolute path")]
    NoStatePath,
    #[error(transparent)]
    Provider(#[from] PatternError),
}

fn invalid(key: &str, detail: impl Into<String>) -> ConfigError {
    ConfigError::Invalid {
        key: key.to_owned(),
        detail: detail.into(),
    }
}

/// An extra sign-in provider written in the configuration.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    #[serde(default)]
    pub login: Vec<String>,
    #[serde(default)]
    pub login_anywhere: Vec<String>,
    pub services: Vec<String>,
}

/// The `[vault]` table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VaultConfig {
    #[serde(default)]
    pub sign_in_providers: BTreeMap<String, ProviderConfig>,
}

/// The `[governance]` table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Governance {
    /// Every write needs approval and flows through `propose`.
    #[serde(default)]
    pub gate_all_writes: bool,
    /// Program and arguments to run when a proposal starts waiting.
    #[serde(default)]
    pub on_proposal: Vec<String>,
}

fn default_audit_provider() -> String {
    "auto".to_owned()
}

fn default_audit_scope() -> String {
    "incremental".to_owned()
}

fn default_audit_timeout() -> u64 {
    900
}

fn default_audit_history() -> usize {
    30
}

fn default_audit_organize() -> bool {
    true
}

/// Provider-specific audit options written in `config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AuditProviderConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fast: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ultracode: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
}

/// The `[audit]` table: the semantic drift audit's safe defaults. Only this file may name a
/// custom command or extra arguments; the UI-facing settings never do.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AuditConfig {
    #[serde(default = "default_audit_provider")]
    pub provider: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub fast: Option<bool>,
    pub ultracode: Option<bool>,
    pub enabled_providers: Option<Vec<String>>,
    #[serde(default)]
    pub providers: BTreeMap<String, AuditProviderConfig>,
    #[serde(default = "default_audit_scope")]
    pub scope: String,
    pub extra_args: Vec<String>,
    pub command: Vec<String>,
    #[serde(default = "default_audit_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "default_audit_history")]
    pub max_history: usize,
    #[serde(default = "default_audit_organize")]
    pub organize: bool,
}

impl Default for AuditConfig {
    fn default() -> AuditConfig {
        AuditConfig {
            provider: default_audit_provider(),
            model: None,
            effort: None,
            fast: None,
            ultracode: None,
            enabled_providers: None,
            providers: BTreeMap::new(),
            scope: default_audit_scope(),
            extra_args: Vec::new(),
            command: Vec::new(),
            timeout_secs: default_audit_timeout(),
            max_history: default_audit_history(),
            organize: default_audit_organize(),
        }
    }
}

/// Checks a provider-independent audit model name: 1 to 128 ASCII characters, the first
/// alphanumeric so it can never become a leading-dash option, the rest letters, digits or
/// `. _ : / @ # -` without whitespace or control characters.
pub fn validate_audit_model(model: &str) -> Result<(), String> {
    if model.is_empty() || model.len() > 128 || !model.is_ascii() {
        return Err("must hold 1 to 128 ASCII characters".to_owned());
    }
    let mut chars = model.chars();
    if !chars.next().is_some_and(|c| c.is_ascii_alphanumeric()) {
        return Err("must start with an ASCII letter or digit".to_owned());
    }
    if !chars
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '/' | '@' | '#' | '-'))
    {
        return Err("may hold only ASCII letters, digits and . _ : / @ # -".to_owned());
    }
    Ok(())
}

/// Checks an audit provider id, including the automatic selection sentinel.
pub fn validate_audit_provider(provider: &str) -> Result<(), String> {
    if provider == "auto" || validate_concrete_audit_provider(provider).is_ok() {
        Ok(())
    } else {
        Err(format!(
            "{provider:?} is not auto, a built-in provider, or custom"
        ))
    }
}

/// Checks a concrete audit provider id. Automatic selection is not a concrete provider.
pub fn validate_concrete_audit_provider(provider: &str) -> Result<(), String> {
    if provider == "custom"
        || ["codex", "claude-code", "devin", "antigravity", "opencode"].contains(&provider)
    {
        Ok(())
    } else {
        Err(format!("{provider:?} is not a built-in provider or custom"))
    }
}

/// Checks an audit effort level.
pub fn validate_audit_effort(effort: &str) -> Result<(), String> {
    if ["low", "medium", "high", "xhigh", "max", "ultra"].contains(&effort) {
        Ok(())
    } else {
        Err(format!(
            "{effort:?} is not low, medium, high, xhigh, max, or ultra"
        ))
    }
}

/// The provider capability rules shared by configuration validation and invocation construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProviderCapabilitySpec {
    pub(crate) effort_levels: &'static [&'static str],
    pub(crate) effort_requires_model: bool,
    pub(crate) supports_fast: bool,
    pub(crate) supports_ultracode: bool,
}

pub(crate) fn provider_capability_spec(provider: &str) -> Option<ProviderCapabilitySpec> {
    const STANDARD_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
    const EXTENDED_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultra"];
    match provider {
        "codex" => Some(ProviderCapabilitySpec {
            effort_levels: EXTENDED_EFFORTS,
            effort_requires_model: false,
            supports_fast: true,
            supports_ultracode: false,
        }),
        "claude-code" => Some(ProviderCapabilitySpec {
            effort_levels: STANDARD_EFFORTS,
            effort_requires_model: false,
            supports_fast: true,
            supports_ultracode: true,
        }),
        "devin" => Some(ProviderCapabilitySpec {
            effort_levels: &[],
            effort_requires_model: false,
            supports_fast: false,
            supports_ultracode: false,
        }),
        "antigravity" => Some(ProviderCapabilitySpec {
            effort_levels: STANDARD_EFFORTS,
            effort_requires_model: false,
            supports_fast: false,
            supports_ultracode: false,
        }),
        "opencode" => Some(ProviderCapabilitySpec {
            effort_levels: STANDARD_EFFORTS,
            effort_requires_model: true,
            supports_fast: false,
            supports_ultracode: false,
        }),
        "custom" => Some(ProviderCapabilitySpec {
            effort_levels: EXTENDED_EFFORTS,
            effort_requires_model: false,
            supports_fast: true,
            supports_ultracode: true,
        }),
        _ => None,
    }
}

/// Validates provider-independent model and effort syntax plus the capabilities one concrete
/// provider can ever express. Cross-field rules that depend on precedence resolution are checked
/// by [`validate_provider_options`] after global, provider-specific and one-shot values merge.
pub(crate) fn validate_provider_option_capabilities(
    provider: &str,
    effort: Option<&str>,
    fast: Option<bool>,
    ultracode: Option<bool>,
) -> Result<(), String> {
    validate_concrete_audit_provider(provider)?;
    let capabilities = provider_capability_spec(provider)
        .ok_or_else(|| format!("{provider:?} is not a built-in provider or custom"))?;
    if let Some(effort) = effort {
        if capabilities.effort_levels.is_empty() {
            return Err(format!(
                "provider {provider} does not support effort overrides"
            ));
        }
        if !capabilities.effort_levels.contains(&effort) {
            return Err(format!(
                "provider {provider} does not support effort {effort:?} (supported: {})",
                capabilities.effort_levels.join(", ")
            ));
        }
    }
    if fast.is_some() && !capabilities.supports_fast {
        return Err(format!(
            "provider {provider} does not support fast mode overrides"
        ));
    }
    if ultracode.is_some() && !capabilities.supports_ultracode {
        return Err(format!(
            "provider {provider} does not support ultracode overrides"
        ));
    }
    Ok(())
}

/// Validates model, effort, fast mode and ultracode after every applicable configuration layer
/// has resolved for one concrete provider. The automatic provider accepts generic syntax here;
/// concrete compatibility is checked after automatic selection resolves to one provider.
pub fn validate_provider_options(
    provider: &str,
    model: Option<&str>,
    effort: Option<&str>,
    fast: Option<bool>,
    ultracode: Option<bool>,
) -> Result<(), String> {
    if let Some(model) = model {
        validate_audit_model(model)?;
    }
    if let Some(effort) = effort {
        validate_audit_effort(effort)?;
    }
    if provider == "auto" {
        return Ok(());
    }
    validate_provider_option_capabilities(provider, effort, fast, ultracode)?;
    let capabilities = provider_capability_spec(provider)
        .ok_or_else(|| format!("{provider:?} is not a built-in provider or custom"))?;
    if effort.is_some() && capabilities.effort_requires_model {
        let Some(model) = model else {
            return Err(format!(
                "provider {provider} effort overrides require a model"
            ));
        };
        if model.contains('#') {
            return Err(format!(
                "provider {provider} model already contains an effort variant"
            ));
        }
    }
    Ok(())
}

/// Checks an audit scope.
pub fn validate_audit_scope(scope: &str) -> Result<(), String> {
    if ["incremental", "full"].contains(&scope) {
        Ok(())
    } else {
        Err(format!("{scope:?} is not incremental or full"))
    }
}

/// How the native viewer presents the one-time link.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UiConfig {
    pub without_terminal: bool,
    pub open: Vec<String>,
    pub window: bool,
}

/// What a gate of the record check does with unrecorded work.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GateMode {
    /// Send the agent back to work, or stop the push.
    #[default]
    Refuse,
    /// Say what is unrecorded and let the turn end or the push pass.
    Warn,
    /// Do nothing.
    Off,
}

impl GateMode {
    pub fn as_str(self) -> &'static str {
        match self {
            GateMode::Refuse => "refuse",
            GateMode::Warn => "warn",
            GateMode::Off => "off",
        }
    }
}

/// The `[record]` table: the gates of the record check and the instruction files `doctor`
/// compares with the Vault's rule documents. A gate acts only where its hook is installed,
/// so each one refuses unless it is set otherwise.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordConfig {
    /// `second-brain hook stop`.
    #[serde(default)]
    pub stop: GateMode,
    /// `second-brain hook pre-push`.
    #[serde(default)]
    pub pre_push: GateMode,
    /// Agent instruction files outside the registered repositories, as absolute paths.
    #[serde(default)]
    pub instruction_files: Vec<PathBuf>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    vault_path: Option<PathBuf>,
    state_path: Option<PathBuf>,
    soft_doc_chars: Option<i64>,
    max_doc_chars: Option<i64>,
    grace_doc_chars: Option<i64>,
    verified_days: Option<i64>,
    stale_slice_days: Option<i64>,
    followup_ttl_days: Option<i64>,
    context_max_logs: Option<i64>,
    context_max_bytes: Option<i64>,
    embed: Option<bool>,
    allow_non_exchange_rename: Option<bool>,
    vault: Option<VaultConfig>,
    governance: Option<Governance>,
    #[serde(default)]
    audit: AuditConfig,
    ui: Option<UiConfig>,
    record: Option<RecordConfig>,
}

/// A validated configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub vault_path: PathBuf,
    pub state_path: PathBuf,
    pub soft_doc_chars: usize,
    pub max_doc_chars: usize,
    pub grace_doc_chars: Option<usize>,
    pub verified_days: u32,
    pub stale_slice_days: u32,
    pub followup_ttl_days: u32,
    pub context_max_logs: u32,
    pub context_max_bytes: u32,
    pub embed: bool,
    pub allow_non_exchange_rename: bool,
    pub vault: VaultConfig,
    pub governance: Governance,
    pub audit: AuditConfig,
    pub ui: UiConfig,
    pub record: RecordConfig,
}

/// Where defaults come from: the environment, passed in so loading stays pure.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Environment {
    pub xdg_state_home: Option<PathBuf>,
    pub home: Option<PathBuf>,
}

impl Environment {
    /// The process environment.
    pub fn from_process() -> Environment {
        let var = |name: &str| {
            std::env::var_os(name)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        Environment {
            xdg_state_home: var("XDG_STATE_HOME"),
            home: var("HOME"),
        }
    }

    /// `$XDG_STATE_HOME/second-brain`, else `$HOME/.local/state/second-brain`.
    pub fn default_state_path(&self) -> Option<PathBuf> {
        if let Some(xdg) = self.xdg_state_home.as_ref().filter(|p| p.is_absolute()) {
            return Some(xdg.join("second-brain"));
        }
        self.home
            .as_ref()
            .filter(|p| p.is_absolute())
            .map(|h| h.join(".local/state/second-brain"))
    }
}

/// The bounds each number is checked against (inclusive).
pub const SOFT_DOC_CHARS: (i64, i64) = (1, 1_000_000);
pub const MAX_DOC_CHARS: (i64, i64) = (1, 1_000_000);
pub const GRACE_DOC_CHARS: (i64, i64) = (0, crate::documents::size::MAX_GRACE_DOC_CHARS as i64);
pub const DAYS: (i64, i64) = (1, 36_500);
pub const CONTEXT_MAX_LOGS: (i64, i64) = (1, 1_000);
pub const CONTEXT_MAX_BYTES: (i64, i64) = (1_024, 16 * 1024 * 1024);

fn bounded(
    key: &str,
    value: Option<i64>,
    default: i64,
    (low, high): (i64, i64),
) -> Result<i64, ConfigError> {
    let value = value.unwrap_or(default);
    if value < low || value > high {
        return Err(invalid(key, format!("{value} is outside {low}..={high}")));
    }
    Ok(value)
}

fn checked_path(key: &str, path: &Path) -> Result<PathBuf, ConfigError> {
    let text = path.to_string_lossy();
    if text.is_empty() {
        return Err(invalid(key, "is empty"));
    }
    if text.contains('\0') {
        return Err(invalid(key, "contains NUL"));
    }
    if !path.is_absolute() {
        return Err(invalid(key, format!("{text} is not an absolute path")));
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(invalid(key, format!("{text} has a . or .. segment")));
    }
    if path.parent().is_none() {
        return Err(invalid(key, "is the filesystem root"));
    }
    Ok(path.components().collect())
}

/// An absolute `path` as the filesystem resolves it: its deepest existing ancestor
/// canonicalized (symlinks followed), the rest appended with `.` dropped and `..` removing the
/// segment before it, as creating the missing directories would. Containment checks compare
/// these, never the spelling.
pub fn resolved(path: &Path) -> PathBuf {
    let mut base = path.to_owned();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let found = loop {
        if let Ok(found) = std::fs::canonicalize(&base) {
            break found;
        }
        match (base.parent(), base.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                base = parent.to_owned();
            }
            // `..` or `.` as the last segment: keep it for the walk below.
            (Some(parent), None) => {
                rest.push(
                    base.components()
                        .next_back()
                        .map_or_else(std::ffi::OsString::new, |c| c.as_os_str().to_owned()),
                );
                base = parent.to_owned();
            }
            _ => break base.clone(),
        }
    };
    let mut out = found;
    for name in rest.iter().rev() {
        match name.to_str() {
            Some("..") => {
                out.pop();
            }
            Some(".") | Some("") => {}
            _ => out.push(name),
        }
    }
    out
}

fn check_apart(vault_path: &Path, state_path: &Path) -> Result<(), ConfigError> {
    let (vault_path, state_path) = (resolved(vault_path), resolved(state_path));
    if state_path.starts_with(&vault_path) {
        return Err(invalid(
            "state_path",
            "lies inside vault_path; state never lives in the Vault",
        ));
    }
    if vault_path.starts_with(&state_path) {
        return Err(invalid("vault_path", "lies inside state_path"));
    }
    Ok(())
}

fn strs(values: &[String]) -> Vec<&str> {
    values.iter().map(String::as_str).collect()
}

impl Config {
    /// Parses and validates a configuration text.
    pub fn parse(text: &str, env: &Environment) -> Result<Config, ConfigError> {
        let raw: Raw = toml::from_str(text).map_err(|e| ConfigError::Parse(e.to_string()))?;
        Config::from_raw(raw, env)
    }

    /// A configuration of defaults around a Vault path and an optional state path (the
    /// `--vault` and `--state` flags), validated like a file.
    pub fn from_paths(
        vault_path: &Path,
        state_path: Option<&Path>,
        env: &Environment,
    ) -> Result<Config, ConfigError> {
        Config::from_raw(
            Raw {
                vault_path: Some(vault_path.to_owned()),
                state_path: state_path.map(Path::to_owned),
                soft_doc_chars: None,
                max_doc_chars: None,
                grace_doc_chars: None,
                verified_days: None,
                stale_slice_days: None,
                followup_ttl_days: None,
                context_max_logs: None,
                context_max_bytes: None,
                embed: None,
                allow_non_exchange_rename: None,
                vault: None,
                governance: None,
                audit: AuditConfig::default(),
                ui: None,
                record: None,
            },
            env,
        )
    }

    /// Replaces the Vault path, the state path or both, validated like a file.
    pub fn with_paths(
        mut self,
        vault_path: Option<&Path>,
        state_path: Option<&Path>,
    ) -> Result<Config, ConfigError> {
        if let Some(vault) = vault_path {
            self.vault_path = checked_path("vault_path", vault)?;
        }
        if let Some(state) = state_path {
            self.state_path = checked_path("state_path", state)?;
        }
        check_apart(&self.vault_path, &self.state_path)?;
        Ok(self)
    }

    fn from_raw(raw: Raw, env: &Environment) -> Result<Config, ConfigError> {
        let vault_path = raw
            .vault_path
            .ok_or_else(|| invalid("vault_path", "is required"))?;
        let vault_path = checked_path("vault_path", &vault_path)?;
        let state_path = match raw.state_path {
            Some(path) => checked_path("state_path", &path)?,
            None => {
                let path = env.default_state_path().ok_or(ConfigError::NoStatePath)?;
                checked_path("state_path", &path)?
            }
        };
        check_apart(&vault_path, &state_path)?;
        let soft_doc_chars =
            bounded("soft_doc_chars", raw.soft_doc_chars, 8_000, SOFT_DOC_CHARS)? as usize;
        let max_doc_chars =
            bounded("max_doc_chars", raw.max_doc_chars, 16_000, MAX_DOC_CHARS)? as usize;
        if soft_doc_chars > max_doc_chars {
            return Err(invalid(
                "soft_doc_chars",
                format!("{soft_doc_chars} is over max_doc_chars {max_doc_chars}"),
            ));
        }
        let ui = raw.ui.unwrap_or_default();
        if let Some((program, args)) = ui.open.split_first() {
            if program.trim().is_empty() {
                return Err(invalid("ui.open", "the program name is empty"));
            }
            if !args.iter().any(|arg| arg.contains("{url}")) {
                return Err(invalid("ui.open", "an argument must contain {url}"));
            }
        }
        let governance = raw.governance.unwrap_or_default();
        // An empty list runs nothing (the default); a list names its program first.
        if governance
            .on_proposal
            .first()
            .is_some_and(|program| program.trim().is_empty())
        {
            return Err(invalid(
                "governance.on_proposal",
                "the program name is empty",
            ));
        }
        let audit = raw.audit;
        validate_audit_provider(&audit.provider).map_err(|e| invalid("audit.provider", e))?;
        if let Some(model) = &audit.model {
            validate_audit_model(model).map_err(|e| invalid("audit.model", e))?;
        }
        if let Some(effort) = &audit.effort {
            validate_audit_effort(effort).map_err(|e| invalid("audit.effort", e))?;
        }
        validate_audit_scope(&audit.scope).map_err(|e| invalid("audit.scope", e))?;
        if audit.provider != "auto" {
            validate_provider_option_capabilities(
                &audit.provider,
                audit.effort.as_deref(),
                audit.fast,
                audit.ultracode,
            )
            .map_err(|e| invalid("audit.provider", e))?;
        }
        if let Some(enabled) = &audit.enabled_providers {
            let mut seen = BTreeSet::new();
            for provider in enabled {
                validate_concrete_audit_provider(provider)
                    .map_err(|e| invalid("audit.enabled_providers", e))?;
                if !seen.insert(provider) {
                    return Err(invalid(
                        "audit.enabled_providers",
                        format!("duplicate provider {provider:?}"),
                    ));
                }
                if provider == "custom" && audit.command.is_empty() {
                    return Err(invalid(
                        "audit.command",
                        "enabled provider custom needs a non-empty command in config.toml",
                    ));
                }
            }
        }
        for (provider, options) in &audit.providers {
            validate_concrete_audit_provider(provider)
                .map_err(|e| invalid("audit.providers", e))?;
            if provider == "custom" && audit.command.is_empty() {
                return Err(invalid(
                    "audit.command",
                    "provider custom needs a non-empty command in config.toml",
                ));
            }
            if let Some(model) = &options.model {
                validate_audit_model(model).map_err(|e| invalid("audit.providers.model", e))?;
            }
            for model in &options.models {
                validate_audit_model(model).map_err(|e| invalid("audit.providers.models", e))?;
            }
            if let Some(effort) = &options.effort {
                validate_audit_effort(effort).map_err(|e| invalid("audit.providers.effort", e))?;
            }
            validate_provider_option_capabilities(
                provider,
                options.effort.as_deref(),
                options.fast,
                options.ultracode,
            )
            .map_err(|e| invalid("audit.providers", e))?;
        }
        if audit.provider != "auto" {
            let specific = audit.providers.get(&audit.provider);
            let choose = |global: &Option<String>, specific: Option<&String>| {
                specific.cloned().or_else(|| global.clone())
            };
            let choose_bool = |global: Option<bool>, specific: Option<bool>| specific.or(global);
            validate_provider_options(
                &audit.provider,
                choose(
                    &audit.model,
                    specific.and_then(|options| options.model.as_ref()),
                )
                .as_deref(),
                choose(
                    &audit.effort,
                    specific.and_then(|options| options.effort.as_ref()),
                )
                .as_deref(),
                choose_bool(audit.fast, specific.and_then(|options| options.fast)),
                choose_bool(
                    audit.ultracode,
                    specific.and_then(|options| options.ultracode),
                ),
            )
            .map_err(|e| invalid("audit.provider", e))?;
        }
        if audit.extra_args.iter().any(|a| a.contains('\0')) {
            return Err(invalid("audit.extra_args", "an argument contains NUL"));
        }
        if audit.command.iter().any(|a| a.contains('\0')) {
            return Err(invalid("audit.command", "an argument contains NUL"));
        }
        if audit
            .command
            .first()
            .is_some_and(|program| program.trim().is_empty())
        {
            return Err(invalid("audit.command", "the program name is empty"));
        }
        if audit.provider == "custom" && audit.command.is_empty() {
            return Err(invalid(
                "audit.command",
                "provider custom needs a non-empty command in config.toml",
            ));
        }
        if !(30..=7200).contains(&audit.timeout_secs) {
            return Err(invalid(
                "audit.timeout_secs",
                format!("{} is outside 30..=7200", audit.timeout_secs),
            ));
        }
        if !(1..=200).contains(&audit.max_history) {
            return Err(invalid(
                "audit.max_history",
                format!("{} is outside 1..=200", audit.max_history),
            ));
        }
        let mut record = raw.record.unwrap_or_default();
        for file in &mut record.instruction_files {
            *file = checked_path("record.instruction_files", file)?;
        }
        let config = Config {
            vault_path,
            state_path,
            soft_doc_chars,
            max_doc_chars,
            grace_doc_chars: raw
                .grace_doc_chars
                .map(|n| bounded("grace_doc_chars", Some(n), 0, GRACE_DOC_CHARS))
                .transpose()?
                .map(|n| n as usize),
            verified_days: bounded("verified_days", raw.verified_days, 90, DAYS)? as u32,
            stale_slice_days: bounded("stale_slice_days", raw.stale_slice_days, 14, DAYS)? as u32,
            followup_ttl_days: bounded("followup_ttl_days", raw.followup_ttl_days, 7, DAYS)? as u32,
            context_max_logs: bounded(
                "context_max_logs",
                raw.context_max_logs,
                10,
                CONTEXT_MAX_LOGS,
            )? as u32,
            context_max_bytes: bounded(
                "context_max_bytes",
                raw.context_max_bytes,
                24_576,
                CONTEXT_MAX_BYTES,
            )? as u32,
            embed: raw.embed.unwrap_or(false),
            allow_non_exchange_rename: raw.allow_non_exchange_rename.unwrap_or(false),
            vault: raw.vault.unwrap_or_default(),
            governance,
            audit,
            ui,
            record,
        };
        config.judge_rules()?;
        Ok(config)
    }

    /// Reads, parses and validates a configuration file.
    pub fn load(path: &Path, env: &Environment) -> Result<Config, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_owned(),
            source,
        })?;
        Config::parse(&text, env)
    }

    /// The judge's rules: the size bounds and every sign-in provider.
    pub fn judge_rules(&self) -> Result<JudgeRules, ConfigError> {
        let mut rules = JudgeRules {
            soft_doc_chars: self.soft_doc_chars,
            max_doc_chars: self.max_doc_chars,
            grace_doc_chars: self.grace_doc_chars,
            ..JudgeRules::default()
        };
        for (name, provider) in &self.vault.sign_in_providers {
            if name.trim().is_empty() {
                return Err(invalid(
                    "vault.sign_in_providers",
                    "a provider has an empty name",
                ));
            }
            rules = rules.with_provider(SignInProvider::new(
                name,
                &strs(&provider.login),
                &strs(&provider.login_anywhere),
                &strs(&provider.services),
            )?);
        }
        Ok(rules)
    }

    /// [`Config::judge_rules`], shared.
    pub fn shared_rules(&self) -> Result<Arc<JudgeRules>, ConfigError> {
        self.judge_rules().map(Arc::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> Environment {
        Environment {
            xdg_state_home: None,
            home: Some(PathBuf::from("/tmp/sb-home")),
        }
    }

    #[test]
    fn defaults() {
        let c = Config::parse("vault_path = \"/srv/vault\"\n", &env()).unwrap();
        assert_eq!(
            c.state_path,
            PathBuf::from("/tmp/sb-home/.local/state/second-brain")
        );
        assert_eq!((c.soft_doc_chars, c.max_doc_chars), (8000, 16000));
        assert_eq!(c.grace_doc_chars, None);
        assert_eq!(c.judge_rules().unwrap().size_limits().existing_max, 20_000);
        assert_eq!(
            (c.verified_days, c.stale_slice_days, c.followup_ttl_days),
            (90, 14, 7)
        );
        assert_eq!((c.context_max_logs, c.context_max_bytes), (10, 24576));
        assert!(!c.embed && !c.allow_non_exchange_rename && !c.governance.gate_all_writes);
        assert!(c.governance.on_proposal.is_empty());
        assert_eq!(c.audit, AuditConfig::default());
        assert_eq!(c.ui, UiConfig::default());
        assert!(c.vault.sign_in_providers.is_empty());
        assert_eq!(c.judge_rules().unwrap().providers.len(), 4);
        let xdg = Environment {
            xdg_state_home: Some("/tmp/xdg".into()),
            home: None,
        };
        let c = Config::parse("vault_path = \"/srv/vault\"\n", &xdg).unwrap();
        assert_eq!(c.state_path, PathBuf::from("/tmp/xdg/second-brain"));
    }

    #[test]
    fn full_file() {
        let text = r#"
vault_path = "/srv/vault"
state_path = "/srv/state"
soft_doc_chars = 4000
max_doc_chars = 9000
grace_doc_chars = 1200
embed = true

[vault.sign_in_providers.Example]
login = ["Example"]
services = ['\bExample\b']

[governance]
gate_all_writes = true
on_proposal = ["notify", "waiting"]

[ui]
without_terminal = true
open = ["viewer", "--app={url}"]
window = true
"#;
        let c = Config::parse(text, &Environment::default()).unwrap();
        assert_eq!(c.governance.on_proposal, ["notify", "waiting"]);
        assert!(c.ui.without_terminal && c.ui.window);
        assert_eq!(c.ui.open, ["viewer", "--app={url}"]);
        assert!(c.embed && c.governance.gate_all_writes);
        let rules = c.judge_rules().unwrap();
        assert_eq!((rules.soft_doc_chars, rules.max_doc_chars), (4000, 9000));
        assert_eq!(rules.grace_doc_chars, Some(1200));
        assert_eq!(rules.size_limits().existing_max, 10_200);
        assert_eq!(rules.providers.len(), 5);
    }

    #[test]
    fn invalid_ui_settings() {
        for entry in [
            r#"open = ["viewer"]"#,
            r#"open = ["{url}", "link"]"#,
            r#"open = ["", "{url}"]"#,
            "unknown = true",
        ] {
            let text = format!("vault_path = '/v'\n[ui]\n{entry}");
            assert!(Config::parse(&text, &env()).is_err(), "{entry}");
        }
    }

    /// Both gates refuse unless the file says otherwise, and each is set alone.
    #[test]
    fn record_gates() {
        let c = Config::parse("vault_path = \"/srv/vault\"\n", &env()).unwrap();
        assert_eq!(
            (c.record.stop, c.record.pre_push),
            (GateMode::Refuse, GateMode::Refuse)
        );
        assert!(c.record.instruction_files.is_empty());
        let text = r#"
vault_path = "/srv/vault"

[record]
stop = "warn"
instruction_files = ["/srv/agents/AGENTS.md", "/srv/my agents/CLAUDE.md"]
"#;
        let c = Config::parse(text, &env()).unwrap();
        assert_eq!(
            (c.record.stop, c.record.pre_push),
            (GateMode::Warn, GateMode::Refuse)
        );
        assert_eq!(
            c.record.instruction_files,
            [
                PathBuf::from("/srv/agents/AGENTS.md"),
                PathBuf::from("/srv/my agents/CLAUDE.md")
            ]
        );
        let off = Config::parse(
            "vault_path = \"/v\"\n[record]\nstop = \"off\"\npre_push = \"off\"\n",
            &env(),
        )
        .unwrap();
        assert_eq!(
            (off.record.stop, off.record.pre_push),
            (GateMode::Off, GateMode::Off)
        );
        let err = |t: &str| Config::parse(t, &env()).unwrap_err().to_string();
        assert!(err("vault_path = \"/v\"\n[record]\nstop = \"block\"\n").contains("parse"));
        assert!(err("vault_path = \"/v\"\n[record]\nunknown = 1\n").contains("parse"));
        assert!(
            err("vault_path = \"/v\"\n[record]\ninstruction_files = [\"AGENTS.md\"]\n")
                .contains("record.instruction_files: AGENTS.md is not an absolute path")
        );
        for program in ["\"\"", "\"  \""] {
            assert!(
                err(&format!(
                    "vault_path = \"/v\"\n[governance]\non_proposal = [{program}, \"x\"]\n"
                ))
                .contains("governance.on_proposal: the program name is empty")
            );
        }
        let none = Config::parse(
            "vault_path = \"/v\"\n[governance]\non_proposal = []\n",
            &env(),
        );
        assert!(none.unwrap().governance.on_proposal.is_empty());
        assert_eq!(
            (
                GateMode::Refuse.as_str(),
                GateMode::Warn.as_str(),
                GateMode::Off.as_str()
            ),
            ("refuse", "warn", "off")
        );
    }

    #[test]
    fn audit_settings_are_validated() {
        let valid = r#"
vault_path = "/srv/vault"

[audit]
provider = "custom"
model = "model-1.0:/@#_"
effort = "xhigh"
scope = "full"
extra_args = ["--safe"]
command = ["audit-program", "--flag"]
timeout_secs = 30
max_history = 200
organize = false
"#;
        let c = Config::parse(valid, &env()).unwrap();
        assert_eq!(c.audit.provider, "custom");
        assert_eq!(c.audit.model.as_deref(), Some("model-1.0:/@#_"));
        assert_eq!(c.audit.effort.as_deref(), Some("xhigh"));
        assert_eq!(c.audit.scope, "full");
        assert_eq!(c.audit.extra_args, ["--safe"]);
        assert_eq!(c.audit.command, ["audit-program", "--flag"]);
        assert_eq!(c.audit.timeout_secs, 30);
        assert_eq!(c.audit.max_history, 200);
        assert!(!c.audit.organize);
        assert!(AuditConfig::default().organize);

        let err = |entry: &str| {
            Config::parse(&format!("vault_path = '/v'\n[audit]\n{entry}"), &env())
                .unwrap_err()
                .to_string()
        };
        for bad in [
            "provider = 'bad'",
            "provider = 'custom'",
            "model = '-rf'",
            "model = ''",
            "model = 'white space'",
            "effort = 'extreme'",
            "scope = 'changed'",
            "timeout_secs = 29",
            "timeout_secs = 7201",
            "max_history = 0",
            "max_history = 201",
            "command = ['  ']",
        ] {
            assert!(err(bad).contains("audit."), "{bad}: {}", err(bad));
        }
        assert!(err("unknown = true").contains("unknown field `unknown`"));
        assert!(validate_audit_model("model").is_ok());
        assert!(validate_audit_model("-model").is_err());
        assert!(validate_audit_model(&"a".repeat(129)).is_err());
    }

    #[test]
    fn paths_only() {
        let c = Config::from_paths(Path::new("/srv/vault"), None, &env()).unwrap();
        assert_eq!(
            c,
            Config::parse("vault_path = \"/srv/vault\"\n", &env()).unwrap()
        );
        let c = Config::from_paths(
            Path::new("/srv/vault"),
            Some(Path::new("/srv/state")),
            &env(),
        )
        .unwrap();
        assert_eq!(c.state_path, PathBuf::from("/srv/state"));
        assert!(Config::from_paths(Path::new("vault"), None, &env()).is_err());
        let moved = c
            .clone()
            .with_paths(Some(Path::new("/srv/other")), None)
            .unwrap();
        assert_eq!(moved.vault_path, PathBuf::from("/srv/other"));
        assert!(
            c.with_paths(None, Some(Path::new("/srv/vault/state")))
                .is_err()
        );
    }

    #[test]
    fn refusals() {
        let e = env();
        let err = |t: &str| Config::parse(t, &e).unwrap_err().to_string();
        assert!(err("").contains("vault_path: is required"));
        assert!(err("vault_path = \"vault\"").contains("not an absolute path"));
        assert!(err("vault_path = \"/srv/../vault\"").contains(". or .."));
        assert!(err("vault_path = \"/\"").contains("filesystem root"));
        assert!(
            err("vault_path = \"/v\"\nstate_path = \"/v/state\"").contains("inside vault_path")
        );
        assert!(err("vault_path = \"/v\"\nmax_doc_chars = 0").contains("outside"));
        for value in [-1, 1_000_001] {
            assert!(
                err(&format!("vault_path = '/v'\ngrace_doc_chars = {value}")).contains("outside")
            );
        }
        assert!(err("vault_path = \"/v\"\nsoft_doc_chars = 20000").contains("over max_doc_chars"));
        assert!(err("vault_path = \"/v\"\nverified_days = -1").contains("outside"));
        assert!(err("vault_path = \"/v\"\nunknown = 1").contains("parse"));
        assert!(
            err("vault_path = \"/v\"\n[vault.sign_in_providers.Bad]\nlogin = [\"(\"]\nservices = [\"x\"]")
                .contains("sign-in provider Bad")
        );
        assert!(matches!(
            Config::parse("vault_path = \"/v\"", &Environment::default()),
            Err(ConfigError::NoStatePath)
        ));
    }

    #[test]
    fn existing_size_ceiling_uses_the_configured_or_bounded_default_grace() {
        for (max, grace, ceiling) in [
            (1000, None, 1250),
            (24_000, None, 28_000),
            (1000, Some(0), 1000),
            (1000, Some(1_000_000), 1_001_000),
        ] {
            let mut text =
                format!("vault_path = '/v'\nsoft_doc_chars = 100\nmax_doc_chars = {max}\n");
            if let Some(grace) = grace {
                text.push_str(&format!("grace_doc_chars = {grace}\n"));
            }
            let rules = Config::parse(&text, &env()).unwrap().judge_rules().unwrap();
            assert_eq!(rules.grace_doc_chars, grace);
            assert_eq!(rules.size_limits().existing_max, ceiling);
        }
    }

    #[test]
    fn audit_provider_option_capabilities_are_enforced() {
        assert!(validate_concrete_audit_provider("codex").is_ok());
        assert!(validate_concrete_audit_provider("custom").is_ok());
        assert!(validate_concrete_audit_provider("auto").is_err());
        assert!(validate_audit_effort("ultra").is_ok());
        assert_eq!(
            validate_audit_effort("extreme").unwrap_err(),
            "\"extreme\" is not low, medium, high, xhigh, max, or ultra"
        );

        assert!(validate_provider_options("codex", None, Some("ultra"), Some(true), None).is_ok());
        assert!(
            validate_provider_options("codex", None, None, None, Some(true)).unwrap_err()
                == "provider codex does not support ultracode overrides"
        );
        assert!(
            validate_provider_options("claude-code", None, None, Some(false), Some(true)).is_ok()
        );
        assert!(
            validate_provider_options("claude-code", None, Some("ultra"), None, None)
                .unwrap_err()
                .contains("provider claude-code does not support effort \"ultra\"")
        );
        for (model, effort, fast, ultracode) in [
            (None, Some("low"), None, None),
            (None, None, Some(true), None),
            (None, None, None, Some(true)),
        ] {
            assert!(
                validate_provider_options("devin", model, effort, fast, ultracode).is_err(),
                "{model:?} {effort:?} {fast:?} {ultracode:?}"
            );
        }
        assert!(
            validate_provider_options("opencode", Some("model-one"), Some("high"), None, None)
                .is_ok()
        );
        assert_eq!(
            validate_provider_options("opencode", None, Some("high"), None, None).unwrap_err(),
            "provider opencode effort overrides require a model"
        );
        assert_eq!(
            validate_provider_options("opencode", Some("model-one#high"), Some("high"), None, None)
                .unwrap_err(),
            "provider opencode model already contains an effort variant"
        );
        assert!(
            validate_provider_options("custom", None, Some("ultra"), Some(true), Some(false))
                .is_ok()
        );
        assert!(
            validate_provider_options("auto", None, Some("ultra"), Some(true), Some(true)).is_ok()
        );
    }

    #[test]
    fn audit_provider_tables_and_enabled_pools_are_validated() {
        let text = r#"
vault_path = "/srv/vault"

[audit]
enabled_providers = ["codex", "custom"]
command = ["audit-program"]

[audit.providers.codex]
model = "codex-model"
effort = "ultra"
fast = true
models = ["codex-model", "codex-mini"]

[audit.providers.custom]
ultracode = true
models = ["custom-model"]
"#;
        let c = Config::parse(text, &env()).unwrap();
        assert_eq!(
            c.audit.enabled_providers,
            Some(vec!["codex".to_owned(), "custom".to_owned()])
        );
        assert_eq!(
            c.audit.providers["codex"].model.as_deref(),
            Some("codex-model")
        );
        assert_eq!(c.audit.providers["codex"].effort.as_deref(), Some("ultra"));
        assert_eq!(c.audit.providers["codex"].fast, Some(true));
        assert_eq!(c.audit.providers["custom"].ultracode, Some(true));
        assert_eq!(c.audit.providers["custom"].models, ["custom-model"]);

        let err = |entry: &str| {
            Config::parse(&format!("vault_path = '/v'\n[audit]\n{entry}"), &env())
                .unwrap_err()
                .to_string()
        };
        assert!(err("enabled_providers = ['auto']").contains("audit.enabled_providers"));
        assert!(err("enabled_providers = ['codex', 'codex']").contains("duplicate provider"));
        assert!(err("enabled_providers = ['custom']").contains("audit.command"));
        assert!(
            err("provider = 'claude-code'\neffort = 'ultra'").contains("does not support effort")
        );
        assert!(err("provider = 'devin'\nfast = true").contains("fast mode"));
        assert!(err("provider = 'opencode'\neffort = 'high'").contains("require a model"));
        assert!(
            Config::parse(
                "vault_path = '/v'\n[audit]\nprovider = 'auto'\nfast = true\nultracode = true\neffort = 'ultra'",
                &env(),
            )
            .is_ok(),
            "automatic provider options are validated after selection"
        );
    }

    #[test]
    fn audit_provider_table_compatibility_is_validated() {
        let err = |table: &str| {
            Config::parse(
                &format!("vault_path = '/v'\n[audit]\ncommand = ['audit-program']\n{table}"),
                &env(),
            )
            .unwrap_err()
            .to_string()
        };
        assert!(
            err("[audit.providers.devin]\neffort = 'low'")
                .contains("provider devin does not support effort overrides")
        );
        assert!(
            err("[audit.providers.antigravity]\nfast = true")
                .contains("provider antigravity does not support fast mode overrides")
        );
        assert!(
            Config::parse(
                "vault_path = '/v'\n[audit]\ncommand = ['audit-program']\n[audit.providers.opencode]\nmodel = 'model#high'\neffort = 'high'\n",
                &env(),
            )
            .is_ok(),
            "dormant provider tables are capability-checked before automatic resolution"
        );
        let selected_err = Config::parse(
            "vault_path = '/v'\n[audit]\nprovider = 'opencode'\nmodel = 'model#high'\neffort = 'high'\n",
            &env(),
        )
        .unwrap_err()
        .to_string();
        assert!(selected_err.contains("already contains an effort variant"));
        assert!(err("[audit.providers.custom]\nmodel = '-bad'").contains("audit.providers.model"));
        assert!(
            err("[audit.providers.codex]\nmodels = ['bad model']")
                .contains("audit.providers.models")
        );
        assert!(err("[audit.providers.unknown]\nmodel = 'model'").contains("audit.providers"));
        assert!(
            Config::parse(
                "vault_path = '/v'\n[audit]\ncommand = ['audit-program']\n[audit.providers.custom]\nmodel = 'model'\nultracode = true\n",
                &env(),
            )
            .is_ok()
        );
    }
}
