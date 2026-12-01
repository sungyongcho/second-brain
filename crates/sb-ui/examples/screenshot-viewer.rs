//! Serve a disposable copy of the starter Vault for the README screenshots. This example
//! never reads a user's configuration, Vault or state. The capture script reads the one-time
//! URL from a private pipe and closes stdin when done, releasing the temporary directories.
//!
//! The copy is committed as `second-brain init-vault` commits it ("Initialize starter Vault").
//! `--vault <dir>` puts it at a directory that must not exist yet, such as
//! `/tmp/second-brain-demo/vault`, so the pages show a clean path; the directory is removed on
//! exit. Without it the copy lives in a fresh temporary directory.
//!
//! ```text
//! cargo run -p sb-ui --example screenshot-viewer -- --vault /tmp/second-brain-demo/vault
//! ```

use std::path::PathBuf;
use std::{error::Error, fs, io::Read};

use sb_core::config::{Config, Environment};
use sb_core::proposals::propose;
use sb_core::session::SessionIdentity;
use sb_core::turn::{Change, Core, CoreOptions, WriteRequest};
use sb_core::vault::revision;
use sb_testkit::{TempVault, workspace_root};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let at = vault_arg()?;
    let vault = TempVault::materialize_as(
        &workspace_root().join("examples/starter-vault"),
        at.as_deref(),
        "Initialize starter Vault",
    )
    .map_err(|e| match &at {
        Some(dir) => format!("{}: {e} (the directory must not exist yet)", dir.display()),
        None => e.to_string(),
    })?;
    let state = tempfile::tempdir()?;
    let config = Config::from_paths(vault.path(), Some(state.path()), &Environment::default())?;
    let mut opts = CoreOptions::from_config(&config)?;
    opts.git_env = vault
        .env()
        .vars()
        .iter()
        .map(|(k, v)| (k.into(), v.clone()))
        .collect();
    let git_env = opts.git_env.clone();
    let core = Core::open(opts)?;
    core.index(false)?.expect("index the starter Vault");
    let session = SessionIdentity::persistent("docs-session");
    for (id, path, reason, before, after) in [
        (
            "review-checks",
            "Projects/acme-api/RULES.md",
            "Record the checks required before merging a change.",
            "None yet; the shared rules apply.",
            "- Run the workspace tests before merging.\n- Record any checks that need follow-up.",
        ),
        (
            "note-shape",
            "System/rules/Notes.md",
            "Make note titles easier to find in search.",
            "One topic per note",
            "Use a descriptive title and keep one topic per note",
        ),
        (
            "device-history",
            "System/rules/Devices.md",
            "Explain what belongs in a change history.",
            "Dated configuration changes",
            "Dated configuration changes and their reasons",
        ),
    ] {
        let original = fs::read_to_string(vault.path().join(path))?;
        assert!(original.contains(before), "starter text changed in {path}");
        let request = WriteRequest {
            request_id: id.into(),
            reason: reason.into(),
            observed: None,
            sources: vec![],
            changes: vec![Change::Put {
                path: path.into(),
                revision: Some(revision(original.as_bytes())),
                text: original.replace(before, after),
            }],
        };
        let result = propose(&core, &request, &session)?;
        assert!(result.proposed().is_some(), "{}", result.to_json());
    }
    let listener = sb_ui::bind(sb_ui::BIND_HOST, 0)?;
    let (ui, token) = sb_ui::Ui::with_git_env(config, listener.local_addr()?.port(), git_env)?;
    println!("{}", ui.bootstrap_url(&token));
    sb_ui::serve(listener, ui, async {
        let _ = tokio::task::spawn_blocking(|| std::io::stdin().read(&mut [0])).await;
    })
    .await?;
    Ok(())
}

/// The directory `--vault <dir>` names, if any; any other argument is refused.
fn vault_arg() -> Result<Option<PathBuf>, Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let mut vault = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--vault") => {
                let dir = PathBuf::from(args.next().ok_or("--vault needs a directory")?);
                if !dir.is_absolute() {
                    return Err("--vault needs an absolute directory".into());
                }
                vault = Some(dir);
            }
            _ => return Err(format!("unknown argument {arg:?}; use --vault <dir>").into()),
        }
    }
    Ok(vault)
}
