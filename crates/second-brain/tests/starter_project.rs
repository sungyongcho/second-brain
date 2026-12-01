//! The embedded starter Vault through `init-vault`, and `project {list, add, archive, delete}`.

mod support;

use std::fs;
use std::path::Path;

use serde_json::json;
use support::{Sandbox, ok, refused, revision_of, stdout, text};

/// Starter invariants: English layout, every note under 8,000 characters, no `verified` date,
/// clean index and health, and a legal `planned -> in_progress` transition.
#[test]
fn init_vault_extracts_a_clean_starter_vault() {
    let sb = Sandbox::new();
    let init = sb.init();
    assert_eq!(init["status"], "initialized");
    assert_eq!(init["files"], 24);
    assert_eq!(init["config"], "written");
    let vault = sb.vault();

    // The starter layout, file by file.
    for rel in [
        "PRINCIPAL.md",
        "System/System.md",
        "System/RULES.md",
        "System/TODO.md",
        "System/rules/shared.md",
        "System/rules/plans.md",
        "System/rules/Projects.md",
        "System/rules/Notes.md",
        "System/rules/Devices.md",
        "System/rules/Deployments.md",
        "System/rules/Accounts.md",
        "System/rules/Life.md",
        "System/rules/System.md",
        "Devices/workstation/workstation.md",
        "Devices/workstation/workstation-change-history.md",
        "Accounts/developer/github/example-dev/account.md",
        "Projects/acme-api/acme-api.md",
        "Projects/acme-api/RULES.md",
        "Projects/acme-api/TODO.md",
        "Projects/acme-api/plans/search-index/search-index.md",
        "Projects/acme-api/plans/search-index/slices/tokenizer.md",
        "Projects/acme-api/logs/2026-03-12-slow-search-queries.md",
        "Projects/acme-api/request-limits.md",
    ] {
        assert!(vault.join(rel).is_file(), "{rel}");
    }
    let principal = sb.read("PRINCIPAL.md");
    let shared = sb.read("System/rules/shared.md");
    for doc in [&principal, &shared] {
        assert!(doc.contains("English"));
        assert!(doc.contains("8,000") && doc.contains("16,000"));
    }
    assert!(
        sb.read("System/rules/Devices.md")
            .contains("<device>-change-history.md")
    );
    assert!(
        !sb.read("Projects/acme-api/acme-api.md")
            .contains("repositories:")
    );
    assert!(
        sb.read("Accounts/developer/ci-service/example-dev/account.md")
            .contains("login_method: Sign in with GitHub")
    );
    for rel in sb_testkit::list_files(&vault) {
        if !rel.ends_with(".md") {
            continue;
        }
        let body = sb.read(&rel);
        assert!(body.chars().count() < 8_000, "{rel}");
        assert!(!body.contains("verified:"), "{rel}");
        assert!(body.is_ascii(), "{rel} is plain English ASCII");
    }

    // Git: one root commit on main, by the synthetic starter identity, plus the Vault id.
    assert_eq!(sb.git(&vault, &["rev-list", "--count", "HEAD"]).trim(), "1");
    assert_eq!(
        sb.git(&vault, &["symbolic-ref", "HEAD"]).trim(),
        "refs/heads/main"
    );
    assert_eq!(
        sb.git(&vault, &["log", "-1", "--format=%an <%ae>"]).trim(),
        "Starter Owner <owner@example.invalid>"
    );
    let id = fs::read_to_string(vault.join(".git/second-brain-vault-id")).unwrap();
    assert_eq!(id.trim(), init["vault_id"]);
    let config = fs::read_to_string(sb.config()).unwrap();
    assert!(config.contains("vault_path = "));

    let index = ok(&sb.run(&["index"]));
    assert_eq!(index["clean"], true, "{index}");
    let health = ok(&sb.run(&["health"]));
    assert_eq!(health["errors"], json!([]), "{health}");
    assert_eq!(health["advisories"], json!([]), "{health}");
    let checked = ok(&sb.run(&["check-config"]));
    assert_eq!(checked["status"], "ok");

    // planned -> in_progress passes the Plan Gate.
    let slice = "Projects/acme-api/plans/search-index/slices/tokenizer.md";
    let before = sb.read(slice);
    let started = before.replace("state: planned", "state: in_progress")
        + "\n## State Changes\n\nStarted because the plan is first in the TODO order.\n";
    let request = json!({
        "request_id": "start-tokenizer",
        "reason": "Start the tokenizer slice",
        "changes": [{"kind": "put", "path": slice,
                     "revision": revision_of(&vault.join(slice)), "text": started}],
    });
    let receipt = ok(&sb.run(&["write", &request.to_string()]));
    assert_eq!(receipt["status"], "committed", "{receipt}");
    let health = ok(&sb.run(&["health"]));
    assert_eq!(health["error_count"], 0, "{health}");
}

#[test]
fn init_vault_is_idempotent_and_refuses_partial_directories() {
    let sb = Sandbox::new();
    let first = sb.init();
    let second = sb.init();
    assert_eq!(second["status"], "already_initialized");
    assert_eq!(second["commit"], first["commit"]);
    assert_eq!(second["vault_id"], first["vault_id"]);
    assert_eq!(second["config"], "unchanged");

    // A dirty initialized Vault is no longer "cleanly initialized": refused, untouched.
    fs::write(sb.vault().join("Notes.md"), "stray\n").unwrap();
    let out = sb
        .raw()
        .args(["--json", "init-vault", "vault"])
        .output()
        .unwrap();
    assert_eq!(refused(&out)["code"], "directory_not_empty");
    assert_eq!(
        fs::read_to_string(sb.vault().join("Notes.md")).unwrap(),
        "stray\n"
    );

    // A half-extracted directory without Git: refused.
    let partial = sb.root().join("partial");
    fs::create_dir_all(partial.join("System")).unwrap();
    fs::write(partial.join("PRINCIPAL.md"), "# Principal\n").unwrap();
    let out = sb
        .raw()
        .args(["--json", "init-vault", "partial"])
        .output()
        .unwrap();
    assert_eq!(refused(&out)["code"], "directory_not_empty");
    assert!(!partial.join(".git").exists());

    // An existing different config file is never overwritten.
    let other = sb.root().join("other.toml");
    fs::write(&other, "vault_path = \"/srv/elsewhere\"\n").unwrap();
    let out = sb
        .raw()
        .args(["--json", "init-vault", "fresh", "--write-config"])
        .arg(&other)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        fs::read_to_string(&other).unwrap(),
        "vault_path = \"/srv/elsewhere\"\n"
    );
}

#[test]
fn project_add_scaffolds_with_the_exemption_and_unique_repositories() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let repo = sb.scratch_repo("svc");
    let added = ok(&sb.run(&[
        "project",
        "add",
        "billing-svc",
        "--title",
        "Billing Service",
        "--status",
        "planned",
        "--repo",
        repo.to_str().unwrap(),
    ]));
    assert_eq!(added["status"], "committed");
    assert_eq!(
        added["changed_paths"],
        json!([
            "Projects/billing-svc/RULES.md",
            "Projects/billing-svc/TODO.md",
            "Projects/billing-svc/billing-svc.md"
        ])
    );
    assert_eq!(
        sb.read("Projects/billing-svc/RULES.md"),
        sb_core::scaffold::OWNER_RULES_TEMPLATE
    );
    let hub = sb.read("Projects/billing-svc/billing-svc.md");
    assert!(hub.starts_with("---\nstatus: planned\nrepositories:\n  - local: '"));
    assert!(hub.contains("# Billing Service\n"));
    let health = ok(&sb.run(&["health"]));
    assert_eq!(health["error_count"], 0, "{health}");
    assert_eq!(health["advisory_count"], 0, "{health}");

    // The repository has one owner.
    let dup = refused(&sb.run(&["project", "add", "other", "--repo", repo.to_str().unwrap()]));
    assert_eq!(dup["code"], "repository_held");
    assert_eq!(dup["held"][0]["owner"], "Projects/billing-svc");
    let exists = refused(&sb.run(&["project", "add", "billing-svc"]));
    assert_eq!(exists["code"], "project_exists");
    let bad = sb.run(&["project", "add", "Bad_Slug"]);
    assert_eq!(bad.status.code(), Some(1));
    let bad = sb.run(&["project", "add", "rel", "--repo", "relative/path"]);
    assert_eq!(bad.status.code(), Some(1));

    // A later RULES.md edit is gated.
    let rules = "Projects/billing-svc/RULES.md";
    let edit = json!({
        "request_id": "edit-rules",
        "reason": "Add a rule",
        "changes": [{"kind": "put", "path": rules,
                     "revision": revision_of(&sb.vault().join(rules)),
                     "text": format!("{}\nTag releases.\n", sb_core::scaffold::OWNER_RULES_TEMPLATE)}],
    });
    let gated = refused(&sb.run(&["write", &edit.to_string()]));
    assert_eq!(gated["code"], "approval_required");

    // list
    let listed = ok(&sb.run(&["project", "list"]));
    let rows = listed["projects"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1]["slug"], "billing-svc");
    assert_eq!(rows[1]["status"], "planned");
    assert_eq!(rows[1]["repositories"][0], repo.to_str().unwrap());
    let table = text(
        &sb.raw()
            .arg("--config")
            .arg(sb.config())
            .args(["project", "list"])
            .output()
            .unwrap(),
    );
    assert!(table.starts_with("SLUG"));
    assert!(table.contains("billing-svc  planned"));

    // archive
    let archived = ok(&sb.run(&["project", "archive", "billing-svc"]));
    assert_eq!(archived["status"], "committed");
    assert!(
        sb.read("Projects/billing-svc/billing-svc.md")
            .contains("status: completed\n")
    );
    let unknown = refused(&sb.run(&["project", "archive", "nobody"]));
    assert_eq!(unknown["code"], "unknown_owner");
}

#[test]
fn project_delete_cancels_by_default_and_purges_through_a_proposal() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    ok(&sb.run(&["project", "add", "scratch"]));

    // A note outside the project links into it.
    let note = json!({
        "request_id": "link-in",
        "reason": "Link the scratch project",
        "changes": [{"kind": "put", "path": "Notes/scratch-pointer.md", "revision": null,
                     "text": "# Scratch Pointer\n\nSee [[Projects/scratch/scratch|the scratch hub]].\n"}],
    });
    ok(&sb.run(&["write", &note.to_string()]));

    let cancelled = ok(&sb.run(&["project", "delete", "scratch"]));
    assert_eq!(cancelled["project_status"], "cancelled");
    assert_eq!(
        cancelled["inbound_links"][0]["source"],
        "Notes/scratch-pointer.md"
    );
    assert!(
        sb.read("Projects/scratch/scratch.md")
            .contains("status: cancelled\n")
    );

    let blocked = refused(&sb.run(&["project", "delete", "scratch", "--purge"]));
    assert_eq!(blocked["code"], "inbound_links");

    // Remove the inbound link, then purge: a deletion proposal, nothing deleted yet.
    let path = sb.vault().join("Notes/scratch-pointer.md");
    let unlink = json!({
        "request_id": "unlink",
        "reason": "Drop the link",
        "changes": [{"kind": "put", "path": "Notes/scratch-pointer.md",
                     "revision": revision_of(&path),
                     "text": "# Scratch Pointer\n\nThe scratch project was retired; see [[System/System]].\n"}],
    });
    ok(&sb.run(&["write", &unlink.to_string()]));
    let proposed = ok(&sb.run(&["project", "delete", "scratch", "--purge"]));
    assert_eq!(proposed["status"], "proposed", "{proposed}");
    assert!(sb.vault().join("Projects/scratch/scratch.md").is_file());
    let shown = ok(&sb.run(&["proposals", "list"]));
    let kinds = shown["proposals"][0]["approvals"].to_string();
    assert!(kinds.contains("deletion"), "{kinds}");

    // A note added to the project after the purge was proposed: the approval re-enumerates the
    // folder under the writer lock and refuses `stale` instead of leaving it behind.
    let id = proposed["request_id"].as_str().unwrap().to_owned();
    let short = proposed["short_id"].as_str().unwrap().to_owned();
    let added = json!({
        "request_id": "late-note",
        "reason": "Add a late note to the scratch project",
        "changes": [{"kind": "put", "path": "Projects/scratch/late-note.md", "revision": null,
                     "text": "# Late Note\n\nWritten after the purge of [[Projects/scratch/scratch]] was proposed.\n"}],
    });
    ok(&sb.run(&["write", &added.to_string()]));
    let mut cmd = sb.raw();
    cmd.arg("--config").arg(sb.config()).args(["approve", &id]);
    let mut tty = support::spawn_pty(cmd);
    tty.read_until("to approve it: ", std::time::Duration::from_secs(60));
    tty.send(&format!("{short}\n"));
    let answer = tty.read_until("\"stale\"", std::time::Duration::from_secs(60));
    let _ = tty.child.wait();
    assert!(answer.contains("Projects/scratch/late-note.md"), "{answer}");
    assert!(sb.vault().join("Projects/scratch/scratch.md").is_file());
    assert!(sb.vault().join("Projects/scratch/late-note.md").is_file());

    // A project with a finished slice cannot be purged.
    let slice = "Projects/acme-api/plans/search-index/slices/tokenizer.md";
    let cancelled_slice = sb.read(slice).replace("state: planned", "state: cancelled")
        + "\n## State Changes\n\nCancelled because the sample needs a finished slice.\n";
    let request = json!({
        "request_id": "cancel-slice",
        "reason": "Cancel the sample slice",
        "changes": [{"kind": "put", "path": slice,
                     "revision": revision_of(&sb.vault().join(slice)), "text": cancelled_slice}],
    });
    let out = sb.run(&["write", &request.to_string()]);
    let receipt = stdout(&out);
    assert_eq!(receipt["status"], "committed", "{receipt}");
    let finished = refused(&sb.run(&["project", "delete", "acme-api", "--purge"]));
    assert_eq!(finished["code"], "finished_slices");
}

#[test]
fn a_frontmatter_hit_round_trips_into_pull() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let found = ok(&sb.run(&["search", "active"]));
    let hit = found["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["best_section"]["breadcrumb"] == "frontmatter")
        .unwrap_or_else(|| panic!("no frontmatter hit: {found}"))
        .clone();
    let path = hit["path"].as_str().unwrap();
    let revision = hit["revision"].as_str().unwrap();
    let pulled = ok(&sb.run(&[
        "pull",
        path,
        "--revision",
        revision,
        "--section",
        "frontmatter",
    ]));
    assert_eq!(pulled["mode"], "section", "{pulled}");
    assert_eq!(pulled["breadcrumb"], "frontmatter");
    assert_eq!(pulled["start_line"], hit["best_section"]["start_line"]);
    assert_eq!(pulled["end_line"], hit["best_section"]["end_line"]);
    let text = pulled["text"].as_str().unwrap();
    assert!(
        text.starts_with("---\n") && text.trim_end().ends_with("---"),
        "{text}"
    );
    assert!(text.contains("active"), "{text}");
}

#[test]
fn init_vault_ignores_git_dir_environment_variable() {
    let sb = Sandbox::new();
    let foreign = sb.scratch_repo("foreign");
    let out = sb
        .raw()
        .env("GIT_DIR", foreign.join(".git"))
        .args(["--json", "--state"])
        .arg(sb.state())
        .arg("init-vault")
        .arg("vault")
        .arg("--write-config")
        .arg("cfg/config.toml")
        .output()
        .unwrap();
    ok(&out);
    assert!(
        !foreign.join(".git/second-brain-vault-id").exists(),
        "init-vault must never write vault id into a foreign GIT_DIR"
    );
    assert!(
        sb.vault().join(".git/second-brain-vault-id").is_file(),
        "init-vault must write vault id into the new Vault's .git"
    );
}

#[test]
fn project_delete_purge_handles_ds_store_and_refuses_symlinks_directly() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    ok(&sb.run(&["project", "add", "gamma", "--title", "Gamma"]));
    let project_dir = sb.vault().join("Projects/gamma");

    // A symlink under the project produces a direct unreadable refusal, never a misleading stale.
    std::os::unix::fs::symlink("/etc/hosts", project_dir.join("link.md")).unwrap();
    let bad_link = refused(&sb.run(&["project", "delete", "gamma", "--purge"]));
    assert_eq!(bad_link["code"], "unreadable", "{bad_link}");
    assert!(
        bad_link["paths"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == "Projects/gamma/link.md"),
        "{bad_link}"
    );
    fs::remove_file(project_dir.join("link.md")).unwrap();

    // An unexpected hidden file produces unclean_hidden_entry directly.
    fs::write(project_dir.join(".secret"), "nope\n").unwrap();
    let hidden = refused(&sb.run(&["project", "delete", "gamma", "--purge"]));
    assert_eq!(hidden["code"], "unclean_hidden_entry", "{hidden}");
    fs::remove_file(project_dir.join(".secret")).unwrap();

    // Administrative dotfiles (.DS_Store tracked or untracked, .gitkeep) do not block purge.
    fs::write(project_dir.join(".DS_Store"), b"finder").unwrap();
    sb.commit_vault("Track a .DS_Store");
    fs::write(project_dir.join(".gitkeep"), b"").unwrap();
    let proposed = ok(&sb.run(&["project", "delete", "gamma", "--purge"]));
    assert_eq!(proposed["status"], "proposed", "{proposed}");
    assert!(
        proposed["paths"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| !p.as_str().unwrap().ends_with(".DS_Store")),
        "{proposed}"
    );
}

#[test]
fn a_symlinked_hub_is_never_read_by_archive_or_delete() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    ok(&sb.run(&["project", "add", "delta", "--title", "Delta"]));
    let hub = sb.vault().join("Projects/delta/delta.md");
    // The hub's text moves outside the Vault, and the hub becomes a link to it.
    let outside = sb.root().join("outside-hub.md");
    fs::copy(&hub, &outside).unwrap();
    fs::remove_file(&hub).unwrap();
    std::os::unix::fs::symlink(&outside, &hub).unwrap();
    let before = fs::read_to_string(&outside).unwrap();
    for args in [
        &["project", "archive", "delta", "--status", "completed"][..],
        &["project", "delete", "delta"][..],
    ] {
        let out = refused(&sb.run(args));
        assert_eq!(out["code"], "unreadable", "{args:?}: {out}");
        assert!(out["detail"].as_str().unwrap().contains("symlink"), "{out}");
    }
    assert_eq!(fs::read_to_string(&outside).unwrap(), before);
    assert!(fs::symlink_metadata(&hub).unwrap().file_type().is_symlink());
}

/// `init-vault --write-config` validates before it writes anything and writes the paths the
/// filesystem resolves, so the printed next step works through a symlinked ancestor or `..`.
#[test]
fn init_vault_validates_first_and_writes_a_working_config() {
    use std::os::unix::fs::symlink;
    let sb = Sandbox::new();
    let root = sb.root();
    let run = |dest: &Path, cfg: &Path, state: &Path| {
        sb.raw()
            .arg("--json")
            .arg("--state")
            .arg(state)
            .arg("init-vault")
            .arg(dest)
            .arg("--write-config")
            .arg(cfg)
            .output()
            .unwrap()
    };
    fs::create_dir_all(root.join("real-parent")).unwrap();
    symlink(root.join("real-parent"), root.join("sym-parent")).unwrap();
    fs::create_dir_all(root.join("a")).unwrap();
    for (n, dest) in [
        root.join("sym-parent/new-sub/vault"),
        root.join("a/../dot-sub/vault"),
    ]
    .iter()
    .enumerate()
    {
        let cfg = root.join(format!("config-{n}.toml"));
        let out = run(dest, &cfg, &root.join(format!("state-{n}")));
        let report = ok(&out);
        let written = fs::read_to_string(&cfg).unwrap();
        let vault = report["vault_path"].as_str().unwrap();
        assert!(
            !vault.contains("sym-parent") && !vault.contains(".."),
            "{report}"
        );
        assert!(
            written.contains(&format!("vault_path = \"{vault}\"")),
            "{written}"
        );
        let next = report["next_step"].as_str().unwrap();
        assert!(next.contains(cfg.to_str().unwrap()), "{next}");
        let indexed = sb
            .raw()
            .arg("--json")
            .arg("--config")
            .arg(&cfg)
            .arg("index")
            .output()
            .unwrap();
        ok(&indexed);
    }
    // A state directory inside the new Vault is refused before the Vault is created.
    let dest = root.join("refused-vault");
    let cfg = root.join("refused.toml");
    let out = run(&dest, &cfg, &dest.join("state"));
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(!dest.exists(), "nothing was written");
    assert!(!cfg.exists());
    // So is an occupied configuration file.
    fs::write(&cfg, "# someone else's\n").unwrap();
    let out = run(&dest, &cfg, &root.join("state-occupied"));
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(!dest.exists(), "nothing was written");
}

/// `project archive` and `project delete` set `status` on every hub Core admits: CRLF lines, no
/// frontmatter, a blank after the closing fence, a value on its own line.
#[test]
fn project_status_changes_work_on_every_admitted_hub_layout() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let hubs = [
        (
            "crlf",
            "---\r\nstatus: active\r\n---\r\n# CRLF\r\n\r\nBody.\r\n",
        ),
        ("nofm", "# NoFM\n\nA hub without frontmatter.\n"),
        (
            "trail",
            "---\nstatus: active\n--- \n# Trail\n\nA blank after the fence.\n",
        ),
        (
            "multi",
            "---\nstatus:\n  active\n---\n# Multi\n\nThe value on its own line.\n",
        ),
        (
            "folded",
            "---\nstatus: >-\n  active\n---\n# Folded\n\nA block scalar status.\n",
        ),
    ];
    for (slug, text) in hubs {
        let req = json!({
            "request_id": format!("seed-{slug}"),
            "reason": format!("Create {slug}"),
            "changes": [{"kind": "put", "path": format!("Projects/{slug}/{slug}.md"),
                         "revision": null, "text": text}],
        });
        ok(&sb.run_stdin(&["write", "-"], &req.to_string()));
        let archived = ok(&sb.run(&["project", "archive", slug]));
        assert_eq!(archived["status"], "committed", "{slug}: {archived}");
        let listed = ok(&sb.run(&["project", "list"]));
        let row = listed["projects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["slug"] == slug)
            .cloned()
            .unwrap_or_else(|| panic!("{slug}: {listed}"));
        assert_eq!(row["status"], "completed", "{slug}: {row}");
        let cancelled = ok(&sb.run(&["project", "delete", slug]));
        assert_eq!(cancelled["project_status"], "cancelled", "{slug}");
    }
    let health = ok(&sb.run(&["health"]));
    assert_eq!(health["error_count"], 0, "{health}");
}

/// `project delete --purge` of a clean project holding an attachment refuses with an accurate
/// code naming it (Core deletes Markdown documents only), never a false `manual_edit`; once the
/// person removes it with Git, the purge is proposed.
#[test]
fn a_purge_names_attachments_instead_of_a_false_manual_edit() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    ok(&sb.run(&["project", "add", "attach", "--title", "Attach"]));
    fs::write(
        sb.vault().join("Projects/attach/diagram.png"),
        b"\x89PNG\r\n",
    )
    .unwrap();
    sb.commit_vault("Add a diagram");
    let refusal = refused(&sb.run(&["project", "delete", "attach", "--purge"]));
    assert_eq!(refusal["code"], "non_document_files", "{refusal}");
    assert_eq!(refusal["paths"], json!(["Projects/attach/diagram.png"]));
    sb.git(&sb.vault(), &["rm", "-q", "Projects/attach/diagram.png"]);
    sb.commit_vault("Remove the diagram");
    let proposed = ok(&sb.run(&["project", "delete", "attach", "--purge"]));
    assert_eq!(proposed["status"], "proposed", "{proposed}");
}

/// A document is named only by its exact path: another spelling of a folder or of a file is
/// not found, also where the file system would find it (the default one of macOS ignores case).
#[test]
fn a_document_is_read_only_by_its_exact_spelling() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    let pulled = ok(&sb.run(&["pull", "Projects/acme-api/acme-api.md"]));
    assert_eq!(pulled["path"], "Projects/acme-api/acme-api.md");
    for other in [
        "Projects/Acme-Api/acme-api.md",
        "Projects/acme-api/Acme-Api.md",
    ] {
        let refusal = refused(&sb.run(&["pull", other]));
        assert_eq!(refusal["code"], "source_not_found", "{other}: {refusal}");
    }
}

/// Vault paths are case-exact: a link that names `Projects/Acme/` is no link into
/// `Projects/acme/` and never blocks purging it. A Vault holds no folder of that other case
/// (a write naming one is refused), so the link is one a person committed.
#[test]
fn a_purge_compares_inbound_links_case_exactly() {
    let sb = Sandbox::new();
    sb.init();
    ok(&sb.run(&["index"]));
    ok(&sb.run(&["project", "add", "acme", "--title", "Acme"]));
    let twin = json!({
        "request_id": "req-upper-acme",
        "reason": "Add a note under a folder of another case",
        "changes": [{"kind": "put", "path": "Projects/Acme/note.md", "revision": null,
                     "text": "# Upper Acme Note\n\nA different folder.\n"}],
    });
    let refusal = refused(&sb.run_stdin(&["write", "-"], &twin.to_string()));
    assert_eq!(refusal["code"], "judged", "{refusal}");
    assert!(
        refusal["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["code"] == "path_case_collision" && p["path"] == "Projects/Acme/note.md"),
        "{refusal}"
    );
    std::fs::create_dir_all(sb.vault().join("Notes")).unwrap();
    std::fs::write(
        sb.vault().join("Notes/ref-upper.md"),
        "# Ref\n\nPoints to [[Projects/Acme/note]] only.\n",
    )
    .unwrap();
    sb.commit_vault("Link to a folder of another case");
    ok(&sb.run(&["index"]));
    let proposed = ok(&sb.run(&["project", "delete", "acme", "--purge"]));
    assert_eq!(proposed["status"], "proposed", "{proposed}");
    // A link into the purged folder itself still refuses.
    let link = json!({
        "request_id": "req-lower-acme",
        "reason": "Link into the project",
        "changes": [{"kind": "put", "path": "Notes/ref-lower.md", "revision": null,
                     "text": "# Ref Lower\n\nPoints to [[Projects/acme/acme]].\n"}],
    });
    ok(&sb.run_stdin(&["write", "-"], &link.to_string()));
    let refusal = refused(&sb.run(&["project", "delete", "acme", "--purge"]));
    assert_eq!(refusal["code"], "inbound_links", "{refusal}");
}
