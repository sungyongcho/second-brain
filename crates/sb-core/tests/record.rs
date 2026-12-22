//! The record check in the Core: what a commit acknowledges, the digest of uncommitted
//! tracked changes, the cache and its rebuild, recorded or not, and the reason turn.

mod support;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sb_core::git::trailers;
use sb_core::proposals::{approve_proposal, propose};
use sb_core::record::marks::{self, CHECKPOINT_KEY, Kind, Mark, Reader};
use sb_core::record::probe::{self, ProbeError};
use sb_core::record::standing::{self, NAMED};
use sb_core::record::{ACKNOWLEDGED, Acknowledgement, Authors, Caller, Digest, RECORD_SKIP};
use sb_core::session::SessionIdentity;
use sb_core::storage::Db;
use sb_core::turn::{
    ApprovedVia, CoreError, Faults, Outcome, RefusalCode, Skip, SkipOutcome, TurnContext,
};
use support::*;
use tempfile::TempDir;

const HUB: &str = "Projects/acme-api/acme-api.md";

/// A corpus Vault and a directory for the repositories its hubs list.
struct Bench {
    fx: Fixture,
    work: TempDir,
    hub: String,
}

impl Bench {
    fn new() -> Bench {
        let fx = Fixture::corpus(&[]);
        let hub = fx.read(HUB);
        Bench {
            fx,
            work: tempfile::tempdir().unwrap(),
            hub,
        }
    }

    fn dir(&self, name: &str) -> PathBuf {
        fs::canonicalize(self.work.path()).unwrap().join(name)
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let out = self
            .fx
            .vault
            .env()
            .command("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// A repository with one commit.
    fn repo(&self, name: &str) -> PathBuf {
        let dir = self.dir(name);
        fs::create_dir_all(&dir).unwrap();
        self.git(&dir, &["init", "-q", "-b", "main"]);
        fs::write(dir.join("README.md"), "scratch\n").unwrap();
        self.commit(&dir, "Start the repository");
        dir
    }

    /// Commits every change of `dir` and returns the new `HEAD`.
    fn commit(&self, dir: &Path, subject: &str) -> String {
        self.git(dir, &["add", "-A"]);
        self.git(dir, &["commit", "-q", "--no-gpg-sign", "-m", subject]);
        self.head(dir)
    }

    /// A commit that adds one file.
    fn work_on(&self, dir: &Path, file: &str, subject: &str) -> String {
        fs::write(dir.join(file), format!("{subject}\n")).unwrap();
        self.commit(dir, subject)
    }

    fn head(&self, dir: &Path) -> String {
        self.git(dir, &["rev-parse", "HEAD"])
    }

    /// Writes the hub so that it lists `repos`, through a Core write.
    fn claim(&self, id: &str, repos: &[&Path]) -> Outcome {
        self.claim_as(id, "active", repos)
    }

    fn claim_as(&self, id: &str, status: &str, repos: &[&Path]) -> Outcome {
        let list: String = repos
            .iter()
            .map(|r| format!("  - local: '{}'\n", r.display()))
            .collect();
        let text = self.hub.replacen(
            "status: active\n",
            &format!("status: {status}\nrepositories:\n{list}"),
            1,
        );
        // Registering names the repositories it lists, as `project add --repo` does.
        let mut ctx = self.fx.ctx();
        ctx.named = repos.iter().map(|r| r.to_path_buf()).collect();
        let req = request(id, vec![put(HUB, Some(self.fx.rev(HUB)), &text)]);
        self.fx.core().write(&req, &ctx).unwrap()
    }

    /// A write of a new note under the owner, by a writer that works in `dir`.
    fn record_in(&self, id: &str, dir: &Path) -> Outcome {
        self.record_from(id, Some(dir))
    }

    /// The same write from `workdir`, or from no checkout at all.
    fn record_from(&self, id: &str, workdir: Option<&Path>) -> Outcome {
        let path = format!("Projects/acme-api/{id}.md");
        let req = request(id, vec![put(&path, None, &note(id, "A record of work."))]);
        let ctx = TurnContext::from_workdir(
            SessionIdentity::persistent("test-session"),
            workdir.map(Path::to_owned),
            Caller::default(),
        );
        self.fx.core().write(&req, &ctx).unwrap()
    }

    fn skip(&self, id: &str, repo: &Path, checkout: &Path, reason: &str) -> SkipOutcome {
        let skip = Skip {
            request_id: id.to_owned(),
            reason: reason.to_owned(),
            owner: "Projects/acme-api".to_owned(),
            repository: repo.display().to_string(),
            checkout: checkout.to_owned(),
        };
        self.fx.core().record_skip(&skip, &self.fx.ctx()).unwrap()
    }

    /// The `Acknowledged` trailers of the Vault's `HEAD`.
    fn acknowledged(&self) -> Vec<Acknowledgement> {
        self.trailers()
            .iter()
            .filter(|(k, _)| k == ACKNOWLEDGED)
            .map(|(_, v)| Acknowledgement::parse(v).unwrap_or_else(|| panic!("{v}")))
            .collect()
    }

    fn trailers(&self) -> Vec<(String, String)> {
        trailers(&self.fx.git(&["log", "-1", "--format=%B"]))
    }

    fn cached(&self) -> Vec<Mark> {
        marks::cached(&self.fx.db(Db::State)).unwrap()
    }

    fn checkpoint(&self) -> Option<String> {
        marks::checkpoint(&self.fx.db(Db::State)).unwrap()
    }

    fn env(&self) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
        self.fx.options().git_env
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(20)
    }

    /// Where `checkout` stands, read as a gate reads: without a lock.
    fn standing(&self, repo: &Path, checkout: &Path) -> sb_core::record::Standing {
        let env = self.env();
        let reader = Reader::open(
            &env,
            &self.fx.root(),
            &self.fx.state.path().join("state"),
            Bench::soon(),
        )
        .unwrap();
        let known = reader.of(&repo.display().to_string()).unwrap();
        standing::assess(&env, checkout, &known, &Authors::default(), Bench::soon()).unwrap()
    }
}

fn ack(repo: &Path, commit: &str, digest: Digest) -> Acknowledgement {
    Acknowledgement {
        repository: repo.display().to_string(),
        commit: commit.to_owned(),
        digest,
    }
}

// ---------------------------------------------------------------------------------------------
// R1: what a commit acknowledges

#[test]
fn a_write_acknowledges_the_checkout_its_writer_works_in() {
    let b = Bench::new();
    // A path with spaces, and a second repository.
    let app = b.repo("my projects/acme api");
    let lib = b.repo("lib");
    let (app_head, lib_head) = (b.head(&app), b.head(&lib));

    // Registering names the repositories the hub lists: it acknowledges each as it stands.
    let out = b.claim("claim", &[&app, &lib]);
    let receipt = committed(&out);
    let wanted = vec![
        ack(&app, &app_head, Digest::Clean),
        ack(&lib, &lib_head, Digest::Clean),
    ];
    assert_eq!(receipt.acknowledged, wanted);
    assert_eq!(b.acknowledged(), wanted);
    let line = format!("Acknowledged: {app_head} clean {}", app.display());
    assert!(
        b.fx.git(&["log", "-1", "--format=%B"]).contains(&line),
        "the path stands as written, spaces included"
    );
    assert!(!b.trailers().iter().any(|(k, _)| k == RECORD_SKIP));

    // The cache holds one row per trailer, complete through HEAD.
    let rows = b.cached();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].repository, app.display().to_string());
    assert_eq!(rows[0].commit, app_head);
    assert_eq!(rows[0].kind, Kind::Record);
    assert_eq!(rows[0].subject, "Test change claim");
    assert_eq!(rows[0].vault_commit, b.fx.head());
    assert_eq!(
        rows[0].at.to_string(),
        b.fx.git(&["log", "-1", "--format=%ct"]).trim()
    );
    assert_eq!(b.checkpoint(), Some(b.fx.head()));

    // A record written from a checkout names the commit that checkout stands at then, and
    // nothing of the owner's other repository.
    let next = b.work_on(&app, "parser.rs", "Add the parser");
    let later = b.work_on(&lib, "util.rs", "Add a helper");
    let sub = app.join("src");
    fs::create_dir_all(&sub).unwrap();
    let receipt = committed(&b.record_in("parser-work", &sub)).clone();
    assert_eq!(receipt.acknowledged, [ack(&app, &next, Digest::Clean)]);
    assert_eq!(b.cached().len(), 3);
    assert!(b.standing(&app, &app).recorded);
    assert!(!b.standing(&lib, &lib).recorded);

    // A replay returns the same acknowledgement and adds no row.
    let again = b.record_in("parser-work", &sub);
    assert!(committed(&again).replayed);
    assert_eq!(committed(&again).acknowledged, receipt.acknowledged);
    assert_eq!(b.cached().len(), 3);

    // A record written from elsewhere acknowledges nothing, whoever writes it and whatever
    // it says: from no checkout, from a repository no hub lists, and from the Vault.
    b.work_on(&app, "lexer.rs", "Add the lexer");
    let stray = b.repo("stray");
    for (id, from) in [
        ("from-nowhere", None),
        ("from-a-stray-repository", Some(stray.as_path())),
        ("from-the-vault", Some(b.fx.root().as_path())),
    ] {
        let out = b.record_from(id, from);
        assert!(committed(&out).acknowledged.is_empty(), "{id}");
        assert!(b.acknowledged().is_empty(), "{id}");
    }
    assert!(!b.standing(&app, &app).recorded);
    assert_eq!(b.cached().len(), 3);
    // The writer that works in the other repository acknowledges that one.
    let out = b.record_in("helper-work", &lib);
    assert_eq!(
        committed(&out).acknowledged,
        [ack(&lib, &later, Digest::Clean)]
    );
    assert!(!b.standing(&app, &app).recorded);

    // A document under no owner, and one under an owner that does not list the writer's
    // repository, acknowledge nothing even from inside it.
    let from_app = TurnContext::from_workdir(
        SessionIdentity::persistent("test-session"),
        Some(app.clone()),
        Caller::default(),
    );
    let req = request(
        "plain-note",
        vec![put("Notes/plain.md", None, &note("Plain", "No owner."))],
    );
    let out = b.fx.core().write(&req, &from_app).unwrap();
    assert!(committed(&out).acknowledged.is_empty());
    assert!(b.acknowledged().is_empty());
    let system = "System/System.md";
    let text = format!("{}\nMore about the system.\n", b.fx.read(system));
    let req = request(
        "system-hub",
        vec![put(system, Some(b.fx.rev(system)), &text)],
    );
    let out = b.fx.core().write(&req, &from_app).unwrap();
    assert!(committed(&out).acknowledged.is_empty());
    assert_eq!(b.cached().len(), 4);
    assert_eq!(b.checkpoint(), Some(b.fx.head()));
    // A receipt that acknowledges nothing does not print the field.
    assert!(committed(&out).to_json().get("acknowledged").is_none());
}

#[test]
fn the_digest_names_content_not_staging_and_untracked_files_do_not_count() {
    let b = Bench::new();
    let app = b.repo("app");
    fs::write(app.join("lib.rs"), "fn a() {}\n").unwrap();
    fs::write(app.join("old.rs"), "fn old() {}\n").unwrap();
    let head = b.commit(&app, "Add the library");
    let env = b.env();
    let read = || probe::read_state(&env, &app, Bench::soon()).unwrap();

    let clean = read();
    assert_eq!(clean.head.as_deref(), Some(head.as_str()));
    assert_eq!(clean.digest, Digest::Clean);
    assert!(clean.edited.is_empty());

    // An untracked file is no tracked change.
    fs::write(app.join("notes.txt"), "scratch\n").unwrap();
    assert_eq!(read().digest, Digest::Clean);

    // An edit gives a digest; staging it does not move the digest; another edit does.
    fs::write(app.join("lib.rs"), "fn a() { 1 }\n").unwrap();
    let edited = read();
    let Digest::Changed(first) = edited.digest.clone() else {
        panic!("{:?}", edited.digest)
    };
    assert_eq!(first.len(), 64);
    assert_eq!(edited.edited, ["lib.rs"]);
    b.git(&app, &["add", "lib.rs"]);
    assert_eq!(read().digest, edited.digest, "staging is not a change");
    fs::write(app.join("lib.rs"), "fn a() { 2 }\n").unwrap();
    let second = read().digest;
    assert_ne!(second, edited.digest);
    assert!(matches!(second, Digest::Changed(_)));

    // A deletion and a mode change are changes, each with its own digest.
    fs::remove_file(app.join("old.rs")).unwrap();
    let deleted = read();
    assert_eq!(deleted.edited, ["lib.rs", "old.rs"]);
    assert_ne!(deleted.digest, second);

    // Back at the committed content: clean again.
    b.git(&app, &["reset", "-q", "--hard"]);
    assert_eq!(read().digest, Digest::Clean);

    // A mode change alone is a change, with a digest of its own; so is a file that became a
    // symlink.
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(app.join("lib.rs"), fs::Permissions::from_mode(0o755)).unwrap();
    let executable = read();
    assert_eq!(executable.edited, ["lib.rs"]);
    assert!(matches!(executable.digest, Digest::Changed(_)));
    fs::write(app.join("lib.rs"), "fn a() { 1 }\n").unwrap();
    assert_ne!(read().digest, executable.digest);
    assert_ne!(read().digest, edited.digest, "the same text, another mode");
    fs::remove_file(app.join("lib.rs")).unwrap();
    std::os::unix::fs::symlink("old.rs", app.join("lib.rs")).unwrap();
    let linked = read();
    assert_eq!(linked.edited, ["lib.rs"]);
    assert!(matches!(linked.digest, Digest::Changed(_)));
    assert_ne!(linked.digest, executable.digest);
    fs::remove_file(app.join("lib.rs")).unwrap();
    b.git(&app, &["reset", "-q", "--hard"]);
    assert_eq!(read().digest, Digest::Clean);

    // A write acknowledges the edited state with its digest.
    fs::write(app.join("lib.rs"), "fn a() { 3 }\n").unwrap();
    let dirty = read().digest;
    committed(&b.claim("claim", &[&app]));
    assert_eq!(b.acknowledged(), [ack(&app, &head, dirty)]);
}

#[test]
fn a_repository_that_cannot_be_read_never_fails_the_write() {
    let b = Bench::new();
    let app = b.repo("app");
    let missing = b.dir("missing");
    // No Git repository: a plain directory.
    let plain = b.dir("plain");
    fs::create_dir_all(&plain).unwrap();
    // A Git repository without a commit.
    let unborn = b.dir("unborn");
    fs::create_dir_all(&unborn).unwrap();
    b.git(&unborn, &["init", "-q", "-b", "main"]);
    // A `.git` file that names no directory: no work tree either.
    let dangling = b.dir("dangling");
    fs::create_dir_all(&dangling).unwrap();
    fs::write(dangling.join(".git"), "gitdir: /nonexistent/place\n").unwrap();
    // Something that looks like a work tree and is none: Git fails in it.
    let broken = b.dir("broken");
    fs::create_dir_all(broken.join(".git")).unwrap();

    let out = b.claim(
        "claim",
        &[&missing, &plain, &unborn, &dangling, &broken, &app],
    );
    let receipt = committed(&out);
    assert!(receipt.pending.is_empty(), "{:?}", receipt.pending);
    // Only the readable repository is acknowledged; the others are left out.
    assert_eq!(
        receipt.acknowledged,
        [ack(&app, &b.head(&app), Digest::Clean)]
    );
    // The one Git could not read is named, so the writer knows.
    let unread: Vec<_> = receipt
        .advisories
        .iter()
        .filter(|a| a.code == "repository_unread")
        .collect();
    assert_eq!(unread.len(), 1, "{:?}", receipt.advisories);
    assert_eq!(unread[0].path, HUB);
    assert!(
        unread[0].detail.contains(&broken.display().to_string()),
        "{}",
        unread[0].detail
    );

    // A repository without a commit has nothing to acknowledge and nothing unrecorded,
    // whatever is staged in it.
    fs::write(unborn.join("draft.rs"), "fn draft() {}\n").unwrap();
    b.git(&unborn, &["add", "draft.rs"]);
    let state = probe::read_state(&b.env(), &unborn, Bench::soon()).unwrap();
    assert_eq!((state.head, state.digest), (None, Digest::Clean));
    assert!(state.edited.is_empty());
    let stands =
        standing::assess(&b.env(), &unborn, &[], &Authors::default(), Bench::soon()).unwrap();
    assert!(stands.recorded && !stands.edits_unrecorded, "{stands:?}");

    // Past its deadline a call is not made, and a failing call says so.
    let env = b.env();
    let late = probe::read_state(&env, &app, Instant::now()).unwrap_err();
    assert!(matches!(late, ProbeError::TimedOut { .. }), "{late}");
    let failed = probe::read_state(&env, &broken, Bench::soon()).unwrap_err();
    assert!(matches!(failed, ProbeError::Failed { .. }), "{failed}");
}

#[test]
fn only_a_running_project_claims_and_the_vault_is_never_a_repository() {
    let b = Bench::new();
    let app = b.repo("app");
    // The Vault listed as a repository of its own project is left out: a commit that
    // acknowledged it would move its HEAD.
    let vault = b.fx.root();
    committed(&b.claim("claim-vault", &[&vault, &app]));
    assert_eq!(b.acknowledged(), [ack(&app, &b.head(&app), Digest::Clean)]);

    // A completed project stops claiming: the write that ends it acknowledges nothing.
    let out = b.claim_as("end", "completed", &[&app]);
    assert!(committed(&out).acknowledged.is_empty());
    assert!(
        committed(&b.record_in("after-the-end", &app))
            .acknowledged
            .is_empty()
    );
    // Reviving it acknowledges the repository again.
    let out = b.claim_as("revive", "planned", &[&app]);
    assert_eq!(committed(&out).acknowledged.len(), 1);
}

#[test]
fn a_writer_in_a_linked_work_tree_acknowledges_that_work_tree() {
    let b = Bench::new();
    let app = b.repo("app");
    committed(&b.claim("claim", &[&app]));
    let side = b.dir("side tree");
    b.git(
        &app,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature",
            side.to_str().unwrap(),
        ],
    );
    let main_head = b.head(&app);
    let side_head = b.work_on(&side, "feature.rs", "Start the feature");
    assert_ne!(main_head, side_head);

    // From the main checkout: its own HEAD, and nothing of the work tree.
    let out = b.record_in("from-the-main-checkout", &app);
    assert_eq!(
        committed(&out).acknowledged,
        [ack(&app, &main_head, Digest::Clean)]
    );
    assert!(!b.standing(&app, &side).recorded);

    // From inside the work tree: the work tree's HEAD, under the repository the hub lists.
    let sub = side.join("src");
    fs::create_dir_all(&sub).unwrap();
    let out = b.record_in("from-the-work-tree", &sub);
    assert_eq!(
        committed(&out).acknowledged,
        [ack(&app, &side_head, Digest::Clean)]
    );
    assert!(b.standing(&app, &side).recorded);
    assert!(b.standing(&app, &app).recorded);

    // Work in the main checkout is not the work tree writer's to acknowledge.
    b.work_on(&app, "main.rs", "Work on main");
    let out = b.record_in("again-from-the-work-tree", &sub);
    assert_eq!(
        committed(&out).acknowledged,
        [ack(&app, &side_head, Digest::Clean)]
    );
    assert!(!b.standing(&app, &app).recorded);
}

/// One process of a client can serve several conversations, and its server does not say which it
/// writes for. Its record then answers for the checkout it stands in and claims nothing in
/// another; a writer that names its conversation claims that conversation's commits.
#[test]
fn a_writer_that_names_no_session_claims_nothing_elsewhere() {
    let b = Bench::new();
    let app = b.repo("app");
    committed(&b.claim("req-claim", &[&app]));
    let side = b.dir("side");
    let to = side.to_str().unwrap();
    b.git(&app, &["worktree", "add", "-q", "-b", "side", to]);
    let state = b.fx.options().state_path;
    let conversation = |id: Option<&str>| Caller {
        client: id.map(str::to_owned),
        process: Some("the app".into()),
        shared: true,
        thread: None,
    };
    let made = |dir: &Path, file: &str, id: &str| {
        let commit = b.work_on(dir, file, file);
        let by = conversation(Some(id));
        sb_core::record::author::note_commit(&b.env(), &state, dir, &by, Bench::soon()).unwrap();
        commit
    };
    let one = made(&app, "one.rs", "one");
    let two = made(&side, "two.rs", "two");
    let write = |id: &str, dir: Option<&Path>, by: Caller| {
        let path = format!("Projects/acme-api/{id}.md");
        let req = request(id, vec![put(&path, None, &note(id, "A record of work."))]);
        let who = SessionIdentity::persistent("test-session");
        let ctx = TurnContext::from_workdir(who, dir.map(Path::to_owned), by);
        committed(&b.fx.core().write(&req, &ctx).unwrap());
        let named = b.acknowledged();
        named.into_iter().map(|a| a.commit).collect::<Vec<_>>()
    };
    assert_eq!(write("log-one", Some(&app), conversation(None)), [one]);
    assert_eq!(write("log-two", None, conversation(Some("two"))), [two]);
}

#[test]
fn an_approved_proposal_acknowledges_nothing() {
    let b = Bench::new();
    let app = b.repo("app");
    committed(&b.claim("claim", &[&app]));
    let head = b.work_on(&app, "limits.rs", "Add request limits");
    assert!(!b.standing(&app, &app).recorded);

    // A rule change under the owner needs approval.
    let rules = "Projects/acme-api/RULES.md";
    let text = format!(
        "{}\n## Recording\n\nRecord every release.\n",
        b.fx.read(rules)
    );
    let req = request(
        "rules-change",
        vec![put(rules, Some(b.fx.rev(rules)), &text)],
    );
    let refused = b.fx.write(&req);
    assert_eq!(refusal(&refused).code, RefusalCode::ApprovalRequired);
    assert_eq!(b.cached().len(), 1, "a refusal acknowledges nothing");
    let core = b.fx.core();
    let who = SessionIdentity::persistent("test-session");
    assert!(propose(&core, &req, &who).unwrap().proposed().is_some());
    assert!(!b.standing(&app, &app).recorded, "a proposal is no record");

    // The approval is the principal's act at a terminal: it does not stand in the checkout
    // the proposer worked in, so it acknowledges nothing. The proposer records or gives a
    // reason from its checkout.
    let out = approve_proposal(&core, "rules-change", ApprovedVia::Tty).unwrap();
    assert!(committed(&out).acknowledged.is_empty());
    let t = b.trailers();
    assert!(t.iter().any(|(k, v)| k == "Approved" && v == "tty"));
    assert!(b.acknowledged().is_empty());
    assert!(!b.standing(&app, &app).recorded);
    assert!(matches!(
        b.skip(
            "after-approval",
            &app,
            &app,
            "Recorded by the approved rule change"
        ),
        SkipOutcome::Committed(_)
    ));
    assert_eq!(b.acknowledged(), [ack(&app, &head, Digest::Clean)]);
    assert!(b.standing(&app, &app).recorded);
}

// ---------------------------------------------------------------------------------------------
// R4: recorded or not

#[test]
fn a_checkout_is_recorded_up_to_its_acknowledged_commits() {
    let b = Bench::new();
    let app = b.repo("app");
    let first = b.head(&app);

    // Nothing acknowledges the repository: it is unrecorded from its first commit.
    let never = standing::assess(&b.env(), &app, &[], &Authors::default(), Bench::soon()).unwrap();
    assert!(!never.recorded);
    assert_eq!(never.unrecorded_commits, 1);
    assert_eq!(never.first_commits[0].commit, first);
    assert_eq!(never.first_commits[0].subject, "Start the repository");
    assert_eq!(never.mark, None);

    committed(&b.claim("claim", &[&app]));
    let s = b.standing(&app, &app);
    assert!(s.recorded);
    assert_eq!(s.head.as_deref(), Some(first.as_str()));
    assert_eq!(
        s.mark.as_ref().map(|m| m.commit.as_str()),
        Some(first.as_str())
    );
    assert_eq!(s.unrecorded_commits, 0);

    // Commits past the mark are unrecorded work, newest first.
    let second = b.work_on(&app, "a.rs", "Add a");
    let third = b.work_on(&app, "b.rs", "Add b with a subject that has spaces");
    let s = b.standing(&app, &app);
    assert!(!s.recorded);
    assert_eq!(s.unrecorded_commits, 2);
    let listed: Vec<(&str, &str)> = s
        .first_commits
        .iter()
        .map(|c| (c.commit.as_str(), c.subject.as_str()))
        .collect();
    assert_eq!(
        listed,
        [
            (third.as_str(), "Add b with a subject that has spaces"),
            (second.as_str(), "Add a")
        ]
    );

    // A record acknowledges HEAD; an ancestor of an acknowledged commit is recorded too.
    committed(&b.record_in("work", &app));
    assert!(b.standing(&app, &app).recorded);
    b.git(&app, &["checkout", "-q", &second]);
    let back = b.standing(&app, &app);
    assert!(back.recorded, "an ancestor of an acknowledged commit");
    assert_eq!(back.head.as_deref(), Some(second.as_str()));
    assert_eq!(
        back.mark.as_ref().map(|m| m.commit.as_str()),
        Some(third.as_str())
    );

    // A branch that leaves the acknowledged history is unrecorded only past the fork.
    b.git(&app, &["checkout", "-q", "-b", "side"]);
    let side = b.work_on(&app, "side.rs", "Work on the side");
    let s = b.standing(&app, &app);
    assert_eq!((s.recorded, s.unrecorded_commits), (false, 1));
    assert_eq!(s.first_commits[0].commit, side);
    committed(&b.record_in("side-work", &app));
    assert!(b.standing(&app, &app).recorded);
    // Both branches stay recorded: every acknowledgement counts, not only the newest.
    b.git(&app, &["checkout", "-q", "main"]);
    assert!(
        b.standing(&app, &app).recorded,
        "main was acknowledged before"
    );
    b.git(&app, &["checkout", "-q", "side"]);
    assert!(b.standing(&app, &app).recorded);

    // Many commits: the count is exact and the list is bounded.
    b.git(&app, &["checkout", "-q", "main"]);
    for i in 0..NAMED + 3 {
        b.work_on(&app, &format!("f{i}.rs"), &format!("Commit {i}"));
    }
    let s = b.standing(&app, &app);
    assert_eq!(s.unrecorded_commits, NAMED + 3);
    assert_eq!(s.first_commits.len(), NAMED);
    assert_eq!(s.first_commits[0].subject, format!("Commit {}", NAMED + 2));
}

#[test]
fn edits_are_recorded_only_as_the_state_that_was_acknowledged() {
    let b = Bench::new();
    let app = b.repo("app");
    fs::write(app.join("lib.rs"), "fn a() {}\n").unwrap();
    b.commit(&app, "Add the library");
    committed(&b.claim("claim", &[&app]));
    assert!(b.standing(&app, &app).recorded);

    // An edit after a clean acknowledgement is unrecorded work.
    fs::write(app.join("lib.rs"), "fn a() { 1 }\n").unwrap();
    let s = b.standing(&app, &app);
    assert!(!s.recorded && s.edits_unrecorded);
    assert_eq!(s.unrecorded_commits, 0);
    assert_eq!(
        (s.edited_files, s.first_files.as_slice()),
        (1, &["lib.rs".to_owned()][..])
    );

    // A record acknowledges this very state: commit and digest.
    committed(&b.record_in("with-edits", &app));
    let s = b.standing(&app, &app);
    assert!(s.recorded && !s.edits_unrecorded);
    assert_eq!(
        s.edited_files, 1,
        "the files are still edited, and acknowledged"
    );
    // Staging the acknowledged edit changes nothing.
    b.git(&app, &["add", "-A"]);
    assert!(b.standing(&app, &app).recorded);

    // Another edit of the same file is unrecorded again.
    fs::write(app.join("lib.rs"), "fn a() { 2 }\n").unwrap();
    assert!(b.standing(&app, &app).edits_unrecorded);
    // Back to the committed text: a clean tree is never edited.
    b.git(&app, &["reset", "-q", "--hard"]);
    let s = b.standing(&app, &app);
    assert!(s.recorded);
    assert_eq!(s.digest, Digest::Clean);
}

#[test]
fn an_unknown_digest_on_either_side_never_makes_work_unrecorded() {
    let b = Bench::new();
    let app = b.repo("app");
    let head = b.head(&app);
    let known = |digest: Digest| {
        vec![Mark {
            repository: app.display().to_string(),
            commit: head.clone(),
            digest,
            vault_commit: "0".repeat(40),
            kind: Kind::Record,
            subject: "A record".into(),
            at: 0,
        }]
    };
    fs::write(app.join("README.md"), "edited\n").unwrap();
    let trace = b.dir("standing.trace");
    let mut env = b.env();
    env.push(("GIT_TRACE".into(), trace.as_os_str().to_owned()));
    // The acknowledgement did not read its digest: the edits are not held against it.
    let s = standing::assess(
        &env,
        &app,
        &known(Digest::Unknown),
        &Authors::default(),
        Bench::soon(),
    )
    .unwrap();
    assert!(s.recorded, "{s:?}");
    // The acknowledgement was clean: the edits are unrecorded.
    let s = standing::assess(
        &env,
        &app,
        &known(Digest::Clean),
        &Authors::default(),
        Bench::soon(),
    )
    .unwrap();
    assert!(!s.recorded && s.edits_unrecorded);
    let calls = fs::read_to_string(trace).unwrap();
    assert!(calls.contains("git status"), "{calls}");
    assert!(
        !calls.contains("git log") && !calls.contains("git rev-list"),
        "{calls}"
    );
    // The check did not read its digest: nothing is held against the checkout.
    let state = sb_core::record::CheckoutState {
        head: Some(head.clone()),
        digest: Digest::Unknown,
        edited: vec!["README.md".into()],
    };
    assert!(standing::judge(&state, &known(Digest::Clean), 0, Vec::new()).recorded);
}

#[test]
fn an_acknowledged_commit_the_repository_no_longer_holds_is_ignored() {
    let b = Bench::new();
    let app = b.repo("app");
    committed(&b.claim("claim", &[&app]));
    b.work_on(&app, "a.rs", "Add a");
    committed(&b.record_in("work", &app));
    // The acknowledged commit is rewritten away: the new one is unrecorded, and the check
    // still answers.
    b.git(
        &app,
        &[
            "commit",
            "-q",
            "--amend",
            "--no-gpg-sign",
            "-m",
            "Add a, reworded",
        ],
    );
    b.git(&app, &["reflog", "expire", "--expire=now", "--all"]);
    b.git(&app, &["gc", "-q", "--prune=now"]);
    let s = b.standing(&app, &app);
    assert_eq!((s.recorded, s.unrecorded_commits), (false, 1));
    assert_eq!(s.first_commits[0].subject, "Add a, reworded");
}

// ---------------------------------------------------------------------------------------------
// R3: the cache and its rebuild

fn rows(b: &Bench) -> Vec<(String, String, String, String, String, String, i64)> {
    b.cached()
        .into_iter()
        .map(|m| {
            (
                m.repository,
                m.commit,
                m.digest.to_string(),
                m.vault_commit,
                m.kind.as_str().to_owned(),
                m.subject,
                m.at,
            )
        })
        .collect()
}

fn recover(b: &Bench) -> sb_core::turn::RecoveryReport {
    b.fx.core().recover(&Faults::default()).unwrap().unwrap()
}

#[test]
fn recover_rebuilds_the_cache_from_the_trailers() {
    let b = Bench::new();
    let app = b.repo("app");
    committed(&b.claim("claim", &[&app]));
    b.work_on(&app, "a.rs", "Add a");
    committed(&b.record_in("work", &app));
    b.work_on(&app, "b.rs", "Reformat");
    assert!(matches!(
        b.skip("skip-1", &app, &app, "Formatting only, nothing to record"),
        SkipOutcome::Committed(_)
    ));
    let before = rows(&b);
    assert_eq!(before.len(), 3);
    assert_eq!(before[2].4, "reason");

    // The cache is deleted, checkpoint included.
    let state = b.fx.db(Db::State);
    state.execute("DELETE FROM acknowledgements", []).unwrap();
    state
        .execute("DELETE FROM meta WHERE key = ?1", [CHECKPOINT_KEY])
        .unwrap();
    drop(state);
    assert!(b.cached().is_empty());
    // A gate still reads the history, exactly.
    assert!(b.standing(&app, &app).recorded);

    let report = recover(&b);
    assert!(report.acknowledgements_rebuilt);
    assert_eq!(report.acknowledgements_added, 3);
    assert_eq!(rows(&b), before, "the rows come back as they were");
    assert_eq!(b.checkpoint(), Some(b.fx.head()));

    // Rows deleted under a checkpoint that still names HEAD: an explicit recover rebuilds.
    b.fx.db(Db::State)
        .execute("DELETE FROM acknowledgements", [])
        .unwrap();
    let report = recover(&b);
    assert!(report.acknowledgements_rebuilt && report.fast_path);
    assert_eq!(rows(&b), before);
    // A second recovery changes nothing.
    recover(&b);
    assert_eq!(rows(&b), before);
}

#[test]
fn a_crashed_turn_is_acknowledged_once_recovery_settles_it() {
    let b = Bench::new();
    let app = b.repo("app");
    committed(&b.claim("claim", &[&app]));
    let head = b.work_on(&app, "a.rs", "Add a");

    // The commit lands, then the process dies before settlement.
    let req = request(
        "crashed",
        vec![put(
            "Projects/acme-api/crashed.md",
            None,
            &note("Crashed", "Written by a turn that died."),
        )],
    );
    let mut ctx = b.fx.ctx();
    ctx.workdir = Some(app.clone());
    ctx.faults.crash_after = Some(8);
    assert!(matches!(
        b.fx.core().write(&req, &ctx),
        Err(CoreError::InjectedCrash(8))
    ));
    assert_eq!(b.acknowledged(), [ack(&app, &head, Digest::Clean)]);
    assert_eq!(b.cached().len(), 1, "not settled: the cache lags");
    assert_ne!(b.checkpoint(), Some(b.fx.head()));
    // A gate reads the commits past the checkpoint from the history.
    assert!(b.standing(&app, &app).recorded);

    // The next turn's recovery settles the commit and caches its acknowledgement, before
    // the turn's own commit.
    let crashed = b.fx.head();
    committed(&b.fx.write(&request(
        "plain-note",
        vec![put("Notes/plain.md", None, &note("Plain", "No owner."))],
    )));
    assert_eq!(
        b.fx.ledger("crashed").map(|(_, c)| c),
        Some(crashed.clone())
    );
    let rows = b.cached();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].commit, head);
    assert_eq!(rows[1].vault_commit, crashed);
    assert_eq!(rows[1].subject, "Test change crashed");
    assert_eq!(b.checkpoint(), Some(b.fx.head()));
    // An explicit recover reads every trailer again and finds the same rows.
    let report = recover(&b);
    assert!(report.acknowledgements_rebuilt);
    assert_eq!(report.acknowledgements_added, 2);
    assert_eq!(b.cached(), rows);
}

#[test]
fn a_state_another_build_wrote_is_caught_up_and_a_rewritten_history_rebuilds() {
    let b = Bench::new();
    let app = b.repo("app");
    committed(&b.claim("claim", &[&app]));
    b.work_on(&app, "a.rs", "Add a");
    committed(&b.record_in("work", &app));
    let full = rows(&b);
    assert_eq!(full.len(), 2);

    // What an earlier build leaves: no table and no checkpoint, while `settled_commit` and
    // the settled ref name HEAD.
    let state = b.fx.db(Db::State);
    state.execute("DROP TABLE acknowledgements", []).unwrap();
    state
        .execute("DELETE FROM meta WHERE key = ?1", [CHECKPOINT_KEY])
        .unwrap();
    drop(state);
    // A gate opens that state read-only, finds no table and reads the history.
    let env = b.env();
    let state_path = b.fx.state.path().join("state");
    let reader = Reader::open(&env, &b.fx.root(), &state_path, Bench::soon()).unwrap();
    assert!(!reader.cache_current);
    assert_eq!(reader.of(&app.display().to_string()).unwrap().len(), 2);
    drop(reader);
    // The next write of this build creates the table and fills it before it commits.
    let third = b.work_on(&app, "b.rs", "Add b");
    committed(&b.record_in("more-work", &app));
    let now = rows(&b);
    assert_eq!(now.len(), 3);
    assert_eq!(now[..2], full[..]);
    assert_eq!(now[2].1, third);

    // What an earlier build does on a state this build wrote: it settles commits and never
    // touches the cache. The checkpoint then lags by the commits it settled.
    let state = b.fx.db(Db::State);
    state
        .execute(
            "DELETE FROM acknowledgements WHERE vault_commit = ?1",
            [b.fx.head()],
        )
        .unwrap();
    state
        .execute(
            "UPDATE meta SET value = ?2 WHERE key = ?1",
            [CHECKPOINT_KEY, &full[1].3],
        )
        .unwrap();
    drop(state);
    let reader = Reader::open(&env, &b.fx.root(), &state_path, Bench::soon()).unwrap();
    assert!(!reader.cache_current);
    assert_eq!(
        reader.of(&app.display().to_string()).unwrap().len(),
        3,
        "the cache and the commits past its checkpoint"
    );
    drop(reader);
    // A turn's recovery replays only the commits past the checkpoint.
    committed(&b.fx.write(&request(
        "plain-note",
        vec![put("Notes/plain.md", None, &note("Plain", "No owner."))],
    )));
    assert_eq!(rows(&b), now);
    assert_eq!(b.checkpoint(), Some(b.fx.head()));

    // A person rewrites the Vault's history: the last two commits go. The checkpoint is no
    // ancestor of HEAD any more, so nothing of the cache counts.
    b.fx.git(&["reset", "-q", "--hard", "HEAD~2"]);
    let reader = Reader::open(&env, &b.fx.root(), &state_path, Bench::soon()).unwrap();
    assert_eq!(reader.of(&app.display().to_string()).unwrap().len(), 2);
    drop(reader);
    assert!(
        !b.standing(&app, &app).recorded,
        "the record of b was undone"
    );
    let report = recover(&b);
    assert!(report.acknowledgements_rebuilt);
    assert_eq!(rows(&b), full);
}

#[test]
fn a_gate_reads_while_a_writer_holds_the_lock() {
    let b = Bench::new();
    let app = b.repo("app");
    committed(&b.claim("claim", &[&app]));
    let lock =
        sb_core::lock::WriterLock::acquire(b.fx.core().repo().common_dir(), Duration::from_secs(5))
            .unwrap();
    let began = Instant::now();
    assert!(b.standing(&app, &app).recorded);
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "the read did not wait for the writer lock"
    );
    drop(lock);
}

// ---------------------------------------------------------------------------------------------
// R2: the reason turn

#[test]
fn a_reason_acknowledges_with_a_commit_that_changes_no_file() {
    let b = Bench::new();
    let app = b.repo("app");
    committed(&b.claim("claim", &[&app]));
    let head = b.work_on(&app, "fmt.rs", "Reformat the sources");
    let vault_before = b.fx.head();
    let tree_before = b.fx.git(&["rev-parse", "HEAD^{tree}"]);

    let reason = "Formatting only: no behaviour changed";
    let SkipOutcome::Committed(receipt) = b.skip("skip-fmt", &app, &app, reason) else {
        panic!("a reason commits")
    };
    assert!(receipt.changed_paths.is_empty());
    assert!(receipt.pending.is_empty(), "{:?}", receipt.pending);
    assert_eq!(receipt.acknowledged, [ack(&app, &head, Digest::Clean)]);
    // One Core commit on top, with the parent's tree.
    assert_eq!(b.fx.git(&["rev-parse", "HEAD~1"]).trim(), vault_before);
    assert_eq!(b.fx.git(&["rev-parse", "HEAD^{tree}"]), tree_before);
    assert_eq!(b.fx.git(&["status", "--porcelain"]), "");
    assert_eq!(
        b.fx.git(&["log", "-1", "--format=%s|%ae"]).trim(),
        format!("{reason}|core@second-brain.invalid")
    );
    let t = b.trailers();
    let get = |key: &str| t.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
    assert_eq!(get("Request-Id"), Some("skip-fmt"));
    assert_eq!(get("Reason"), Some(reason));
    assert_eq!(get("Session"), Some("test-session"));
    assert_eq!(get(RECORD_SKIP), Some("Projects/acme-api"));
    assert_eq!(b.acknowledged(), [ack(&app, &head, Digest::Clean)]);
    // A write turn like any other: the ledger, the refs, the index and the cache.
    let head_now = b.fx.head();
    assert_eq!(receipt.commit_sha, head_now);
    assert_eq!(
        b.fx.ledger("skip-fmt").map(|(_, c)| c),
        Some(head_now.clone())
    );
    for name in [sb_core::git::PUBLISHED_REF, sb_core::git::SETTLED_REF] {
        assert_eq!(b.fx.git_ref(name), Some(head_now.clone()), "{name}");
    }
    assert_eq!(b.fx.indexed_commit(), head_now);
    let rows = b.cached();
    assert_eq!(rows.last().unwrap().kind, Kind::Reason);
    assert_eq!(rows.last().unwrap().subject, reason);
    assert!(b.standing(&app, &app).recorded);

    // Nothing is unrecorded now: it says so and commits nothing.
    let SkipOutcome::Recorded(stands) =
        b.skip("skip-again", &app, &app, "Nothing new, said once more")
    else {
        panic!("nothing to acknowledge")
    };
    assert!(stands.recorded);
    assert_eq!(b.fx.head(), head_now);
    assert_eq!(b.fx.ledger("skip-again"), None);

    // The same request id again replays the receipt of its commit.
    let again = b.skip("skip-fmt", &app, &app, reason);
    let SkipOutcome::Committed(again) = again else {
        panic!("a replay")
    };
    assert!(again.replayed);
    assert_eq!(again.commit_sha, head_now);
    assert_eq!(b.fx.head(), head_now);
}

#[test]
fn a_reason_is_one_line_and_names_a_repository_the_hub_lists() {
    let b = Bench::new();
    let app = b.repo("app");
    let other = b.repo("other");
    committed(&b.claim("claim", &[&app]));
    b.work_on(&app, "a.rs", "Add a");
    let head = b.fx.head();

    // The reason: 10 to 200 characters on one line.
    for bad in [
        "too short",
        "",
        &"x".repeat(201),
        "two lines\nof reason here",
        "a bell \u{7} rings in this reason",
    ] {
        let skip = Skip {
            request_id: "skip-bad".into(),
            reason: bad.to_owned(),
            owner: "Projects/acme-api".into(),
            repository: app.display().to_string(),
            checkout: app.clone(),
        };
        let err = b.fx.core().record_skip(&skip, &b.fx.ctx()).unwrap_err();
        assert!(
            matches!(err, CoreError::InvalidRequest(_)),
            "{bad:?}: {err}"
        );
    }
    // A repository the owner's hub does not list, and an owner without a hub.
    let SkipOutcome::Refused(r) = b.skip("skip-other", &other, &other, "Not a listed repository")
    else {
        panic!("refused")
    };
    assert_eq!(r.code, RefusalCode::Stale);
    assert!(r.detail.contains("does not list"), "{}", r.detail);
    let skip = Skip {
        request_id: "skip-no-owner".into(),
        reason: "An owner that has no hub at all".into(),
        owner: "Projects/unknown".into(),
        repository: app.display().to_string(),
        checkout: app.clone(),
    };
    assert!(matches!(
        b.fx.core().record_skip(&skip, &b.fx.ctx()).unwrap(),
        SkipOutcome::Refused(_)
    ));
    // A checkout of another repository under a listed name.
    let SkipOutcome::Refused(_) = b.skip("skip-mixed", &app, &other, "The checkout is another one")
    else {
        panic!("refused")
    };
    assert_eq!(b.fx.head(), head, "nothing was committed");
    assert_eq!(b.cached().len(), 1);

    // A linked work tree is acknowledged under its repository, at its own HEAD.
    let side = b.dir("side");
    b.git(
        &app,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            side.to_str().unwrap(),
        ],
    );
    let side_head = b.work_on(&side, "s.rs", "Work in the side tree");
    let SkipOutcome::Committed(receipt) =
        b.skip("skip-side", &app, &side, "A spike that needs no record")
    else {
        panic!("committed")
    };
    assert_eq!(receipt.acknowledged, [ack(&app, &side_head, Digest::Clean)]);
    assert!(b.standing(&app, &side).recorded);
    // The main checkout stands at an ancestor of that commit; its next commit does not.
    assert!(b.standing(&app, &app).recorded);
    b.work_on(&app, "b.rs", "Fix a typo");
    assert!(!b.standing(&app, &app).recorded);
    assert!(b.standing(&app, &side).recorded);

    // An edited tree is acknowledged with its digest.
    let SkipOutcome::Committed(_) = b.skip("skip-main", &app, &app, "The commit is a typo fix")
    else {
        panic!("committed")
    };
    fs::write(app.join("README.md"), "edited\n").unwrap();
    let SkipOutcome::Committed(receipt) =
        b.skip("skip-edit", &app, &app, "An experiment left uncommitted")
    else {
        panic!("committed")
    };
    assert!(matches!(receipt.acknowledged[0].digest, Digest::Changed(_)));
    assert!(b.standing(&app, &app).recorded);
    let commits: BTreeSet<String> = b.cached().into_iter().map(|m| m.vault_commit).collect();
    assert_eq!(commits.len(), 4);
}
