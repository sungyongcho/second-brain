//! Semantic drift audits.
//!
//! An audit is a bounded, read-only inspection delegated to a coding-agent subprocess. The core
//! owns validated configuration, private descriptor-pinned run state, exact change coverage,
//! provider invocation, terminal-result verification, and the proposal watermark. Audit
//! subprocesses receive `SECOND_BRAIN_AUDIT=1`; the CLI and MCP server mechanically force every
//! write through a manual-review proposal attributed to the audit run.
//!
//! State lives under `<state_path>/audit/`: `settings.json` for safe overrides, `state.json` for
//! the incremental watermark, `runs/<run-id>.json` for bounded history, `tmp/` for per-run
//! provider configuration, and `audit.lock` for a non-blocking exclusive `flock`.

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
use crate::health::HealthReport;
use crate::record::registry;
use crate::session;
use crate::storage::{self, Db, StorageError};
use crate::turn::{Core, CoreError, CoreOptions};
use crate::view::{self, Settings};

pub use crate::config::{
    validate_audit_effort, validate_audit_model, validate_audit_provider, validate_audit_scope,
};

/// Built-in provider ids in `auto` priority order.
pub const BUILTIN_PROVIDERS: [&str; 5] =
    ["codex", "claude-code", "devin", "antigravity", "opencode"];
/// Effort levels accepted by the audit configuration.
pub const EFFORT_LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// Audit scopes.
pub const SCOPES: [&str; 2] = ["incremental", "full"];

const DIR_MODE: u32 = 0o700;
const FILE_MODE: u32 = 0o600;
const OUTPUT_CAP: usize = 1024 * 1024;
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

fn verify_file(file: &File) -> io::Result<()> {
    let stat = fstat(file.as_raw_fd())?;
    if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(invalid_io("audit state entry is not a regular file"));
    }
    if stat.st_uid != unsafe { libc::geteuid() } {
        return Err(invalid_io("audit state file is owned by another user"));
    }
    Ok(())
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

fn openat(
    dirfd: RawFd,
    name: &str,
    flags: i32,
    mode: u32,
    path: &Path,
) -> Result<File, AuditError> {
    let c = c_name(name)?;
    // SAFETY: dirfd is an open directory descriptor and name is valid for the call.
    let fd = unsafe { libc::openat(dirfd, c.as_ptr(), flags | libc::O_CLOEXEC, mode) };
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

fn unlinkat(dirfd: RawFd, name: &str, path: &Path) -> Result<(), AuditError> {
    let c = c_name(name)?;
    // SAFETY: dirfd pins the directory whose entry is removed.
    let rc = unsafe { libc::unlinkat(dirfd, c.as_ptr(), 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io_error(path, io::Error::last_os_error()))
    }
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
        #[cfg(target_os = "linux")]
        let directory = PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()));
        #[cfg(not(target_os = "linux"))]
        let directory = path.to_owned();
        let entries = fs::read_dir(&directory).map_err(|e| io_error(path, e))?;
        let mut out = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| io_error(path, e))?;
            if let Ok(name) = entry.file_name().into_string() {
                out.push(name);
            }
        }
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
    let file = match openat(dirfd, name, libc::O_RDONLY | libc::O_NOFOLLOW, 0, path) {
        Ok(file) => file,
        Err(error) if dirs_not_found(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    verify_file(&file).map_err(|e| io_error(path, e))?;
    let mut bytes = Vec::new();
    (&file)
        .take(OUTPUT_CAP as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| io_error(path, e))?;
    if bytes.len() > OUTPUT_CAP {
        return Err(AuditError::Invalid(format!(
            "{} exceeds the audit state size limit",
            path.display()
        )));
    }
    Ok(Some(bytes))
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organize: Option<bool>,
}

fn validate_settings(config: &Config, settings: &AuditSettings) -> Result<(), AuditError> {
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
    Ok(())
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

/// The effective audit invocation. Provider, model, effort and scope may be overridden by
/// `settings.json`; command, extra arguments, timeout and history always come from `config.toml`.
/// This structure is internal input to process construction and is never serialized for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveAuditSettings {
    pub provider: String,
    pub model: Option<String>,
    pub effort: Option<String>,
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
    pub scope: String,
    pub organize: bool,
    pub timeout_secs: u64,
    pub max_history: usize,
    pub custom_command_configured: bool,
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
    if effective.provider == "devin" && effective.effort.is_some() {
        return Err(AuditError::Invalid(
            "provider devin does not support effort overrides".to_owned(),
        ));
    }
    if effective.provider == "opencode" && effective.effort.is_some() {
        let Some(model) = &effective.model else {
            return Err(AuditError::Invalid(
                "provider opencode effort overrides require a model".to_owned(),
            ));
        };
        if model.contains('#') {
            return Err(AuditError::Invalid(
                "provider opencode model already contains an effort variant".to_owned(),
            ));
        }
    }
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
    Proposed,
    Failed,
}

impl AuditStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            AuditStatus::Running => "running",
            AuditStatus::SkippedUnchanged => "skipped_unchanged",
            AuditStatus::Clean => "clean",
            AuditStatus::Proposed => "proposed",
            AuditStatus::Failed => "failed",
        }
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
    pub status: AuditStatus,
    pub vault_head: Option<String>,
    pub fingerprint: Option<String>,
    pub changed_vault_files: usize,
    pub changed_repos: usize,
    pub health_errors: usize,
    pub health_advisories: usize,
    pub proposals_created: Vec<String>,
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

/// Loads run records newest first, capped by `limit`, while skipping unreadable run files.
pub fn load_run_history(state_path: &Path, limit: usize) -> Result<RunHistory, AuditError> {
    let dirs = match open_dirs(state_path, false) {
        Ok(dirs) => dirs,
        Err(error) if dirs_not_found(&error) => return Ok(RunHistory::default()),
        Err(error) => return Err(error),
    };
    load_history_in(&dirs, limit)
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

fn sweep_tmp(dirs: &PinnedDirs) -> Result<(), AuditError> {
    for name in dirs.tmp_names()? {
        if name == "." || name == ".." {
            continue;
        }
        let path = dirs.root.join("tmp").join(&name);
        match unlinkat(dirs.tmp.as_raw_fd(), &name, &path) {
            Ok(()) => {}
            Err(error) if dirs_not_found(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// A held audit lock. Dropping it releases the flock and its pinned directory descriptors.
#[derive(Debug)]
pub struct AuditLock {
    _file: File,
    _dirs: PinnedDirs,
}

/// Takes `<state_path>/audit/audit.lock` when it is free, creating it privately when needed.
/// A successful acquisition first reconciles interrupted runs and sweeps stale temporary files.
pub fn try_lock(state_path: &Path) -> Result<Option<AuditLock>, AuditError> {
    let dirs = open_dirs(state_path, true)?;
    let Some(file) = named_lock(&dirs, "audit.lock", false)? else {
        return Ok(None);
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

fn search_dirs() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> =
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect();
    if let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        for suffix in [".local/bin", ".opencode/bin", ".cargo/bin"] {
            out.push(home.join(suffix));
        }
    }
    let mut seen = BTreeSet::new();
    out.into_iter().filter(|p| seen.insert(p.clone())).collect()
}

fn resolve_executable(program: &str) -> Option<PathBuf> {
    let path = Path::new(program);
    if path.is_absolute() || program.contains('/') {
        return absolute_executable(path);
    }
    search_dirs()
        .into_iter()
        .map(|dir| dir.join(program))
        .find_map(|p| absolute_executable(&p))
}

fn home_file_exists(parts: &[&str]) -> bool {
    let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    else {
        return false;
    };
    parts.iter().any(|part| home.join(part).is_file())
}

fn display_program(program: &str) -> String {
    Path::new(program)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "custom-command".to_owned())
}

/// Detects built-in providers and the configured custom command without exposing home paths.
pub fn detect_providers(config: &Config) -> Vec<DetectedProvider> {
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
        let binary_found = resolve_executable(binary).is_some();
        let config_found = configs.iter().any(|c| home_file_exists(&[c]));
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
        let available = resolve_executable(program).is_some();
        out.push(DetectedProvider {
            id: "custom".to_owned(),
            label: "Custom (config.toml)".to_owned(),
            binary: display_program(program),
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

fn choose_provider(
    effective: &EffectiveAuditSettings,
    detected: &[DetectedProvider],
) -> Result<DetectedProvider, AuditError> {
    if effective.provider == "auto" {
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

const AUDIT_MCP_TOOLS: [&str; 8] = [
    "mcp__second-brain__search_vault",
    "mcp__second-brain__list_documents",
    "mcp__second-brain__pull_note",
    "mcp__second-brain__context",
    "mcp__second-brain__rules",
    "mcp__second-brain__history",
    "mcp__second-brain__health",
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
    vault_head: String,
    repo_heads: BTreeMap<String, String>,
    health: HealthReport,
    health_digest: String,
    organize_report: crate::organize::OrganizeReport,
    organization: crate::organize::PromptSection,
    fingerprint: String,
}

fn collect_scan(
    config: &Config,
    core: &Core,
    opts: &CoreOptions,
    dry_run: bool,
    organize_enabled: bool,
) -> Result<Scan, AuditError> {
    let vault_head = core.repo().head()?;
    let mut repo_heads = BTreeMap::new();
    if let Some(id) = view::stored_vault_id(core.repo().common_dir())
        && config.state_path.join(Db::Search.file_name()).is_file()
        && let Ok(search) = storage::open_read_only(&config.state_path, Db::Search, &id)
        && let Ok(claims) = registry::claims_of_index(&search)
    {
        for claim in registry::registered(&claims, &config.vault_path) {
            if repo_heads.contains_key(&claim.repository) {
                continue;
            }
            if let Ok(head) = git_commit(Path::new(&claim.repository), "HEAD")
                && !head.is_empty()
            {
                repo_heads.insert(claim.repository, head);
            }
        }
    }

    let view = if dry_run {
        view::open_index_only(&config.vault_path, &config.state_path, opts.proc.clone())?
    } else {
        view::open_live(opts)?
    };
    let _snapshot = view.read_snapshot().map_err(view::QueryError::from)?;
    let settings = Settings::from_config(config);
    let mut followups = view.live_followups(settings.followup_ttl_days, session::now())?;
    if let Some(state) = view.state.as_ref() {
        let audit_ids = crate::proposals::audit_pending_request_ids(state)?;
        followups.retain(|f| !audit_ids.contains(&f.request_id));
    }
    let health = crate::health::report_with_followups(
        &view,
        &settings,
        None,
        session::now(),
        Some(&followups),
        false,
    )?;
    let mut rows = Vec::new();
    for (severity, finding) in health
        .errors
        .iter()
        .map(|f| ("error", f))
        .chain(health.advisories.iter().map(|f| ("advisory", f)))
    {
        rows.push((
            severity.to_owned(),
            finding.code.clone().unwrap_or_else(|| finding.kind.clone()),
            finding.paths.clone(),
            finding.detail.clone(),
        ));
    }
    rows.sort();
    let rows_json = serde_json::to_string(&rows).expect("health rows serialize");
    let health_digest = sha256_hex(rows_json.as_bytes());
    let organize_report = if organize_enabled {
        match view.search() {
            Ok(search) => crate::organize::analyze_vault(
                search,
                crate::organize::OrganizeOptions::from_settings(&settings),
                None,
            )?,
            Err(view::QueryError::IndexNotReady) => crate::organize::OrganizeReport::default(),
            Err(error) => return Err(error.into()),
        }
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
        vault_head,
        repo_heads,
        health,
        health_digest,
        organization: crate::organize::render_prompt_section(&organize_report),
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
    for commit in commits.iter().take(covered_count) {
        out.push_str(&format!(
            "- {} {}\n",
            &commit.id[..12.min(commit.id.len())],
            commit.subject
        ));
        for path in commit.paths.iter().take(40) {
            paths.insert(path.clone());
            out.push_str(&format!("  {path}\n"));
        }
        if commit.paths.len() > 40 {
            out.push_str(&format!(
                "  ... {} more changed paths\n",
                commit.paths.len() - 40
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
    Ok((out, paths, covered_head, total == covered_count))
}

fn parse_repo_log(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let (id, subject) = line.split_once('\0')?;
            Some((id.to_owned(), subject.to_owned()))
        })
        .collect()
}

fn collect_delta(
    config: &Config,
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
    if let Some(id) = view::stored_vault_id(core.repo().common_dir())
        && config.state_path.join(Db::Search.file_name()).is_file()
        && let Ok(search) = storage::open_read_only(&config.state_path, Db::Search, &id)
        && let Ok(claims) = registry::claims_of_index(&search)
    {
        let mut seen = BTreeSet::new();
        for claim in registry::registered(&claims, &config.vault_path) {
            if !seen.insert(claim.repository.clone()) {
                continue;
            }
            let Some(head) = scan.repo_heads.get(&claim.repository) else {
                continue;
            };
            let repository = Path::new(&claim.repository);
            let old = watermark.last_repo_heads.get(&claim.repository);
            let ranged = scope == "incremental"
                && old.is_some_and(|old| git_is_ancestor(repository, old, head));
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
            repo_text.push_str(&format!("### {} ({})\n", claim.repository, claim.owner));
            for (id, subject) in commits.iter().take(covered_count) {
                repo_text.push_str(&format!("- {} {}\n", &id[..12.min(id.len())], subject));
            }
            if total > covered_count {
                repo_text.push_str(&format!(
                    "Coverage note: {} newer commits remain for the next incremental audit.\n",
                    total - covered_count
                ));
            }
        }
    }
    if repo_text.is_empty() {
        repo_text.push_str("No registered repository changes in the selected baseline.\n");
    }
    let mut health_text = String::new();
    let mut count = 0;
    for (severity, finding) in scan
        .health
        .errors
        .iter()
        .map(|f| ("error", f))
        .chain(scan.health.advisories.iter().map(|f| ("advisory", f)))
    {
        if count == 40 {
            health_text.push_str("- ... additional health findings omitted\n");
            break;
        }
        count += 1;
        let code = finding.code.as_deref().unwrap_or(&finding.kind);
        health_text.push_str(&format!(
            "- {severity} {code} [{}]: {}\n",
            finding.paths.join(", "),
            finding.detail
        ));
    }
    if count == 0 {
        health_text.push_str("No current health findings.\n");
    }
    let complete_coverage = scan.organization.complete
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

fn build_prompt(
    scan: &Scan,
    delta: &Delta,
    watermark: &AuditWatermark,
    scope: &str,
    config: &Config,
) -> String {
    let structural = !scan.organize_report.split_plans.is_empty()
        || !scan.organize_report.group_suggestions.is_empty();
    let mut prompt = String::from(
        "You are running a read-only Second Brain semantic drift audit. The environment variable \
         SECOND_BRAIN_AUDIT=1 is set, and the write tool is mechanically gated.\n\n",
    );
    prompt.push_str(&format!(
        "Use only the exact audited paths: Vault `{}` and state `{}`. Use the configured `second-brain` MCP \
         tools, or pass those exact paths with `--vault` and `--state` to every CLI call. Never rely on ambient configuration.\n\n",
        config.vault_path.display(),
        config.state_path.display()
    ));
    prompt.push_str(
        "Your task:\n\
         1. Inspect the Vault documents affected by recent Vault changes, recent repository commits, and \
         the current health findings for factual contradictions across notes, stale status, plans or TODOs, \
         duplicated rules, outdated device or configuration notes, and drift against registered repositories.\n\
         2. Never directly edit Vault files, repository files, or system configuration. Never call write: \
         it is mechanically gated.\n\
         3. Before proposing any Vault fix, call rules for every target path and pull_note for the current revisions.\n",
    );
    if structural {
        prompt.push_str(
            "4. If you find genuine, concrete factual semantic drift or contradictions, submit exactly one clean \
             atomic factual proposal containing only verified fixes. In MCP call propose with manual_review set to true; \
             in the CLI pipe the request to `second-brain propose --manual-review -`. The human owner will review the unified diff.\n\
             5. If the structural organization candidates below justify a split or grouping fix, submit exactly one separate \
             atomic structural proposal with manual_review set to true. When splitting or grouping, preserve every fact \
             (zero information loss), update all listed inbound #anchor callers in the same atomic proposal, use `move` \
             for subfolder clustering and `delete` with `successor` for fragment consolidation (Core rewrites inbound \
             wikilinks automatically), and never split logs, finished slices, Life/ records, or kept_whole notes. When \
             both factual and structural fixes exist, submit up to 2 proposals total, keeping them separate.\n\
             6. End your final reply with exactly one terminal marker line, with no text after it. For a clean result use \
             `SECOND_BRAIN_AUDIT_RESULT: {\"outcome\":\"clean\",\"summary\":\"1-3 sentence summary\"}`. For proposals use \
             `SECOND_BRAIN_AUDIT_RESULT: {\"outcome\":\"proposed\",\"proposals\":[\"<request_id>\"],\"summary\":\"1-3 sentence summary\"}`, \
             listing every submitted proposal id in `proposals`.\n",
        );
    } else {
        prompt.push_str(
            "4. If you find genuine, concrete semantic drift or contradictions, submit exactly one clean atomic \
             proposal containing only verified fixes. In MCP call propose with manual_review set to true; in the \
             CLI pipe the request to `second-brain propose --manual-review -`. The human owner will review the unified diff.\n\
             5. End your final reply with exactly one terminal marker line, with no text after it. For a clean result use \
             `SECOND_BRAIN_AUDIT_RESULT: {\"outcome\":\"clean\",\"summary\":\"1-3 sentence summary\"}`. For a proposal use \
             `SECOND_BRAIN_AUDIT_RESULT: {\"outcome\":\"proposed\",\"proposals\":[\"<request_id>\"],\"summary\":\"1-3 sentence summary\"}`.\n",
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
            "\nCoverage limit: the prompt omits some history or structural evidence. \
             Only the displayed evidence is covered. The next incremental audit remains eligible.\n",
        );
    }
    if structural {
        prompt.push_str(
            "\nRemember: propose at most twice, once for factual drift and once for structural organization; never \
             combine those kinds in one proposal. Do not create a proposal for speculative style improvements; only \
             verified factual drift and evidence-backed structural organization belong in the review.\n",
        );
    } else {
        prompt.push_str(
            "\nRemember: propose at most once. Do not create a proposal for speculative style improvements; only \
             verified factual drift belongs in the review.\n",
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

fn run_child(
    invocation: &ProviderInvocation,
    prompt: &str,
    config: &Config,
    timeout: Duration,
) -> Result<ChildOutput, AuditError> {
    let mut cmd = Command::new(&invocation.argv[0]);
    cmd.process_group(0);
    cmd.args(&invocation.argv[1..])
        .current_dir(&config.vault_path)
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

#[derive(Debug, Deserialize)]
struct TerminalResult {
    outcome: String,
    #[serde(default)]
    proposals: BTreeSet<String>,
    #[serde(default)]
    summary: String,
}

fn parse_terminal_result(text: &str) -> Option<TerminalResult> {
    let line = text
        .trim_end()
        .lines()
        .next_back()?
        .strip_prefix(TERMINAL_MARKER)?;
    serde_json::from_str(line.trim()).ok()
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
        status: AuditStatus::Running,
        vault_head: Some(scan.vault_head.clone()),
        fingerprint: Some(scan.fingerprint.clone()),
        changed_vault_files: 0,
        changed_repos: 0,
        health_errors: scan.health.error_count,
        health_advisories: scan.health.advisory_count,
        proposals_created: Vec::new(),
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

fn finish_from_child(
    run: &mut AuditRun,
    provider: &str,
    output: ChildOutput,
    proposals_created: Vec<String>,
    timeout: Duration,
    effective: &EffectiveAuditSettings,
) {
    run.proposals_created = proposals_created;
    let (stdout_text, stream_failed) = provider_stdout(provider, &output.stdout);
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
        return;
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
        return;
    }
    let attributed: BTreeSet<_> = run.proposals_created.iter().cloned().collect();
    if let Some(result) = &terminal
        && let Some(missing) = result.proposals.difference(&attributed).next()
    {
        run.status = AuditStatus::Failed;
        run.error = Some(format!(
            "provider claimed proposal {missing}, but no such audited proposal exists"
        ));
        run.summary =
            "The provider terminal result did not match the audited proposals.".to_owned();
        return;
    }
    if !attributed.is_empty() {
        let Some(result) =
            terminal.filter(|t| t.outcome == "proposed" && t.proposals == attributed)
        else {
            run.status = AuditStatus::Failed;
            run.error = Some("the final SECOND_BRAIN_AUDIT_RESULT must report proposed and list every attributed proposal id".into());
            run.summary =
                "The provider terminal result did not match the audited proposals.".into();
            return;
        };
        run.status = AuditStatus::Proposed;
        run.summary = if result.summary.trim().is_empty() {
            format!("Submitted {} proposal(s) for review.", attributed.len())
        } else {
            clean_text(&redact_sensitive(&result.summary, effective), SUMMARY_CHARS)
        };
        return;
    }
    if stream_failed {
        run.status = AuditStatus::Failed;
        run.error = Some("provider stream-json reported an error or tool denial".to_owned());
        run.summary = "The provider reported an error or a denied tool.".to_owned();
        return;
    }
    match terminal {
        Some(result) if result.outcome == "clean" && !result.summary.trim().is_empty() => {
            run.status = AuditStatus::Clean;
            run.summary = clean_text(&redact_sensitive(&result.summary, effective), SUMMARY_CHARS);
        }
        _ => {
            run.status = AuditStatus::Failed;
            run.error = Some(
                "provider exited 0 without a terminal SECOND_BRAIN_AUDIT_RESULT marker".to_owned(),
            );
            run.summary = "The provider exited without a verifiable audit result.".to_owned();
        }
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
    if let Some(scope) = &request.scope {
        effective.scope = scope.clone();
    }
    if let Some(organize) = request.organize {
        effective.organize = organize;
    }
    validate_effective(&effective)?;
    Ok(effective)
}

fn run_impl(
    config: &Config,
    request: &AuditRunRequest,
    lock: Option<&AuditLock>,
) -> Result<AuditOutcome, AuditError> {
    let _held_lock = lock;
    validate_request(request)?;
    let settings = load_settings(&config.state_path)?;
    validate_settings(config, &settings)?;
    let effective = effective_for_request(config, &settings, request)?;
    let public = effective.public();
    let opts = CoreOptions::from_config(config)?;
    let core = Core::open(opts.clone())?;
    let scan = collect_scan(config, &core, &opts, request.dry_run, effective.organize)?;
    let watermark = load_watermark(&config.state_path)?;
    let would_skip = effective.scope == "incremental"
        && !request.forced
        && scan.organization.complete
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
            effective: public,
            provider,
            command: Vec::new(),
            prompt: String::new(),
            would_skip,
            dry_run: false,
        });
    }

    let provider = resolve_provider(config, &effective)?;
    let delta = collect_delta(config, &core, &scan, &watermark, &effective.scope)?;
    let prompt = build_prompt(&scan, &delta, &watermark, &effective.scope, config);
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
    let timeout = Duration::from_secs(
        request
            .timeout_secs
            .unwrap_or(effective.timeout_secs)
            .max(1),
    );

    let execution = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let child = run_child(&invocation, &prompt, config, timeout);
        match child {
            Ok(output) => match crate::proposals::proposals_for_audit_run(&core, &run_id) {
                Ok(proposals) => {
                    let ids = proposals.into_iter().map(|p| p.request_id).collect();
                    finish_from_child(&mut run, &provider.id, output, ids, timeout, &effective);
                }
                Err(error) => {
                    run.status = AuditStatus::Failed;
                    run.error = Some(clean_text(&error.to_string(), ERROR_CHARS));
                    run.summary = "The audit proposals could not be attributed.".to_owned();
                }
            },
            Err(error) => {
                run.status = AuditStatus::Failed;
                run.error = Some(clean_text(
                    &redact_sensitive(&error.to_string(), &effective),
                    ERROR_CHARS,
                ));
                run.summary = "The audit provider could not be executed.".to_owned();
            }
        }
    }));
    if execution.is_err() {
        run.status = AuditStatus::Failed;
        run.error = Some("the audit finalizer failed unexpectedly".to_owned());
        run.summary = "The audit failed unexpectedly.".to_owned();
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
    if matches!(run.status, AuditStatus::Clean | AuditStatus::Proposed) {
        save_watermark_in(
            &dirs,
            &AuditWatermark {
                last_run_id: Some(run.id.clone()),
                last_completed_at: run.finished_at.clone(),
                last_vault_head: Some(delta.covered_vault_head.clone()),
                last_repo_heads: delta.covered_repo_heads.clone(),
                last_fingerprint: delta.complete_coverage.then(|| scan.fingerprint.clone()),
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
    use std::os::unix::fs::symlink;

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
            status: AuditStatus::Clean,
            vault_head: None,
            fingerprint: None,
            changed_vault_files: 0,
            changed_repos: 0,
            health_errors: 0,
            health_advisories: 0,
            proposals_created: Vec::new(),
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
}
