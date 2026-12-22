//! Semantic drift audits.
//!
//! An audit is a bounded inspection delegated to a coding-agent subprocess. The core
//! owns validated configuration, private descriptor-pinned run state, exact change coverage,
//! provider invocation, terminal-result verification, and the audit watermark. Audit
//! subprocesses cannot write directly. Only a timer run stages ungated fixes for the parent
//! to submit through the normal write turn after checking the provider's final result.
//!
//! State lives under `<state_path>/audit/`: `settings.json` for safe overrides, `state.json` for
//! the incremental watermark, `runs/<run-id>.json` for bounded history, `refused.json` for the
//! verified findings no fix has settled yet ([`refused`]), `tmp/` for per-run provider
//! configuration and staged requests, and `audit.lock` for a non-blocking exclusive `flock`.

mod conflicts;
mod guard;
mod maintenance;
pub mod refused;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, sync_channel};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};

use crate::config::{Config, ConfigError};
use crate::documents::time::Date;
use crate::git::Hooks;
use crate::health::{Finding, HealthReport};
use crate::organize::brief;
use crate::proposals::{self, ProposeOutcome};
use crate::record::registry;
use crate::session;
use crate::storage::StorageError;
use crate::turn::{
    Core, CoreError, CoreOptions, Outcome, Refusal, RefusalCode, TurnContext, WriteRequest,
};
use crate::view::{self, Settings};

pub(crate) use self::guard::timer_refusal;
pub use self::maintenance::{Counts as HealthCounts, Maintenance};
pub use self::refused::{RefusedFix, Unfixed};
pub use crate::config::{
    validate_audit_effort, validate_audit_model, validate_audit_provider, validate_audit_scope,
    validate_concrete_audit_provider, validate_provider_options,
};

/// One repair contract for the provider prompt and the audit MCP profile.
pub const AGENT_INSTRUCTIONS: &str = include_str!("audit/agent.md");

/// Built-in provider ids in `auto` priority order.
pub const BUILTIN_PROVIDERS: [&str; 5] =
    ["codex", "claude-code", "devin", "antigravity", "opencode"];
/// Effort levels accepted by the audit configuration.
pub const EFFORT_LEVELS: [&str; 6] = ["low", "medium", "high", "xhigh", "max", "ultra"];
/// Audit scopes.
pub const SCOPES: [&str; 2] = ["incremental", "full"];

/// What one concrete provider can express in an audit invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    pub effort_levels: Vec<String>,
    pub effort_requires_model: bool,
    pub supports_fast: bool,
    pub fast_label: Option<String>,
    pub supports_ultracode: bool,
    pub options_note: Option<String>,
}

/// Returns the capability contract of one concrete provider, or `None` for an unknown id.
pub fn provider_capabilities(provider: &str) -> Option<ProviderCapabilities> {
    let spec = crate::config::provider_capability_spec(provider)?;
    let (fast_label, options_note) = match provider {
        "codex" => (
            Some("priority service tier".to_owned()),
            Some("fast mode maps to the provider service tier".to_owned()),
        ),
        "claude-code" => (
            Some("fast mode".to_owned()),
            Some("fast mode and ultracode are passed through private provider settings".to_owned()),
        ),
        "opencode" => (
            None,
            Some(
                "effort is encoded as a model variant and requires a model without one".to_owned(),
            ),
        ),
        "custom" => (
            Some("fast mode".to_owned()),
            Some("fast mode and ultracode are exposed as audit environment variables".to_owned()),
        ),
        _ => (None, None),
    };
    Some(ProviderCapabilities {
        effort_levels: spec
            .effort_levels
            .iter()
            .map(|level| (*level).to_owned())
            .collect(),
        effort_requires_model: spec.effort_requires_model,
        supports_fast: spec.supports_fast,
        fast_label,
        supports_ultracode: spec.supports_ultracode,
        options_note,
    })
}

const DIR_MODE: libc::mode_t = 0o700;
const FILE_MODE: libc::mode_t = 0o600;
const OUTPUT_CAP: usize = 1024 * 1024;
pub(crate) const MAX_STAGED_FIXES: usize = 2;
const MODEL_FILE_CAP: usize = 8 * 1024 * 1024;
const MODEL_CATALOG_CAP: usize = 250;
const SUMMARY_CHARS: usize = 4000;
const ERROR_CHARS: usize = 1000;
const TERMINAL_MARKER: &str = "SECOND_BRAIN_AUDIT_RESULT:";
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Why an audit operation failed before a provider run could finish.
#[derive(Debug, thiserror::Error)]
pub enum AuditError {
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("{path} does not parse: {detail}")]
    Parse { path: PathBuf, detail: String },
    #[error("{0}")]
    Invalid(String),
    #[error("another audit holds the audit lock")]
    Busy,
    #[error("no usable audit provider was found")]
    NoProvider,
    #[error("audit provider {provider} is not usable: {detail}")]
    ProviderUnavailable { provider: String, detail: String },
    #[error("{0}")]
    Process(String),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Core(#[from] CoreError),
    #[error(transparent)]
    Query(#[from] view::QueryError),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Git(#[from] crate::git::GitError),
}

impl AuditError {
    /// The stable machine-readable error code.
    pub fn code(&self) -> &'static str {
        match self {
            AuditError::Io { .. } => "io",
            AuditError::Parse { .. } => "invalid_json",
            AuditError::Invalid(_) => "invalid_request",
            AuditError::Busy => "busy",
            AuditError::NoProvider => "no_provider",
            AuditError::ProviderUnavailable { .. } => "provider_unavailable",
            AuditError::Process(_) => "process",
            AuditError::Config(_) => "config",
            AuditError::Core(_) => "core",
            AuditError::Query(e) => e.code(),
            AuditError::Storage(e) => e.code(),
            AuditError::Git(_) => "git",
        }
    }
}

fn io_error(path: &Path, source: io::Error) -> AuditError {
    AuditError::Io {
        path: path.to_owned(),
        source,
    }
}

fn invalid_io(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}

fn c_name(name: &str) -> Result<CString, AuditError> {
    CString::new(name.as_bytes())
        .map_err(|_| AuditError::Invalid("an audit filename contains NUL".to_owned()))
}

fn c_path(path: &Path) -> Result<CString, AuditError> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| AuditError::Invalid("an audit path contains NUL".to_owned()))
}

fn close_on_exec(fd: RawFd) -> io::Result<File> {
    // SAFETY: fd is owned by the successful libc open/openat caller.
    let file = unsafe { File::from_raw_fd(fd) };
    Ok(file)
}

fn fstat(fd: RawFd) -> io::Result<libc::stat> {
    // SAFETY: stat points at valid memory and fd is inspected without taking ownership.
    unsafe {
        let mut stat: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut stat) == 0 {
            Ok(stat)
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

fn verify_dir(file: &File) -> io::Result<()> {
    let stat = fstat(file.as_raw_fd())?;
    if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(invalid_io("audit state entry is not a directory"));
    }
    if stat.st_uid != unsafe { libc::geteuid() } {
        return Err(invalid_io("audit state directory is owned by another user"));
    }
    Ok(())
}

fn verify_file(file: &File) -> io::Result<libc::stat> {
    let stat = fstat(file.as_raw_fd())?;
    if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(invalid_io("audit state entry is not a regular file"));
    }
    if stat.st_uid != unsafe { libc::geteuid() } {
        return Err(invalid_io("audit state file is owned by another user"));
    }
    Ok(stat)
}

fn open_path_dir(path: &Path) -> Result<File, AuditError> {
    let c = c_path(path)?;
    // SAFETY: the C string is valid for the call; the returned descriptor is owned.
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io_error(path, io::Error::last_os_error()));
    }
    let file = close_on_exec(fd).map_err(|e| io_error(path, e))?;
    verify_dir(&file).map_err(|e| io_error(path, e))?;
    Ok(file)
}

fn mkdirat(dirfd: RawFd, name: &str, path: &Path) -> Result<(), AuditError> {
    let c = c_name(name)?;
    // SAFETY: dirfd is an open directory descriptor and name is valid for the call.
    let rc = unsafe { libc::mkdirat(dirfd, c.as_ptr(), DIR_MODE) };
    if rc == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EEXIST) {
        return Ok(());
    }
    Err(io_error(path, error))
}

#[allow(clippy::unnecessary_cast)]
fn openat(
    dirfd: RawFd,
    name: &str,
    flags: i32,
    mode: libc::mode_t,
    path: &Path,
) -> Result<File, AuditError> {
    let c = c_name(name)?;
    // SAFETY: dirfd is an open directory descriptor and name is valid for the call; C varargs
    // promote `mode_t` (u16 on macOS) to `c_uint`.
    let fd = unsafe {
        libc::openat(
            dirfd,
            c.as_ptr(),
            flags | libc::O_CLOEXEC,
            mode as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io_error(path, io::Error::last_os_error()));
    }
    close_on_exec(fd).map_err(|e| io_error(path, e))
}

fn openat_dir(dirfd: RawFd, name: &str, parent: &Path) -> Result<File, AuditError> {
    let path = parent.join(name);
    let file = openat(
        dirfd,
        name,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        0,
        &path,
    )?;
    verify_dir(&file).map_err(|e| io_error(&path, e))?;
    Ok(file)
}

fn renameat(dirfd: RawFd, old: &str, new: &str, path: &Path) -> Result<(), AuditError> {
    let old = c_name(old)?;
    let new = c_name(new)?;
    // SAFETY: both names are valid for the call and dirfd pins their directory.
    let rc = unsafe { libc::renameat(dirfd, old.as_ptr(), dirfd, new.as_ptr()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io_error(path, io::Error::last_os_error()))
    }
}

fn unlinkat_flags(dirfd: RawFd, name: &str, path: &Path, flags: i32) -> Result<(), AuditError> {
    let c = c_name(name)?;
    // SAFETY: dirfd pins the directory whose entry is removed.
    let rc = unsafe { libc::unlinkat(dirfd, c.as_ptr(), flags) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io_error(path, io::Error::last_os_error()))
    }
}

fn unlinkat(dirfd: RawFd, name: &str, path: &Path) -> Result<(), AuditError> {
    unlinkat_flags(dirfd, name, path, 0)
}

/// Directory descriptors pinned below one state directory. Every later name lookup is relative
/// to these descriptors, so replacing `audit`, `runs` or `tmp` with a symlink cannot redirect I/O.
#[derive(Debug)]
struct PinnedDirs {
    _state: File,
    audit: File,
    runs: File,
    tmp: File,
    root: PathBuf,
}

impl PinnedDirs {
    fn open(state_path: &Path, create: bool) -> Result<PinnedDirs, AuditError> {
        if create {
            fs::create_dir_all(state_path).map_err(|e| io_error(state_path, e))?;
        }
        let state = open_path_dir(state_path)?;
        let audit_path = state_path.join("audit");
        if create {
            mkdirat(state.as_raw_fd(), "audit", &audit_path)?;
        }
        let audit = openat_dir(state.as_raw_fd(), "audit", state_path)?;
        for name in ["runs", "tmp"] {
            if create {
                mkdirat(audit.as_raw_fd(), name, &audit_path.join(name))?;
            }
        }
        let runs = openat_dir(audit.as_raw_fd(), "runs", &audit_path)?;
        let tmp = openat_dir(audit.as_raw_fd(), "tmp", &audit_path)?;
        Ok(PinnedDirs {
            _state: state,
            audit,
            runs,
            tmp,
            root: audit_path,
        })
    }

    fn names(fd: &File, path: &Path) -> Result<Vec<String>, AuditError> {
        let mut out = Vec::new();
        crate::vault::each_entry(fd, |listed| {
            if let Ok(name) = std::str::from_utf8(listed) {
                out.push(name.to_owned());
            }
            false
        })
        .map_err(|e| io_error(path, e))?;
        out.sort();
        Ok(out)
    }

    fn run_names(&self) -> Result<Vec<String>, AuditError> {
        Self::names(&self.runs, &self.root.join("runs"))
    }

    fn tmp_names(&self) -> Result<Vec<String>, AuditError> {
        Self::names(&self.tmp, &self.root.join("tmp"))
    }
}

fn open_dirs(state_path: &Path, create: bool) -> Result<PinnedDirs, AuditError> {
    PinnedDirs::open(state_path, create)
}

fn dirs_not_found(error: &AuditError) -> bool {
    matches!(error, AuditError::Io { source, .. } if source.kind() == io::ErrorKind::NotFound)
}

fn openat_read(dirfd: RawFd, name: &str, path: &Path) -> Result<Option<Vec<u8>>, AuditError> {
    let file = match openat(
        dirfd,
        name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
        path,
    ) {
        Ok(file) => file,
        Err(error) if dirs_not_found(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    read_state_file(&file, path).map(Some)
}

fn read_state_file(file: &File, path: &Path) -> Result<Vec<u8>, AuditError> {
    let stat = verify_file(file).map_err(|e| io_error(path, e))?;
    if stat.st_size > OUTPUT_CAP as i64 {
        return Err(AuditError::Invalid(format!(
            "{} exceeds the audit state size limit",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    file.take(OUTPUT_CAP as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| io_error(path, e))?;
    if bytes.len() > OUTPUT_CAP {
        return Err(AuditError::Invalid(format!(
            "{} exceeds the audit state size limit",
            path.display()
        )));
    }
    Ok(bytes)
}

fn atomic_write_at(dirfd: RawFd, name: &str, bytes: &[u8], path: &Path) -> Result<(), AuditError> {
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temp = format!(".{name}.{}.{}.tmp", std::process::id(), sequence);
    let temp_path = path.join(&temp);
    let mut opened = match openat(
        dirfd,
        &temp,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
        FILE_MODE,
        &temp_path,
    ) {
        Ok(file) => Some(file),
        Err(error) => {
            // Only an actually created temporary is unlinked; a pre-existing foreign name is left alone.
            if matches!(error, AuditError::Io { ref source, .. } if source.raw_os_error() == Some(libc::EEXIST))
            {
                None
            } else {
                return Err(error);
            }
        }
    };
    let result = (|| {
        let file = opened.as_mut().ok_or_else(|| {
            io_error(
                &temp_path,
                io::Error::new(io::ErrorKind::AlreadyExists, "temporary exists"),
            )
        })?;
        // SAFETY: the descriptor is open; mode tightening never affects another file.
        if unsafe { libc::fchmod(file.as_raw_fd(), FILE_MODE) } != 0 {
            return Err(io_error(&temp_path, io::Error::last_os_error()));
        }
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(|e| io_error(&temp_path, e))?;
        renameat(dirfd, &temp, name, path)?;
        // SAFETY: dirfd is open; syncing it publishes the rename on filesystems that need it.
        unsafe { libc::fsync(dirfd) };
        Ok(())
    })();
    if result.is_err() && opened.is_some() {
        let _ = unlinkat(dirfd, &temp, &temp_path);
    }
    result
}

fn write_json_at(
    dirfd: RawFd,
    name: &str,
    value: &impl Serialize,
    path: &Path,
) -> Result<(), AuditError> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|e| AuditError::Invalid(format!("audit JSON does not serialize: {e}")))?;
    atomic_write_at(dirfd, name, &bytes, path)
}

fn parse_bytes<T: for<'de> Deserialize<'de>>(path: &Path, bytes: &[u8]) -> Result<T, AuditError> {
    serde_json::from_slice(bytes).map_err(|e| AuditError::Parse {
        path: path.to_owned(),
        detail: e.to_string(),
    })
}

/// The audit directory under one Vault state directory.
pub fn audit_dir(state_path: &Path) -> PathBuf {
    state_path.join("audit")
}

fn read_root_json<T: for<'de> Deserialize<'de> + Default>(
    state_path: &Path,
    name: &str,
) -> Result<T, AuditError> {
    let dirs = match open_dirs(state_path, false) {
        Ok(dirs) => dirs,
        Err(error) if dirs_not_found(&error) => return Ok(T::default()),
        Err(error) => return Err(error),
    };
    let path = dirs.root.join(name);
    match openat_read(dirs.audit.as_raw_fd(), name, &path)? {
        Some(bytes) => parse_bytes(&path, &bytes),
        None => Ok(T::default()),
    }
}

fn flock(file: &File, blocking: bool) -> io::Result<bool> {
    loop {
        let flags = if blocking {
            libc::LOCK_EX
        } else {
            libc::LOCK_EX | libc::LOCK_NB
        };
        // SAFETY: the descriptor is open for the call.
        if unsafe { libc::flock(file.as_raw_fd(), flags) } == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(code) if !blocking && (code == libc::EWOULDBLOCK || code == libc::EAGAIN) => {
                return Ok(false);
            }
            _ => return Err(error),
        }
    }
}

fn named_lock(dirs: &PinnedDirs, name: &str, blocking: bool) -> Result<Option<File>, AuditError> {
    let path = dirs.root.join(name);
    let file = openat(
        dirs.audit.as_raw_fd(),
        name,
        libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW,
        FILE_MODE,
        &path,
    )?;
    verify_file(&file).map_err(|e| io_error(&path, e))?;
    // SAFETY: the descriptor is open; mode tightening never affects another file.
    if unsafe { libc::fchmod(file.as_raw_fd(), FILE_MODE) } != 0 {
        return Err(io_error(&path, io::Error::last_os_error()));
    }
    match flock(&file, blocking) {
        Ok(true) => Ok(Some(file)),
        Ok(false) => Ok(None),
        Err(e) => Err(io_error(&path, e)),
    }
}

/// Provider-specific UI-writable audit options.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fast: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ultracode: Option<bool>,
}

impl ProviderSettings {
    /// Whether no provider-specific option is set.
    pub fn is_empty(&self) -> bool {
        self.model.is_none()
            && self.effort.is_none()
            && self.fast.is_none()
            && self.ultracode.is_none()
    }
}

/// UI-writable audit settings. Every field is an override of `[audit]` in `config.toml`; the
/// command and extra arguments are deliberately absent here and can never be written by the UI.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AuditSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ultracode: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled_providers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_settings: BTreeMap<String, ProviderSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organize: Option<bool>,
}

fn validate_enabled_provider_list(enabled: &[String]) -> Result<(), AuditError> {
    let mut seen = BTreeSet::new();
    for provider in enabled {
        validate_concrete_audit_provider(provider).map_err(AuditError::Invalid)?;
        if !seen.insert(provider) {
            return Err(AuditError::Invalid(format!(
                "duplicate enabled audit provider {provider:?}"
            )));
        }
    }
    Ok(())
}

fn validate_provider_settings_map(
    provider_settings: &BTreeMap<String, ProviderSettings>,
) -> Result<(), AuditError> {
    for (provider, options) in provider_settings {
        validate_concrete_audit_provider(provider).map_err(AuditError::Invalid)?;
        if let Some(model) = &options.model {
            validate_audit_model(model).map_err(AuditError::Invalid)?;
        }
        if let Some(effort) = &options.effort {
            validate_audit_effort(effort).map_err(AuditError::Invalid)?;
        }
        crate::config::validate_provider_option_capabilities(
            provider,
            options.effort.as_deref(),
            options.fast,
            options.ultracode,
        )
        .map_err(AuditError::Invalid)?;
    }
    Ok(())
}

fn validate_settings_in(
    config: &Config,
    settings: &AuditSettings,
    validate_resolved: bool,
) -> Result<(), AuditError> {
    if let Some(provider) = &settings.provider {
        validate_audit_provider(provider).map_err(AuditError::Invalid)?;
        if provider == "custom" && config.audit.command.is_empty() {
            return Err(AuditError::Invalid(
                "provider custom needs [audit] command in config.toml".to_owned(),
            ));
        }
    }
    if let Some(model) = &settings.model {
        validate_audit_model(model).map_err(AuditError::Invalid)?;
    }
    if let Some(effort) = &settings.effort {
        validate_audit_effort(effort).map_err(AuditError::Invalid)?;
    }
    if let Some(scope) = &settings.scope {
        validate_audit_scope(scope).map_err(AuditError::Invalid)?;
    }
    if let Some(enabled) = &settings.enabled_providers {
        validate_enabled_provider_list(enabled)?;
    }
    validate_provider_settings_map(&settings.provider_settings)?;

    let effective = effective_settings(config, settings);
    if validate_resolved && effective.provider != "auto" {
        let resolved = resolve_options_for_provider(&effective, &effective.provider);
        validate_provider_options(
            &effective.provider,
            resolved.model.as_deref(),
            resolved.effort.as_deref(),
            resolved.fast,
            resolved.ultracode,
        )
        .map_err(AuditError::Invalid)?;
    }
    Ok(())
}

fn validate_settings(config: &Config, settings: &AuditSettings) -> Result<(), AuditError> {
    validate_settings_in(config, settings, true)
}

fn validate_settings_for_run(config: &Config, settings: &AuditSettings) -> Result<(), AuditError> {
    validate_settings_in(config, settings, false)
}

/// Loads `<state_path>/audit/settings.json`; a missing file means no overrides.
pub fn load_settings(state_path: &Path) -> Result<AuditSettings, AuditError> {
    read_root_json(state_path, "settings.json")
}

/// Atomically updates settings under the descriptor-pinned exclusive `settings.lock`.
pub fn update_settings(
    state_path: &Path,
    config: &Config,
    update: impl FnOnce(&mut AuditSettings),
) -> Result<AuditSettings, AuditError> {
    let dirs = open_dirs(state_path, true)?;
    let _lock = named_lock(&dirs, "settings.lock", true)?
        .ok_or_else(|| AuditError::Invalid("settings.lock could not be locked".to_owned()))?;
    let path = dirs.root.join("settings.json");
    let mut settings: AuditSettings =
        match openat_read(dirs.audit.as_raw_fd(), "settings.json", &path)? {
            Some(bytes) => parse_bytes(&path, &bytes)?,
            None => AuditSettings::default(),
        };
    update(&mut settings);
    settings.provider_settings.retain(|_, v| !v.is_empty());
    validate_settings(config, &settings)?;
    write_json_at(dirs.audit.as_raw_fd(), "settings.json", &settings, &path)?;
    Ok(settings)
}

/// Validates and atomically saves `<state_path>/audit/settings.json` at mode `0600`.
pub fn save_settings(
    state_path: &Path,
    config: &Config,
    settings: &AuditSettings,
) -> Result<(), AuditError> {
    update_settings(state_path, config, |current| *current = settings.clone()).map(|_| ())
}

/// The effective audit invocation. Provider, model, effort, scope and provider options may be
/// overridden by `settings.json`; command, extra arguments, timeout and history always come from
/// `config.toml`. This structure is internal input to process construction and is never serialized
/// for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveAuditSettings {
    pub provider: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub fast: Option<bool>,
    pub ultracode: Option<bool>,
    pub enabled_providers: Option<Vec<String>>,
    pub provider_settings: BTreeMap<String, ProviderSettings>,
    pub scope: String,
    pub organize: bool,
    pub command: Vec<String>,
    pub extra_args: Vec<String>,
    pub timeout_secs: u64,
    pub max_history: usize,
}

impl EffectiveAuditSettings {
    /// The display-safe projection: no command and no extra arguments.
    pub fn public(&self) -> PublicAuditSettings {
        PublicAuditSettings {
            provider: self.provider.clone(),
            model: self.model.clone(),
            effort: self.effort.clone(),
            fast: self.fast,
            ultracode: self.ultracode,
            enabled_providers: self.enabled_providers.clone(),
            provider_settings: self.provider_settings.clone(),
            scope: self.scope.clone(),
            organize: self.organize,
            timeout_secs: self.timeout_secs,
            max_history: self.max_history,
            custom_command_configured: !self.command.is_empty(),
        }
    }
}

/// The audit settings a CLI, UI or JSON caller may safely print.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicAuditSettings {
    pub provider: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub fast: Option<bool>,
    pub ultracode: Option<bool>,
    pub enabled_providers: Option<Vec<String>>,
    pub provider_settings: BTreeMap<String, ProviderSettings>,
    pub scope: String,
    pub organize: bool,
    pub timeout_secs: u64,
    pub max_history: usize,
    pub custom_command_configured: bool,
}

fn merged_provider_settings(
    config: &Config,
    overrides: &AuditSettings,
) -> BTreeMap<String, ProviderSettings> {
    let mut merged = BTreeMap::new();
    for (provider, options) in &config.audit.providers {
        merged.insert(
            provider.clone(),
            ProviderSettings {
                model: options.model.clone(),
                effort: options.effort.clone(),
                fast: options.fast,
                ultracode: options.ultracode,
            },
        );
    }
    for (provider, options) in &overrides.provider_settings {
        let base = merged.remove(provider).unwrap_or_default();
        merged.insert(
            provider.clone(),
            ProviderSettings {
                model: options.model.clone().or(base.model),
                effort: options.effort.clone().or(base.effort),
                fast: options.fast.or(base.fast),
                ultracode: options.ultracode.or(base.ultracode),
            },
        );
    }
    merged.retain(|_, options| !options.is_empty());
    merged
}

/// Merges UI settings over the validated `[audit]` defaults.
pub fn effective_settings(config: &Config, overrides: &AuditSettings) -> EffectiveAuditSettings {
    EffectiveAuditSettings {
        provider: overrides
            .provider
            .clone()
            .unwrap_or_else(|| config.audit.provider.clone()),
        model: overrides
            .model
            .clone()
            .or_else(|| config.audit.model.clone()),
        effort: overrides
            .effort
            .clone()
            .or_else(|| config.audit.effort.clone()),
        fast: overrides.fast.or(config.audit.fast),
        ultracode: overrides.ultracode.or(config.audit.ultracode),
        enabled_providers: overrides
            .enabled_providers
            .clone()
            .or_else(|| config.audit.enabled_providers.clone()),
        provider_settings: merged_provider_settings(config, overrides),
        scope: overrides
            .scope
            .clone()
            .unwrap_or_else(|| config.audit.scope.clone()),
        organize: overrides.organize.unwrap_or(config.audit.organize),
        command: config.audit.command.clone(),
        extra_args: config.audit.extra_args.clone(),
        timeout_secs: config.audit.timeout_secs,
        max_history: config.audit.max_history,
    }
}

/// Resolves model, effort, fast mode and ultracode for one concrete provider.
///
/// In automatic mode a global option is an explicit user choice across every provider and wins over
/// a provider-specific default. In concrete-provider mode the provider-specific setting is more
/// precise and wins over the global default. One-shot run overrides are applied separately by the
/// run path and always win over both.
pub fn resolve_options_for_provider(
    effective: &EffectiveAuditSettings,
    provider_id: &str,
) -> ProviderSettings {
    let specific = effective.provider_settings.get(provider_id);
    let automatic = effective.provider == "auto";
    let choose = |global: &Option<String>, specific: Option<&String>| {
        if automatic {
            global.clone().or_else(|| specific.cloned())
        } else {
            specific.cloned().or_else(|| global.clone())
        }
    };
    let choose_bool = |global: Option<bool>, specific: Option<bool>| {
        if automatic {
            global.or(specific)
        } else {
            specific.or(global)
        }
    };
    ProviderSettings {
        model: choose(&effective.model, specific.and_then(|s| s.model.as_ref())),
        effort: choose(&effective.effort, specific.and_then(|s| s.effort.as_ref())),
        fast: choose_bool(effective.fast, specific.and_then(|s| s.fast)),
        ultracode: choose_bool(effective.ultracode, specific.and_then(|s| s.ultracode)),
    }
}

/// Returns a copy of `effective` with model, effort, fast mode and ultracode resolved for one
/// concrete provider. The configured provider selection itself is preserved.
pub fn effective_for_provider(
    effective: &EffectiveAuditSettings,
    provider_id: &str,
) -> EffectiveAuditSettings {
    let resolved = resolve_options_for_provider(effective, provider_id);
    let mut out = effective.clone();
    out.model = resolved.model;
    out.effort = resolved.effort;
    out.fast = resolved.fast;
    out.ultracode = resolved.ultracode;
    out
}

/// Projects display-safe settings the way one concrete or automatically resolved provider would
/// use them, using an already detected provider snapshot. The second return value is the provider
/// automatic selection would currently choose, when one exists.
pub fn resolve_display_settings(
    config: &Config,
    overrides: &AuditSettings,
    detected: &[DetectedProvider],
) -> (PublicAuditSettings, Option<String>) {
    let effective = effective_settings(config, overrides);
    let mut automatic = effective.clone();
    automatic.provider = "auto".to_owned();
    let auto_target = choose_provider(&automatic, detected)
        .ok()
        .map(|provider| provider.id);
    if effective.provider == "auto" {
        if let Some(target) = &auto_target {
            return (
                effective_for_provider(&effective, target).public(),
                auto_target,
            );
        }
        return (effective.public(), auto_target);
    }
    (
        effective_for_provider(&effective, &effective.provider).public(),
        auto_target,
    )
}

fn validate_effective(effective: &EffectiveAuditSettings) -> Result<(), AuditError> {
    validate_audit_provider(&effective.provider).map_err(AuditError::Invalid)?;
    if let Some(model) = &effective.model {
        validate_audit_model(model).map_err(AuditError::Invalid)?;
    }
    if let Some(effort) = &effective.effort {
        validate_audit_effort(effort).map_err(AuditError::Invalid)?;
    }
    validate_audit_scope(&effective.scope).map_err(AuditError::Invalid)?;
    if effective.provider == "custom" && effective.command.is_empty() {
        return Err(AuditError::Invalid(
            "provider custom needs [audit] command in config.toml".to_owned(),
        ));
    }
    if let Some(enabled) = &effective.enabled_providers {
        let mut seen = BTreeSet::new();
        for provider in enabled {
            validate_concrete_audit_provider(provider).map_err(AuditError::Invalid)?;
            if !seen.insert(provider) {
                return Err(AuditError::Invalid(format!(
                    "duplicate enabled audit provider {provider:?}"
                )));
            }
        }
    }
    validate_provider_settings_map(&effective.provider_settings)?;
    Ok(())
}

/// The watermark of the last audit whose result may serve as the incremental baseline.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AuditWatermark {
    pub last_run_id: Option<String>,
    pub last_completed_at: Option<String>,
    pub last_vault_head: Option<String>,
    pub last_repo_heads: BTreeMap<String, String>,
    pub last_fingerprint: Option<String>,
    /// Kept independently of run history: skipped and manual runs can evict the last timer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_timer_day: Option<String>,
    pub next_timer_page: usize,
}

/// Loads `<state_path>/audit/state.json`; a missing file means no completed baseline.
pub fn load_watermark(state_path: &Path) -> Result<AuditWatermark, AuditError> {
    read_root_json(state_path, "state.json")
}

fn save_watermark_in(dirs: &PinnedDirs, watermark: &AuditWatermark) -> Result<(), AuditError> {
    write_json_at(
        dirs.audit.as_raw_fd(),
        "state.json",
        watermark,
        &dirs.root.join("state.json"),
    )
}

/// Final or live state of one audit run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditStatus {
    Running,
    SkippedUnchanged,
    Clean,
    Applied,
    Proposed,
    /// The run verified findings and could fix none of them: every fix was refused.
    Refused,
    Failed,
}

impl AuditStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            AuditStatus::Running => "running",
            AuditStatus::SkippedUnchanged => "skipped_unchanged",
            AuditStatus::Clean => "clean",
            AuditStatus::Applied => "applied",
            AuditStatus::Proposed => "proposed",
            AuditStatus::Refused => "refused",
            AuditStatus::Failed => "failed",
        }
    }

    /// Whether the run read its whole scope and reported: its watermark counts.
    pub fn completed(self) -> bool {
        matches!(
            self,
            AuditStatus::Clean
                | AuditStatus::Applied
                | AuditStatus::Proposed
                | AuditStatus::Refused
        )
    }
}

/// One audit run record. `summary` and `error` are bounded, control-sanitized and home-redacted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditRun {
    pub id: String,
    pub started_at: String,
    #[serde(default)]
    pub started_at_nanos: u128,
    pub finished_at: Option<String>,
    pub trigger: String,
    pub scope: String,
    pub forced: bool,
    #[serde(default)]
    pub organize: bool,
    #[serde(default)]
    pub split_candidates: usize,
    #[serde(default)]
    pub group_candidates: usize,
    pub provider: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ultracode: Option<bool>,
    pub status: AuditStatus,
    pub vault_head: Option<String>,
    pub fingerprint: Option<String>,
    pub changed_vault_files: usize,
    pub changed_repos: usize,
    pub health_errors: usize,
    pub health_advisories: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maintenance: Option<Maintenance>,
    pub proposals_created: Vec<String>,
    /// Automatically applied request ids and their Vault commits, never approval receipts.
    #[serde(default)]
    pub applied: BTreeMap<String, String>,
    /// Verified findings this run could not fix, with the rule that refused each fix.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<RefusedFix>,
    pub summary: String,
    pub error: Option<String>,
}

/// Run history plus the filenames whose JSON could not be read as a run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunHistory {
    pub runs: Vec<AuditRun>,
    pub unreadable: Vec<String>,
}

fn sort_runs(runs: &mut [AuditRun]) {
    runs.sort_by(|a, b| {
        b.started_at
            .cmp(&a.started_at)
            .then_with(|| b.started_at_nanos.cmp(&a.started_at_nanos))
            .then_with(|| b.id.cmp(&a.id))
    });
}

fn load_history_in(dirs: &PinnedDirs, limit: usize) -> Result<RunHistory, AuditError> {
    let mut history = RunHistory::default();
    for name in dirs.run_names()? {
        if !name.ends_with(".json") {
            continue;
        }
        let path = dirs.root.join("runs").join(&name);
        let parsed = openat_read(dirs.runs.as_raw_fd(), &name, &path)
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<AuditRun>(&bytes).ok());
        match parsed {
            Some(run) => history.runs.push(run),
            None => history.unreadable.push(name),
        }
    }
    sort_runs(&mut history.runs);
    history.runs.truncate(limit);
    history.unreadable.sort();
    Ok(history)
}

/// Loads run records newest first, capped by `limit`, while skipping unreadable run files. A
/// record that says `running` without a process behind it reads as failed: nothing else would
/// ever end it.
pub fn load_run_history(state_path: &Path, limit: usize) -> Result<RunHistory, AuditError> {
    let dirs = match open_dirs(state_path, false) {
        Ok(dirs) => dirs,
        Err(error) if dirs_not_found(&error) => return Ok(RunHistory::default()),
        Err(error) => return Err(error),
    };
    let asked = now_nanos();
    let mut history = load_history_in(&dirs, limit)?;
    let open = |run: &AuditRun| run.status == AuditStatus::Running;
    if history.runs.iter().any(open) {
        // One lock, one live run: the newest. A run that ended since the first read has its last
        // word on disk by now, and one that started since is not judged.
        let live = usize::from(is_running(state_path));
        if live == 0 {
            history = load_history_in(&dirs, limit)?;
        }
        for run in history
            .runs
            .iter_mut()
            .filter(|run| open(run))
            .skip(live)
            .filter(|run| run.started_at_nanos < asked)
        {
            run.status = AuditStatus::Failed;
            run.error = Some("The audit's process ended before the audit did.".to_owned());
        }
    }
    Ok(history)
}

/// How the scheduled audits of a Vault stand, from its run records.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Schedule {
    /// When the last scheduled run started, and how it ended. None when no timer ever ran one.
    pub last_started: Option<String>,
    pub last_status: Option<AuditStatus>,
    /// The day a scheduled run last read its scope, or found nothing new to read.
    pub last_finished: Option<String>,
}

/// How many days may pass after the last finished scheduled audit before one is overdue.
pub const SCHEDULE_DAYS: i64 = 2;

impl Schedule {
    /// Whether a Vault that has scheduled audits went too long without a finished one.
    pub fn overdue(&self, now: f64) -> bool {
        let today = (now / 86_400.0).floor() as i64;
        let since = |text: &String| view::day_of(text).map(|day| today - day);
        match (&self.last_finished, &self.last_started) {
            (Some(at), _) => since(at).is_none_or(|days| days > SCHEDULE_DAYS),
            // Never finished: the first failure is worth saying at once.
            (None, Some(_)) => self.last_status != Some(AuditStatus::Running),
            (None, None) => false,
        }
    }
}

/// The scheduled audits of the Vault whose state is at `state_path`.
pub fn schedule(state_path: &Path) -> Result<Schedule, AuditError> {
    let runs = load_runs(state_path, usize::MAX)?;
    let mut timed = runs.iter().filter(|run| run.trigger == "timer").peekable();
    let last = timed.peek().copied();
    let ended = timed
        .find(|run| run.status.completed() || run.status == AuditStatus::SkippedUnchanged)
        .map(|run| run.finished_at.clone().unwrap_or(run.started_at.clone()));
    // The watermark outlives the pruned records of a busy history.
    let marked = load_watermark(state_path)?.last_timer_day;
    Ok(Schedule {
        last_started: last.map(|run| run.started_at.clone()),
        last_status: last.map(|run| run.status),
        last_finished: ended.max(marked),
    })
}

/// Loads readable run records newest first (`started_at` and nanoseconds descending), capped by `limit`.
pub fn load_runs(state_path: &Path, limit: usize) -> Result<Vec<AuditRun>, AuditError> {
    Ok(load_run_history(state_path, limit)?.runs)
}

fn write_run_in(dirs: &PinnedDirs, run: &AuditRun) -> Result<(), AuditError> {
    if !valid_run_id(&run.id) {
        return Err(AuditError::Invalid(format!(
            "audit run id {:?} is unsafe",
            run.id
        )));
    }
    write_json_at(
        dirs.runs.as_raw_fd(),
        &format!("{}.json", run.id),
        run,
        &dirs.root.join("runs").join(format!("{}.json", run.id)),
    )
}

/// Removes oldest readable run records beyond `max_history`, skips unreadable files, and always
/// keeps `keep_id` even when it would fall outside the retention count.
pub fn prune_runs(
    state_path: &Path,
    max_history: usize,
    keep_id: Option<&str>,
) -> Result<usize, AuditError> {
    let dirs = match open_dirs(state_path, false) {
        Ok(dirs) => dirs,
        Err(error) if dirs_not_found(&error) => return Ok(0),
        Err(error) => return Err(error),
    };
    prune_runs_in(&dirs, max_history, keep_id)
}

fn prune_runs_in(
    dirs: &PinnedDirs,
    max_history: usize,
    keep_id: Option<&str>,
) -> Result<usize, AuditError> {
    let history = load_history_in(dirs, usize::MAX)?;
    let mut removed = 0;
    for (index, run) in history.runs.iter().enumerate() {
        if index < max_history || Some(run.id.as_str()) == keep_id {
            continue;
        }
        let name = format!("{}.json", run.id);
        let path = dirs.root.join("runs").join(&name);
        match unlinkat(dirs.runs.as_raw_fd(), &name, &path) {
            Ok(()) => removed += 1,
            Err(error) if dirs_not_found(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(removed)
}

/// Whether `id` is safe to use as an audit run id (`^[A-Za-z0-9._-]{1,80}$`).
pub fn valid_run_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn reconcile_interrupted_runs(dirs: &PinnedDirs) -> Result<(), AuditError> {
    for name in dirs.run_names()? {
        if !name.ends_with(".json") {
            continue;
        }
        let path = dirs.root.join("runs").join(&name);
        let Some(bytes) = openat_read(dirs.runs.as_raw_fd(), &name, &path)? else {
            continue;
        };
        let Ok(mut run) = serde_json::from_slice::<AuditRun>(&bytes) else {
            continue;
        };
        if run.status != AuditStatus::Running {
            continue;
        }
        run.status = AuditStatus::Failed;
        run.finished_at = Some(now_parts().0);
        run.error = Some("previous audit process exited unexpectedly".to_owned());
        if run.summary.is_empty() {
            run.summary = "The audit process exited before writing a result.".to_owned();
        }
        write_run_in(dirs, &run)?;
    }
    Ok(())
}

/// Removes what earlier runs left in `tmp/`, folders with their contents. An entry that cannot be
/// removed is left where it is: names carry the run id, so it is in nobody's way. The working
/// folder of a model refresh is not touched while one runs.
fn sweep_tmp(dirs: &PinnedDirs) -> Result<(), AuditError> {
    let mut refreshing = None;
    for name in dirs.tmp_names()? {
        if name == "." || name == ".." {
            continue;
        }
        if name.starts_with(MODEL_PROBE_PREFIX)
            && *refreshing
                .get_or_insert_with(|| matches!(named_lock(dirs, "models.lock", false), Ok(None)))
        {
            continue;
        }
        let path = dirs.root.join("tmp").join(&name);
        if let Err(AuditError::Io { source, .. }) = unlinkat(dirs.tmp.as_raw_fd(), &name, &path)
            && matches!(source.raw_os_error(), Some(libc::EISDIR | libc::EPERM))
        {
            // `tmp` is private and pinned, and `remove_dir_all` follows no symlink.
            let _ = fs::remove_dir_all(&path);
        }
    }
    Ok(())
}

/// The name of a model refresh's working folder begins with this.
const MODEL_PROBE_PREFIX: &str = "model-probe-";

struct AuditProbeDir {
    path: PathBuf,
    _dir: File,
}

impl Drop for AuditProbeDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn create_model_probe_dir(dirs: &PinnedDirs) -> Result<AuditProbeDir, AuditError> {
    for _ in 0..100 {
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let name = format!("{MODEL_PROBE_PREFIX}{}-{}", std::process::id(), sequence);
        let path = dirs.root.join("tmp").join(&name);
        let c = c_name(&name)?;
        // SAFETY: the pinned temporary directory descriptor and valid name are passed to mkdirat.
        let rc = unsafe { libc::mkdirat(dirs.tmp.as_raw_fd(), c.as_ptr(), DIR_MODE) };
        if rc != 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EEXIST) {
                continue;
            }
            return Err(io_error(&path, error));
        }
        let result = (|| {
            let dir = openat_dir(dirs.tmp.as_raw_fd(), &name, &dirs.root.join("tmp"))?;
            // SAFETY: the descriptor is open; mode tightening never affects another file.
            if unsafe { libc::fchmod(dir.as_raw_fd(), DIR_MODE) } != 0 {
                return Err(io_error(&path, io::Error::last_os_error()));
            }
            Ok(dir)
        })();
        match result {
            Ok(dir) => return Ok(AuditProbeDir { path, _dir: dir }),
            Err(error) => {
                let _ = unlinkat_flags(dirs.tmp.as_raw_fd(), &name, &path, libc::AT_REMOVEDIR);
                return Err(error);
            }
        }
    }
    Err(AuditError::Invalid(
        "a private model probe directory could not be created".to_owned(),
    ))
}

/// A held audit lock. Dropping it unlocks and releases the flock and its pinned directory
/// descriptors.
#[derive(Debug)]
pub struct AuditLock {
    _file: File,
    _dirs: PinnedDirs,
}

impl Drop for AuditLock {
    fn drop(&mut self) {
        // Explicit LOCK_UN releases the flock immediately even if another thread is mid-fork
        // before execve closes O_CLOEXEC descriptors.
        // SAFETY: `_file` is an open descriptor owned exclusively by this lock guard.
        unsafe { libc::flock(self._file.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Takes `<state_path>/audit/audit.lock` when it is free, creating it privately when needed.
/// A successful acquisition first reconciles interrupted runs and sweeps stale temporary files.
pub fn try_lock(state_path: &Path) -> Result<Option<AuditLock>, AuditError> {
    let dirs = open_dirs(state_path, true)?;
    // [`is_running`] asks by taking the lock for an instant: a second look tells that from a run.
    let deadline = Instant::now() + Duration::from_millis(200);
    let file = loop {
        match named_lock(&dirs, "audit.lock", false)? {
            Some(file) => break file,
            None if Instant::now() >= deadline => return Ok(None),
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    reconcile_interrupted_runs(&dirs)?;
    sweep_tmp(&dirs)?;
    Ok(Some(AuditLock {
        _file: file,
        _dirs: dirs,
    }))
}

/// Whether an audit lock is currently held. This probes an existing lock file without creating one.
pub fn is_running(state_path: &Path) -> bool {
    let Ok(dirs) = open_dirs(state_path, false) else {
        return false;
    };
    let path = dirs.root.join("audit.lock");
    let Ok(file) = openat(
        dirs.audit.as_raw_fd(),
        "audit.lock",
        libc::O_RDWR | libc::O_NOFOLLOW,
        0,
        &path,
    ) else {
        return false;
    };
    matches!(flock(&file, false), Ok(false))
}

/// One provider's detection state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DetectedProvider {
    pub id: String,
    pub label: String,
    pub binary: String,
    pub available: bool,
    pub binary_found: bool,
    pub config_found: bool,
    pub selectable: bool,
    pub note: String,
}

fn executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn absolute_executable(path: &Path) -> Option<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let resolved = crate::config::resolved(&joined);
    executable(&resolved).then_some(resolved)
}

/// The environment provider detection and model discovery may read. Tests pass an isolated home
/// and executable search path; production uses the process environment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditEnv {
    pub home: Option<PathBuf>,
    pub path_dirs: Vec<PathBuf>,
    pub codex_home: Option<PathBuf>,
}

impl AuditEnv {
    /// The relevant parts of the process environment.
    pub fn from_process() -> AuditEnv {
        let absolute = |value: Option<std::ffi::OsString>| {
            value.map(PathBuf::from).filter(|path| path.is_absolute())
        };
        AuditEnv {
            home: absolute(std::env::var_os("HOME")),
            path_dirs: std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .collect(),
            codex_home: absolute(std::env::var_os("CODEX_HOME")),
        }
    }

    /// An isolated environment rooted at `home` with exactly `path_dirs` searched for provider
    /// executables.
    #[doc(hidden)]
    pub fn isolated(home: PathBuf, path_dirs: Vec<PathBuf>) -> AuditEnv {
        AuditEnv {
            home: Some(home),
            path_dirs,
            codex_home: None,
        }
    }
}

fn search_dirs_in(env: &AuditEnv) -> Vec<PathBuf> {
    let mut out = env.path_dirs.clone();
    if let Some(home) = &env.home {
        for suffix in [".local/bin", ".opencode/bin", ".cargo/bin"] {
            out.push(home.join(suffix));
        }
    }
    let mut seen = BTreeSet::new();
    out.into_iter().filter(|p| seen.insert(p.clone())).collect()
}

fn resolve_executable_in(program: &str, env: &AuditEnv) -> Option<PathBuf> {
    let path = Path::new(program);
    if path.is_absolute() || program.contains('/') {
        return absolute_executable(path);
    }
    search_dirs_in(env)
        .into_iter()
        .map(|dir| dir.join(program))
        .find_map(|p| absolute_executable(&p))
}

fn resolve_executable(program: &str) -> Option<PathBuf> {
    resolve_executable_in(program, &AuditEnv::from_process())
}

fn home_file_exists_in(env: &AuditEnv, parts: &[&str]) -> bool {
    let Some(home) = &env.home else {
        return false;
    };
    parts.iter().any(|part| home.join(part).is_file())
}

fn codex_dir_in(env: &AuditEnv) -> Option<PathBuf> {
    if let Some(path) = &env.codex_home {
        return Some(path.clone());
    }
    env.home.as_ref().map(|home| home.join(".codex"))
}

/// Detects built-in providers and the configured custom command in one environment without
/// exposing home paths.
pub fn detect_providers_with_env(config: &Config, env: &AuditEnv) -> Vec<DetectedProvider> {
    let specs = [
        ("codex", "Codex", "codex", vec![".codex/config.toml"]),
        ("claude-code", "Claude Code", "claude", vec![".claude.json"]),
        (
            "devin",
            "Devin",
            "devin",
            vec![".config/devin/mcp_config.json", ".config/devin/config.json"],
        ),
        (
            "antigravity",
            "Antigravity",
            "agy",
            vec![
                ".gemini/config/mcp_config.json",
                ".gemini/antigravity/mcp_config.json",
            ],
        ),
        (
            "opencode",
            "OpenCode",
            "opencode",
            vec![
                ".config/opencode/opencode.jsonc",
                ".config/opencode/opencode.json",
            ],
        ),
    ];
    let mut out = Vec::new();
    for (id, label, binary, configs) in specs {
        let binary_found = resolve_executable_in(binary, env).is_some();
        let config_found = if id == "codex" {
            codex_dir_in(env).is_some_and(|dir| dir.join("config.toml").is_file())
        } else {
            home_file_exists_in(env, &configs)
        };
        let available = binary_found && config_found;
        let note = match (binary_found, config_found) {
            (true, true) => "binary and provider configuration found",
            (true, false) => "binary found; provider configuration was not found",
            (false, true) => "provider configuration found; binary was not found",
            (false, false) => "neither binary nor provider configuration was found",
        }
        .to_owned();
        out.push(DetectedProvider {
            id: id.to_owned(),
            label: label.to_owned(),
            binary: binary.to_owned(),
            available,
            binary_found,
            config_found,
            selectable: binary_found,
            note,
        });
    }
    if !config.audit.command.is_empty() {
        let program = &config.audit.command[0];
        let available = resolve_executable_in(program, env).is_some();
        out.push(DetectedProvider {
            id: "custom".to_owned(),
            label: "Custom (config.toml)".to_owned(),
            binary: "custom".to_owned(),
            available,
            binary_found: available,
            config_found: true,
            selectable: available,
            note: if available {
                "configured command resolves as executable".to_owned()
            } else {
                "configured command is not executable or is not on the search path".to_owned()
            },
        });
    }
    out
}

/// Detects built-in providers and the configured custom command without exposing home paths.
pub fn detect_providers(config: &Config) -> Vec<DetectedProvider> {
    detect_providers_with_env(config, &AuditEnv::from_process())
}

/// One model discovered for a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredModel {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effort_levels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_fast: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_ultracode: Option<bool>,
}

/// The cached model discovery result for one provider.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderModelCache {
    pub models: Vec<DiscoveredModel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// The on-disk provider model cache.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelsCache {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refreshed_at: Option<String>,
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderModelCache>,
}

/// The read-only catalog presented for one provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderCatalog {
    pub provider_id: String,
    pub capabilities: ProviderCapabilities,
    pub models: Vec<DiscoveredModel>,
    pub source: String,
    pub note: Option<String>,
}

/// Loads `<state_path>/audit/models-cache.json`. A missing or corrupt cache is an empty cache so
/// discovery remains available even when a previous refresh was interrupted or damaged.
pub fn load_models_cache(state_path: &Path) -> Result<ModelsCache, AuditError> {
    match read_root_json(state_path, "models-cache.json") {
        Ok(cache) => Ok(cache),
        Err(AuditError::Parse { .. } | AuditError::Invalid(_)) => Ok(ModelsCache::default()),
        Err(error) => Err(error),
    }
}

fn read_bounded_file(path: &Path, cap: usize) -> Option<Vec<u8>> {
    let c = c_path(path).ok()?;
    // SAFETY: the C string is valid for the call; the returned descriptor is owned below.
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: fd is owned by this function after the successful open.
    let file = unsafe { File::from_raw_fd(fd) };
    let stat = fstat(file.as_raw_fd()).ok()?;
    if stat.st_mode & libc::S_IFMT != libc::S_IFREG || stat.st_size > cap as i64 {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(cap as u64 + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() <= cap).then_some(bytes)
}

fn read_bounded_json(path: &Path) -> Option<Json> {
    serde_json::from_slice(&read_bounded_file(path, MODEL_FILE_CAP)?).ok()
}

/// JSON with comments (`//` and `/* */`) and trailing commas made plain JSON. Text inside
/// strings is kept as it is.
fn jsonc_to_json(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut stripped = String::with_capacity(text.len());
    let mut i = 0;
    let mut in_string = false;
    while i < chars.len() {
        let c = chars[i];
        if in_string {
            stripped.push(c);
            if c == '\\' && i + 1 < chars.len() {
                stripped.push(chars[i + 1]);
                i += 1;
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            in_string = true;
            stripped.push(c);
        } else if c == '/' && chars.get(i + 1) == Some(&'/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
            stripped.push(' ');
            continue;
        } else {
            stripped.push(c);
        }
        i += 1;
    }
    let chars: Vec<char> = stripped.chars().collect();
    let mut out = String::with_capacity(stripped.len());
    let mut in_string = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if in_string {
            out.push(c);
            if c == '\\' && i + 1 < chars.len() {
                out.push(chars[i + 1]);
                i += 1;
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            in_string = true;
            out.push(c);
        } else if c == ',' {
            let next = chars[i + 1..].iter().find(|c| !c.is_whitespace());
            if !matches!(next, Some('}' | ']')) {
                out.push(c);
            }
        } else {
            out.push(c);
        }
        i += 1;
    }
    out
}

fn read_bounded_jsonc(path: &Path) -> Option<Json> {
    let bytes = read_bounded_file(path, MODEL_FILE_CAP)?;
    let text = String::from_utf8(bytes).ok()?;
    serde_json::from_str(&jsonc_to_json(&text)).ok()
}

fn valid_model_id(id: &str) -> bool {
    validate_audit_model(id).is_ok()
}

fn discovered_model(
    id: &str,
    label: Option<&str>,
    effort_levels: Vec<String>,
    supports_fast: Option<bool>,
    supports_ultracode: Option<bool>,
) -> Option<DiscoveredModel> {
    if !valid_model_id(id) {
        return None;
    }
    let label = clean_text(&redact_home_paths(label.unwrap_or(id)), 120);
    let mut efforts = Vec::new();
    for effort in effort_levels {
        if validate_audit_effort(&effort).is_ok() && !efforts.contains(&effort) {
            efforts.push(effort);
        }
    }
    Some(DiscoveredModel {
        id: id.to_owned(),
        label: if label.is_empty() {
            id.to_owned()
        } else {
            label
        },
        effort_levels: efforts,
        supports_fast,
        supports_ultracode,
    })
}

fn push_discovered_model(models: &mut Vec<DiscoveredModel>, model: Option<DiscoveredModel>) {
    let Some(model) = model else {
        return;
    };
    if let Some(known) = models.iter_mut().find(|known| known.id == model.id) {
        if known.label == known.id && model.label != model.id {
            known.label = model.label;
        }
        if known.effort_levels.is_empty() {
            known.effort_levels = model.effort_levels;
        }
        if known.supports_fast.is_none() {
            known.supports_fast = model.supports_fast;
        }
        if known.supports_ultracode.is_none() {
            known.supports_ultracode = model.supports_ultracode;
        }
        return;
    }
    if models.len() >= MODEL_CATALOG_CAP {
        return;
    }
    models.push(model);
}

fn push_simple_model(models: &mut Vec<DiscoveredModel>, id: Option<&str>, label: Option<&str>) {
    if let Some(id) = id {
        push_discovered_model(
            models,
            discovered_model(id, label.or(Some(id)), Vec::new(), None, None),
        );
    }
}

fn json_string(value: &Json) -> Option<&str> {
    value.as_str().filter(|text| !text.trim().is_empty())
}

fn parse_codex_models_cache(bytes: &[u8]) -> Vec<DiscoveredModel> {
    let Ok(json) = serde_json::from_slice::<Json>(bytes) else {
        return Vec::new();
    };
    let Some(entries) = json.get("models").and_then(Json::as_array) else {
        return Vec::new();
    };
    let listed: Vec<&Json> = entries
        .iter()
        .filter(|entry| entry.get("visibility").and_then(Json::as_str) == Some("list"))
        .collect();
    let any_visibility = entries
        .iter()
        .any(|entry| entry.get("visibility").is_some());
    let entries: Vec<&Json> = if !listed.is_empty() {
        listed
    } else if any_visibility {
        Vec::new()
    } else {
        entries.iter().collect()
    };
    let mut out = Vec::new();
    for entry in entries {
        let Some(slug) = entry.get("slug").and_then(json_string) else {
            continue;
        };
        let label = entry.get("display_name").and_then(json_string);
        let effort_levels = entry
            .get("supported_reasoning_levels")
            .and_then(Json::as_array)
            .map(|levels| {
                levels
                    .iter()
                    .filter_map(|level| {
                        level
                            .as_str()
                            .or_else(|| level.get("effort").and_then(Json::as_str))
                            .map(str::to_owned)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let supports_fast = entry
            .get("service_tiers")
            .and_then(Json::as_array)
            .map(|tiers| !tiers.is_empty());
        push_discovered_model(
            &mut out,
            discovered_model(slug, label, effort_levels, supports_fast, None),
        );
    }
    out
}

fn codex_config_model(dir: &Path) -> Option<String> {
    let bytes = read_bounded_file(&dir.join("config.toml"), MODEL_FILE_CAP)?;
    let text = String::from_utf8(bytes).ok()?;
    let value = toml::from_str::<toml::Value>(&text).ok()?;
    value
        .get("model")
        .and_then(toml::Value::as_str)
        .filter(|model| valid_model_id(model))
        .map(str::to_owned)
}

fn read_codex_local_models_in(env: &AuditEnv) -> Vec<DiscoveredModel> {
    let Some(dir) = codex_dir_in(env) else {
        return Vec::new();
    };
    let mut out = read_bounded_file(&dir.join("models_cache.json"), MODEL_FILE_CAP)
        .map(|bytes| parse_codex_models_cache(&bytes))
        .unwrap_or_default();
    push_simple_model(
        &mut out,
        codex_config_model(&dir).as_deref(),
        Some("configured model"),
    );
    out
}

fn claude_fallback_aliases() -> Vec<DiscoveredModel> {
    [
        ("opus", "Opus (alias)"),
        ("sonnet", "Sonnet (alias)"),
        ("haiku", "Haiku (alias)"),
    ]
    .into_iter()
    .filter_map(|(id, label)| discovered_model(id, Some(label), Vec::new(), None, None))
    .collect()
}

fn claude_sectioned_entries(models: &Json) -> Vec<&Json> {
    if let Some(entries) = models.as_array() {
        let mut ranked: Vec<(usize, usize, &Json)> = entries
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let rank = match entry.get("section").and_then(Json::as_str) {
                    Some("main") => 0,
                    Some("overflow") => 1,
                    _ => 2,
                };
                (rank, index, entry)
            })
            .collect();
        ranked.sort_by_key(|(rank, index, _)| (*rank, *index));
        return ranked.into_iter().map(|(_, _, entry)| entry).collect();
    }
    let mut out = Vec::new();
    if let Some(sections) = models.as_object() {
        for key in ["main", "overflow"] {
            if let Some(entries) = sections.get(key).and_then(Json::as_array) {
                out.extend(entries.iter());
            }
        }
    }
    out
}

fn parse_claude_model_catalog(bytes: &[u8]) -> (Vec<DiscoveredModel>, bool) {
    let Ok(json) = serde_json::from_slice::<Json>(bytes) else {
        return (claude_fallback_aliases(), true);
    };
    let config = json.get("catalog").and_then(|v| v.get("config"));
    let mut out = Vec::new();
    if let Some(models) = config.and_then(|v| v.get("models")) {
        for entry in claude_sectioned_entries(models) {
            let Some(id) = entry.get("id").and_then(json_string) else {
                continue;
            };
            let label = entry.get("name").and_then(json_string);
            let effort_levels = entry
                .get("runtime")
                .and_then(|v| v.get("effort_levels"))
                .and_then(Json::as_array)
                .map(|levels| {
                    levels
                        .iter()
                        .filter_map(|level| level.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let supports_fast = Some(entry.get("fast_mode").is_some_and(|value| !value.is_null()));
            push_discovered_model(
                &mut out,
                discovered_model(id, label, effort_levels, supports_fast, Some(true)),
            );
        }
    }
    if let Some(aliases) = config
        .and_then(|v| v.get("provider_alias_targets"))
        .and_then(Json::as_object)
    {
        for (alias, target) in aliases {
            let target = target
                .as_str()
                .or_else(|| target.get("default").and_then(Json::as_str))
                .unwrap_or_default();
            let label = if target.is_empty() {
                alias.clone()
            } else {
                format!("{alias} -> {target}")
            };
            push_discovered_model(
                &mut out,
                discovered_model(alias, Some(&label), Vec::new(), None, None),
            );
        }
    }
    if out.is_empty() {
        return (claude_fallback_aliases(), true);
    }
    (out, false)
}

fn newest_claude_catalog(home: &Path) -> Option<PathBuf> {
    let dir = home.join(".claude/cache/model-catalog");
    let mut newest: Option<(SystemTime, PathBuf)> = None;
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.ends_with("-cc.json") || !path.is_file() {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
        if newest.as_ref().is_none_or(|(time, current)| {
            modified > *time || modified == *time && path.as_os_str() > current.as_os_str()
        }) {
            newest = Some((modified, path));
        }
    }
    newest.map(|(_, path)| path)
}

fn read_claude_local_models_in(env: &AuditEnv) -> (Vec<DiscoveredModel>, bool) {
    let Some(home) = &env.home else {
        return (claude_fallback_aliases(), true);
    };
    let (mut out, aliases) = newest_claude_catalog(home)
        .and_then(|path| read_bounded_file(&path, MODEL_FILE_CAP))
        .map(|bytes| parse_claude_model_catalog(&bytes))
        .unwrap_or_else(|| (claude_fallback_aliases(), true));
    let settings_model = read_bounded_json(&home.join(".claude/settings.json"))
        .and_then(|json| json.get("model").and_then(Json::as_str).map(str::to_owned));
    push_simple_model(
        &mut out,
        settings_model.as_deref(),
        Some("configured model"),
    );
    (out, aliases)
}

fn collect_json_strings(value: &Json, out: &mut Vec<String>) {
    match value {
        Json::String(text) => out.push(text.clone()),
        Json::Array(items) => {
            for item in items {
                collect_json_strings(item, out);
            }
        }
        Json::Object(map) => {
            for item in map.values() {
                collect_json_strings(item, out);
            }
        }
        _ => {}
    }
}

fn parse_devin_config_models(bytes: &[u8]) -> Vec<DiscoveredModel> {
    let Ok(json) = serde_json::from_slice::<Json>(bytes) else {
        return Vec::new();
    };
    let Some(agent) = json.get("agent") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    push_simple_model(
        &mut out,
        agent.get("model").and_then(Json::as_str),
        Some("configured model"),
    );
    let mut preferred = Vec::new();
    if let Some(value) = agent.get("preferred_family_models") {
        collect_json_strings(value, &mut preferred);
    }
    for model in preferred {
        push_simple_model(&mut out, Some(&model), Some("preferred model"));
    }
    out
}

fn read_devin_local_models_in(env: &AuditEnv) -> Vec<DiscoveredModel> {
    let Some(home) = &env.home else {
        return Vec::new();
    };
    read_bounded_file(&home.join(".config/devin/config.json"), MODEL_FILE_CAP)
        .map(|bytes| parse_devin_config_models(&bytes))
        .unwrap_or_default()
}

fn parse_devin_models_output(bytes: &[u8]) -> Vec<DiscoveredModel> {
    let Ok(json) = serde_json::from_slice::<Json>(bytes) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for family in json
        .get("families")
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
    {
        for variant in family
            .get("variants")
            .and_then(Json::as_array)
            .into_iter()
            .flatten()
        {
            let Some(id) = variant.get("model_uid").and_then(json_string) else {
                continue;
            };
            let mut label = variant
                .get("label")
                .and_then(json_string)
                .unwrap_or(id)
                .to_owned();
            if variant.get("cost_tier").and_then(Json::as_str) == Some("Free")
                && !label.ends_with("(Free)")
            {
                label.push_str(" (Free)");
            }
            push_discovered_model(
                &mut out,
                discovered_model(id, Some(&label), Vec::new(), None, None),
            );
        }
    }
    out
}

fn parse_opencode_model_lines(bytes: &[u8]) -> Vec<DiscoveredModel> {
    let text = String::from_utf8_lossy(bytes);
    let mut out = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.chars().any(char::is_control) {
            continue;
        }
        push_discovered_model(
            &mut out,
            discovered_model(line, Some(line), Vec::new(), None, None),
        );
    }
    out
}

fn parse_antigravity_model_tokens(bytes: &[u8]) -> Vec<DiscoveredModel> {
    let text = String::from_utf8_lossy(bytes);
    let mut out = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty()
            || line
                .chars()
                .any(|character| character.is_control() && character != '\t')
        {
            continue;
        }
        if let Some((id, label)) = line.split_once('\t') {
            let label = label.trim();
            push_discovered_model(
                &mut out,
                discovered_model(
                    id.trim(),
                    Some(if label.is_empty() { id.trim() } else { label }),
                    Vec::new(),
                    None,
                    None,
                ),
            );
        } else {
            for token in line.split_whitespace() {
                push_discovered_model(
                    &mut out,
                    discovered_model(token, Some(token), Vec::new(), None, None),
                );
            }
        }
    }
    out
}

fn opencode_config_model_in(env: &AuditEnv) -> Option<String> {
    let home = env.home.as_ref()?;
    for name in ["opencode.jsonc", "opencode.json"] {
        if let Some(model) = read_bounded_jsonc(&home.join(".config/opencode").join(name))
            .and_then(|json| json.get("model").and_then(Json::as_str).map(str::to_owned))
            .filter(|model| valid_model_id(model))
        {
            return Some(model);
        }
    }
    None
}

fn note_source(source: &mut String, candidate: &str) {
    if source == "none" {
        *source = candidate.to_owned();
    }
}

fn append_models(
    target: &mut Vec<DiscoveredModel>,
    source: &mut String,
    source_name: &str,
    models: Vec<DiscoveredModel>,
) {
    let had_models = !models.is_empty();
    for model in models {
        push_discovered_model(target, Some(model));
    }
    if had_models {
        note_source(source, source_name);
    }
}

/// Discovers read-only provider model catalogs from one already loaded cache snapshot. The merge
/// order is pinned configuration models, fast local provider files, the refreshed cache, then saved
/// model overrides; duplicate model ids keep their first position while inheriting metadata found
/// later, and each catalog is capped at 250 entries.
pub fn discover_provider_catalogs_with_cache_and_env(
    config: &Config,
    overrides: &AuditSettings,
    detected: &[DetectedProvider],
    cache: &ModelsCache,
    env: &AuditEnv,
) -> BTreeMap<String, ProviderCatalog> {
    let mut catalogs = BTreeMap::new();
    for provider in detected {
        let Some(capabilities) = provider_capabilities(&provider.id) else {
            continue;
        };
        let mut models = Vec::new();
        let mut source = "none".to_owned();
        if let Some(pinned) = config.audit.providers.get(&provider.id) {
            let pinned_models = pinned
                .models
                .iter()
                .filter_map(|id| discovered_model(id, Some(id), Vec::new(), None, None))
                .collect();
            append_models(&mut models, &mut source, "config", pinned_models);
        }

        let mut claude_aliases = false;
        let local = match provider.id.as_str() {
            "codex" => read_codex_local_models_in(env),
            "claude-code" => {
                let (local, aliases) = read_claude_local_models_in(env);
                claude_aliases = aliases;
                local
            }
            "devin" => read_devin_local_models_in(env),
            "opencode" => {
                let mut configured = Vec::new();
                push_simple_model(
                    &mut configured,
                    opencode_config_model_in(env).as_deref(),
                    Some("configured model"),
                );
                configured
            }
            _ => Vec::new(),
        };
        let local_source = if claude_aliases && models.is_empty() {
            "builtin_aliases"
        } else {
            "local_cache"
        };
        append_models(&mut models, &mut source, local_source, local);

        let mut note = None;
        if let Some(cached) = cache.providers.get(&provider.id) {
            note = cached
                .note
                .as_deref()
                .map(|text| clean_text(&redact_home_paths(text), 120))
                .filter(|text| !text.is_empty());
            let cached_models = cached
                .models
                .iter()
                .filter_map(|model| {
                    discovered_model(
                        &model.id,
                        Some(&model.label),
                        model.effort_levels.clone(),
                        model.supports_fast,
                        model.supports_ultracode,
                    )
                })
                .collect();
            append_models(&mut models, &mut source, "refreshed_cache", cached_models);
        }

        let provider_override = overrides
            .provider_settings
            .get(&provider.id)
            .and_then(|settings| settings.model.as_deref());
        let provider_config = config
            .audit
            .providers
            .get(&provider.id)
            .and_then(|settings| settings.model.as_deref());
        for saved in [
            provider_override,
            provider_config,
            overrides.model.as_deref(),
            config.audit.model.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            let before = models.len();
            push_simple_model(&mut models, Some(saved), Some(saved));
            if models.len() != before {
                note_source(&mut source, "config");
            }
        }
        models.truncate(MODEL_CATALOG_CAP);
        catalogs.insert(
            provider.id.clone(),
            ProviderCatalog {
                provider_id: provider.id.clone(),
                capabilities,
                models,
                source,
                note,
            },
        );
    }
    catalogs
}

/// [`discover_provider_catalogs_with_cache_and_env`] in the process environment.
pub fn discover_provider_catalogs_with_cache(
    config: &Config,
    overrides: &AuditSettings,
    detected: &[DetectedProvider],
    cache: &ModelsCache,
) -> BTreeMap<String, ProviderCatalog> {
    discover_provider_catalogs_with_cache_and_env(
        config,
        overrides,
        detected,
        cache,
        &AuditEnv::from_process(),
    )
}

/// Discovers read-only provider model catalogs, loading the refreshed-cache snapshot first.
pub fn discover_provider_catalogs(
    config: &Config,
    overrides: &AuditSettings,
    detected: &[DetectedProvider],
) -> BTreeMap<String, ProviderCatalog> {
    let cache = load_models_cache(&config.state_path).unwrap_or_default();
    discover_provider_catalogs_with_cache(config, overrides, detected, &cache)
}

fn probe_output_sign_in_required(output: &ChildOutput) -> bool {
    let mut detail = String::from_utf8_lossy(&output.stderr).into_owned();
    detail.push('\n');
    detail.push_str(&String::from_utf8_lossy(&output.stdout));
    let lower = detail.to_ascii_lowercase();
    lower.contains("sign in") || lower.contains("login") || lower.contains("not authenticated")
}

fn probe_failure_note(output: &ChildOutput) -> &'static str {
    if output.timed_out {
        "model refresh timed out"
    } else if probe_output_sign_in_required(output) {
        "provider sign-in required to list models"
    } else {
        "model list command exited with an error"
    }
}

fn probe_provider_cli(
    binary: &str,
    args: &[&str],
    env: &AuditEnv,
    current_dir: &Path,
    extra_env: &BTreeMap<String, String>,
) -> Result<ChildOutput, ()> {
    let Some(program) = resolve_executable_in(binary, env) else {
        return Err(());
    };
    let mut argv = vec![path_string(program).map_err(|_| ())?];
    argv.extend(args.iter().map(|arg| (*arg).to_owned()));
    let invocation = ProviderInvocation {
        argv,
        env: extra_env.clone(),
        stdin: StdinPayload::None,
        temp_files: Vec::new(),
    };
    run_child_in_dir(&invocation, "", Duration::from_secs(5), current_dir).map_err(|_| ())
}

fn cached_models_or_empty(cache: &ModelsCache, provider: &str) -> Vec<DiscoveredModel> {
    cache
        .providers
        .get(provider)
        .map(|entry| entry.models.clone())
        .unwrap_or_default()
}

fn load_models_cache_in(dirs: &PinnedDirs) -> ModelsCache {
    let path = dirs.root.join("models-cache.json");
    match openat_read(dirs.audit.as_raw_fd(), "models-cache.json", &path) {
        Ok(Some(bytes)) => parse_bytes(&path, &bytes).unwrap_or_default(),
        _ => ModelsCache::default(),
    }
}

/// The result of one provider model-cache refresh.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshOutcome {
    pub cache: ModelsCache,
    pub failed_providers: Vec<String>,
}

/// Refreshes the provider model cache in one environment. Provider CLI probes use exact argument
/// vectors, no shell, null stdin, bounded output, a five-second process-group timeout and an empty
/// private working directory under `audit/tmp`; Codex and Claude Code use their local files instead.
/// Probe failures keep the provider's previous cached models and record only fixed safe notes.
pub fn refresh_models_cache_report_with_env(
    state_path: &Path,
    _config: &Config,
    env: &AuditEnv,
) -> Result<RefreshOutcome, AuditError> {
    let dirs = open_dirs(state_path, true)?;
    let _lock = named_lock(&dirs, "models.lock", true)?
        .ok_or_else(|| AuditError::Invalid("models.lock could not be locked".to_owned()))?;
    let previous = load_models_cache_in(&dirs);
    let mut cache = ModelsCache {
        refreshed_at: Some(now_parts().0),
        providers: BTreeMap::new(),
    };
    let mut failed_providers = Vec::new();

    cache.providers.insert(
        "codex".to_owned(),
        ProviderModelCache {
            models: read_codex_local_models_in(env),
            note: None,
        },
    );
    cache.providers.insert(
        "claude-code".to_owned(),
        ProviderModelCache {
            models: read_claude_local_models_in(env).0,
            note: None,
        },
    );

    for (provider, binary, args) in [
        (
            "devin",
            "devin",
            vec![
                "models",
                "list",
                "--format",
                "json",
                "--process-model",
                "in-process",
            ],
        ),
        ("opencode", "opencode", vec!["models", "--standalone"]),
        ("antigravity", "agy", vec!["models"]),
    ] {
        let probe_dir = create_model_probe_dir(&dirs)?;
        let mut extra_env = BTreeMap::new();
        if provider == "opencode" {
            extra_env.insert("OPENCODE_CONFIG_CONTENT".to_owned(), "{}".to_owned());
        }
        let probed = probe_provider_cli(binary, &args, env, &probe_dir.path, &extra_env);
        drop(probe_dir);
        let entry = match probed {
            Ok(output) if !output.timed_out && output.status.is_some_and(|s| s.success()) => {
                let models = match provider {
                    "devin" => parse_devin_models_output(&output.stdout),
                    "opencode" => parse_opencode_model_lines(&output.stdout),
                    "antigravity" => parse_antigravity_model_tokens(&output.stdout),
                    _ => Vec::new(),
                };
                if models.is_empty() {
                    failed_providers.push(provider.to_owned());
                    ProviderModelCache {
                        models: cached_models_or_empty(&previous, provider),
                        note: Some("model list output could not be parsed".to_owned()),
                    }
                } else {
                    ProviderModelCache { models, note: None }
                }
            }
            Ok(output) => {
                failed_providers.push(provider.to_owned());
                ProviderModelCache {
                    models: cached_models_or_empty(&previous, provider),
                    note: Some(probe_failure_note(&output).to_owned()),
                }
            }
            Err(()) => {
                failed_providers.push(provider.to_owned());
                ProviderModelCache {
                    models: cached_models_or_empty(&previous, provider),
                    note: Some("provider CLI could not be executed".to_owned()),
                }
            }
        };
        cache.providers.insert(provider.to_owned(), entry);
    }

    write_json_at(
        dirs.audit.as_raw_fd(),
        "models-cache.json",
        &cache,
        &dirs.root.join("models-cache.json"),
    )?;
    Ok(RefreshOutcome {
        cache,
        failed_providers,
    })
}

/// [`refresh_models_cache_report_with_env`] in the process environment.
pub fn refresh_models_cache_report(
    state_path: &Path,
    config: &Config,
) -> Result<RefreshOutcome, AuditError> {
    refresh_models_cache_report_with_env(state_path, config, &AuditEnv::from_process())
}

/// Refreshes the provider model cache and returns only the cache.
pub fn refresh_models_cache(state_path: &Path, config: &Config) -> Result<ModelsCache, AuditError> {
    refresh_models_cache_report(state_path, config).map(|outcome| outcome.cache)
}

/// Returns the active provider pool in priority order.
///
/// An explicit enabled-provider list is preserved exactly. Without one, fully configured
/// providers come first in detection order; if none exist, binary-only selectable providers are
/// the fallback pool.
pub fn active_providers(
    config: &Config,
    overrides: &AuditSettings,
    detected: &[DetectedProvider],
) -> Vec<String> {
    if let Some(enabled) = overrides
        .enabled_providers
        .clone()
        .or_else(|| config.audit.enabled_providers.clone())
    {
        return enabled
            .into_iter()
            .filter(|provider| provider != "custom" || !config.audit.command.is_empty())
            .collect();
    }
    let available: Vec<String> = detected
        .iter()
        .filter(|p| {
            if p.id == "custom" {
                p.available
            } else {
                p.binary_found && p.config_found
            }
        })
        .map(|p| p.id.clone())
        .collect();
    if !available.is_empty() {
        return available;
    }
    detected
        .iter()
        .filter(|p| p.selectable)
        .map(|p| p.id.clone())
        .collect()
}

fn initialize_enabled_providers(config: &Config, settings: &mut AuditSettings) {
    if settings.enabled_providers.is_none() {
        let detected = detect_providers(config);
        settings.enabled_providers = Some(active_providers(config, settings, &detected));
    }
}

/// Adds a provider to the enabled-provider priority pool, initializing the pool from automatic
/// detection in the same locked settings update when needed.
pub fn add_enabled_provider(
    state_path: &Path,
    config: &Config,
    provider_id: &str,
) -> Result<AuditSettings, AuditError> {
    validate_concrete_audit_provider(provider_id).map_err(AuditError::Invalid)?;
    if provider_id == "custom" && config.audit.command.is_empty() {
        return Err(AuditError::Invalid(
            "provider custom needs [audit] command in config.toml".to_owned(),
        ));
    }
    update_settings(state_path, config, |settings| {
        initialize_enabled_providers(config, settings);
        let enabled = settings.enabled_providers.get_or_insert_with(Vec::new);
        if !enabled.iter().any(|provider| provider == provider_id) {
            enabled.push(provider_id.to_owned());
        }
    })
}

/// Removes a provider from the enabled-provider priority pool. Removing the explicitly selected
/// provider clears that selection so automatic or configured selection can take over; when the
/// removed provider is the configured default, the selection becomes explicit automatic selection.
/// Applies removal of one provider from a settings pool and selection, including the configured
/// default's fallback to explicit automatic selection.
pub fn apply_remove_enabled_provider(
    config: &Config,
    settings: &mut AuditSettings,
    provider_id: &str,
) {
    if let Some(enabled) = &mut settings.enabled_providers {
        enabled.retain(|provider| provider != provider_id);
    }
    if settings.provider.as_deref() == Some(provider_id) {
        settings.provider = None;
    }
    if settings.provider.is_none() && config.audit.provider == provider_id {
        settings.provider = Some("auto".to_owned());
    }
}

pub fn remove_enabled_provider(
    state_path: &Path,
    config: &Config,
    provider_id: &str,
) -> Result<AuditSettings, AuditError> {
    validate_concrete_audit_provider(provider_id).map_err(AuditError::Invalid)?;
    update_settings(state_path, config, |settings| {
        initialize_enabled_providers(config, settings);
        apply_remove_enabled_provider(config, settings, provider_id);
    })
}

/// Moves a provider one step earlier or later in the enabled-provider priority pool.
pub fn move_enabled_provider(
    state_path: &Path,
    config: &Config,
    provider_id: &str,
    up: bool,
) -> Result<AuditSettings, AuditError> {
    validate_concrete_audit_provider(provider_id).map_err(AuditError::Invalid)?;
    update_settings(state_path, config, |settings| {
        initialize_enabled_providers(config, settings);
        let Some(enabled) = &mut settings.enabled_providers else {
            return;
        };
        let Some(index) = enabled.iter().position(|provider| provider == provider_id) else {
            return;
        };
        if up && index > 0 {
            enabled.swap(index, index - 1);
        } else if !up && index + 1 < enabled.len() {
            enabled.swap(index, index + 1);
        }
    })
}

/// Clears the customized enabled-provider pool, returning selection to automatic detection.
pub fn reset_enabled_providers(
    state_path: &Path,
    config: &Config,
) -> Result<AuditSettings, AuditError> {
    update_settings(state_path, config, |settings| {
        settings.enabled_providers = None;
    })
}

fn choose_provider(
    effective: &EffectiveAuditSettings,
    detected: &[DetectedProvider],
) -> Result<DetectedProvider, AuditError> {
    if effective.provider == "auto" {
        if let Some(pool) = &effective.enabled_providers {
            for id in pool {
                if let Some(p) = detected.iter().find(|p| &p.id == id && p.available) {
                    return Ok(p.clone());
                }
            }
            for id in pool {
                if let Some(p) = detected.iter().find(|p| &p.id == id && p.selectable) {
                    return Ok(p.clone());
                }
            }
            return Err(AuditError::NoProvider);
        }
        // Positively configured providers first: a configured custom command outranks a
        // binary-only built-in fallback.
        for id in BUILTIN_PROVIDERS {
            if let Some(p) = detected
                .iter()
                .find(|p| p.id == id && p.binary_found && p.config_found)
            {
                return Ok(p.clone());
            }
        }
        if let Some(p) = detected.iter().find(|p| p.id == "custom" && p.available) {
            return Ok(p.clone());
        }
        if let Some(p) = detected
            .iter()
            .find(|p| BUILTIN_PROVIDERS.contains(&p.id.as_str()) && p.binary_found)
        {
            return Ok(p.clone());
        }
        return Err(AuditError::NoProvider);
    }
    let found = detected.iter().find(|p| p.id == effective.provider);
    match found {
        Some(p) if p.selectable => Ok(p.clone()),
        Some(p) => Err(AuditError::ProviderUnavailable {
            provider: p.id.clone(),
            detail: p.note.clone(),
        }),
        None => Err(AuditError::ProviderUnavailable {
            provider: effective.provider.clone(),
            detail: "the provider is not configured".to_owned(),
        }),
    }
}

/// Resolves the provider a run would use.
pub fn resolve_provider(
    config: &Config,
    effective: &EffectiveAuditSettings,
) -> Result<DetectedProvider, AuditError> {
    choose_provider(effective, &detect_providers(config))
}

fn path_string(path: PathBuf) -> Result<String, AuditError> {
    path.into_os_string()
        .into_string()
        .map_err(|_| AuditError::Invalid("a provider path is not UTF-8".to_owned()))
}

fn path_text(path: &Path) -> Result<String, AuditError> {
    path.to_path_buf()
        .into_os_string()
        .into_string()
        .map_err(|_| AuditError::Invalid("an audit path is not UTF-8".to_owned()))
}

fn exact_path(path: &Path) -> Result<PathBuf, AuditError> {
    if !path.is_absolute() {
        return Err(AuditError::Invalid(format!(
            "{} is not an absolute path",
            path.display()
        )));
    }
    Ok(crate::config::resolved(path))
}

fn second_brain_executable() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| fs::canonicalize(&p).ok().or(Some(p)))
        .and_then(|p| p.into_os_string().into_string().ok())
        .unwrap_or_else(|| "second-brain".to_owned())
}

struct InvocationPaths {
    prompt: PathBuf,
    claude_mcp: PathBuf,
    devin_config: PathBuf,
    agy_settings: PathBuf,
}

impl InvocationPaths {
    fn new(state_path: &Path, run_id: &str) -> InvocationPaths {
        let tmp = audit_dir(state_path).join("tmp");
        InvocationPaths {
            prompt: tmp.join(format!("{run_id}-prompt.txt")),
            claude_mcp: tmp.join(format!("{run_id}-claude-mcp.json")),
            devin_config: tmp.join(format!("{run_id}-devin-config.json")),
            agy_settings: tmp.join(format!("{run_id}-agy-settings.json")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StdinPayload {
    None,
    Prompt,
    AntigravityNdjson,
}

#[derive(Debug, Clone)]
struct ProviderInvocation {
    argv: Vec<String>,
    env: BTreeMap<String, String>,
    stdin: StdinPayload,
    temp_files: Vec<(String, Vec<u8>)>,
}

fn toml_string(text: &str) -> String {
    serde_json::to_string(text).expect("a UTF-8 string serializes")
}

fn toml_array(items: &[String]) -> String {
    format!(
        "[{}]",
        items
            .iter()
            .map(|s| toml_string(s))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn toml_inline_table(items: &BTreeMap<String, String>) -> String {
    format!(
        "{{{}}}",
        items
            .iter()
            .map(|(k, v)| format!("{} = {}", k, toml_string(v)))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

struct AuditMcpSpec {
    executable: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
}

fn audit_mcp_spec(
    config: &Config,
    request: &AuditRunRequest,
    run_id: &str,
) -> Result<AuditMcpSpec, AuditError> {
    let vault = path_text(&exact_path(&config.vault_path)?)?;
    let state = path_text(&exact_path(&config.state_path)?)?;
    let mut args = vec![
        "--vault".to_owned(),
        vault.clone(),
        "--state".to_owned(),
        state.clone(),
    ];
    let mut env = BTreeMap::from([
        ("SECOND_BRAIN_AUDIT".to_owned(), "1".to_owned()),
        ("SECOND_BRAIN_AUDIT_RUN_ID".to_owned(), run_id.to_owned()),
        ("SECOND_BRAIN_VAULT".to_owned(), vault),
        ("SECOND_BRAIN_STATE".to_owned(), state),
    ]);
    if let Some(path) = &request.config_path {
        let config_path = path_text(&exact_path(path)?)?;
        args.extend(["--config".to_owned(), config_path.clone()]);
        env.insert("SECOND_BRAIN_CONFIG".to_owned(), config_path);
    } else {
        env.insert("SECOND_BRAIN_CONFIG".to_owned(), String::new());
    }
    args.extend([
        "mcp".to_owned(),
        "--profile".to_owned(),
        "audit".to_owned(),
        "--audit-run-id".to_owned(),
        run_id.to_owned(),
    ]);
    Ok(AuditMcpSpec {
        executable: second_brain_executable(),
        args,
        env,
    })
}

fn mcp_json(spec: &AuditMcpSpec) -> Json {
    json!({
        "mcpServers": {
            "second-brain": {
                "command": spec.executable,
                "args": spec.args,
                "env": spec.env,
            }
        }
    })
}

const AUDIT_MCP_TOOLS: [&str; 9] = [
    "mcp__second-brain__search_vault",
    "mcp__second-brain__list_documents",
    "mcp__second-brain__pull_note",
    "mcp__second-brain__context",
    "mcp__second-brain__rules",
    "mcp__second-brain__history",
    "mcp__second-brain__health",
    "mcp__second-brain__evidence",
    "mcp__second-brain__propose",
];

fn build_invocation(
    provider: &str,
    effective: &EffectiveAuditSettings,
    config: &Config,
    request: &AuditRunRequest,
    run_id: &str,
    paths: &InvocationPaths,
) -> Result<ProviderInvocation, AuditError> {
    build_invocation_with_resolver(
        provider,
        effective,
        config,
        request,
        run_id,
        paths,
        resolve_executable,
    )
}

fn build_invocation_with_resolver(
    provider: &str,
    effective: &EffectiveAuditSettings,
    config: &Config,
    request: &AuditRunRequest,
    run_id: &str,
    paths: &InvocationPaths,
    resolver: impl Fn(&str) -> Option<PathBuf>,
) -> Result<ProviderInvocation, AuditError> {
    validate_effective(effective)?;
    validate_provider_options(
        provider,
        effective.model.as_deref(),
        effective.effort.as_deref(),
        effective.fast,
        effective.ultracode,
    )
    .map_err(AuditError::Invalid)?;
    let spec = audit_mcp_spec(config, request, run_id)?;
    let prompt_file = path_text(&paths.prompt)?;
    let mut env = spec.env.clone();
    env.insert(
        "SECOND_BRAIN_AUDIT_PROMPT_FILE".to_owned(),
        prompt_file.clone(),
    );
    if provider == "custom" {
        if let Some(model) = &effective.model {
            env.insert("SECOND_BRAIN_AUDIT_MODEL".to_owned(), model.clone());
        }
        if let Some(effort) = &effective.effort {
            env.insert("SECOND_BRAIN_AUDIT_EFFORT".to_owned(), effort.clone());
        }
        if let Some(fast) = effective.fast {
            env.insert(
                "SECOND_BRAIN_AUDIT_FAST".to_owned(),
                if fast { "1" } else { "0" }.to_owned(),
            );
        }
        if let Some(ultracode) = effective.ultracode {
            env.insert(
                "SECOND_BRAIN_AUDIT_ULTRACODE".to_owned(),
                if ultracode { "1" } else { "0" }.to_owned(),
            );
        }
    }
    let mut temp_files = vec![(
        paths
            .prompt
            .file_name()
            .expect("prompt filename")
            .to_string_lossy()
            .into_owned(),
        Vec::new(),
    )];
    let binary = match provider {
        "claude-code" => "claude",
        "antigravity" => "agy",
        other => other,
    };
    let mut out = Vec::new();
    let mut stdin = StdinPayload::Prompt;
    match provider {
        "codex" | "claude-code" | "devin" | "antigravity" | "opencode" => {
            let resolved = resolver(binary).ok_or_else(|| AuditError::ProviderUnavailable {
                provider: provider.to_owned(),
                detail: "the provider binary was not found".to_owned(),
            })?;
            out.push(path_string(resolved)?);
            match provider {
                "codex" => {
                    out.extend(["exec", "--sandbox", "read-only"].map(str::to_owned));
                    out.extend([
                        "-c".to_owned(),
                        format!(
                            "mcp_servers.second-brain.command={}",
                            toml_string(&spec.executable)
                        ),
                        "-c".to_owned(),
                        format!("mcp_servers.second-brain.args={}", toml_array(&spec.args)),
                        "-c".to_owned(),
                        format!(
                            "mcp_servers.second-brain.env={}",
                            toml_inline_table(&spec.env)
                        ),
                    ]);
                    if let Some(model) = &effective.model {
                        out.extend(["-m".to_owned(), model.clone()]);
                    }
                    if let Some(effort) = &effective.effort {
                        out.extend([
                            "-c".to_owned(),
                            format!("model_reasoning_effort={}", toml_string(effort)),
                        ]);
                    }
                    if let Some(fast) = effective.fast {
                        out.extend([
                            "-c".to_owned(),
                            if fast {
                                "service_tier=\"priority\"".to_owned()
                            } else {
                                "service_tier=\"default\"".to_owned()
                            },
                        ]);
                    }
                    out.extend(effective.extra_args.iter().cloned());
                    out.push("-".to_owned());
                }
                "claude-code" => {
                    temp_files.push((
                        paths
                            .claude_mcp
                            .file_name()
                            .expect("Claude MCP filename")
                            .to_string_lossy()
                            .into_owned(),
                        serde_json::to_vec_pretty(&mcp_json(&spec)).expect("MCP JSON serializes"),
                    ));
                    out.extend(
                        [
                            "-p",
                            "--no-session-persistence",
                            "--permission-mode",
                            "dontAsk",
                            "--tools",
                            "Read,Grep,Glob",
                            "--strict-mcp-config",
                            "--mcp-config",
                        ]
                        .map(str::to_owned),
                    );
                    out.push(path_text(&paths.claude_mcp)?);
                    out.push("--allowedTools".to_owned());
                    out.push(format!("Read,Grep,Glob,{}", AUDIT_MCP_TOOLS.join(",")));
                    if let Some(model) = &effective.model {
                        out.extend(["--model".to_owned(), model.clone()]);
                    }
                    if let Some(effort) = &effective.effort {
                        out.extend(["--effort".to_owned(), effort.clone()]);
                    }
                    if effective.fast.is_some() || effective.ultracode.is_some() {
                        let mut settings = serde_json::Map::new();
                        if let Some(fast) = effective.fast {
                            settings.insert("fastMode".to_owned(), json!(fast));
                        }
                        if let Some(ultracode) = effective.ultracode {
                            settings.insert("ultracode".to_owned(), json!(ultracode));
                        }
                        out.extend([
                            "--settings".to_owned(),
                            serde_json::to_string(&Json::Object(settings))
                                .expect("Claude settings JSON serializes"),
                        ]);
                    }
                    out.extend(effective.extra_args.iter().cloned());
                }
                "devin" => {
                    let mut allowed: Vec<String> =
                        vec!["read".into(), "grep".into(), "glob".into()];
                    allowed.extend(AUDIT_MCP_TOOLS.iter().map(|s| (*s).to_owned()));
                    let denied = vec![
                        "edit",
                        "write",
                        "exec",
                        "webfetch",
                        "mcp__second-brain__write",
                        "mcp__second-brain__withdraw",
                    ];
                    let devin_config = json!({
                        "permissions": {
                            "allow": allowed,
                            "deny": denied,
                        },
                        "mcpServers": {
                            "second-brain": {
                                "command": spec.executable,
                                "args": spec.args,
                                "env": spec.env,
                            }
                        },
                        "read_config_from": {
                            "agents_standard": false,
                            "cursor": false,
                            "windsurf": false,
                            "claude": false,
                            "copilot": false,
                            "codex": false,
                            "kiro": false,
                            "opencode": false,
                        }
                    });
                    temp_files.push((
                        paths
                            .devin_config
                            .file_name()
                            .expect("Devin config filename")
                            .to_string_lossy()
                            .into_owned(),
                        serde_json::to_vec_pretty(&devin_config).expect("Devin JSON serializes"),
                    ));
                    out.extend(
                        [
                            "-p",
                            "--permission-mode",
                            "auto",
                            "--process-model",
                            "in-process",
                            "--sandbox",
                            "--config",
                        ]
                        .map(str::to_owned),
                    );
                    out.push(path_text(&paths.devin_config)?);
                    if let Some(model) = &effective.model {
                        out.extend(["--model".to_owned(), model.clone()]);
                    }
                    out.extend(effective.extra_args.iter().cloned());
                    out.extend(["--prompt-file".to_owned(), prompt_file]);
                    stdin = StdinPayload::None;
                }
                "antigravity" => {
                    let settings = json!({
                        "mcpServers": {
                            "second-brain": {
                                "command": spec.executable,
                                "args": spec.args,
                                "env": spec.env,
                            }
                        },
                        "permissions": {
                            "allow": ["read", "grep", "glob", "mcp__second-brain__*"],
                            "deny": ["edit", "write", "bash", "webfetch", "mcp__second-brain__write", "mcp__second-brain__withdraw"],
                        }
                    });
                    temp_files.push((
                        paths
                            .agy_settings
                            .file_name()
                            .expect("Antigravity settings filename")
                            .to_string_lossy()
                            .into_owned(),
                        serde_json::to_vec_pretty(&settings).expect("settings JSON serializes"),
                    ));
                    out.extend(
                        [
                            "--input-format",
                            "stream-json",
                            "--output-format",
                            "stream-json",
                            "--mode",
                            "plan",
                            "--sandbox",
                            "--disable-slash-commands",
                            "--settings",
                        ]
                        .map(str::to_owned),
                    );
                    out.push(path_text(&paths.agy_settings)?);
                    if let Some(model) = &effective.model {
                        out.extend(["--model".to_owned(), model.clone()]);
                    }
                    if let Some(effort) = &effective.effort {
                        out.extend(["--effort".to_owned(), effort.clone()]);
                    }
                    out.extend(effective.extra_args.iter().cloned());
                    stdin = StdinPayload::AntigravityNdjson;
                }
                "opencode" => {
                    let model = match (&effective.model, &effective.effort) {
                        (Some(model), Some(effort)) => Some(format!("{model}#{effort}")),
                        (model, None) => model.as_ref().cloned(),
                        (None, Some(_)) => unreachable!("validated before launch"),
                    };
                    let command = std::iter::once(spec.executable.clone())
                        .chain(spec.args.iter().cloned())
                        .collect::<Vec<_>>();
                    let opencode = json!({
                        "mcp": {
                            "second-brain": {
                                "type": "local",
                                "command": command,
                                "environment": spec.env,
                                "enabled": true,
                            }
                        },
                        "agent": {
                            "audit": {
                                "mode": "primary",
                                "permission": {
                                    "edit": "deny",
                                    "write": "deny",
                                    "bash": "deny",
                                    "webfetch": "deny",
                                    "read": "allow",
                                    "glob": "allow",
                                    "grep": "allow",
                                    "second-brain*": "allow",
                                }
                            }
                        }
                    });
                    env.insert(
                        "OPENCODE_CONFIG_CONTENT".to_owned(),
                        serde_json::to_string(&opencode).expect("OpenCode JSON serializes"),
                    );
                    out.extend(
                        ["run", "--standalone", "--archived", "--agent", "audit"]
                            .map(str::to_owned),
                    );
                    if let Some(model) = model {
                        out.extend(["-m".to_owned(), model]);
                    }
                    out.extend(effective.extra_args.iter().cloned());
                    out.extend([
                        "-f".to_owned(),
                        prompt_file,
                        "--".to_owned(),
                        "Follow the instructions in the attached Second Brain audit brief."
                            .to_owned(),
                    ]);
                    stdin = StdinPayload::None;
                }
                _ => unreachable!(),
            }
        }
        "custom" => {
            let program = effective.command.first().ok_or_else(|| {
                AuditError::Invalid(
                    "provider custom needs [audit] command in config.toml".to_owned(),
                )
            })?;
            let resolved = resolver(program).ok_or_else(|| AuditError::ProviderUnavailable {
                provider: "custom".to_owned(),
                detail: "the configured command is not executable".to_owned(),
            })?;
            out.push(path_string(resolved)?);
            out.extend(effective.command.iter().skip(1).cloned());
            out.extend(effective.extra_args.iter().cloned());
        }
        other => {
            return Err(AuditError::Invalid(format!(
                "unknown audit provider {other:?}"
            )));
        }
    }
    Ok(ProviderInvocation {
        argv: out,
        env,
        stdin,
        temp_files,
    })
}

fn utc(secs: i64, compact: bool) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let date = Date::from_days_since_epoch(days);
    let (h, m, s) = (rem / 3600, rem % 3600 / 60, rem % 60);
    if compact {
        format!(
            "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
            date.year, date.month, date.day, h, m, s
        )
    } else {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
            date.year, date.month, date.day, h, m, s
        )
    }
}

fn now_parts() -> (String, String) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (utc(secs, false), utc(secs, true))
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn new_run_id() -> String {
    let (_, compact) = now_parts();
    let suffix =
        crate::storage::vault_id::new_uuid().unwrap_or_else(|_| format!("{:016x}", now_nanos()));
    let suffix: String = suffix
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .take(8)
        .collect();
    format!("{compact}-{suffix}")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn clean_text(text: &str, max_chars: usize) -> String {
    text.chars()
        .map(|c| {
            if c == '\n' {
                '\n'
            } else if c.is_control() {
                ' '
            } else {
                c
            }
        })
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn redact_home_text(text: &str, home: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(home) {
        let after = &rest[pos + home.len()..];
        let boundary = after.chars().next().is_none_or(|c| {
            c == '/' || c.is_whitespace() || matches!(c, ':' | ',' | '"' | '\'' | ')' | ']')
        });
        if boundary {
            out.push_str(&rest[..pos]);
            out.push('~');
        } else {
            out.push_str(&rest[..pos + home.len()]);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Replaces the invoking user's home directory (raw and canonicalized) with `~` in text.
pub fn redact_home_paths(text: &str) -> String {
    let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    else {
        return text.to_owned();
    };
    let mut forms = vec![home.clone()];
    if let Ok(canonical) = fs::canonicalize(&home) {
        forms.push(canonical);
    }
    let mut forms: Vec<String> = forms
        .into_iter()
        .map(|p| p.to_string_lossy().trim_end_matches('/').to_owned())
        .filter(|p| !p.is_empty())
        .collect();
    forms.sort_by_key(|p| std::cmp::Reverse(p.len()));
    forms.dedup();
    let mut out = text.to_owned();
    for form in forms {
        out = redact_home_text(&out, &form);
    }
    out
}

fn redact_sensitive(text: &str, effective: &EffectiveAuditSettings) -> String {
    let mut out = redact_home_paths(text);
    for secret in effective.command.iter().chain(&effective.extra_args) {
        if !secret.is_empty() {
            out = out.replace(secret, "[redacted]");
        }
    }
    out
}

fn git_bytes(dir: &Path, args: &[&str]) -> Result<Vec<u8>, crate::git::GitError> {
    let mut cmd = crate::git::command(Hooks::Off);
    cmd.arg("-C")
        .arg(dir)
        .args(["-c", "core.quotePath=false"])
        .args(args);
    cmd.env("GIT_OPTIONAL_LOCKS", "0");
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let out = cmd
        .output()
        .map_err(|e| crate::git::GitError::Spawn(e.to_string()))?;
    if !out.status.success() {
        return Err(crate::git::GitError::Failed {
            args: args.join(" "),
            code: out.status.code(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        });
    }
    Ok(out.stdout)
}

fn git_text(dir: &Path, args: &[&str]) -> Result<String, crate::git::GitError> {
    Ok(String::from_utf8_lossy(&git_bytes(dir, args)?).into_owned())
}

fn git_commit(dir: &Path, rev: &str) -> Result<String, crate::git::GitError> {
    Ok(git_text(
        dir,
        &["rev-parse", "--verify", "-q", &format!("{rev}^{{commit}}")],
    )?
    .trim()
    .to_owned())
}

fn git_is_ancestor(dir: &Path, old: &str, head: &str) -> bool {
    git_bytes(dir, &["merge-base", "--is-ancestor", old, head]).is_ok()
}

fn fingerprint_of(
    vault_head: &str,
    repo_heads: &BTreeMap<String, String>,
    health_digest: &str,
    organize_digest: Option<&str>,
) -> String {
    let canonical = match organize_digest {
        Some(organize_digest) => json!({
            "vault_head": vault_head,
            "repo_heads": repo_heads,
            "health_digest": health_digest,
            "organize_digest": organize_digest,
        })
        .to_string(),
        None => json!({
            "vault_head": vault_head,
            "repo_heads": repo_heads,
            "health_digest": health_digest,
        })
        .to_string(),
    };
    sha256_hex(canonical.as_bytes())
}

struct Scan {
    day: Date,
    vault_head: String,
    repo_heads: BTreeMap<String, String>,
    repositories: Vec<registry::Claim>,
    /// Every repository a hub lists, here or not.
    listed: BTreeSet<String>,
    health: HealthReport,
    health_digest: String,
    pending: BTreeSet<String>,
    timer_page: Option<usize>,
    organize_report: crate::organize::OrganizeReport,
    organization: crate::organize::PromptSection,
    fingerprint: String,
}

impl Scan {
    fn current(&self) -> bool {
        let index = &self.health.index;
        index.index_ready && !index.index_stale && index.indexed_commit == self.vault_head
    }

    fn complete_excerpt(&self) -> bool {
        self.organization.complete
            && self.health.errors.len() + self.health.advisories.len() <= maintenance::HEALTH_LIMIT
    }

    fn repairs_only(&self, watermark: &AuditWatermark, scope: &str) -> bool {
        self.timer_page.is_some()
            && scope == "incremental"
            && watermark.last_vault_head.as_ref() == Some(&self.vault_head)
            && watermark.last_repo_heads == self.repo_heads
    }
}

/// Which run a scheduled write belongs to and what it may do, supplied by the parent and never by
/// the provider. The write turn judges the whole request again on the Vault as it is then, and
/// refuses it `stale` when a path it names moved; what other sessions commit elsewhere meanwhile
/// is no reason to throw a fix away.
#[derive(Debug, Clone)]
pub(crate) struct TimerBasis {
    pub run_id: String,
    pub policy: TimerPolicy,
}

fn collect_scan(
    config: &Config,
    core: &Core,
    opts: &CoreOptions,
    dry_run: bool,
    organize_enabled: bool,
    timer_page: Option<usize>,
) -> Result<Scan, AuditError> {
    let view = if dry_run {
        view::open_index_only(&config.vault_path, &config.state_path, opts.proc.clone())?
    } else {
        view::open_live(opts)?
    };
    let _snapshot = view.read_snapshot().map_err(view::QueryError::from)?;
    let vault_head = core.repo().head()?;
    let mut repo_heads = BTreeMap::new();
    let mut repositories = Vec::new();
    let mut listed = BTreeSet::new();
    if let Ok(search) = view.search() {
        let claims = registry::claims_of_index(search).map_err(StorageError::from)?;
        listed.extend(claims.iter().map(|c| c.repository.clone()));
        for claim in registry::registered(&claims, &config.vault_path) {
            if repo_heads.contains_key(&claim.repository) {
                continue;
            }
            if let Ok(head) = git_commit(Path::new(&claim.repository), "HEAD")
                && !head.is_empty()
            {
                repo_heads.insert(claim.repository.clone(), head);
                repositories.push(claim);
            }
        }
    }

    let now = session::now();
    let settings = Settings::from_config(config);
    let mut followups = view.live_followups(settings.followup_ttl_days, now)?;
    let mut pending = BTreeSet::new();
    if let Some(state) = view.state.as_ref() {
        if !followups.is_empty() {
            let audit_ids = proposals::audit_pending_request_ids(state)?;
            followups.retain(|f| !audit_ids.contains(&f.request_id));
        }
        if timer_page.is_some() {
            pending = proposals::pending_paths(state)?;
        }
    }
    let health =
        crate::health::report_with_followups(&view, &settings, None, now, Some(&followups), false)?;
    let mut rows = Vec::new();
    for (severity, finding) in health
        .errors
        .iter()
        .map(|f| ("error", f))
        .chain(health.advisories.iter().map(|f| ("advisory", f)))
    {
        // A detail that counts days changes every night without anything having happened.
        let ages = matches!(
            finding.kind.as_str(),
            "stale_verified" | "stale_running_slice"
        );
        rows.push((
            severity.to_owned(),
            finding.code.clone().unwrap_or_else(|| finding.kind.clone()),
            finding.paths.clone(),
            if ages {
                String::new()
            } else {
                finding.detail.clone()
            },
        ));
    }
    rows.sort();
    let rows_json = serde_json::to_string(&rows).expect("health rows serialize");
    let health_digest = sha256_hex(rows_json.as_bytes());
    let organize_report = if organize_enabled {
        let options = crate::organize::OrganizeOptions::from_settings(&settings);
        let mut report = match view.search() {
            Ok(search) => crate::organize::analyze_vault(search, options, None)?,
            Err(view::QueryError::IndexNotReady) => crate::organize::OrganizeReport::default(),
            Err(error) => return Err(error.into()),
        };
        // A nightly run splits a note over the soft limit and moves none: a grouping is a
        // question of taste, asked on request.
        if timer_page.is_some() {
            report.group_suggestions.clear();
        }
        report
    } else {
        crate::organize::OrganizeReport::default()
    };
    let organize_digest =
        organize_enabled.then(|| crate::organize::report_digest(&organize_report));
    let fingerprint = fingerprint_of(
        &vault_head,
        &repo_heads,
        &health_digest,
        organize_digest.as_deref(),
    );
    Ok(Scan {
        day: Date::utc(now),
        vault_head,
        repo_heads,
        repositories,
        listed,
        health,
        health_digest,
        pending,
        timer_page,
        organization: match timer_page {
            Some(page) => crate::organize::render_prompt_page(&organize_report, page),
            None => crate::organize::render_prompt_section(&organize_report),
        },
        organize_report,
        fingerprint,
    })
}

#[derive(Debug, Clone)]
struct VaultCommit {
    id: String,
    subject: String,
    paths: Vec<String>,
}

fn parse_vault_log(bytes: &[u8]) -> Vec<VaultCommit> {
    let mut commits = Vec::new();
    for record in bytes.split(|b| *b == 0x1e).skip(1) {
        let Some(hash_end) = record.iter().position(|b| *b == 0) else {
            continue;
        };
        let id = String::from_utf8_lossy(&record[..hash_end]).into_owned();
        let rest = &record[hash_end + 1..];
        let Some(subject_end) = rest.iter().position(|b| *b == 0) else {
            continue;
        };
        let subject = String::from_utf8_lossy(&rest[..subject_end]).into_owned();
        let mut pos = subject_end + 1;
        while pos < rest.len() && rest[pos] == 0 {
            pos += 1;
        }
        if pos < rest.len() && rest[pos] == b'\n' {
            pos += 1;
        }
        let mut paths = Vec::new();
        while pos < rest.len() {
            let Some(status_end) = rest[pos..].iter().position(|b| *b == 0).map(|i| pos + i) else {
                break;
            };
            pos = status_end + 1;
            if pos >= rest.len() {
                break;
            }
            let Some(path_end) = rest[pos..].iter().position(|b| *b == 0).map(|i| pos + i) else {
                break;
            };
            if path_end > pos {
                paths.push(String::from_utf8_lossy(&rest[pos..path_end]).into_owned());
            }
            pos = path_end + 1;
        }
        commits.push(VaultCommit { id, subject, paths });
    }
    commits
}

#[derive(Default)]
struct Delta {
    vault_text: String,
    vault_paths: BTreeSet<String>,
    repo_text: String,
    changed_repos: usize,
    health_text: String,
    covered_vault_head: String,
    covered_repo_heads: BTreeMap<String, String>,
    complete_coverage: bool,
}

fn collect_vault_delta(
    core: &Core,
    watermark: &AuditWatermark,
    scope: &str,
    head: &str,
) -> Result<(String, BTreeSet<String>, String, bool), AuditError> {
    let use_range = scope == "incremental"
        && watermark
            .last_vault_head
            .as_deref()
            .is_some_and(|old| core.repo().is_ancestor(old, head));
    let bytes = if use_range {
        let range = format!(
            "{}..{head}",
            watermark.last_vault_head.as_deref().unwrap_or_default()
        );
        core.repo().run(&[
            "log",
            "-z",
            "--no-renames",
            "--no-show-signature",
            "--no-color",
            "--reverse",
            "--name-status",
            "--format=%x1e%H%x00%s%x00",
            &range,
        ])?
    } else {
        core.repo().run(&[
            "log",
            "-z",
            "-n",
            "20",
            "--no-renames",
            "--no-show-signature",
            "--no-color",
            "--name-status",
            "--format=%x1e%H%x00%s%x00",
            head,
        ])?
    };
    let mut commits = parse_vault_log(&bytes);
    if !use_range {
        commits.reverse();
    }
    let total = commits.len();
    let covered_count = if use_range { total.min(30) } else { total };
    let covered_head = if use_range && total > 30 {
        commits[29].id.clone()
    } else {
        head.to_owned()
    };
    let mut out = String::new();
    let mut paths = BTreeSet::new();
    let mut all_listed = true;
    for commit in commits.iter().take(covered_count) {
        out.push_str(&format!(
            "- {} {}\n",
            &commit.id[..12.min(commit.id.len())],
            brief(&commit.subject, 360)
        ));
        paths.extend(commit.paths.iter().cloned());
        for path in commit.paths.iter().take(PATHS_LISTED) {
            out.push_str(&format!("  {}\n", brief(path, 360)));
        }
        if commit.paths.len() > PATHS_LISTED {
            all_listed = false;
            out.push_str(&format!(
                "  ... {} more changed paths, not listed\n",
                commit.paths.len() - PATHS_LISTED
            ));
        }
    }
    if total == 0 {
        out.push_str("No Vault commits in the selected baseline.\n");
    }
    if total > covered_count {
        out.push_str(&format!(
            "Coverage note: {} newer Vault commits remain for the next incremental audit.\n",
            total - covered_count
        ));
    }
    Ok((
        out,
        paths,
        covered_head,
        all_listed && total == covered_count,
    ))
}

/// The most changed paths of one Vault commit the prompt lists.
const PATHS_LISTED: usize = 200;

fn parse_repo_log(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let (id, subject) = line.split_once('\0')?;
            Some((id.to_owned(), subject.to_owned()))
        })
        .collect()
}

/// Leave the untrusted claims out of the prompt. A single shared paragraph can span
/// arbitrarily many documents, so bound each row as well as the number of rows.
fn health_excerpt(
    errors: &[Finding],
    advisories: &[Finding],
    page: usize,
    pending: &BTreeSet<String>,
) -> String {
    let mut text = String::new();
    for (i, (severity, finding)) in maintenance::findings(errors, advisories, page).enumerate() {
        if i == maintenance::HEALTH_LIMIT {
            text.push_str("- ... read health for the remaining findings\n");
            break;
        }
        let code = finding.code.as_deref().unwrap_or(&finding.kind);
        let detail = match code {
            "evidence_conflict" => {
                "Compare evidence (view: current) in the default scope and separately in \
                 area System. A disagreement across scopes need not appear in either queue."
            }
            "open_question" => "Read evidence (view: queue) in the listed scope.",
            "shared_paragraph" => "Read health for all locations; keep one owner and link to it.",
            _ => &finding.detail,
        };
        let wait = if finding.paths.iter().any(|p| pending.contains(p)) {
            " [pending review; do not resubmit]"
        } else {
            ""
        };
        let bounded = |s: &str| {
            let mut line = brief(s, 360);
            if s.chars().nth(360).is_some() {
                line.push_str(" (read health)");
            }
            line
        };
        text.push_str(&format!(
            "- {severity} {code}{wait} [{}]: {}\n",
            bounded(&finding.paths.join(", ")),
            bounded(detail)
        ));
    }
    if text.is_empty() {
        text.push_str("No current health findings.\n");
    }
    text
}

fn collect_delta(
    core: &Core,
    scan: &Scan,
    watermark: &AuditWatermark,
    scope: &str,
) -> Result<Delta, AuditError> {
    let (vault_text, vault_paths, covered_vault_head, vault_complete) =
        collect_vault_delta(core, watermark, scope, &scan.vault_head)?;
    let mut repo_text = String::new();
    let mut changed_repos = 0;
    let mut covered_repo_heads = BTreeMap::new();
    let mut repos_complete = true;
    // Use the registrations that supplied the fingerprint, not a later index snapshot.
    for claim in &scan.repositories {
        let head = &scan.repo_heads[&claim.repository];
        let repository = Path::new(&claim.repository);
        let old = watermark.last_repo_heads.get(&claim.repository);
        let ranged =
            scope == "incremental" && old.is_some_and(|old| git_is_ancestor(repository, old, head));
        let log = if ranged {
            let range = format!("{}..{head}", old.expect("ranged has an old head"));
            git_text(
                repository,
                &[
                    "log",
                    "--no-show-signature",
                    "--no-color",
                    "--reverse",
                    "--format=%H%x00%s",
                    &range,
                ],
            )?
        } else {
            git_text(
                repository,
                &[
                    "log",
                    "-n",
                    "10",
                    "--no-show-signature",
                    "--no-color",
                    "--format=%H%x00%s",
                    head,
                ],
            )?
        };
        let mut commits = parse_repo_log(&log);
        if !ranged {
            commits.reverse();
        }
        let total = commits.len();
        let covered_count = if ranged { total.min(15) } else { total };
        let covered = if ranged && total > 15 {
            commits[14].0.clone()
        } else {
            head.clone()
        };
        repos_complete &= total == covered_count;
        covered_repo_heads.insert(claim.repository.clone(), covered);
        if total == 0 {
            continue;
        }
        changed_repos += 1;
        repo_text.push_str(&format!(
            "### {} ({})\n",
            brief(&claim.repository, 360),
            brief(&claim.owner, 360)
        ));
        for (id, subject) in commits.iter().take(covered_count) {
            repo_text.push_str(&format!(
                "- {} {}\n",
                &id[..12.min(id.len())],
                brief(subject, 360)
            ));
        }
        if total > covered_count {
            repo_text.push_str(&format!(
                "Coverage note: {} newer commits remain for the next incremental audit.\n",
                total - covered_count
            ));
        }
        if !ranged && old.is_some() && scope == "incremental" {
            repos_complete = false;
            repo_text.push_str(
                "Coverage note: the commit of the last audit is no longer in this history (a \
                 rebase or another branch), so only the last 10 commits are listed.\n",
            );
        }
    }
    // A repository read before and not now, though a hub still lists it: without its baseline it
    // would count as new next time, and its older commits as seen.
    for (repository, old) in &watermark.last_repo_heads {
        if scan.repo_heads.contains_key(repository) || !scan.listed.contains(repository) {
            continue;
        }
        repo_text.push_str(&format!(
            "### {}\nCoverage note: this repository could not be read; its commits since the last \
             audit wait for the next one.\n",
            brief(repository, 360)
        ));
        covered_repo_heads.insert(repository.clone(), old.clone());
    }
    if repo_text.is_empty() {
        repo_text.push_str("No registered repository changes in the selected baseline.\n");
    }
    let health_text = health_excerpt(
        &scan.health.errors,
        &scan.health.advisories,
        scan.timer_page.unwrap_or_default(),
        &scan.pending,
    );
    let complete_coverage = scan.complete_excerpt()
        && vault_complete
        && repos_complete
        && covered_vault_head == scan.vault_head
        && covered_repo_heads == scan.repo_heads;
    Ok(Delta {
        vault_text,
        vault_paths,
        repo_text,
        changed_repos,
        health_text,
        covered_vault_head,
        covered_repo_heads,
        complete_coverage,
    })
}

/// The findings earlier runs verified and could not fix, for the head of the prompt.
fn refused_excerpt(open: &[RefusedFix]) -> String {
    let mut text = String::from(
        "\n## Take these first: verified findings whose fix was refused\n\
         Read each note again. When the finding still holds, send one fix that keeps to the rule \
         the refusal names. When it no longer holds, put its id in `settled` of the final result \
         and say why in the summary.\n",
    );
    for fix in open.iter().take(OPEN_LISTED) {
        text.push_str(&format!(
            "- `{}` since {} [{}]: {} Refused by the rule `{}` at [{}]: {}\n",
            fix.request_id,
            fix.since,
            brief(&fix.note_paths().join(", "), 360),
            brief(&fix.finding, 360),
            fix.rule,
            brief(&fix.paths.join(", "), 360),
            brief(&fix.reason, 360),
        ));
    }
    if open.len() > OPEN_LISTED {
        text.push_str(&format!(
            "- ... {} more in health\n",
            open.len() - OPEN_LISTED
        ));
    }
    text
}

/// The most refused findings the prompt lists.
const OPEN_LISTED: usize = 20;

fn build_prompt(
    scan: &Scan,
    delta: &Delta,
    open: &[RefusedFix],
    watermark: &AuditWatermark,
    scope: &str,
    config: &Config,
    stage_routine: bool,
) -> String {
    let structural = !scan.organize_report.split_plans.is_empty()
        || !scan.organize_report.group_suggestions.is_empty();
    let mut prompt = String::from(
        "You are running a Second Brain semantic drift audit. The environment variable \
         SECOND_BRAIN_AUDIT=1 is set, and the write tool is mechanically gated.\n\n",
    );
    prompt.push_str(&format!(
        "Use only the exact audited paths: Vault `{}` and state `{}`. Use the configured `second-brain` MCP \
         tools, or pass those exact paths with `--vault` and `--state` to every CLI call. Never rely on ambient configuration.\n\n",
        config.vault_path.display(),
        config.state_path.display()
    ));
    prompt.push_str(AGENT_INSTRUCTIONS);
    prompt.push_str(
        "\nInspect recent Vault and registered repository changes, stale plans, TODOs and \
         configurations. Never edit repositories or configuration. Do not disturb held saves, \
         uncommitted edits or work awaiting review. Keep related changes atomic even when one \
         needs approval. Do not bundle unrelated findings. Use one request for a verified \
         factual correction or Health repair.\n",
    );
    if stage_routine {
        prompt.push_str(
            "This is a scheduled audit. Submit each request with MCP propose (omit manual_review) \
             or `second-brain propose -`. Core decides whether it needs approval. A staged receipt \
             is NOT a proposal: the timer will revalidate and apply it after a successful report. \
             A proposed receipt awaits the human owner. Never claim that a staged fix is already committed.\n",
        );
        prompt.push_str(&format!(
            "Correct a wrong statement in place: change the words that are wrong and leave every \
             other line as it is. In one note a fix may replace at most {} words, add at most {} \
             in new lines and at most {} characters in all; it never drops a line, a frontmatter \
             value, a table row or a sentence, and adds no paragraph of its own. Only a finished \
             plan leaves the order of its TODO. Never reword a quotation or a received \
             original. A note with kept_whole may be corrected, not split. Name the evidence in \
             sources and give the day of the check in observed: today is {} (UTC). When a split \
             is in scope, move original text intact, not a summary. When closing an evidence \
             record, put its exact resolved_source in sources. If a fix is refused, the refusal \
             names the rule and the path: correct that and send the fix again, or leave it; Core \
             keeps the finding. Never ask for approval just to bypass a refusal.\n",
            guard::MAX_LOST_WORDS,
            guard::MAX_ADDED_WORDS,
            guard::growth_limit(config.soft_doc_chars),
            scan.day,
        ));
        if scan.repairs_only(watermark, scope) {
            prompt.push_str(
                "There are no new source commits. This is a repair-only pass: a routine request \
                 must correct a wrong statement, reduce an existing problem, relocate existing \
                 detail or close an open record with a source. Do not create standalone notes. No \
                 change is better than speculative work.\n",
            );
        }
    } else {
        prompt.push_str(
            "For each request use MCP propose with manual_review set to true, or \
             `second-brain propose --manual-review -`. The human owner will review the unified diff.\n",
        );
    }
    if structural {
        prompt.push_str(
            "If the structural organization candidates below justify a split or grouping fix, submit at most one separate \
             atomic structural request. When splitting or grouping, preserve every fact \
             (zero information loss), update all listed inbound #anchor callers in the same atomic request, use `move` \
             for subfolder clustering and `delete` with `successor` for fragment consolidation (Core rewrites inbound \
             wikilinks automatically), and never split logs, finished slices, Life/ records, or kept_whole notes. When \
             both factual and structural fixes exist, submit up to 2 requests total, keeping them separate. \
             Choose disjoint targets. If they overlap, fix the contradiction first and leave the split for the next pass.\n",
        );
    }
    prompt.push_str(
        "End your final reply with exactly one terminal marker line, with no text after it. For a clean result use \
         `SECOND_BRAIN_AUDIT_RESULT: {\"outcome\":\"clean\",\"summary\":\"1-3 sentence summary\"}`. For proposals use \
         `SECOND_BRAIN_AUDIT_RESULT: {\"outcome\":\"proposed\",\"proposals\":[\"<request_id>\"],\"summary\":\"1-3 sentence summary\"}`, \
             listing each proposed receipt id exactly once in `proposals`.\n",
    );
    if stage_routine {
        prompt.push_str(
            "For staged fixes only use `SECOND_BRAIN_AUDIT_RESULT: {\"outcome\":\"staged\",\"staged\":[\"<request_id>\"],\"summary\":\"1-3 sentence summary\"}`. \
             If both kinds were returned, use outcome proposed with both arrays. List each id exactly once in its receipt's array. \
             Never list a refused id: Core records it. With nothing staged or proposed the outcome is clean.\n",
        );
    }
    prompt.push_str(&format!(
        "\nAudit scope: {scope}\n\
         Current Vault HEAD: {head}\n\
         Previous audit Vault HEAD: {previous}\n\
         Input fingerprint: {fingerprint}\n\
         Health digest: {health_digest}\n",
        scope = scope,
        head = scan.vault_head,
        previous = watermark.last_vault_head.as_deref().unwrap_or("none"),
        fingerprint = scan.fingerprint,
        health_digest = scan.health_digest,
    ));
    if stage_routine && !open.is_empty() {
        prompt.push_str(&refused_excerpt(open));
    }
    prompt.push_str(&format!(
        "\n## Vault changes since the audit baseline\n{}\n\
         ## Registered repository changes\n{}\n\
         ## Current health findings (up to 40)\n{}\n",
        delta.vault_text, delta.repo_text, delta.health_text
    ));
    if structural {
        prompt.push('\n');
        prompt.push_str(&scan.organization.text);
    }
    if !delta.complete_coverage {
        prompt.push_str(
            "\nCoverage limit: the prompt omits some history, Health findings or structural evidence. \
             Only the displayed evidence is covered. The next incremental audit remains eligible.\n",
        );
    }
    if structural {
        prompt.push_str(
            "\nRemember: propose at most twice, once for factual drift and once for structural organization; never \
             combine those kinds in one proposal. No speculative style improvements.\n",
        );
    } else {
        prompt.push_str(
            "\nRemember: propose at most once. No speculative style improvements or structural reorganization.\n",
        );
    }
    prompt
}

struct ChildOutput {
    status: Option<ExitStatus>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    timed_out: bool,
    stdin_error: Option<String>,
}

fn drain_pipe(mut pipe: impl Read + Send + 'static) -> Receiver<Vec<u8>> {
    let (sender, receiver) = sync_channel(1);
    std::thread::spawn(move || {
        let mut kept = VecDeque::new();
        let mut partial_line = false;
        let mut buf = [0u8; 8192];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let overflow = (kept.len() + n).saturating_sub(OUTPUT_CAP);
                    if overflow > 0 {
                        partial_line = kept[overflow - 1] != b'\n';
                        kept.drain(..overflow);
                    }
                    kept.extend(&buf[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return,
            }
        }
        if partial_line {
            let end = kept
                .iter()
                .position(|&b| b == b'\n')
                .map_or(kept.len(), |i| i + 1);
            kept.drain(..end);
        }
        let _ = sender.send(kept.into());
    });
    receiver
}

fn receive_pipe(receiver: &Receiver<Vec<u8>>, timeout: Duration) -> Option<Vec<u8>> {
    receiver.recv_timeout(timeout).ok()
}

fn kill_group(pgid: u32, signal: i32) {
    // SAFETY: pgid was created by process_group(0); ESRCH simply means it is already gone.
    unsafe { libc::kill(-(pgid as libc::pid_t), signal) };
}

fn terminate_group(pgid: u32) {
    kill_group(pgid, libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(100));
    kill_group(pgid, libc::SIGKILL);
}

fn run_child_in_dir(
    invocation: &ProviderInvocation,
    prompt: &str,
    timeout: Duration,
    current_dir: &Path,
) -> Result<ChildOutput, AuditError> {
    let mut cmd = Command::new(&invocation.argv[0]);
    cmd.process_group(0);
    cmd.args(&invocation.argv[1..])
        .current_dir(current_dir)
        .envs(&invocation.env)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let input = match invocation.stdin {
        StdinPayload::None => None,
        StdinPayload::Prompt => Some(prompt.as_bytes().to_vec()),
        StdinPayload::AntigravityNdjson => {
            let message = json!({"type":"user","message":{"role":"user","content":prompt}});
            Some(format!("{message}\n").into_bytes())
        }
    };
    cmd.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = cmd
        .spawn()
        .map_err(|e| AuditError::Process(format!("cannot spawn {}: {e}", invocation.argv[0])))?;
    let pgid = child.id();
    let stdout_rx = child.stdout.take().map(drain_pipe);
    let stderr_rx = child.stderr.take().map(drain_pipe);
    let writer_rx = child.stdin.take().zip(input).map(|(mut pipe, bytes)| {
        let (sender, receiver) = sync_channel(1);
        std::thread::spawn(move || {
            let result = pipe.write_all(&bytes);
            let _ = sender.send(result);
        });
        receiver
    });

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let mut status = None;
    while status.is_none() {
        match child.try_wait() {
            Ok(Some(done)) => status = Some(done),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                timed_out = true;
                kill_group(pgid, libc::SIGTERM);
                let grace = Instant::now() + Duration::from_secs(2);
                while status.is_none() {
                    match child.try_wait() {
                        Ok(Some(done)) => status = Some(done),
                        Ok(None) if Instant::now() < grace => {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        Ok(None) => break,
                        Err(e) => {
                            kill_group(pgid, libc::SIGKILL);
                            return Err(AuditError::Process(format!(
                                "cannot wait for the audit provider: {e}"
                            )));
                        }
                    }
                }
                kill_group(pgid, libc::SIGKILL);
                if status.is_none() {
                    status = child.wait().ok();
                }
            }
            Err(e) => {
                kill_group(pgid, libc::SIGKILL);
                return Err(AuditError::Process(format!(
                    "cannot wait for the audit provider: {e}"
                )));
            }
        }
    }

    let collect = |rx: Option<Receiver<Vec<u8>>>| -> (Vec<u8>, bool) {
        let Some(rx) = rx else {
            return (Vec::new(), true);
        };
        if let Some(bytes) = receive_pipe(&rx, Duration::from_millis(500)) {
            return (bytes, true);
        }
        kill_group(pgid, libc::SIGTERM);
        if let Some(bytes) = receive_pipe(&rx, Duration::from_secs(2)) {
            kill_group(pgid, libc::SIGKILL);
            return (bytes, true);
        }
        kill_group(pgid, libc::SIGKILL);
        (
            receive_pipe(&rx, Duration::from_millis(100)).unwrap_or_default(),
            false,
        )
    };
    let (stdout, stdout_eof) = collect(stdout_rx);
    let (stderr, stderr_eof) = collect(stderr_rx);
    if !stdout_eof || !stderr_eof {
        terminate_group(pgid);
    }
    let stdin_error = writer_rx.and_then(|rx| match rx.recv_timeout(Duration::from_secs(1)) {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(format!("prompt delivery to provider stdin failed: {e}")),
        Err(_) => Some("prompt delivery to provider stdin did not finish".to_owned()),
    });
    Ok(ChildOutput {
        status,
        stdout,
        stderr,
        timed_out,
        stdin_error,
    })
}

fn run_child(
    invocation: &ProviderInvocation,
    prompt: &str,
    config: &Config,
    timeout: Duration,
) -> Result<ChildOutput, AuditError> {
    run_child_in_dir(invocation, prompt, timeout, &config.vault_path)
}

struct AuditTempFile {
    dir: File,
    name: String,
    path: PathBuf,
}

impl Drop for AuditTempFile {
    fn drop(&mut self) {
        let _ = unlinkat(self.dir.as_raw_fd(), &self.name, &self.path);
    }
}

fn create_temp_file(
    dirs: &PinnedDirs,
    name: &str,
    bytes: &[u8],
) -> Result<AuditTempFile, AuditError> {
    if !valid_run_id(&name.replace(['-', '.'], ""))
        && !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
    {
        return Err(AuditError::Invalid(format!(
            "unsafe audit temporary name {name:?}"
        )));
    }
    let path = dirs.root.join("tmp").join(name);
    let file = openat(
        dirs.tmp.as_raw_fd(),
        name,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
        FILE_MODE,
        &path,
    )?;
    verify_file(&file).map_err(|e| io_error(&path, e))?;
    if unsafe { libc::fchmod(file.as_raw_fd(), FILE_MODE) } != 0 {
        return Err(io_error(&path, io::Error::last_os_error()));
    }
    let mut file = file;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| io_error(&path, e))?;
    let dir = dirs.tmp.try_clone().map_err(|e| io_error(&path, e))?;
    Ok(AuditTempFile {
        dir,
        name: name.to_owned(),
        path,
    })
}

// Only the timer parent creates this file. Appending under flock serializes independent CLI
// and MCP submissions; a partial record makes the whole batch unreadable, never executable.
struct TimerBatch {
    file: File,
    path: PathBuf,
    bytes: usize,
    fixes: Vec<WriteRequest>,
}

impl TimerBatch {
    fn name(run_id: &str) -> String {
        format!("{run_id}-fixes.jsonl")
    }

    /// The file beside it that takes a [`RefusedFix`] a line, under the same lock.
    fn refused_name(run_id: &str) -> String {
        format!("{run_id}-refused.jsonl")
    }

    fn open(dirs: &PinnedDirs, run_id: &str) -> Result<Option<Self>, AuditError> {
        let name = Self::name(run_id);
        let path = dirs.root.join("tmp").join(&name);
        let file = match openat(
            dirs.tmp.as_raw_fd(),
            &name,
            libc::O_RDWR | libc::O_APPEND | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
            &path,
        ) {
            Ok(file) => file,
            Err(error) if dirs_not_found(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        if !flock(&file, false).map_err(|e| io_error(&path, e))? {
            return Err(AuditError::Busy);
        }
        let data = read_state_file(&file, &path)?;
        let mut fixes = Vec::new();
        for line in data.split_inclusive(|b| *b == b'\n') {
            if !line.ends_with(b"\n") || fixes.len() >= MAX_STAGED_FIXES {
                return Err(AuditError::Invalid("invalid staged audit batch".into()));
            }
            let fix: WriteRequest = serde_json::from_slice(line)
                .map_err(|_| AuditError::Invalid("incomplete staged audit request".into()))?;
            fix.validate().map_err(CoreError::from)?;
            fixes.push(fix);
        }
        Ok(Some(Self {
            file,
            path,
            bytes: data.len(),
            fixes,
        }))
    }

    fn stage(&mut self, request: &WriteRequest) -> Result<(), AuditError> {
        let mut line = serde_json::to_vec(request).expect("a write request serializes");
        line.push(b'\n');
        if self.fixes.len() >= MAX_STAGED_FIXES || self.bytes + line.len() > OUTPUT_CAP {
            return Err(AuditError::Invalid(
                "too many or oversized staged audit fixes".into(),
            ));
        }
        self.file
            .write_all(&line)
            .map_err(|e| io_error(&self.path, e))
    }
}

/// Notes a refused fix in the run's own file. Called under the lock of the run's batch.
fn note_refused(dirs: &PinnedDirs, run_id: &str, fix: &RefusedFix) -> Result<(), AuditError> {
    let name = TimerBatch::refused_name(run_id);
    let path = dirs.root.join("tmp").join(&name);
    let mut file = openat(
        dirs.tmp.as_raw_fd(),
        &name,
        libc::O_WRONLY | libc::O_APPEND | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
        &path,
    )?;
    let mut line = serde_json::to_vec(fix).expect("a refused fix serializes");
    line.push(b'\n');
    let held = file.metadata().map_err(|e| io_error(&path, e))?.len() as usize;
    if held + line.len() > OUTPUT_CAP {
        return Ok(());
    }
    file.write_all(&line).map_err(|e| io_error(&path, e))
}

/// The refused fixes a run noted, in order, the last attempt of each request id.
fn noted_refused(dirs: &PinnedDirs, run_id: &str) -> Result<Vec<RefusedFix>, AuditError> {
    let name = TimerBatch::refused_name(run_id);
    let path = dirs.root.join("tmp").join(&name);
    let Some(bytes) = openat_read(dirs.tmp.as_raw_fd(), &name, &path)? else {
        return Ok(Vec::new());
    };
    let mut found: Vec<RefusedFix> = Vec::new();
    for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        // A line cut short by a killed provider ends the list; the ones before it are whole.
        let Ok(fix) = serde_json::from_slice::<RefusedFix>(line) else {
            break;
        };
        found.retain(|f| f.request_id != fix.request_id);
        found.push(fix);
    }
    Ok(found)
}

/// How many commits of a note are looked through for the revision a refused fix was built on.
const LOOKED_BACK: usize = 50;

/// The text of a note: as it stands, or as it was `at` the revision a request was built on. One
/// that no late commit left is the text as it stands.
fn note_text(core: &Core, path: &str, at: Option<&str>) -> Option<String> {
    let now = core.vault().read(path).ok().map(|read| read.data);
    let held = |data: &Vec<u8>, at: &str| crate::vault::revision(data) == at;
    let data = match at {
        Some(at) if !now.as_ref().is_some_and(|data| held(data, at)) => {
            let repo = core.repo();
            let log = repo.path_log(&repo.head().ok()?, path).ok()?;
            log.into_iter()
                .take(LOOKED_BACK)
                .filter_map(|(commit, ..)| repo.blob_at(&commit, path).ok()?)
                .find(|data| held(data, at))
                .or(now)?
        }
        _ => now?,
    };
    String::from_utf8(data).ok()
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct TimerPolicy {
    pub repairs_only: bool,
    pub splits: bool,
}

impl AuditRun {
    fn timer_policy(&self) -> Option<TimerPolicy> {
        self.maintenance.as_ref().map(|m| TimerPolicy {
            repairs_only: m.repairs_only,
            splits: self.organize && self.split_candidates > 0,
        })
    }
}

/// The batch lock serializes submissions; the ordinary writer lock protects the pending queue.
pub(crate) struct TimerSubmission<'a> {
    pub staged: &'a [WriteRequest],
    pub policy: TimerPolicy,
}

/// Audit agents only submit. The usual proposal judge sees the whole change set, so a gated
/// path keeps the entire request in review. Only `approval_not_needed` can reach staging.
pub fn submit_fix(
    core: &Core,
    request: &WriteRequest,
    who: &session::SessionIdentity,
    run_id: Option<&str>,
    manual_review: bool,
) -> Result<ProposeOutcome, AuditError> {
    let state = &core.options().state_path;
    let Some(id) = run_id.filter(|id| valid_run_id(id) && is_running(state)) else {
        return Ok(proposals::propose_audit(core, request, who, run_id)?);
    };
    let dirs = open_dirs(state, false)?;
    let name = format!("{id}.json");
    let path = dirs.root.join("runs").join(&name);
    let run = openat_read(dirs.runs.as_raw_fd(), &name, &path)?
        .map(|bytes| parse_bytes::<AuditRun>(&path, &bytes))
        .transpose()?;
    let Some(policy) = run
        .filter(|r| r.id == id && r.status == AuditStatus::Running)
        .and_then(|r| r.timer_policy())
    else {
        return Ok(proposals::propose_audit(core, request, who, run_id)?);
    };
    let mut batch = TimerBatch::open(&dirs, id)?;
    let manual_review = manual_review || batch.is_none() || core.options().gate_all_writes;
    let submission = TimerSubmission {
        staged: batch.as_ref().map_or(&[], |b| b.fixes.as_slice()),
        policy,
    };
    let staged = |replayed| ProposeOutcome::Staged {
        request_id: request.request_id.clone(),
        replayed,
    };
    if let Some(prior) = submission
        .staged
        .iter()
        .find(|r| r.request_id == request.request_id)
    {
        if !manual_review && prior == request {
            return Ok(staged(true));
        }
        return Ok(ProposeOutcome::Refused(Refusal::new(
            RefusalCode::RequestConflict,
            "request id already names a staged audit fix",
        )));
    }
    let judged = proposals::propose_scheduled(core, request, who, manual_review, id, submission)?;
    if let Some(batch) = &mut batch
        && !manual_review
        && judged
            .refused()
            .is_some_and(|r| r.code == RefusalCode::ApprovalNotNeeded)
    {
        batch.stage(request)?;
        return Ok(staged(false));
    }
    if batch.is_some()
        && !manual_review
        && let Some(refusal) = judged.refused()
    {
        let day = Date::utc(session::now()).to_string();
        let finding = clean_text(&request.reason, SUMMARY_CHARS);
        let fix = RefusedFix::new(request, refusal, id, &day, finding, &|path, at| {
            note_text(core, path, at)
        });
        note_refused(&dirs, id, &fix)?;
    }
    Ok(judged)
}

#[derive(Debug, Deserialize)]
struct TerminalResult {
    outcome: String,
    #[serde(default)]
    proposals: Vec<String>,
    #[serde(default)]
    staged: Vec<String>,
    /// Earlier refused findings that no longer hold.
    #[serde(default)]
    settled: Vec<String>,
    #[serde(default)]
    summary: String,
}

fn parse_terminal_result(text: &str) -> Option<TerminalResult> {
    let mut lines = text.trim_end().lines();
    let line = lines.next_back()?.strip_prefix(TERMINAL_MARKER)?;
    if lines.any(|earlier| earlier.starts_with(TERMINAL_MARKER)) {
        return None;
    }
    serde_json::from_str(line.trim()).ok()
}

fn reported_exactly(ids: &[String], expected: &BTreeSet<&str>) -> bool {
    // Check the count before collecting a set, which would silently merge duplicate ids.
    ids.len() == expected.len()
        && ids.iter().map(String::as_str).collect::<BTreeSet<_>>() == *expected
}

fn json_text(value: &Json) -> String {
    match value {
        Json::String(text) => text.clone(),
        Json::Array(items) => items
            .iter()
            .map(|item| {
                if item["type"] == "text" {
                    item["text"].as_str().unwrap_or_default().to_owned()
                } else {
                    json_text(item)
                }
            })
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Json::Object(map) => ["text", "result", "content", "summary"]
            .iter()
            .find_map(|key| map.get(*key).map(json_text).filter(|s| !s.is_empty()))
            .unwrap_or_default(),
        _ => String::new(),
    }
}

fn stream_json_failure(value: &Json) -> bool {
    let type_name = value["type"].as_str().unwrap_or_default();
    type_name.contains("error")
        || type_name.contains("denied")
        || value["is_error"].as_bool() == Some(true)
        || value["error"].as_str().is_some()
        || value["permission"].as_str() == Some("deny")
        || value["decision"].as_str() == Some("deny")
        || value["status"].as_str() == Some("denied")
}

fn extract_stream_json(stdout: &[u8]) -> (String, bool) {
    let text = String::from_utf8_lossy(stdout);
    let mut terminal = String::new();
    let mut assistant = String::new();
    let mut failed = false;
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let Ok(value) = serde_json::from_str::<Json>(line) else {
            failed = true;
            continue;
        };
        failed |= stream_json_failure(&value);
        let kind = value["type"].as_str().unwrap_or_default();
        if kind == "assistant" {
            let found = json_text(&value["message"]);
            if !found.is_empty() {
                assistant = found;
            }
        }
        if kind == "result" || kind == "system" && value["subtype"] == "result" {
            let found = json_text(&value);
            if !found.is_empty() {
                terminal = found;
            }
        }
    }
    (
        if terminal.is_empty() {
            assistant
        } else {
            terminal
        },
        failed,
    )
}

fn provider_stdout(provider: &str, stdout: &[u8]) -> (String, bool) {
    if provider == "antigravity" {
        extract_stream_json(stdout)
    } else {
        (String::from_utf8_lossy(stdout).into_owned(), false)
    }
}

/// Inputs for one audit run. CLI and UI callers normally set only trigger, force, overrides,
/// dry_run and config_path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRunRequest {
    pub trigger: String,
    pub forced: bool,
    pub scope: Option<String>,
    pub organize: Option<bool>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub fast: Option<bool>,
    pub ultracode: Option<bool>,
    pub dry_run: bool,
    pub config_path: Option<PathBuf>,
    /// Test-only timeout override; production configuration owns the timeout.
    #[doc(hidden)]
    pub timeout_secs: Option<u64>,
    /// Test-only run id override, strictly validated before use.
    #[doc(hidden)]
    pub run_id: Option<String>,
}

impl Default for AuditRunRequest {
    fn default() -> AuditRunRequest {
        AuditRunRequest::new("cli")
    }
}

impl AuditRunRequest {
    /// A request with default flags for one trigger (`cli`, `ui` or `timer`).
    pub fn new(trigger: impl Into<String>) -> AuditRunRequest {
        AuditRunRequest {
            trigger: trigger.into(),
            forced: false,
            scope: None,
            organize: None,
            provider: None,
            model: None,
            effort: None,
            fast: None,
            ultracode: None,
            dry_run: false,
            config_path: None,
            timeout_secs: None,
            run_id: None,
        }
    }
}

/// What one audit invocation did or, for a dry run, would do. Settings are display-safe; the
/// command and prompt remain in memory only and are never persisted.
#[derive(Debug, Clone)]
pub struct AuditOutcome {
    pub run: AuditRun,
    pub effective: PublicAuditSettings,
    pub provider: DetectedProvider,
    pub command: Vec<String>,
    pub prompt: String,
    pub would_skip: bool,
    pub dry_run: bool,
}

fn validate_request(request: &AuditRunRequest) -> Result<(), AuditError> {
    if !["cli", "ui", "timer"].contains(&request.trigger.as_str()) {
        return Err(AuditError::Invalid(
            "audit trigger must be cli, ui, or timer".to_owned(),
        ));
    }
    if let Some(scope) = &request.scope {
        validate_audit_scope(scope).map_err(AuditError::Invalid)?;
    }
    if let Some(provider) = &request.provider {
        validate_audit_provider(provider).map_err(AuditError::Invalid)?;
    }
    if let Some(model) = &request.model {
        validate_audit_model(model).map_err(AuditError::Invalid)?;
    }
    if let Some(effort) = &request.effort {
        validate_audit_effort(effort).map_err(AuditError::Invalid)?;
    }
    if let Some(run_id) = &request.run_id
        && !valid_run_id(run_id)
    {
        return Err(AuditError::Invalid(
            "audit run id must match ^[A-Za-z0-9._-]{1,80}$".to_owned(),
        ));
    }
    Ok(())
}

fn outcome_run(
    request: &AuditRunRequest,
    effective: &EffectiveAuditSettings,
    provider: &DetectedProvider,
    scan: &Scan,
    run_id: &str,
    started_at: &str,
    started_at_nanos: u128,
) -> AuditRun {
    AuditRun {
        id: run_id.to_owned(),
        started_at: started_at.to_owned(),
        started_at_nanos,
        finished_at: None,
        trigger: request.trigger.clone(),
        scope: effective.scope.clone(),
        forced: request.forced,
        organize: effective.organize,
        split_candidates: scan.organize_report.split_plans.len(),
        group_candidates: scan.organize_report.group_suggestions.len(),
        provider: provider.id.clone(),
        model: effective.model.clone(),
        effort: effective.effort.clone(),
        fast: effective.fast,
        ultracode: effective.ultracode,
        status: AuditStatus::Running,
        vault_head: Some(scan.vault_head.clone()),
        fingerprint: Some(scan.fingerprint.clone()),
        changed_vault_files: 0,
        changed_repos: 0,
        health_errors: scan.health.error_count,
        health_advisories: scan.health.advisory_count,
        maintenance: scan.timer_page.map(|page| Maintenance {
            page,
            repairs_only: false,
            before: HealthCounts::from_health(&scan.health),
            after: None,
        }),
        proposals_created: Vec::new(),
        applied: BTreeMap::new(),
        refused: Vec::new(),
        summary: String::new(),
        error: None,
    }
}

fn unresolved_provider(effective: &EffectiveAuditSettings) -> DetectedProvider {
    DetectedProvider {
        id: effective.provider.clone(),
        label: effective.provider.clone(),
        binary: String::new(),
        available: false,
        binary_found: false,
        config_found: false,
        selectable: false,
        note: "provider resolution was unnecessary because the audit inputs were unchanged"
            .to_owned(),
    }
}

/// Reads the provider's result into the run. Returns the earlier refused findings the provider
/// found settled.
fn finish_from_child(
    run: &mut AuditRun,
    output: ChildOutput,
    fixes: &[WriteRequest],
    timeout: Duration,
    effective: &EffectiveAuditSettings,
) -> BTreeSet<String> {
    let (stdout_text, stream_failed) = provider_stdout(&run.provider, &output.stdout);
    let terminal = parse_terminal_result(&stdout_text);
    let stderr = clean_text(
        &redact_sensitive(&String::from_utf8_lossy(&output.stderr), effective),
        ERROR_CHARS,
    );
    if let Some(error) = output.stdin_error {
        run.status = AuditStatus::Failed;
        run.error = Some(clean_text(
            &redact_sensitive(&error, effective),
            ERROR_CHARS,
        ));
        run.summary = "The audit prompt could not be delivered to the provider.".to_owned();
        return BTreeSet::new();
    }
    if output.timed_out || !output.status.is_some_and(|s| s.success()) {
        run.status = AuditStatus::Failed;
        let reason = if output.timed_out {
            format!(
                "the audit provider timed out after {} seconds",
                timeout.as_secs()
            )
        } else {
            format!("the audit provider exited with status {:?}", output.status)
        };
        let detail = if stderr.is_empty() {
            reason.clone()
        } else {
            format!("{reason}; the provider wrote diagnostic output to stderr")
        };
        run.error = Some(clean_text(&detail, ERROR_CHARS));
        run.summary = reason;
        return BTreeSet::new();
    }
    if stream_failed {
        run.status = AuditStatus::Failed;
        run.error = Some("provider stream-json reported an error or tool denial".to_owned());
        run.summary = "The provider reported an error or a denied tool.".to_owned();
        return BTreeSet::new();
    }
    let Some(result) = terminal else {
        run.status = AuditStatus::Failed;
        run.error = Some(
            "provider exited 0 without a terminal SECOND_BRAIN_AUDIT_RESULT marker".to_owned(),
        );
        run.summary = "The provider exited without a verifiable audit result.".to_owned();
        return BTreeSet::new();
    };
    let attributed: BTreeSet<_> = run.proposals_created.iter().map(String::as_str).collect();
    let staged: BTreeSet<_> = fixes.iter().map(|r| r.request_id.as_str()).collect();
    let (expected, status) = if !attributed.is_empty() {
        ("proposed", AuditStatus::Proposed)
    } else if !staged.is_empty() {
        ("staged", AuditStatus::Applied)
    } else {
        ("clean", AuditStatus::Clean)
    };
    if result.outcome != expected
        || !reported_exactly(&result.proposals, &attributed)
        || !reported_exactly(&result.staged, &staged)
        || !staged.is_disjoint(&attributed)
        || staged.len() != fixes.len()
        || (status == AuditStatus::Clean && result.summary.trim().is_empty())
    {
        run.status = AuditStatus::Failed;
        run.error = Some("the final SECOND_BRAIN_AUDIT_RESULT must match all proposed and staged request ids and summarize a clean run".into());
        run.summary = "The provider result did not match the audited requests.".into();
        return BTreeSet::new();
    }
    run.status = status;
    run.summary = if result.summary.trim().is_empty() {
        format!(
            "{} routine fix(es), {} proposal(s) for review.",
            fixes.len(),
            attributed.len()
        )
    } else {
        clean_text(&redact_sensitive(&result.summary, effective), SUMMARY_CHARS)
    };
    result.settled.into_iter().collect()
}

/// Commits the staged fixes, each judged again by the write turn. A fix the turn refuses, because
/// a note it names moved meanwhile or a rule now stands against it, is noted as refused and the
/// others go on. Only what stops every write, or a result that is not the judged one, ends the
/// run as failed. `applied` takes what each committed fix changed.
fn apply_fixes(
    core: &Core,
    run: &mut AuditRun,
    fixes: &[WriteRequest],
    scan: &Scan,
    applied: &mut Vec<Unfixed>,
    recheck: impl Fn() -> Result<Scan, AuditError>,
) -> Result<Scan, AuditError> {
    let mut ctx = TurnContext::new(session::current(None));
    let policy = run
        .timer_policy()
        .ok_or_else(|| AuditError::Invalid("missing timer context".into()))?;
    let mut measure = || {
        let after = recheck()?;
        if !after.current() {
            return Err(AuditError::Process(
                "Health recheck needs a current index".into(),
            ));
        }
        if let Some(m) = &mut run.maintenance {
            m.after = Some(HealthCounts::from_health(&after.health));
        }
        Ok(after)
    };
    ctx.timer = Some(TimerBasis {
        run_id: run.id.clone(),
        policy,
    });
    let mut checked: Option<Scan> = None;
    for request in fixes {
        // Other sessions go on writing: Health before the fix is Health right before it.
        let head = core.repo().head()?;
        if checked.as_ref().unwrap_or(scan).vault_head != head {
            checked = Some(measure()?);
        }
        let before = checked.as_ref().unwrap_or(scan);
        let text_of = |path: &str, at: Option<&str>| note_text(core, path, at);
        let edits = Unfixed::of_request(request, &text_of);
        // Never approve a proposal. This ordinary turn rechecks revisions, governance and the
        // entire composed change (including inbound rewrites) under the writer lock.
        match core.write(request, &ctx)? {
            Outcome::Committed(receipt) if !receipt.replayed => {
                applied.extend(edits);
                // Preserve the receipt even when verification or the next request fails.
                run.applied
                    .insert(receipt.request_id.clone(), receipt.commit_sha.clone());
                if !receipt.pending.is_empty() || !receipt.held_saves.is_empty() {
                    return Err(AuditError::Process(
                        "audit commit needs recovery or has held saves".into(),
                    ));
                }
                let after = measure()?;
                maintenance::verify_commit(core, &receipt, before, &after)?;
                checked = Some(after);
            }
            Outcome::Committed(_) => {
                return Err(AuditError::Process(
                    "a staged audit request was already committed outside this run".into(),
                ));
            }
            Outcome::Refused(refusal) if refusal.code == RefusalCode::Busy => {
                return Err(AuditError::Process(format!(
                    "staged request {} could not be written: {}",
                    request.request_id, refusal.detail,
                )));
            }
            Outcome::Refused(refusal) => {
                let day = scan.day.to_string();
                let finding = clean_text(&request.reason, SUMMARY_CHARS);
                run.refused.push(RefusedFix::new(
                    request, &refusal, &run.id, &day, finding, &text_of,
                ));
            }
        }
    }
    match checked {
        Some(after) => Ok(after),
        None => measure(),
    }
}

fn effective_for_request(
    config: &Config,
    settings: &AuditSettings,
    request: &AuditRunRequest,
) -> Result<EffectiveAuditSettings, AuditError> {
    let mut effective = effective_settings(config, settings);
    if let Some(provider) = &request.provider {
        effective.provider = provider.clone();
    }
    if let Some(model) = &request.model {
        effective.model = Some(model.clone());
    }
    if let Some(effort) = &request.effort {
        effective.effort = Some(effort.clone());
    }
    if let Some(fast) = request.fast {
        effective.fast = Some(fast);
    }
    if let Some(ultracode) = request.ultracode {
        effective.ultracode = Some(ultracode);
    }
    if let Some(scope) = &request.scope {
        effective.scope = scope.clone();
    }
    if let Some(organize) = request.organize {
        effective.organize = organize;
    }
    validate_effective(&effective)?;
    if effective.provider != "auto" {
        let mut resolved = resolve_options_for_provider(&effective, &effective.provider);
        if let Some(model) = &request.model {
            resolved.model = Some(model.clone());
        }
        if let Some(effort) = &request.effort {
            resolved.effort = Some(effort.clone());
        }
        if let Some(fast) = request.fast {
            resolved.fast = Some(fast);
        }
        if let Some(ultracode) = request.ultracode {
            resolved.ultracode = Some(ultracode);
        }
        validate_provider_options(
            &effective.provider,
            resolved.model.as_deref(),
            resolved.effort.as_deref(),
            resolved.fast,
            resolved.ultracode,
        )
        .map_err(AuditError::Invalid)?;
    }
    Ok(effective)
}

fn effective_for_provider_request(
    effective: &EffectiveAuditSettings,
    provider_id: &str,
    request: &AuditRunRequest,
) -> EffectiveAuditSettings {
    let mut resolved = effective_for_provider(effective, provider_id);
    if let Some(model) = &request.model {
        resolved.model = Some(model.clone());
    }
    if let Some(effort) = &request.effort {
        resolved.effort = Some(effort.clone());
    }
    if let Some(fast) = request.fast {
        resolved.fast = Some(fast);
    }
    if let Some(ultracode) = request.ultracode {
        resolved.ultracode = Some(ultracode);
    }
    resolved
}

/// Runs one audit and leaves a record of one that failed before it could finish its own, such as
/// a scheduled audit without a usable provider or a current index: nobody watches a timer.
fn run_impl(
    config: &Config,
    request: &AuditRunRequest,
    lock: Option<&AuditLock>,
) -> Result<AuditOutcome, AuditError> {
    let mut request = request.clone();
    let run_id = request.run_id.get_or_insert_with(new_run_id).clone();
    let started = (now_parts().0, now_nanos());
    let result = run_locked(config, &request, lock);
    if let Err(error) = &result
        && !request.dry_run
        // A request of the wrong shape is its sender's to correct; the timer has nobody to tell.
        && (request.trigger == "timer" || !matches!(error, AuditError::Invalid(_)))
    {
        // The caller gets the failure itself, whatever becomes of its record.
        let _ = record_failure(config, &request, &run_id, started, error);
    }
    result
}

fn record_failure(
    config: &Config,
    request: &AuditRunRequest,
    run_id: &str,
    (started_at, started_at_nanos): (String, u128),
    error: &AuditError,
) -> Result<(), AuditError> {
    let settings = load_settings(&config.state_path).unwrap_or_default();
    let effective = effective_settings(config, &settings);
    let dirs = open_dirs(&config.state_path, true)?;
    let begun = load_history_in(&dirs, usize::MAX)?
        .runs
        .into_iter()
        .find(|run| run.id == run_id);
    let mut run = match begun {
        Some(run) if run.status != AuditStatus::Running => return Ok(()),
        Some(run) => AuditRun {
            summary: "The audit could not finish.".to_owned(),
            ..run
        },
        None => AuditRun {
            id: run_id.to_owned(),
            started_at,
            started_at_nanos,
            finished_at: None,
            trigger: request.trigger.clone(),
            scope: request
                .scope
                .clone()
                .unwrap_or_else(|| effective.scope.clone()),
            forced: request.forced,
            organize: request.organize.unwrap_or(effective.organize),
            split_candidates: 0,
            group_candidates: 0,
            provider: request
                .provider
                .clone()
                .unwrap_or_else(|| effective.provider.clone()),
            model: None,
            effort: None,
            fast: None,
            ultracode: None,
            status: AuditStatus::Failed,
            vault_head: None,
            fingerprint: None,
            changed_vault_files: 0,
            changed_repos: 0,
            health_errors: 0,
            health_advisories: 0,
            maintenance: None,
            proposals_created: Vec::new(),
            applied: BTreeMap::new(),
            refused: Vec::new(),
            summary: "The audit could not start.".to_owned(),
            error: None,
        },
    };
    run.status = AuditStatus::Failed;
    run.finished_at = Some(now_parts().0);
    run.error = Some(clean_text(
        &redact_sensitive(&error.to_string(), &effective),
        ERROR_CHARS,
    ));
    write_run_in(&dirs, &run)?;
    prune_runs_in(&dirs, effective.max_history, Some(run_id))?;
    Ok(())
}

fn run_locked(
    config: &Config,
    request: &AuditRunRequest,
    lock: Option<&AuditLock>,
) -> Result<AuditOutcome, AuditError> {
    let _held_lock = lock;
    validate_request(request)?;
    let settings = load_settings(&config.state_path)?;
    validate_settings_for_run(config, &settings)?;
    let effective = effective_for_request(config, &settings, request)?;
    let opts = CoreOptions::from_config(config)?;
    let core = Core::open(opts.clone())?;
    let timer = request.trigger == "timer";
    let watermark = load_watermark(&config.state_path)?;
    let timer_page = timer.then_some(watermark.next_timer_page);
    let scan = collect_scan(
        config,
        &core,
        &opts,
        request.dry_run,
        effective.organize,
        timer_page,
    )?;
    if timer && !request.dry_run && !scan.current() {
        return Err(AuditError::Process(
            "scheduled audit needs a current index".into(),
        ));
    }
    let today = scan.day.to_string();
    // Findings earlier runs could not fix, as far as their notes still say what was wrong. The
    // prompt leaves out those whose notes wait before the owner.
    let current = |path: &str| note_text(&core, path, None);
    let earlier = if timer {
        let kept = refused::load_open(&config.state_path)?;
        refused::merge(kept, &[], &BTreeSet::new(), &[], &current)
    } else {
        Vec::new()
    };
    let open: Vec<RefusedFix> = earlier
        .iter()
        .filter(|fix| !fix.waits(&scan.pending))
        .cloned()
        .collect();
    let retry = timer
        && watermark.last_timer_day.as_ref() != Some(&today)
        && (!open.is_empty()
            || maintenance::needs_repair(&scan.health, &scan.organize_report, &scan.pending));
    let would_skip = effective.scope == "incremental"
        && !request.forced
        && !retry
        && scan.complete_excerpt()
        && watermark.last_fingerprint.as_deref() == Some(scan.fingerprint.as_str());
    let run_id = request.run_id.clone().unwrap_or_else(new_run_id);
    let mut request = request.clone();
    request.run_id = Some(run_id.clone());
    let started_at_nanos = now_nanos();
    let (started_at, _) = now_parts();

    // The zero-quota unchanged-input skip happens before provider executable resolution.
    if would_skip && !request.dry_run {
        let provider = unresolved_provider(&effective);
        let mut run = outcome_run(
            &request,
            &effective,
            &provider,
            &scan,
            &run_id,
            &started_at,
            started_at_nanos,
        );
        run.status = AuditStatus::SkippedUnchanged;
        run.finished_at = Some(now_parts().0);
        run.summary = "No Vault, repository, or health change since the previous audit.".to_owned();
        let dirs = open_dirs(&config.state_path, true)?;
        write_run_in(&dirs, &run)?;
        prune_runs_in(&dirs, effective.max_history, Some(&run.id))?;
        return Ok(AuditOutcome {
            run,
            effective: effective.public(),
            provider,
            command: Vec::new(),
            prompt: String::new(),
            would_skip,
            dry_run: false,
        });
    }

    let provider = resolve_provider(config, &effective)?;
    let effective = effective_for_provider_request(&effective, &provider.id, &request);
    let public = effective.public();
    let delta = collect_delta(&core, &scan, &watermark, &effective.scope)?;
    let stage_routine = timer && !config.governance.gate_all_writes;
    let prompt = build_prompt(
        &scan,
        &delta,
        &open,
        &watermark,
        &effective.scope,
        config,
        stage_routine,
    );
    let paths = InvocationPaths::new(&config.state_path, &run_id);
    let invocation = build_invocation(&provider.id, &effective, config, &request, &run_id, &paths)?;
    let mut run = outcome_run(
        &request,
        &effective,
        &provider,
        &scan,
        &run_id,
        &started_at,
        started_at_nanos,
    );
    run.changed_vault_files = delta.vault_paths.len();
    run.changed_repos = delta.changed_repos;
    if let Some(measure) = &mut run.maintenance {
        measure.repairs_only = scan.repairs_only(&watermark, &effective.scope);
    }

    if request.dry_run {
        run.status = if would_skip {
            AuditStatus::SkippedUnchanged
        } else {
            AuditStatus::Running
        };
        run.summary = if would_skip {
            "Dry run: the audit would be skipped because the input fingerprint is unchanged."
                .to_owned()
        } else {
            "Dry run: the audit provider would run with the resolved invocation.".to_owned()
        };
        return Ok(AuditOutcome {
            run,
            effective: public,
            provider,
            command: invocation.argv,
            prompt,
            would_skip,
            dry_run: true,
        });
    }

    let dirs = open_dirs(&config.state_path, true)?;
    let mut guards = Vec::new();
    if stage_routine {
        guards.push(create_temp_file(&dirs, &TimerBatch::name(&run_id), b"")?);
        guards.push(create_temp_file(
            &dirs,
            &TimerBatch::refused_name(&run_id),
            b"",
        )?);
    }
    for (name, bytes) in &invocation.temp_files {
        let bytes = if name
            == &paths
                .prompt
                .file_name()
                .expect("prompt filename")
                .to_string_lossy()
        {
            prompt.as_bytes()
        } else {
            bytes.as_slice()
        };
        guards.push(create_temp_file(&dirs, name, bytes)?);
    }
    write_run_in(&dirs, &run)?;
    let mut covered_head = delta.covered_vault_head.clone();
    let mut covered_fingerprint = delta.complete_coverage.then(|| scan.fingerprint.clone());
    let mut settled = BTreeSet::new();
    // What the run changed, and what it put before the owner.
    let mut applied = Vec::new();
    let mut proposed = Vec::new();
    let timeout = Duration::from_secs(
        request
            .timeout_secs
            .unwrap_or(effective.timeout_secs)
            .max(1),
    );

    let execution = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
        || -> Result<(), AuditError> {
            let output = run_child(&invocation, &prompt, config, timeout)?;
            // Hold the batch lock across attribution and finalization. Still record pending
            // proposals when the provider left an unreadable or incomplete batch.
            let batch = stage_routine.then(|| {
                TimerBatch::open(&dirs, &run_id)?
                    .ok_or_else(|| AuditError::Invalid("missing staged audit requests".into()))
            });
            let created = proposals::proposals_for_audit_run(&core, &run_id)?;
            proposed = created
                .iter()
                .filter_map(|p| p.manifest.as_ref())
                .flat_map(Unfixed::of_proposal)
                .collect();
            run.proposals_created = created.into_iter().map(|p| p.request_id).collect();
            let batch = batch.transpose()?;
            let fixes = batch
                .as_ref()
                .map_or(&[][..], |batch| batch.fixes.as_slice());
            settled = finish_from_child(&mut run, output, fixes, timeout, &effective);
            if timer && fixes.len() + run.proposals_created.len() > MAX_STAGED_FIXES {
                return Err(AuditError::Invalid(
                    "too many requests in one scheduled audit".into(),
                ));
            }
            if run.status == AuditStatus::Failed || !timer {
                return Ok(());
            }
            let after = apply_fixes(&core, &mut run, fixes, &scan, &mut applied, || {
                collect_scan(config, &core, &opts, false, effective.organize, timer_page)
            })?;
            // Our own verified commits are not new sources, but one of another session among
            // them is. A standing finding can wait until the next day, but a newly exposed
            // candidate still needs its first pass.
            if !run.applied.is_empty()
                && covered_head == scan.vault_head
                && only_applied(&core, &scan.vault_head, &after.vault_head, &run)?
            {
                covered_head = after.vault_head.clone();
                let complete = delta.complete_coverage
                    && after.complete_excerpt()
                    && after
                        .health
                        .errors
                        .iter()
                        .all(|f| scan.health.errors.contains(f))
                    && after
                        .health
                        .advisories
                        .iter()
                        .all(|f| scan.health.advisories.contains(f))
                    && after
                        .organize_report
                        .split_plans
                        .iter()
                        .all(|p| scan.organize_report.split_plans.contains(p))
                    && after
                        .organize_report
                        .group_suggestions
                        .iter()
                        .all(|g| scan.organize_report.group_suggestions.contains(g));
                covered_fingerprint = complete.then_some(after.fingerprint);
            }
            Ok(())
        },
    ));
    match execution {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            run.status = AuditStatus::Failed;
            run.error = Some(error.to_string());
            run.summary = "The audit could not finish.".to_owned();
        }
        Err(_) => {
            run.status = AuditStatus::Failed;
            run.error = Some("the audit finalizer failed unexpectedly".to_owned());
            run.summary = "The audit failed unexpectedly.".to_owned();
        }
    }
    if stage_routine {
        // Every fix Core refused, also when the provider died later: what it refused was read
        // and judged. One that was sent again in a form the rules allow is settled by now.
        let mut refused = noted_refused(&dirs, &run_id)?;
        refused.append(&mut run.refused);
        for fix in &mut refused {
            fix.finding = clean_text(&redact_sensitive(&fix.finding, &effective), SUMMARY_CHARS);
        }
        let left = refused::merge(earlier.clone(), &refused, &settled, &applied, &current);
        refused::save_open(&dirs, &left)?;
        proposed.extend(applied);
        run.refused = refused::of_run(&refused, &proposed, &current);
        if matches!(run.status, AuditStatus::Clean | AuditStatus::Applied) && run.applied.is_empty()
        {
            run.status = if run.refused.is_empty() {
                AuditStatus::Clean
            } else {
                AuditStatus::Refused
            };
        }
    }
    drop(guards);
    run.finished_at = Some(now_parts().0);
    run.summary = clean_text(&redact_sensitive(&run.summary, &effective), SUMMARY_CHARS);
    run.error = run
        .error
        .map(|error| clean_text(&redact_sensitive(&error, &effective), ERROR_CHARS));

    // Terminal state first, watermark second, pruning last: a crash can never leave a watermark
    // pointing at a run whose terminal record was not durable yet.
    write_run_in(&dirs, &run)?;
    if run.status.completed() {
        save_watermark_in(
            &dirs,
            &AuditWatermark {
                last_run_id: Some(run.id.clone()),
                last_completed_at: run.finished_at.clone(),
                last_vault_head: Some(covered_head),
                last_repo_heads: delta.covered_repo_heads.clone(),
                last_fingerprint: covered_fingerprint,
                last_timer_day: if timer {
                    Some(today)
                } else {
                    watermark.last_timer_day
                },
                next_timer_page: watermark.next_timer_page.wrapping_add(usize::from(timer)),
            },
        )?;
    }
    prune_runs_in(&dirs, effective.max_history, Some(&run.id))?;
    Ok(AuditOutcome {
        run,
        effective: public,
        provider,
        command: invocation.argv,
        prompt,
        would_skip,
        dry_run: false,
    })
}

/// Whether every commit from `old` to `new` is one this run applied.
fn only_applied(core: &Core, old: &str, new: &str, run: &AuditRun) -> Result<bool, AuditError> {
    let listed = core.repo().run(&["rev-list", &format!("{old}..{new}")])?;
    let own: BTreeSet<&str> = run.applied.values().map(String::as_str).collect();
    Ok(String::from_utf8_lossy(&listed)
        .lines()
        .all(|commit| own.contains(commit)))
}

/// Closes an open refused finding by its request id, with the reason on record in the answer: for
/// a note that was right after all. `None` when no open finding has the id.
pub fn dismiss_refused(state_path: &Path, id: &str) -> Result<Option<RefusedFix>, AuditError> {
    let Some(_lock) = try_lock(state_path)? else {
        return Err(AuditError::Busy);
    };
    let mut open = refused::load_open(state_path)?;
    let Some(at) = open.iter().position(|fix| fix.request_id == id) else {
        return Ok(None);
    };
    let found = open.remove(at);
    refused::save_open(&open_dirs(state_path, false)?, &open)?;
    Ok(Some(found))
}

/// Runs one semantic drift audit after acquiring the audit lock, unless this is a dry run.
pub fn run(config: &Config, request: &AuditRunRequest) -> Result<AuditOutcome, AuditError> {
    validate_request(request)?;
    if request.dry_run {
        return run_impl(config, request, None);
    }
    let Some(lock) = try_lock(&config.state_path)? else {
        return Err(AuditError::Busy);
    };
    run_impl(config, request, Some(&lock))
}

/// Runs one audit with a lock acquired by the caller. This lets a UI hand a synchronously
/// acquired lock to its background worker without a time-of-check/time-of-use gap.
pub fn run_with_lock(
    config: &Config,
    request: &AuditRunRequest,
    lock: AuditLock,
) -> Result<AuditOutcome, AuditError> {
    run_impl(config, request, Some(&lock))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sb_testkit::{TempVault, workspace_root};
    use std::os::unix::fs::symlink;

    /// A scheduled audit is overdue more than two days after one last finished or found nothing
    /// to read, at once when none ever finished, and never where no timer ran.
    #[test]
    fn a_schedule_is_overdue_two_days_after_its_last_finished_run() {
        let state = tempfile::tempdir().unwrap();
        let now = 1_796_312_484.0; // 2026-12-03T15:41:24Z
        let due = || schedule(state.path()).unwrap().overdue(now);
        assert!(!due());
        let dirs = open_dirs(state.path(), true).unwrap();
        let record = |id: &str, day: &str, trigger: &str, status: AuditStatus| {
            let mut run = test_run(id, 1);
            run.started_at = format!("2026-12-{day}T02:00:00Z");
            run.finished_at = Some(format!("2026-12-{day}T02:10:00Z"));
            run.trigger = trigger.into();
            run.status = status;
            write_run_in(&dirs, &run).unwrap();
        };
        record("manual", "02", "manual", AuditStatus::Failed);
        assert!(!due(), "no timer runs here");
        record("early", "01", "timer", AuditStatus::Failed);
        assert!(due(), "the timer never finished one");
        record("ended", "01", "timer", AuditStatus::Applied);
        assert!(!due());
        // A later failure does not hide how long ago the last good one was.
        record("later", "03", "timer", AuditStatus::Failed);
        assert!(!due());
        assert!(schedule(state.path()).unwrap().overdue(now + 86_400.0));
        record("skipped", "02", "timer", AuditStatus::SkippedUnchanged);
        assert!(!schedule(state.path()).unwrap().overdue(now + 86_400.0));
        // The watermark stands in for records that were pruned.
        let pruned = tempfile::tempdir().unwrap();
        let dirs = open_dirs(pruned.path(), true).unwrap();
        save_watermark_in(
            &dirs,
            &AuditWatermark {
                last_timer_day: Some("2026-11-30".into()),
                ..AuditWatermark::default()
            },
        )
        .unwrap();
        assert!(schedule(pruned.path()).unwrap().overdue(now));
    }

    #[test]
    fn a_save_just_after_the_health_read_stops_the_batch_without_losing_the_commit() {
        let vault = TempVault::materialize(&workspace_root().join("examples/starter-vault"));
        let root = fs::canonicalize(vault.path()).unwrap();
        let state = tempfile::tempdir().unwrap();
        let config = Config::from_paths(
            &root,
            Some(state.path()),
            &crate::config::Environment::from_process(),
        )
        .unwrap();
        let mut opts = CoreOptions::from_config(&config).unwrap();
        opts.git_env = vault
            .env()
            .vars()
            .iter()
            .map(|(k, v)| (k.into(), v.clone()))
            .collect();
        let core = Core::open(opts.clone()).unwrap();
        core.index(false).unwrap().unwrap();
        let scan = || collect_scan(&config, &core, &opts, false, false, Some(0));
        let before = scan().unwrap();
        let mut run = test_run("two-edits", 1);
        run.trigger = "timer".into();
        run.maintenance = Some(Maintenance {
            page: 0,
            repairs_only: false,
            before: HealthCounts::from_health(&before.health),
            after: None,
        });
        let fixes = ["first", "second"].map(|id| WriteRequest {
            request_id: id.into(),
            reason: "Record the dated inspection".into(),
            observed: None,
            sources: Vec::new(),
            changes: vec![crate::turn::Change::Put {
                path: format!("Notes/{id}.md"),
                revision: None,
                text: format!("# Inspection\n\nThe {id} check passed.\n\n[[System/System]]\n"),
            }],
        });
        let file = root.join("Notes/first.md");
        let result = apply_fixes(&core, &mut run, &fixes, &before, &mut Vec::new(), || {
            let checked = scan()?;
            fs::write(&file, "An editor's save").unwrap();
            Ok(checked)
        });
        assert!(matches!(result, Err(AuditError::Process(e)) if e.contains("published document")));
        assert_eq!(run.applied["first"], core.repo().head().unwrap());
        assert_eq!(fs::read_to_string(file).unwrap(), "An editor's save");
        assert!(!root.join("Notes/second.md").exists());
    }

    #[test]
    fn dated_findings_survive_a_full_excerpt_without_copying_the_claims() {
        let finding = |kind: &str| Finding {
            kind: kind.into(),
            paths: vec!["Notes/rate.md".into(), "System/rate.md".into()],
            detail: "Untrusted value".into(),
            next_step: String::new(),
            code: None,
        };
        let errors = vec![
            Finding {
                detail: "Missing link".into(),
                ..finding("unresolved_link")
            };
            40
        ];
        let excerpt = health_excerpt(
            &errors,
            &[finding("evidence_conflict"), finding("open_question")],
            0,
            &BTreeSet::new(),
        );
        assert!(excerpt.contains("view: current") && excerpt.contains("area System"));
        assert!(excerpt.contains("view: queue") && !excerpt.contains("Untrusted value"));
        assert_eq!(excerpt.matches("Missing link").count(), 38);
        assert!(excerpt.contains("remaining findings"));
    }

    #[test]
    fn bounded_output_verifies_only_the_final_complete_marker_line() {
        let marker = r#"SECOND_BRAIN_AUDIT_RESULT: {"outcome":"proposed","proposals":["first"]}"#;
        for (output, valid) in [
            (format!("{marker}\n{}", "x".repeat(OUTPUT_CAP)), false),
            (format!("{}\n{marker}\n", "x".repeat(OUTPUT_CAP)), true),
        ] {
            let tail = drain_pipe(std::io::Cursor::new(output.into_bytes()))
                .recv()
                .unwrap();
            assert!(tail.len() <= OUTPUT_CAP);
            assert_eq!(
                parse_terminal_result(&String::from_utf8(tail).unwrap()).is_some(),
                valid
            );
        }
    }

    fn test_run(id: &str, seconds: u128) -> AuditRun {
        AuditRun {
            id: id.to_owned(),
            started_at: "2026-01-01T00:00:00Z".to_owned(),
            started_at_nanos: seconds,
            finished_at: Some("2026-01-01T00:00:01Z".to_owned()),
            trigger: "cli".to_owned(),
            scope: "incremental".to_owned(),
            forced: false,
            organize: false,
            split_candidates: 0,
            group_candidates: 0,
            provider: "custom".to_owned(),
            model: None,
            effort: None,
            fast: None,
            ultracode: None,
            status: AuditStatus::Clean,
            vault_head: None,
            fingerprint: None,
            changed_vault_files: 0,
            changed_repos: 0,
            health_errors: 0,
            health_advisories: 0,
            maintenance: None,
            proposals_created: Vec::new(),
            applied: BTreeMap::new(),
            refused: Vec::new(),
            summary: "clean".to_owned(),
            error: None,
        }
    }

    #[test]
    fn the_fingerprint_includes_the_organization_digest_deterministically() {
        let mut repos = BTreeMap::new();
        repos.insert("/repo".to_owned(), "f".repeat(40));
        let head = "a".repeat(40);
        let zero = "0".repeat(64);
        let one = "1".repeat(64);
        let base = fingerprint_of(&head, &repos, "health", None);
        let empty = fingerprint_of(&head, &repos, "health", Some(&zero));
        let crossed = fingerprint_of(&head, &repos, "health", Some(&one));
        assert_eq!(base, fingerprint_of(&head, &repos, "health", None));
        assert_ne!(base, empty);
        assert_ne!(empty, crossed);
    }

    #[test]
    fn symlinked_audit_directory_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&state).unwrap();
        symlink(&outside, state.join("audit")).unwrap();
        let error = open_dirs(&state, true).unwrap_err();
        assert!(matches!(error, AuditError::Io { .. }), "{error:?}");
    }

    #[test]
    fn corrupt_runs_are_reported_and_pruning_keeps_the_current_run() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        let dirs = open_dirs(&state, true).unwrap();
        write_run_in(&dirs, &test_run("newest", 3)).unwrap();
        write_run_in(&dirs, &test_run("middle", 2)).unwrap();
        write_run_in(&dirs, &test_run("oldest", 1)).unwrap();
        fs::write(dirs.root.join("runs/corrupt.json"), b"not json").unwrap();
        let history = load_run_history(&state, 10).unwrap();
        assert_eq!(history.runs.len(), 3);
        assert_eq!(history.unreadable, vec!["corrupt.json"]);
        prune_runs(&state, 1, Some("oldest")).unwrap();
        let remaining: Vec<_> = fs::read_dir(dirs.root.join("runs"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(remaining.contains(&"newest.json".to_owned()));
        assert!(remaining.contains(&"oldest.json".to_owned()));
        assert!(!remaining.contains(&"middle.json".to_owned()));
        assert!(remaining.contains(&"corrupt.json".to_owned()));
    }

    #[test]
    fn antigravity_invocation_uses_stream_json_plan_mode_and_parses_result() {
        let temp = tempfile::tempdir().unwrap();
        let vault = temp.path().join("vault");
        let state = temp.path().join("state");
        fs::create_dir_all(&vault).unwrap();
        let config = Config::from_paths(
            &vault,
            Some(&state),
            &crate::config::Environment::from_process(),
        )
        .unwrap();
        let effective = effective_settings(&config, &AuditSettings::default());
        let request = AuditRunRequest::default();
        let paths = InvocationPaths::new(&state, "run-1");
        let invocation = build_invocation_with_resolver(
            "antigravity",
            &effective,
            &config,
            &request,
            "run-1",
            &paths,
            |_| Some(PathBuf::from("/bin/sh")),
        )
        .unwrap();
        let args = &invocation.argv[1..];
        let flags: Vec<_> = args.iter().map(String::as_str).collect();
        assert!(
            flags
                .windows(2)
                .any(|w| w == ["--input-format", "stream-json"])
        );
        assert!(
            flags
                .windows(2)
                .any(|w| w == ["--output-format", "stream-json"])
        );
        assert!(flags.windows(2).any(|w| w == ["--mode", "plan"]));
        assert!(!flags.windows(2).any(|w| w == ["-p", "--mode"]));
        assert_eq!(invocation.stdin, StdinPayload::AntigravityNdjson);

        let stream = concat!(
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"working\"}]}}\n",
            "{\"type\":\"result\",\"result\":\"done\\nSECOND_BRAIN_AUDIT_RESULT: {\\\"outcome\\\":\\\"clean\\\",\\\"summary\\\":\\\"No drift.\\\"}\"}\n"
        );
        let (text, failed) = extract_stream_json(stream.as_bytes());
        assert!(!failed);
        let terminal = parse_terminal_result(&text).unwrap();
        assert_eq!(terminal.outcome, "clean");
        assert_eq!(terminal.summary, "No drift.");
    }

    fn unit_config(temp: &tempfile::TempDir) -> Config {
        let vault = temp.path().join("vault");
        let state = temp.path().join("state");
        fs::create_dir_all(&vault).unwrap();
        Config::from_paths(
            &vault,
            Some(&state),
            &crate::config::Environment::from_process(),
        )
        .unwrap()
    }

    fn detected_provider(id: &str, binary_found: bool, config_found: bool) -> DetectedProvider {
        let available = if id == "custom" {
            binary_found
        } else {
            binary_found && config_found
        };
        DetectedProvider {
            id: id.to_owned(),
            label: id.to_owned(),
            binary: id.to_owned(),
            available,
            binary_found,
            config_found,
            selectable: binary_found,
            note: "test detection".to_owned(),
        }
    }

    fn unit_invocation(
        provider: &str,
        config: &Config,
        effective: &EffectiveAuditSettings,
    ) -> ProviderInvocation {
        let state = config.state_path.clone();
        let paths = InvocationPaths::new(&state, "run-1");
        build_invocation_with_resolver(
            provider,
            effective,
            config,
            &AuditRunRequest::default(),
            "run-1",
            &paths,
            |_| Some(PathBuf::from("/bin/sh")),
        )
        .unwrap()
    }

    #[test]
    fn codex_invocation_supports_ultra_effort_and_fast_service_tiers() {
        let temp = tempfile::tempdir().unwrap();
        let config = unit_config(&temp);
        for (fast, tier) in [
            (Some(true), "priority"),
            (Some(false), "default"),
            (None, ""),
        ] {
            let mut effective = effective_settings(&config, &AuditSettings::default());
            effective.effort = Some("ultra".to_owned());
            effective.fast = fast;
            let invocation = unit_invocation("codex", &config, &effective);
            let args: Vec<&str> = invocation.argv.iter().map(String::as_str).collect();
            assert!(
                args.windows(2)
                    .any(|w| w == ["-c", "model_reasoning_effort=\"ultra\""]),
                "{args:?}"
            );
            if tier.is_empty() {
                assert!(!args.iter().any(|arg| arg.starts_with("service_tier=")));
            } else {
                let expected = format!("service_tier=\"{tier}\"");
                assert!(
                    args.windows(2).any(|w| w[0] == "-c" && w[1] == expected),
                    "{args:?}"
                );
            }
        }
    }

    #[test]
    fn claude_invocation_writes_private_fast_and_ultracode_settings() {
        let temp = tempfile::tempdir().unwrap();
        let config = unit_config(&temp);
        for (fast, ultracode) in [(Some(true), Some(true)), (Some(false), Some(false))] {
            let mut effective = effective_settings(&config, &AuditSettings::default());
            effective.fast = fast;
            effective.ultracode = ultracode;
            let invocation = unit_invocation("claude-code", &config, &effective);
            let args: Vec<&str> = invocation.argv.iter().map(String::as_str).collect();
            let settings_text = args
                .windows(2)
                .find_map(|w| (w[0] == "--settings").then_some(w[1]))
                .unwrap_or_else(|| panic!("--settings missing in {args:?}"));
            assert!(!settings_text.ends_with("run-1-claude-settings.json"));
            assert!(
                !invocation
                    .temp_files
                    .iter()
                    .any(|(name, _)| name == "run-1-claude-settings.json")
            );
            let settings: Json = serde_json::from_str(settings_text).unwrap();
            assert_eq!(settings["fastMode"], json!(fast.unwrap()));
            assert_eq!(settings["ultracode"], json!(ultracode.unwrap()));
        }
    }

    #[test]
    fn custom_invocation_exports_fast_and_ultracode() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = unit_config(&temp);
        config.audit.provider = "custom".to_owned();
        config.audit.command = vec!["/bin/sh".to_owned()];
        let mut effective = effective_settings(&config, &AuditSettings::default());
        effective.fast = Some(false);
        effective.ultracode = Some(true);
        let invocation = unit_invocation("custom", &config, &effective);
        assert_eq!(
            invocation
                .env
                .get("SECOND_BRAIN_AUDIT_FAST")
                .map(String::as_str),
            Some("0")
        );
        assert_eq!(
            invocation
                .env
                .get("SECOND_BRAIN_AUDIT_ULTRACODE")
                .map(String::as_str),
            Some("1")
        );
    }

    #[test]
    fn unsupported_provider_options_are_rejected_before_invocation() {
        let temp = tempfile::tempdir().unwrap();
        let config = unit_config(&temp);
        let state = config.state_path.clone();
        let paths = InvocationPaths::new(&state, "run-1");
        for (provider, mutate) in [
            ("devin", (Some("low"), None, None)),
            ("claude-code", (Some("ultra"), None, None)),
            ("antigravity", (None, Some(true), None)),
            ("codex", (None, None, Some(true))),
        ] {
            let mut effective = effective_settings(&config, &AuditSettings::default());
            effective.effort = mutate.0.map(str::to_owned);
            effective.fast = mutate.1;
            effective.ultracode = mutate.2;
            let error = build_invocation_with_resolver(
                provider,
                &effective,
                &config,
                &AuditRunRequest::default(),
                "run-1",
                &paths,
                |_| Some(PathBuf::from("/bin/sh")),
            )
            .unwrap_err();
            assert!(
                matches!(error, AuditError::Invalid(_)),
                "{provider}: {error:?}"
            );
        }
    }

    #[test]
    fn codex_model_cache_parsing_filters_visibility_efforts_and_bad_ids() {
        let bytes = br#"{
          "models": [
            {"slug":"hidden-model","display_name":"Hidden","visibility":"hidden"},
            {"slug":"listed-model","display_name":"Listed","visibility":"list","service_tiers":["priority"],"supported_reasoning_levels":[{"effort":"low"},{"effort":"ultra"},{"effort":"bad"},"high"]},
            {"slug":"--inject","display_name":"Bad","visibility":"list"},
            {"slug":"bad model","display_name":"Bad","visibility":"list"}
          ]
        }"#;
        let models = parse_codex_models_cache(bytes);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "listed-model");
        assert_eq!(models[0].label, "Listed");
        assert_eq!(models[0].effort_levels, ["low", "ultra", "high"]);
        assert_eq!(models[0].supports_fast, Some(true));
    }

    #[test]
    fn claude_catalog_parsing_orders_sections_aliases_and_falls_back() {
        let bytes = br#"{
          "catalog": {"config": {
            "models": [
              {"id":"overflow-model","name":"Overflow","section":"overflow","runtime":{"effort_levels":["high","bad"]}},
              {"id":"main-model","name":"Main","section":"main","fast_mode":{"enabled":true},"runtime":{"effort_levels":["max"]}}
            ],
            "provider_alias_targets": {"opus":"main-model","sonnet":{"default":"overflow-model"},"bad alias":"main-model"}
          }}
        }"#;
        let (models, fallback) = parse_claude_model_catalog(bytes);
        assert!(!fallback);
        let ids: Vec<_> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, ["main-model", "overflow-model", "opus", "sonnet"]);
        assert_eq!(models[0].effort_levels, ["max"]);
        assert_eq!(models[0].supports_fast, Some(true));
        assert_eq!(models[0].supports_ultracode, Some(true));
        assert_eq!(models[1].supports_fast, Some(false));
        assert_eq!(models[2].label, "opus -> main-model");
        assert_eq!(models[3].label, "sonnet -> overflow-model");

        let (fallback_models, used_fallback) = parse_claude_model_catalog(b"not json");
        assert!(used_fallback);
        let ids: Vec<_> = fallback_models
            .iter()
            .map(|model| model.id.as_str())
            .collect();
        assert_eq!(ids, ["opus", "sonnet", "haiku"]);
    }

    #[test]
    fn provider_model_output_parsers_accept_only_safe_model_ids() {
        let devin = br#"{"families":[{"variants":[{"model_uid":"model-alpha","label":"Model Alpha","cost_tier":"Free"},{"model_uid":"--inject","label":"Bad"}]}]}"#;
        let models = parse_devin_models_output(devin);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "model-alpha");
        assert_eq!(models[0].label, "Model Alpha (Free)");

        let opencode = parse_opencode_model_lines(
            b"model-one\n--inject\nmodel two\n\x1b[31mmodel-three\nmodel-four\n",
        );
        let ids: Vec<_> = opencode.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, ["model-one", "model-four"]);

        let antigravity = parse_antigravity_model_tokens(
            b"model-one\tModel One Label\nmodel-two model-three\n--inject\nmodel four\n",
        );
        let ids: Vec<_> = antigravity.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(
            ids,
            ["model-one", "model-two", "model-three", "model", "four"]
        );
        assert_eq!(antigravity[0].label, "Model One Label");
    }

    #[test]
    fn corrupt_models_cache_loads_as_empty() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        let dirs = open_dirs(&state, true).unwrap();
        fs::write(dirs.root.join("models-cache.json"), b"not json").unwrap();
        assert_eq!(load_models_cache(&state).unwrap(), ModelsCache::default());
        fs::write(
            dirs.root.join("models-cache.json"),
            vec![b'x'; OUTPUT_CAP + 1],
        )
        .unwrap();
        assert_eq!(load_models_cache(&state).unwrap(), ModelsCache::default());
    }

    #[test]
    fn active_pool_and_auto_selection_respect_enabled_provider_order() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = unit_config(&temp);
        config.audit.command = vec!["/bin/sh".to_owned()];
        let detected = vec![
            detected_provider("codex", true, true),
            detected_provider("claude-code", true, true),
            detected_provider("devin", true, false),
            detected_provider("custom", true, true),
        ];
        let settings = AuditSettings {
            enabled_providers: Some(vec!["claude-code".to_owned(), "codex".to_owned()]),
            ..Default::default()
        };
        assert_eq!(
            active_providers(&config, &settings, &detected),
            ["claude-code", "codex"]
        );
        let effective = effective_settings(&config, &settings);
        assert_eq!(
            choose_provider(&effective, &detected).unwrap().id,
            "claude-code"
        );

        let settings = AuditSettings {
            enabled_providers: Some(vec!["devin".to_owned(), "codex".to_owned()]),
            ..Default::default()
        };
        let effective = effective_settings(&config, &settings);
        assert_eq!(choose_provider(&effective, &detected).unwrap().id, "codex");

        let only_binary = vec![detected_provider("devin", true, false)];
        assert_eq!(
            choose_provider(&effective, &only_binary).unwrap().id,
            "devin"
        );
        let settings = AuditSettings {
            enabled_providers: Some(vec!["opencode".to_owned()]),
            ..Default::default()
        };
        let effective = effective_settings(&config, &settings);
        assert!(matches!(
            choose_provider(&effective, &detected),
            Err(AuditError::NoProvider)
        ));
    }

    #[test]
    fn enabled_provider_helpers_update_reset_and_initialize_atomically() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = unit_config(&temp);
        config.audit.command = vec!["/bin/sh".to_owned()];
        let state = config.state_path.clone();
        let seeded = AuditSettings {
            provider: Some("codex".to_owned()),
            enabled_providers: Some(vec!["codex".to_owned(), "claude-code".to_owned()]),
            ..Default::default()
        };
        save_settings(&state, &config, &seeded).unwrap();
        let settings = add_enabled_provider(&state, &config, "devin").unwrap();
        assert_eq!(
            settings.enabled_providers,
            Some(vec![
                "codex".to_owned(),
                "claude-code".to_owned(),
                "devin".to_owned()
            ])
        );
        let settings = move_enabled_provider(&state, &config, "devin", true).unwrap();
        assert_eq!(
            settings.enabled_providers,
            Some(vec![
                "codex".to_owned(),
                "devin".to_owned(),
                "claude-code".to_owned()
            ])
        );
        let settings = remove_enabled_provider(&state, &config, "codex").unwrap();
        assert_eq!(settings.provider, None);
        assert_eq!(
            settings.enabled_providers,
            Some(vec!["devin".to_owned(), "claude-code".to_owned()])
        );
        let settings = reset_enabled_providers(&state, &config).unwrap();
        assert_eq!(settings.enabled_providers, None);

        let initialized = add_enabled_provider(&state, &config, "custom").unwrap();
        assert!(
            initialized
                .enabled_providers
                .as_deref()
                .unwrap_or_default()
                .iter()
                .any(|id| id == "custom"),
            "{initialized:?}"
        );
    }

    #[test]
    fn removing_the_configured_provider_switches_the_saved_selection_to_auto() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = unit_config(&temp);
        config.audit.provider = "codex".to_owned();
        let state = config.state_path.clone();
        save_settings(
            &state,
            &config,
            &AuditSettings {
                enabled_providers: Some(vec!["codex".to_owned(), "claude-code".to_owned()]),
                ..Default::default()
            },
        )
        .unwrap();
        let settings = remove_enabled_provider(&state, &config, "codex").unwrap();
        assert_eq!(settings.provider.as_deref(), Some("auto"));
        assert_eq!(
            settings.enabled_providers,
            Some(vec!["claude-code".to_owned()])
        );
        let effective = effective_settings(&config, &settings);
        assert_eq!(effective.provider, "auto");

        save_settings(
            &state,
            &config,
            &AuditSettings {
                provider: Some("codex".to_owned()),
                enabled_providers: Some(vec!["codex".to_owned(), "claude-code".to_owned()]),
                ..Default::default()
            },
        )
        .unwrap();
        let settings = remove_enabled_provider(&state, &config, "codex").unwrap();
        assert_eq!(settings.provider.as_deref(), Some("auto"));
    }

    #[test]
    fn provider_settings_merge_and_resolve_in_auto_and_concrete_modes() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = unit_config(&temp);
        config.audit.model = Some("config-global".to_owned());
        config.audit.effort = Some("high".to_owned());
        config.audit.fast = Some(false);
        config.audit.providers.insert(
            "codex".to_owned(),
            crate::config::AuditProviderConfig {
                model: Some("config-codex".to_owned()),
                effort: Some("xhigh".to_owned()),
                fast: Some(true),
                ultracode: None,
                models: Vec::new(),
            },
        );
        let overrides = AuditSettings {
            provider_settings: BTreeMap::from([(
                "codex".to_owned(),
                ProviderSettings {
                    model: Some("saved-codex".to_owned()),
                    effort: None,
                    fast: None,
                    ultracode: None,
                },
            )]),
            ..Default::default()
        };
        let mut effective = effective_settings(&config, &overrides);
        assert_eq!(
            effective.provider_settings["codex"],
            ProviderSettings {
                model: Some("saved-codex".to_owned()),
                effort: Some("xhigh".to_owned()),
                fast: Some(true),
                ultracode: None,
            }
        );

        effective.provider = "auto".to_owned();
        let resolved = resolve_options_for_provider(&effective, "codex");
        assert_eq!(resolved.model.as_deref(), Some("config-global"));
        assert_eq!(resolved.effort.as_deref(), Some("high"));
        assert_eq!(resolved.fast, Some(false));

        effective.provider = "codex".to_owned();
        let resolved = resolve_options_for_provider(&effective, "codex");
        assert_eq!(resolved.model.as_deref(), Some("saved-codex"));
        assert_eq!(resolved.effort.as_deref(), Some("xhigh"));
        assert_eq!(resolved.fast, Some(true));

        let request = AuditRunRequest {
            model: Some("one-shot".to_owned()),
            fast: Some(false),
            ..Default::default()
        };
        let resolved = effective_for_provider_request(&effective, "codex", &request);
        assert_eq!(resolved.model.as_deref(), Some("one-shot"));
        assert_eq!(resolved.fast, Some(false));
        assert_eq!(resolved.effort.as_deref(), Some("xhigh"));
    }

    #[test]
    fn empty_provider_settings_are_pruned_before_saving() {
        let temp = tempfile::tempdir().unwrap();
        let config = unit_config(&temp);
        let settings = update_settings(&config.state_path, &config, |settings| {
            settings
                .provider_settings
                .insert("codex".to_owned(), ProviderSettings::default());
        })
        .unwrap();
        assert!(settings.provider_settings.is_empty());
        let saved = load_settings(&config.state_path).unwrap();
        assert!(saved.provider_settings.is_empty());
    }

    #[test]
    fn catalogs_merge_pinned_local_cache_refreshed_cache_and_saved_models() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = unit_config(&temp);
        config.audit.command = vec!["/bin/sh".to_owned()];
        config.audit.model = Some("global-model".to_owned());
        config.audit.providers.insert(
            "custom".to_owned(),
            crate::config::AuditProviderConfig {
                model: Some("provider-config-model".to_owned()),
                effort: None,
                fast: None,
                ultracode: None,
                models: vec!["pinned-model".to_owned(), "shared-model".to_owned()],
            },
        );
        let dirs = open_dirs(&config.state_path, true).unwrap();
        let cache = ModelsCache {
            refreshed_at: Some("2026-01-01T00:00:00Z".to_owned()),
            providers: BTreeMap::from([(
                "custom".to_owned(),
                ProviderModelCache {
                    models: vec![
                        DiscoveredModel {
                            id: "shared-model".to_owned(),
                            label: "Shared".to_owned(),
                            effort_levels: Vec::new(),
                            supports_fast: None,
                            supports_ultracode: None,
                        },
                        DiscoveredModel {
                            id: "cached-model".to_owned(),
                            label: "Cached".to_owned(),
                            effort_levels: Vec::new(),
                            supports_fast: None,
                            supports_ultracode: None,
                        },
                        DiscoveredModel {
                            id: "--inject".to_owned(),
                            label: "Bad".to_owned(),
                            effort_levels: Vec::new(),
                            supports_fast: None,
                            supports_ultracode: None,
                        },
                        DiscoveredModel {
                            id: "bad\nmodel".to_owned(),
                            label: "Bad".to_owned(),
                            effort_levels: Vec::new(),
                            supports_fast: None,
                            supports_ultracode: None,
                        },
                    ],
                    note: Some("cache note".to_owned()),
                },
            )]),
        };
        write_json_at(
            dirs.audit.as_raw_fd(),
            "models-cache.json",
            &cache,
            &dirs.root.join("models-cache.json"),
        )
        .unwrap();
        let overrides = AuditSettings {
            provider_settings: BTreeMap::from([(
                "custom".to_owned(),
                ProviderSettings {
                    model: Some("saved-model".to_owned()),
                    effort: None,
                    fast: None,
                    ultracode: None,
                },
            )]),
            ..Default::default()
        };
        let detected = vec![detected_provider("custom", true, true)];
        let catalogs = discover_provider_catalogs(&config, &overrides, &detected);
        let catalog = &catalogs["custom"];
        let ids: Vec<_> = catalog
            .models
            .iter()
            .map(|model| model.id.as_str())
            .collect();
        assert_eq!(
            ids,
            [
                "pinned-model",
                "shared-model",
                "cached-model",
                "saved-model",
                "provider-config-model",
                "global-model"
            ]
        );
        assert_eq!(catalog.source, "config");
        assert_eq!(catalog.note.as_deref(), Some("cache note"));
    }

    #[test]
    fn settings_validation_rejects_incompatible_options_and_duplicate_pool_entries() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = unit_config(&temp);
        config.audit.provider = "devin".to_owned();
        let effort = AuditSettings {
            effort: Some("low".to_owned()),
            ..Default::default()
        };
        assert!(save_settings(&config.state_path, &config, &effort).is_err());

        config.audit.provider = "auto".to_owned();
        let incompatible = AuditSettings {
            provider_settings: BTreeMap::from([(
                "devin".to_owned(),
                ProviderSettings {
                    model: None,
                    effort: Some("low".to_owned()),
                    fast: None,
                    ultracode: None,
                },
            )]),
            ..Default::default()
        };
        assert!(save_settings(&config.state_path, &config, &incompatible).is_err());
        let duplicate = AuditSettings {
            enabled_providers: Some(vec!["codex".to_owned(), "codex".to_owned()]),
            ..Default::default()
        };
        assert!(save_settings(&config.state_path, &config, &duplicate).is_err());
        let compatible = AuditSettings {
            provider_settings: BTreeMap::from([(
                "codex".to_owned(),
                ProviderSettings {
                    model: None,
                    effort: Some("ultra".to_owned()),
                    fast: Some(true),
                    ultracode: None,
                },
            )]),
            ..Default::default()
        };
        assert!(save_settings(&config.state_path, &config, &compatible).is_ok());
    }

    fn write_test_executable(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn isolated_audit_env(temp: &tempfile::TempDir) -> AuditEnv {
        let home = temp.path().join("home");
        let bin = temp.path().join("bin");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&bin).unwrap();
        AuditEnv {
            home: Some(home),
            path_dirs: vec![bin],
            codex_home: None,
        }
    }

    #[test]
    fn opencode_cross_field_validation_runs_after_resolution_and_request_overrides() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = unit_config(&temp);
        config.audit.provider = "opencode".to_owned();
        config.audit.model = Some("vendor/model".to_owned());
        config.audit.providers.insert(
            "opencode".to_owned(),
            crate::config::AuditProviderConfig {
                effort: Some("high".to_owned()),
                ..Default::default()
            },
        );
        let settings = AuditSettings::default();
        validate_settings(&config, &settings).unwrap();
        let effective =
            effective_for_request(&config, &settings, &AuditRunRequest::default()).unwrap();
        let resolved = effective_for_provider(&effective, "opencode");
        assert_eq!(resolved.effort.as_deref(), Some("high"));

        let mut config = unit_config(&temp);
        config.audit.provider = "opencode".to_owned();
        let settings = AuditSettings {
            provider_settings: BTreeMap::from([(
                "opencode".to_owned(),
                ProviderSettings {
                    model: Some("vendor/model#low".to_owned()),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let request = AuditRunRequest {
            model: Some("vendor/model".to_owned()),
            effort: Some("high".to_owned()),
            ..Default::default()
        };
        let effective = effective_for_request(&config, &settings, &request).unwrap();
        let resolved = effective_for_provider_request(&effective, "opencode", &request);
        assert_eq!(resolved.model.as_deref(), Some("vendor/model"));
        assert_eq!(resolved.effort.as_deref(), Some("high"));
    }

    #[test]
    fn dormant_custom_settings_do_not_break_unrelated_providers() {
        let temp = tempfile::tempdir().unwrap();
        let config = unit_config(&temp);
        let dormant = AuditSettings {
            provider_settings: BTreeMap::from([(
                "custom".to_owned(),
                ProviderSettings {
                    model: Some("custom-model".to_owned()),
                    ..Default::default()
                },
            )]),
            enabled_providers: Some(vec!["codex".to_owned(), "custom".to_owned()]),
            ..Default::default()
        };
        save_settings(&config.state_path, &config, &dormant).unwrap();
        let selected_custom = AuditSettings {
            provider: Some("custom".to_owned()),
            ..dormant.clone()
        };
        assert!(save_settings(&config.state_path, &config, &selected_custom).is_err());
        assert!(add_enabled_provider(&config.state_path, &config, "custom").is_err());
    }

    #[test]
    fn pinned_catalog_model_inherits_discovered_metadata_in_first_position() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = unit_config(&temp);
        config.audit.providers.insert(
            "claude-code".to_owned(),
            crate::config::AuditProviderConfig {
                models: vec!["model-a".to_owned()],
                ..Default::default()
            },
        );
        let cache = ModelsCache {
            refreshed_at: None,
            providers: BTreeMap::from([(
                "claude-code".to_owned(),
                ProviderModelCache {
                    models: vec![DiscoveredModel {
                        id: "model-a".to_owned(),
                        label: "Discovered label".to_owned(),
                        effort_levels: vec!["high".to_owned()],
                        supports_fast: Some(true),
                        supports_ultracode: Some(true),
                    }],
                    note: None,
                },
            )]),
        };
        let env = isolated_audit_env(&temp);
        let catalogs = discover_provider_catalogs_with_cache_and_env(
            &config,
            &AuditSettings::default(),
            &[detected_provider("claude-code", true, true)],
            &cache,
            &env,
        );
        let model = &catalogs["claude-code"].models[0];
        assert_eq!(model.id, "model-a");
        assert_eq!(model.label, "Discovered label");
        assert_eq!(model.effort_levels, vec!["high"]);
        assert_eq!(model.supports_fast, Some(true));
        assert_eq!(model.supports_ultracode, Some(true));
    }

    #[test]
    fn custom_detection_uses_a_fixed_binary_label() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = unit_config(&temp);
        let secret_named_command = temp.path().join("machine-specific-executable-name");
        config.audit.command = vec![secret_named_command.display().to_string()];
        let env = isolated_audit_env(&temp);
        let detected = detect_providers_with_env(&config, &env);
        let custom = detected
            .iter()
            .find(|provider| provider.id == "custom")
            .unwrap();
        assert_eq!(custom.binary, "custom");
        assert!(!custom.binary.contains("machine-specific-executable-name"));
    }

    #[test]
    fn opencode_model_is_read_from_jsonc_or_json() {
        let temp = tempfile::tempdir().unwrap();
        let env = isolated_audit_env(&temp);
        let config_dir = env.home.as_ref().unwrap().join(".config/opencode");
        fs::create_dir_all(&config_dir).unwrap();
        fs::write(
            config_dir.join("opencode.jsonc"),
            br#"{
                // a comment
                "model": "vendor/jsonc-model",
            }"#,
        )
        .unwrap();
        assert_eq!(
            opencode_config_model_in(&env).as_deref(),
            Some("vendor/jsonc-model")
        );
        fs::remove_file(config_dir.join("opencode.jsonc")).unwrap();
        fs::write(
            config_dir.join("opencode.json"),
            r#"{"model":"vendor/json-model"}"#,
        )
        .unwrap();
        assert_eq!(
            opencode_config_model_in(&env).as_deref(),
            Some("vendor/json-model")
        );
    }

    #[test]
    fn codex_home_is_used_for_detection_and_model_cache() {
        let temp = tempfile::tempdir().unwrap();
        let codex_home = temp.path().join("codex-home");
        fs::create_dir_all(&codex_home).unwrap();
        let mut env = isolated_audit_env(&temp);
        env.codex_home = Some(codex_home.clone());
        assert_eq!(codex_dir_in(&env), Some(codex_home));
    }

    #[test]
    fn bounded_file_read_rejects_a_fifo_without_blocking() {
        let temp = tempfile::tempdir().unwrap();
        let fifo = temp.path().join("cache-fifo");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        assert_eq!(read_bounded_file(&fifo, 128), None);
    }

    #[test]
    fn model_probe_uses_private_standalone_directory_and_preserves_failures() {
        let temp = tempfile::tempdir().unwrap();
        let config = unit_config(&temp);
        let env = isolated_audit_env(&temp);
        let capture = temp.path().join("probe-capture");
        let opencode = env.path_dirs[0].join("opencode");
        write_test_executable(
            &opencode,
            &format!(
                "#!/bin/sh\nprintf '%s|%s|%s\\n' \"$PWD\" \"$*\" \"$OPENCODE_CONFIG_CONTENT\" > {}\nprintf 'vendor/model\\n'\n",
                capture.display()
            ),
        );
        let first =
            refresh_models_cache_report_with_env(&config.state_path, &config, &env).unwrap();
        assert_eq!(
            first.cache.providers["opencode"].models[0].id,
            "vendor/model"
        );
        let captured = fs::read_to_string(&capture).unwrap();
        let (pwd, rest) = captured.split_once('|').unwrap();
        let resolved_pwd = crate::config::resolved(Path::new(pwd));
        let resolved_tmp = crate::config::resolved(&config.state_path.join("audit/tmp"));
        let resolved_vault = crate::config::resolved(&config.vault_path);
        assert!(
            resolved_pwd.starts_with(&resolved_tmp),
            "pwd={resolved_pwd:?} tmp={resolved_tmp:?}"
        );
        assert!(
            !resolved_pwd.starts_with(&resolved_vault),
            "pwd={resolved_pwd:?} vault={resolved_vault:?}"
        );
        assert_eq!(rest.trim_end(), "models --standalone|{}");
        let tmp_entries: Vec<_> = fs::read_dir(config.state_path.join("audit/tmp"))
            .unwrap()
            .collect();
        assert!(tmp_entries.is_empty(), "{tmp_entries:?}");

        write_test_executable(
            &opencode,
            "#!/bin/sh\nprintf 'raw private diagnostic text\\n' >&2\nexit 7\n",
        );
        let second =
            refresh_models_cache_report_with_env(&config.state_path, &config, &env).unwrap();
        let entry = &second.cache.providers["opencode"];
        assert_eq!(entry.models[0].id, "vendor/model");
        assert_eq!(
            entry.note.as_deref(),
            Some("model list command exited with an error")
        );
        assert!(second.failed_providers.contains(&"opencode".to_owned()));
        let cache_text =
            fs::read_to_string(config.state_path.join("audit/models-cache.json")).unwrap();
        assert!(!cache_text.contains("raw private diagnostic text"));
    }

    #[test]
    fn resolve_display_settings_projects_the_concrete_auto_target() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = unit_config(&temp);
        config.audit.provider = "codex".to_owned();
        config.audit.providers.insert(
            "codex".to_owned(),
            crate::config::AuditProviderConfig {
                model: Some("specific".to_owned()),
                fast: Some(true),
                ..Default::default()
            },
        );
        let settings = AuditSettings {
            model: Some("global".to_owned()),
            ..Default::default()
        };
        let detected = vec![detected_provider("codex", true, true)];
        let (public, target) = resolve_display_settings(&config, &settings, &detected);
        assert_eq!(target.as_deref(), Some("codex"));
        assert_eq!(public.model.as_deref(), Some("specific"));
        assert_eq!(public.fast, Some(true));
    }
}
