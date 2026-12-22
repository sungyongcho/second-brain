//! The read commands over a real Git Vault: `health`, `context`, `rules` and `history`.

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::time::{Duration, Instant, SystemTime};

use sb_core::context::{self, Context, Named, Overview, OwnerContext, context_with, hook_owner};
use sb_core::documents::ApprovalKind;
use sb_core::documents::paragraphs::paragraph_key;
use sb_core::health::{Finding, HealthReport, health_with};
use sb_core::history::history_with;
use sb_core::lock::WriterLock;
use sb_core::rules::rules_with;
use sb_core::storage::Db;
use sb_core::turn::{Approval, ApprovedVia, Change, Rewritten};
use sb_core::view::{self, QueryError, Settings, within};
use sha2::{Digest, Sha256};
use support::*;

/// The fixture commit time (`Thu, 01 Jan 2026 00:00:00 +0000`): every fixture commit, Core's
/// included, carries it.
const T0: f64 = 1_767_225_600.0;
const DAY: f64 = 86_400.0;
const TOKENIZER: &str = "Projects/acme-api/plans/search-index/slices/tokenizer.md";
const RANKING: &str = "Projects/acme-api/plans/search-index/slices/ranking.md";

fn indexed(extra: &[(&str, &str)]) -> Fixture {
    let fx = Fixture::corpus(extra);
    let out = fx.core().index(false).unwrap();
    assert!(out.is_ok(), "{out:?}");
    fx
}

fn health_at(fx: &Fixture, owner: Option<&str>, days: f64) -> HealthReport {
    health_with(&fx.options(), &Settings::default(), owner, T0 + days * DAY).unwrap()
}

fn of_kind<'a>(found: &'a [Finding], kind: &str) -> Vec<&'a Finding> {
    found.iter().filter(|f| f.kind == kind).collect()
}

fn paths_of(found: &[Finding], kind: &str) -> Vec<Vec<String>> {
    of_kind(found, kind)
        .into_iter()
        .map(|f| f.paths.clone())
        .collect()
}

fn digest_files(fx: &Fixture, name: &str) -> String {
    let dir = fx.state.path().join("state");
    let mut h = Sha256::new();
    for suffix in ["", "-wal"] {
        if let Ok(bytes) = fs::read(dir.join(format!("{name}{suffix}"))) {
            h.update(&bytes);
        }
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn set_mtime(fx: &Fixture, path: &str, at: SystemTime) {
    let file = fs::OpenOptions::new()
        .write(true)
        .open(fx.path(path))
        .unwrap();
    file.set_modified(at).unwrap();
}

fn epoch(seconds: f64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs_f64(seconds)
}

fn sized(title: &str, word: &str, chars: usize) -> String {
    let head = format!("# {title}\n\nA short lead for {title}.\n\n");
    let mut body = String::new();
    while head.chars().count() + body.chars().count() + 1 < chars {
        body.push_str(word);
        body.push(' ');
    }
    let mut text = head + body.trim_end();
    while text.chars().count() + 1 < chars {
        text.push('x');
    }
    text.push('\n');
    text.chars().take(chars - 1).collect::<String>() + "\n"
}

fn log(day: u32, slug: &str, body: &str) -> (String, String) {
    (
        format!("Projects/acme-api/logs/2026-02-{day:02}-{slug}.md"),
        format!("# Log {slug}\n\nWhat happened on day {day}.\n\n## Outcome\n\n{body}\n"),
    )
}

#[test]
fn the_clean_corpus_has_no_errors() {
    let fx = indexed(&[]);
    let report = health_at(&fx, None, 1.0);
    assert_eq!(report.errors, Vec::<Finding>::new());
    assert_eq!(report.error_count, 0);
    assert!(report.index.index_ready && !report.index.index_stale);
    // The only advisories of the clean corpus are orphans; Accounts/ and Life/ never are.
    assert!(report.advisories.iter().all(|f| f.kind == "orphan_note"));
    let orphans: Vec<String> = paths_of(&report.advisories, "orphan_note").concat();
    assert!(orphans.contains(&"Notes/foo-and-bar.md".to_owned()));
    assert!(
        orphans
            .iter()
            .all(|p| !p.starts_with("Accounts/") && !p.starts_with("Life/"))
    );
    // The exclusion matters: these documents have no body link in or out.
    let search = fx.db(Db::Search);
    for lonely in [
        "Life/reading-list.md",
        "Accounts/developer/github/example-dev/account.md",
    ] {
        let n: i64 = search
            .query_row(
                "SELECT count(*) FROM edges WHERE place IS NULL AND resolved_path IS NOT NULL \
                 AND (source = ?1 OR resolved_path = ?1)",
                [lonely],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0, "{lonely}");
    }
    // Hubs and rules are never orphans either.
    assert!(
        !orphans
            .iter()
            .any(|p| p.ends_with("RULES.md") || p == "System/System.md")
    );
}

/// A live read notices files that are not notes: an outside-layout file or a name that breaks
/// the path rules, added or removed in the work tree, enters or leaves `health` without an
/// explicit index, and a path-rule break keeps its own code and fault.
#[test]
fn live_health_follows_outside_and_path_syntax_files() {
    let fx = indexed(&[]);
    let stray = "Stray/rogue.md";
    assert!(paths_of(&health_at(&fx, None, 0.0).errors, "outside_layout").is_empty());
    fx.edit(stray, "# Rogue\n");
    assert_eq!(
        paths_of(&health_at(&fx, None, 0.0).errors, "outside_layout"),
        [[stray]]
    );
    fs::remove_file(fx.path(stray)).unwrap();
    assert!(paths_of(&health_at(&fx, None, 0.0).errors, "outside_layout").is_empty());
    let (nfd_note, nfd_png) = ("Notes/cafe\u{301}.md", "Notes/diagram\u{301}.png");
    fx.edit(nfd_note, "# Cafe\n");
    fx.edit(nfd_png, "png");
    let h = health_at(&fx, None, 0.0);
    assert!(
        of_kind(&h.errors, "outside_layout").is_empty(),
        "{:?}",
        h.errors
    );
    let found = of_kind(&h.errors, "path_syntax");
    assert_eq!(found.len(), 2, "{:?}", h.errors);
    for f in found {
        assert_eq!(f.code.as_deref(), Some("path_syntax"));
        assert_eq!(
            f.detail,
            format!("{} breaks the Vault path rules: not NFC.", f.paths[0])
        );
    }
}

/// A Vault a person gave two names that differ only by case (possible only where the file
/// system tells them apart): `health` reports each one, and a write to one of them is not
/// refused for a collision that was already there.
#[test]
fn a_collision_already_in_the_vault_is_reported_and_blocks_nothing_else() {
    let fx = indexed(&[]);
    const NOTE: &str = "Notes/search-glossary.md";
    const TWIN: &str = "Notes/Search-Glossary.md";
    fx.edit(TWIN, &note("Glossary Twin", "A second spelling."));
    if fs::read_to_string(fx.path(NOTE))
        .unwrap()
        .contains("Glossary Twin")
    {
        // This file system takes the two spellings for one name: there is no such Vault here.
        fx.git(&["checkout", "--", NOTE]);
        return;
    }
    fx.human_commit("Add a twin by hand");
    let found: Vec<(Vec<String>, String)> = health_at(&fx, None, 0.0)
        .errors
        .iter()
        .filter(|f| f.code.as_deref() == Some("path_case_collision"))
        .map(|f| (f.paths.clone(), f.detail.clone()))
        .collect();
    assert_eq!(found.len(), 2, "{found:?}");
    for (paths, detail) in &found {
        assert!(paths == &[NOTE] || paths == &[TWIN], "{paths:?}");
        assert!(detail.contains("are one name where a file system ignores case"));
    }
    // An edit of one of the two commits: the collision stood before.
    let text = fx
        .read(NOTE)
        .replace("Short definitions", "Brief definitions");
    assert_ne!(text, fx.read(NOTE));
    let out = fx.write(&request(
        "req-existing-collision",
        vec![put(NOTE, Some(fx.rev(NOTE)), &text)],
    ));
    committed(&out);
    assert_eq!(fx.read(NOTE), text);
}

/// A Vault whose Git tree holds two names that differ only by case, in a work tree that lists
/// one of them (what a checkout gives where the file system ignores case): `health` reports the
/// collision on the name that is there, and says that Git alone holds the other.
#[test]
fn a_twin_that_only_git_holds_is_reported() {
    let fx = indexed(&[]);
    const NOTE: &str = "Notes/search-glossary.md";
    const TWIN: &str = "Notes/Search-Glossary.md";
    // Commit the twin without ever writing it to the work tree.
    let blob = fx.git(&["hash-object", "-w", NOTE]);
    fx.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("100644,{},{TWIN}", blob.trim()),
    ]);
    fx.git(&[
        "commit",
        "-q",
        "--no-gpg-sign",
        "-m",
        "Add a twin to the tree",
    ]);
    let tracked = fx.git(&["ls-tree", "-r", "--name-only", "HEAD", "Notes"]);
    assert!(tracked.lines().any(|n| n == NOTE), "{tracked}");
    assert!(tracked.lines().any(|n| n == TWIN), "{tracked}");
    let listed: Vec<String> = fs::read_dir(fx.path("Notes"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        !listed.iter().any(|n| n == "Search-Glossary.md"),
        "{listed:?}"
    );

    let report = health_at(&fx, None, 0.0);
    let collisions: Vec<&Finding> = report
        .errors
        .iter()
        .filter(|f| f.code.as_deref() == Some("path_case_collision"))
        .collect();
    let found: Vec<(Vec<String>, String)> = collisions
        .iter()
        .map(|f| (f.paths.clone(), f.detail.clone()))
        .collect();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].0, [NOTE]);
    // The next step never moves one of the two onto the other: where the file system ignores
    // case, Git would keep one text and drop the other from the tree.
    let next = &collisions[0].next_step;
    assert!(next.contains("`git mv <first> <another name>`"), "{next}");
    assert!(
        next.contains("`git checkout -- <second> <another name>`"),
        "{next}"
    );
    assert!(next.contains("Never `git mv` one onto the other"), "{next}");
    assert_eq!(
        found[0].1,
        format!(
            "path_case_collision: \"{NOTE}\" and \"{TWIN}\" are one name where a file system \
             ignores case; Git holds both and the work tree has one file for the two"
        )
    );
}

/// A file that is not a note can be a link target: removing or restoring one in the work tree
/// re-resolves the notes that link to it, on an incremental index and on a live read.
#[test]
fn link_targets_that_are_not_notes_stay_current() {
    let (target, linker) = ("Notes/view.base", "Notes/linker.md");
    let fx = indexed(&[
        (target, "views: []\n"),
        (linker, "# Linker\n\nSee [[Notes/view.base]].\n"),
    ]);
    let unresolved = |fx: &Fixture| paths_of(&health_at(fx, None, 0.0).errors, "unresolved_link");
    assert!(unresolved(&fx).is_empty());
    let incremental = |fx: &Fixture| {
        fx.core()
            .index(false)
            .unwrap()
            .unwrap()
            .map(|r| r.upserted)
            .unwrap_or_default()
    };
    fs::remove_file(fx.path(target)).unwrap();
    assert_eq!(incremental(&fx), [linker]);
    assert_eq!(unresolved(&fx), [[linker]]);
    fx.edit(target, "views: []\n");
    assert_eq!(incremental(&fx), [linker]);
    assert!(unresolved(&fx).is_empty());
    // The live read alone notices it too.
    fs::remove_file(fx.path(target)).unwrap();
    assert_eq!(unresolved(&fx), [[linker]]);
    fx.edit(target, "views: []\n");
    assert!(unresolved(&fx).is_empty());
}

#[test]
fn stale_running_slices_follow_the_commit_time_never_the_mtime() {
    let fx = indexed(&[]);
    let stale = |days: f64| {
        paths_of(
            &health_at(&fx, None, days).advisories,
            "stale_running_slice",
        )
    };
    assert!(stale(13.0).is_empty());
    assert!(stale(14.0).is_empty());
    assert_eq!(stale(15.0), [vec![TOKENIZER.to_owned()]]);
    // A fresh mtime does not make an old commit fresh, and the planned slice never counts.
    set_mtime(&fx, TOKENIZER, epoch(T0 + 15.0 * DAY));
    let report = health_at(&fx, None, 15.0);
    assert!(
        report.index.refreshed,
        "the new stat signature refreshes the index"
    );
    assert_eq!(
        paths_of(&report.advisories, "stale_running_slice"),
        [vec![TOKENIZER.to_owned()]]
    );
    // An ancient mtime does not make a recent commit stale.
    set_mtime(&fx, TOKENIZER, epoch(T0 - 400.0 * DAY));
    assert!(stale(13.0).is_empty());
    assert!(!stale(30.0).concat().contains(&RANKING.to_owned()));
}

#[test]
fn stale_verified_after_ninety_days() {
    let fx = indexed(&[(
        "Notes/checked.md",
        "---\nverified: 2026-01-01\n---\n# Checked\n\nChecked against [[Notes/embedding-models]].\n",
    )]);
    let stale = |days: f64| paths_of(&health_at(&fx, None, days).advisories, "stale_verified");
    assert!(stale(90.0).is_empty());
    assert_eq!(stale(91.0), [vec!["Notes/checked.md".to_owned()]]);
    let custom = Settings {
        verified_days: 10,
        ..Settings::default()
    };
    let report = health_with(&fx.options(), &custom, None, T0 + 11.0 * DAY).unwrap();
    assert_eq!(of_kind(&report.advisories, "stale_verified").len(), 1);
}

/// A document that names its own renewal or end falls due on that day, whenever it was checked,
/// and one that is over falls due no more.
#[test]
fn a_document_falls_due_on_the_day_it_names() {
    let subscription = |properties: &str| {
        format!(
            "---\nverified: 2026-01-01\n{properties}---\n# Plan\n\nWhat the plan costs and when \
             it renews.\n"
        )
    };
    let at = |name: &str| format!("Accounts/ai/{name}/example/subscription.md");
    let cases = [
        ("renewing", "status: active\nnext_renewal: 2026-01-20\n"),
        (
            "ending",
            "status: active\nexpires_at: 2026-01-20T10:00:00Z\n",
        ),
        ("unsaid", "next_renewal: 2026-01-20\n"),
        ("later", "status: active\nnext_renewal: 2027-01-20\n"),
        ("over", "status: ended\nexpires_at: 2026-01-20\n"),
        ("dateless", "status: active\nnext_renewal:\nexpires_at:\n"),
    ]
    .map(|(name, properties)| (at(name), subscription(properties)));
    let extra: Vec<(&str, &str)> = cases
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    let fx = indexed(&extra);
    let due = |days: f64, kind: &str| {
        let mut found = paths_of(&health_at(&fx, None, days).advisories, kind).concat();
        found.retain(|p| p.starts_with("Accounts/ai/"));
        found
    };
    // 2026-01-20 is day 19: due from the day after.
    assert!(due(19.0, "date_passed").is_empty());
    let passed = [at("ending"), at("renewing"), at("unsaid")];
    assert_eq!(due(20.0, "date_passed"), passed);
    // Only the document without a date of its own waits for the age of its check.
    assert_eq!(due(100.0, "stale_verified"), [at("dateless")]);
    assert_eq!(due(100.0, "date_passed"), passed);
    // Renewed: the next date ends the finding.
    fx.edit(
        &at("renewing"),
        &subscription("status: active\nnext_renewal: 2026-06-20\n"),
    );
    fx.human_commit("Record the renewal");
    assert_eq!(due(20.0, "date_passed"), [at("ending"), at("unsaid")]);
}

/// A clean report claims structure and no more, and counts what nobody ever checked. `Life`,
/// logs, hubs and finished work are no such documents.
#[test]
fn health_says_what_it_did_not_check() {
    let fx = indexed(&[
        (
            "Notes/unchecked.md",
            "# Unchecked\n\nSee [[Notes/embedding-models]].\n",
        ),
        (
            "Notes/checked.md",
            "---\nverified: 2026-01-01\n---\n# Checked\n\nSee [[Notes/embedding-models]].\n",
        ),
    ]);
    let count = |owner| health_at(&fx, owner, 1.0).never_checked;
    let before = count(None);
    let search = fx.db(Db::Search);
    let expected: i64 = search
        .query_row(
            "SELECT count(*) FROM notes WHERE area = 'Notes' AND role = 'note' \
             AND verified_at IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(before["Notes"] as i64, expected);
    assert!(!before.contains_key("Life"), "{before:?}");
    assert_eq!(health_at(&fx, None, 1.0).verdict, "no structural errors");
    let owned = count(Some("Projects/acme-api"));
    assert!(owned.keys().all(|area| area == "Projects"), "{owned:?}");
    fx.edit(
        "Notes/unchecked.md",
        "---\nverified: 2026-01-01\n---\n# Unchecked\n\nSee [[Notes/no-such-note]].\n",
    );
    fx.human_commit("Date the check");
    let report = health_at(&fx, None, 1.0);
    assert_eq!(report.never_checked["Notes"], before["Notes"] - 1);
    assert_eq!(report.verdict, "1 error");
}

/// An interrupted write is one that left Core's commit unsettled; the owner's own commits after a
/// settled write are none.
#[test]
fn a_view_tells_an_interrupted_write_from_the_owners_commit() {
    let fx = indexed(&[]);
    let interrupted = || sb_core::view::open_live(&fx.options()).unwrap().interrupted;
    assert!(!interrupted());
    let settled = fx.git_ref(sb_core::git::SETTLED_REF).unwrap();
    fx.edit(
        "Notes/mine.md",
        "# Mine\n\nSee [[Notes/embedding-models]].\n",
    );
    fx.human_commit("Add a note by hand");
    assert!(!interrupted());
    let written = committed(&fx.write(&request(
        "one",
        vec![put(
            "Notes/theirs.md",
            None,
            "# Theirs\n\nSee [[Notes/mine]].\n",
        )],
    )))
    .commit_sha
    .clone();
    assert!(!interrupted());
    fx.git(&["update-ref", sb_core::git::SETTLED_REF, &settled]);
    assert_eq!(fx.head(), written);
    assert!(interrupted());
}

#[test]
fn the_soft_limit_flags_from_one_character_over() {
    let at = sized("At Limit", "alpha", 8_000);
    let over = sized("Over Limit", "bravo", 8_001);
    let fx = indexed(&[("Notes/at-limit.md", &at), ("Notes/over-limit.md", &over)]);
    let search = fx.db(Db::Search);
    let chars = |p: &str| -> i64 {
        search
            .query_row("SELECT char_count FROM notes WHERE path = ?1", [p], |r| {
                r.get(0)
            })
            .unwrap()
    };
    assert_eq!(chars("Notes/at-limit.md"), 8_000);
    assert_eq!(chars("Notes/over-limit.md"), 8_001);
    let report = health_at(&fx, None, 1.0);
    assert_eq!(
        paths_of(&report.advisories, "doc_soft_limit"),
        [vec!["Notes/over-limit.md".to_owned()]]
    );
    assert!(report.errors.is_empty(), "{:?}", report.errors);
}

#[test]
fn a_broken_anchor_keeps_its_document_link() {
    let fx = indexed(&[(
        "Notes/anchors.md",
        "# Anchors\n\nSee [[Notes/embedding-models#Candidates]] and \
         [[Notes/embedding-models#Nowhere]].\n",
    )]);
    let report = health_at(&fx, None, 1.0);
    let broken = of_kind(&report.advisories, "broken_anchor");
    assert_eq!(broken.len(), 1);
    assert_eq!(broken[0].paths, ["Notes/anchors.md"]);
    assert!(broken[0].detail.contains("Nowhere"));
    assert!(of_kind(&report.errors, "unresolved_link").is_empty());
    let resolved: i64 = fx
        .db(Db::Search)
        .query_row(
            "SELECT count(*) FROM edges WHERE source = 'Notes/anchors.md' \
             AND resolved_path = 'Notes/embedding-models.md'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(resolved, 2);
}

#[test]
fn orphans_exclude_accounts_and_life() {
    let fx = indexed(&[
        ("Notes/lonely.md", "# Lonely\n\nA note nothing links to.\n"),
        (
            "Life/solo.md",
            "# Solo\n\nA personal note nothing links to.\n",
        ),
        (
            "Accounts/misc/example/solo/account.md",
            "# Solo Account\n\nAn account nothing links to.\n",
        ),
    ]);
    let orphans = paths_of(&health_at(&fx, None, 1.0).advisories, "orphan_note").concat();
    assert!(orphans.contains(&"Notes/lonely.md".to_owned()));
    assert!(!orphans.contains(&"Life/solo.md".to_owned()));
    assert!(!orphans.contains(&"Accounts/misc/example/solo/account.md".to_owned()));
}

#[test]
fn shared_paragraphs_join_on_hashes_across_non_log_documents() {
    let shared = "This exact paragraph explains the cache eviction policy in detail.";
    let short = "Thirty-nine characters of shared text.";
    assert!(short.chars().count() < 40);
    let (log_path, log_text) = log(1, "copy", shared);
    let fx = indexed(&[
        (
            "Notes/cache-a.md",
            &format!("# Cache A\n\nFirst cache note.\n\n{shared}\n\n{short}\n"),
        ),
        (
            "Notes/cache-b.md",
            &format!("# Cache B\n\nSecond cache note.\n\n{shared}\n\n{short}\n"),
        ),
        (&log_path, &log_text),
    ]);
    let report = health_at(&fx, None, 1.0);
    let found = of_kind(&report.errors, "shared_paragraph");
    assert_eq!(found.len(), 1, "{:?}", report.errors);
    assert_eq!(found[0].paths, ["Notes/cache-a.md", "Notes/cache-b.md"]);
    assert!(found[0].detail.contains("Notes/cache-a.md:5"));
}

/// The trail of links two notes repeat on purpose.
const TRAIL: &str =
    "[[Notes/search-glossary|Search glossary]] \u{b7} [[Notes/embedding-models|Embedding models]]";

/// A paragraph that only links elsewhere is the text kept in one home: two notes may repeat it.
/// One that says 40 characters of its own beside a link is still a copy.
#[test]
fn a_paragraph_that_only_links_elsewhere_is_not_a_shared_paragraph() {
    let embed = "![[Notes/repeated-headings#Server#Setup]]";
    let pointer =
        "\\* [[Notes/embedding-models#Trade-offs|What a larger model costs on every reindex]]";
    let mixed = "The terms used here are defined in [[Notes/search-glossary|the search \
                 glossary]] and nowhere else.";
    for links in [TRAIL, embed, pointer] {
        assert!(links.chars().count() >= 40, "{links}");
    }
    let body = format!("{TRAIL}\n\n{embed}\n\n{pointer}\n\n{mixed}\n");
    let fx = indexed(&[
        (
            "Notes/trail-a.md",
            &format!("# Trail A\n\nFirst note of the pair.\n\n{body}"),
        ),
        (
            "Notes/trail-b.md",
            &format!("# Trail B\n\nSecond note of the pair.\n\n{body}"),
        ),
    ]);
    let report = health_at(&fx, None, 1.0);
    assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
    let found = &report.errors[0];
    assert_eq!(found.kind, "shared_paragraph");
    assert_eq!(found.paths, ["Notes/trail-a.md", "Notes/trail-b.md"]);
    assert!(
        found
            .detail
            .ends_with("at Notes/trail-a.md:11, Notes/trail-b.md:11."),
        "{}",
        found.detail
    );
}

/// An index Release 1 built holds the hashes it gave paragraphs of links, and carries no
/// projection stamp. A change of binary alone would keep them: this build says such an index
/// lags where it only reads, and rebuilds it on the first read that may write.
#[test]
fn a_live_read_rebuilds_an_index_an_earlier_build_projected() {
    let fx = indexed(&[
        (
            "Notes/trail-a.md",
            &format!("# Trail A\n\nFirst note of the pair.\n\n{TRAIL}\n"),
        ),
        (
            "Notes/trail-b.md",
            &format!("# Trail B\n\nSecond note of the pair.\n\n{TRAIL}\n"),
        ),
    ]);
    let shared = |report: &HealthReport| of_kind(&report.errors, "shared_paragraph").len();
    let index_only =
        || match context_with(&fx.options(), &Settings::default(), None, None, true, T0).unwrap() {
            Context::Overview(o) => o.index,
            Context::Owner(_) => panic!("an overview"),
        };
    assert_eq!(shared(&health_at(&fx, None, 1.0)), 0);
    assert!(!index_only().index_stale);

    // The index as Release 1 left it.
    let hash: String = Sha256::digest(paragraph_key(TRAIL).as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    {
        let search = fx.db(Db::Search);
        search
            .execute(
                "DELETE FROM meta WHERE key IN ('projection_version', 'projection_generation')",
                [],
            )
            .unwrap();
        let rows = search
            .execute(
                "INSERT INTO note_paragraphs(note_id, ord, para_hash, start_line) \
                 SELECT id, 0, ?1, 5 FROM notes \
                 WHERE path IN ('Notes/trail-a.md', 'Notes/trail-b.md')",
                [&hash],
            )
            .unwrap();
        assert_eq!(rows, 2);
    }
    let search_before = digest_files(&fx, "search.sqlite");

    // A read that cannot write serves the rows as they are, and says they lag.
    assert!(index_only().index_stale);
    let common = fx.core().repo().common_dir().to_owned();
    let lock = WriterLock::acquire(&common, Duration::from_secs(1)).unwrap();
    let report = health_at(&fx, None, 1.0);
    assert!(report.index.index_stale && !report.index.refreshed);
    assert_eq!(shared(&report), 1);
    assert_eq!(digest_files(&fx, "search.sqlite"), search_before);
    drop(lock);

    // The first live read rebuilds: the paragraph of links is no finding any more.
    let report = health_at(&fx, None, 1.0);
    assert!(report.index.refreshed && !report.index.index_stale);
    assert_eq!(shared(&report), 0, "{:?}", report.errors);
    assert!(!index_only().index_stale);
    let report = health_at(&fx, None, 1.0);
    assert!(!report.index.refreshed && !report.index.index_stale);
}

#[test]
fn manual_edits_unresolved_links_and_deletions_are_errors() {
    let fx = indexed(&[]);
    fx.edit(
        "Notes/embedding-models.md",
        "# Embedding Models\n\nComparison notes, now pointing at [[Notes/missing-target]].\n",
    );
    fx.edit(
        "Notes/untracked.md",
        "# Untracked\n\nA new note, not committed.\n",
    );
    fs::remove_file(fx.path("Notes/foo-bar-identifier.md")).unwrap();
    let report = health_at(&fx, None, 1.0);
    assert!(report.index.refreshed && !report.index.index_stale);
    let unresolved = of_kind(&report.errors, "unresolved_link");
    assert_eq!(unresolved.len(), 1);
    assert_eq!(unresolved[0].paths, ["Notes/embedding-models.md"]);
    assert!(unresolved[0].detail.contains("Notes/missing-target"));
    let uncommitted = paths_of(&report.errors, "uncommitted").concat();
    for path in [
        "Notes/embedding-models.md",
        "Notes/untracked.md",
        "Notes/foo-bar-identifier.md",
    ] {
        assert!(
            uncommitted.contains(&path.to_owned()),
            "{path}: {uncommitted:?}"
        );
    }
    assert!(
        of_kind(&report.errors, "uncommitted")
            .iter()
            .any(|f| f.detail.contains("deleted this document"))
    );
}

#[test]
fn judge_and_plan_gate_violations_are_persisted_errors() {
    let fx = indexed(&[
        (
            "Notes/no-lead.md",
            "# No Lead\n\n## Section\n\nBody only.\n",
        ),
        (
            "Notes/bad-verified.md",
            "---\nverified: soon\n---\n# Bad Verified\n\nA lead.\n",
        ),
        (
            "Projects/acme-api/plans/extra/extra.md",
            "# Extra\n\nA plan the TODO order does not list.\n",
        ),
        (
            "Projects/acme-api/plans/extra/slices/one.md",
            "---\nstate: planned\n---\n# One\n\nThe only slice of the extra plan.\n\n## Scope\n\n\
             Do one thing.\n\n## Done When\n\nThe thing is done.\n",
        ),
    ]);
    let report = health_at(&fx, None, 1.0);
    assert_eq!(
        paths_of(&report.errors, "missing_lead"),
        [vec!["Notes/no-lead.md".to_owned()]]
    );
    assert!(
        of_kind(&report.errors, "document_problem")
            .iter()
            .any(|f| f.paths == ["Notes/bad-verified.md"]
                && f.code.as_deref() == Some("field_invalid"))
    );
    let gate = of_kind(&report.errors, "plan_gate");
    assert!(!gate.is_empty(), "{:?}", report.errors);
    assert!(gate.iter().all(|f| f.code.is_some()));
    // The owner filter keeps the plan gate finding and drops the Notes ones.
    let owned = health_at(&fx, Some("acme-api"), 1.0);
    assert_eq!(owned.owner.as_deref(), Some("Projects/acme-api"));
    assert!(!of_kind(&owned.errors, "plan_gate").is_empty());
    assert!(of_kind(&owned.errors, "missing_lead").is_empty());
    assert!(matches!(
        health_with(&fx.options(), &Settings::default(), Some("nobody"), T0),
        Err(QueryError::UnknownOwner(_))
    ));
}

#[test]
fn a_todo_listing_a_finished_plan_is_stale() {
    let fx = indexed(&[]);
    fx.edit(
        TOKENIZER,
        &(fx.read(TOKENIZER)
            .replace("state: in_progress", "state: completed")
            + "\nCompleted once the unit tests passed.\n"),
    );
    fx.edit(
        RANKING,
        &(fx.read(RANKING)
            .replace("state: planned", "state: cancelled")
            + "\n## State Changes\n\nCancelled because ranking moved to another plan.\n"),
    );
    let settled = fx.git_ref(sb_core::git::SETTLED_REF);
    fx.human_commit("Finish the search index plan");
    // HEAD moved only through a person's commit, with every Core turn settled: the read
    // refreshes the index itself, and never moves the settlement refs.
    let report = health_at(&fx, None, 1.0);
    assert!(!report.index.index_stale);
    assert_eq!(fx.git_ref(sb_core::git::SETTLED_REF), settled);
    fx.core().index(false).unwrap().unwrap();
    let report = health_at(&fx, None, 1.0);
    assert!(!report.index.index_stale);
    assert_eq!(
        paths_of(&report.advisories, "stale_todo_plan"),
        [vec![
            "Projects/acme-api/TODO.md".to_owned(),
            "Projects/acme-api/plans/search-index/search-index.md".to_owned()
        ]]
    );
    // A plan without slices is never finished, so a TODO listing it stays quiet.
    let empty = indexed(&[
        (
            "Projects/acme-api/TODO.md",
            "---\norder:\n  - '[[Projects/acme-api/plans/search-index/search-index]]'\n  - \
         '[[Projects/acme-api/plans/empty/empty]]'\n---\n# Acme API TODO\n\nOpen plans.\n",
        ),
        (
            "Projects/acme-api/plans/empty/empty.md",
            "# Empty\n\nA plan without slices yet.\n",
        ),
    ]);
    assert!(of_kind(&health_at(&empty, None, 1.0).advisories, "stale_todo_plan").is_empty());
}

#[test]
fn held_saves_are_errors_and_follow_the_owner_filter() {
    let fx = indexed(&[]);
    let held = fx.core().held_dir();
    fs::create_dir_all(&held).unwrap();
    for (name, path) in [
        ("hold-1", "Projects/acme-api/acme-api.md"),
        ("hold-2", "Notes/embedding-models.md"),
    ] {
        fs::write(
            held.join(format!("{name}.json")),
            serde_json::json!({"path": path, "commit": "abc123", "detail": "a concurrent save"})
                .to_string(),
        )
        .unwrap();
    }
    let report = health_at(&fx, None, 1.0);
    assert_eq!(
        paths_of(&report.errors, "held_save"),
        [
            vec!["Notes/embedding-models.md".to_owned()],
            vec!["Projects/acme-api/acme-api.md".to_owned()]
        ]
    );
    let owned = health_at(&fx, Some("Projects/acme-api"), 1.0);
    assert_eq!(
        paths_of(&owned.errors, "held_save"),
        [vec!["Projects/acme-api/acme-api.md".to_owned()]]
    );
}

#[test]
fn open_followups_are_reported_without_touching_state() {
    let fx = indexed(&[]);
    let stale = request(
        "req-stale",
        vec![put(
            "Notes/embedding-models.md",
            Some("0".repeat(64)),
            "# X\n\nY.\n",
        )],
    );
    refusal(&fx.write(&stale));
    // A followup of a process from another boot: a write turn would reap it, a read skips it.
    fx.db(Db::State)
        .execute(
            "INSERT INTO followups(session, boot_id, pid, process_start_time, path, request_id, \
                 code, next_step, state, created_at) \
             VALUES ('proc:other', 'other-boot', 1, 1, 'Notes/x.md', 'r', 'stale', 'n', 'open', \
                 unixepoch('subsec'))",
            [],
        )
        .unwrap();
    let before = digest_files(&fx, "state.sqlite");
    let now = sb_core::session::now();
    let report = health_with(&fx.options(), &Settings::default(), None, now).unwrap();
    let open = of_kind(&report.advisories, "open_followups");
    assert_eq!(open.len(), 1, "{:?}", report.advisories);
    assert_eq!(open[0].paths, ["Notes/embedding-models.md"]);
    assert_eq!(open[0].code.as_deref(), Some("stale"));
    let Context::Overview(overview) = context_with(
        &fx.options(),
        &Settings::default(),
        None,
        Some("test-session"),
        false,
        now,
    )
    .unwrap() else {
        panic!("an overview")
    };
    assert_eq!(
        (
            overview.open_followups.for_session,
            overview.open_followups.total
        ),
        (1, 1)
    );
    assert_eq!(digest_files(&fx, "state.sqlite"), before);
    let states: Vec<String> = {
        let state = fx.db(Db::State);
        let mut stmt = state
            .prepare("SELECT state FROM followups ORDER BY session")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(states, ["open", "open"]);
    // Past the TTL nothing is live.
    let later = health_with(&fx.options(), &Settings::default(), None, now + 8.0 * DAY).unwrap();
    assert!(of_kind(&later.advisories, "open_followups").is_empty());
}

#[test]
fn a_busy_writer_lock_serves_the_index_as_stale() {
    let fx = indexed(&[]);
    let common = fx.core().repo().common_dir().to_owned();
    let lock = WriterLock::acquire(&common, Duration::from_secs(1)).unwrap();
    fx.edit(
        "Notes/embedding-models.md",
        "# Embedding Models\n\nNow linking [[Notes/missing-target]].\n",
    );
    let search_before = digest_files(&fx, "search.sqlite");
    let began = Instant::now();
    let report = health_at(&fx, None, 1.0);
    assert!(began.elapsed() < Duration::from_secs(5));
    assert!(report.index.index_stale && !report.index.refreshed);
    assert!(of_kind(&report.errors, "unresolved_link").is_empty());
    assert_eq!(digest_files(&fx, "search.sqlite"), search_before);
    drop(lock);
    let report = health_at(&fx, None, 1.0);
    assert!(report.index.refreshed && !report.index.index_stale);
    assert_eq!(of_kind(&report.errors, "unresolved_link").len(), 1);
}

fn owner_context(fx: &Fixture, settings: &Settings, index_only: bool) -> OwnerContext {
    match context_with(
        &fx.options(),
        settings,
        Some("acme-api"),
        Some("test-session"),
        index_only,
        T0 + DAY,
    )
    .unwrap()
    {
        Context::Owner(c) => *c,
        Context::Overview(_) => panic!("an owner context"),
    }
}

#[test]
fn context_lists_owners_and_an_owner_working_set() {
    let fx = indexed(&[]);
    let Context::Overview(Overview {
        owners,
        pending_proposals,
        index,
        ..
    }) = context_with(&fx.options(), &Settings::default(), None, None, false, T0).unwrap()
    else {
        panic!("an overview")
    };
    let names: Vec<&str> = owners.iter().map(|o| o.owner.as_str()).collect();
    assert_eq!(names, ["Projects/acme-api", "System"]);
    assert_eq!(owners[0].running_slices, 1);
    assert_eq!(owners[0].status.as_deref(), Some("active"));
    assert_eq!(owners[0].notes, 8);
    assert_eq!(pending_proposals, 0);
    assert!(index.index_ready && index.index_generation >= 1);

    let c = owner_context(&fx, &Settings::default(), false);
    assert_eq!(c.owner, "Projects/acme-api");
    assert_eq!(c.hub.path, "Projects/acme-api/acme-api.md");
    assert_eq!(c.running_slices.len(), 1);
    assert_eq!(c.running_slices[0].path, TOKENIZER);
    assert_eq!(c.running_slices[0].state, "in_progress");
    assert_eq!(c.plans.len(), 1);
    assert!(c.plans[0].ordered);
    assert_eq!(c.plans[0].slices.len(), 2);
    assert_eq!(c.notes[0].path, "Projects/acme-api/embedding-pipeline.md");
    assert_eq!(c.deployments[0].path, "Deployments/acme-api-production.md");
    assert_eq!(c.logs.len(), 1);
    assert!(!c.logs_truncated);
    assert_eq!(c.health.error_count, 0);
    let json = serde_json::to_value(Context::Owner(Box::new(c))).unwrap();
    assert_eq!(json["logs_truncated"], false);
    // Logs, notes and deployments are named, not told: `pull_note` reads the one that matters.
    for list in ["logs", "notes", "deployments"] {
        let first = json[list][0].as_object().unwrap();
        assert_eq!(
            first.keys().collect::<Vec<_>>(),
            ["path", "title"],
            "{list}"
        );
    }
    assert_eq!(json["index_ready"], true);
}

#[test]
fn context_names_the_newest_logs_and_stays_within_its_bytes() {
    let logs: Vec<(String, String)> = (1..=12)
        .map(|d| log(d, &format!("entry-{d}"), &format!("Outcome of entry {d}.")))
        .collect();
    let extra: Vec<(&str, &str)> = logs.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
    let fx = indexed(&extra);
    let c = owner_context(&fx, &Settings::default(), false);
    assert_eq!(c.logs.len(), 10);
    assert_eq!(c.logs_total, 13);
    assert!(c.logs_truncated);
    assert_eq!(
        c.logs[0].path,
        "Projects/acme-api/logs/2026-02-12-entry-12.md"
    );
    assert_eq!(
        c.logs[9].path,
        "Projects/acme-api/logs/2026-02-03-entry-3.md"
    );

    // A log of any size costs its name alone, and an owner with many notes still gets a bounded
    // answer that says what it left out.
    let words: String = (0..9_000).map(|i| format!("w{i} ")).collect();
    let mut many: Vec<(String, String)> = (1..=3)
        .map(|d| log(d, &format!("big-{d}"), words.trim_end()))
        .collect();
    many.extend((0..220).map(|n| {
        (
            format!(
                "Projects/acme-api/topic-{n:03}-with-a-name-that-is-rather-long-for-a-document.md"
            ),
            format!("# Topic {n}\n\nOne of many. See [[Projects/acme-api/acme-api]].\n"),
        )
    }));
    let extra: Vec<(&str, &str)> = many.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
    let fx = indexed(&extra);
    let c = owner_context(&fx, &Settings::default(), false);
    assert_eq!((c.logs.len(), c.logs_truncated), (4, false));
    assert!(c.notes_truncated && c.notes.len() < c.notes_total && c.notes_total > 220);
    let json = serde_json::to_string(&Context::Owner(Box::new(c))).unwrap();
    assert!((20_000..=24_576).contains(&json.len()), "{}", json.len());
    let roomy = Settings {
        context_max_bytes: 1024 * 1024,
        ..Settings::default()
    };
    let c = owner_context(&fx, &roomy, false);
    assert_eq!(c.notes.len(), c.notes_total);
    assert!(!c.notes_truncated);
    // The newest logs come before the notes, and no more of them than fit. The hub, the plans and
    // the rest are named whatever the limit.
    let size = |c: &OwnerContext| serde_json::to_string(c).unwrap().len();
    let (bare, short) = [0, 200]
        .map(|more: usize| Settings {
            context_max_bytes: 0,
            context_max_logs: more as u32,
            ..Settings::default()
        })
        .into();
    let bare = owner_context(&fx, &bare, false);
    assert!(bare.logs.is_empty() && bare.notes.is_empty() && !bare.plans.is_empty());
    let short = Settings {
        context_max_bytes: size(&bare) as u32 + 200,
        ..short
    };
    let c = owner_context(&fx, &short, false);
    assert!(
        (1..4).contains(&c.logs.len()) && c.logs_truncated,
        "{:?}",
        c.logs
    );
    assert_eq!(c.logs[0].path, "Projects/acme-api/logs/2026-02-03-big-3.md");
    assert!(c.notes.is_empty() && c.notes_truncated);
    assert!(size(&c) <= short.context_max_bytes as usize);
}

#[test]
fn index_only_context_is_pure_read() {
    let fx = indexed(&[]);
    let common = fx.core().repo().common_dir().to_owned();
    let lock = WriterLock::acquire(&common, Duration::from_secs(1)).unwrap();
    fx.edit("Notes/new-note.md", "# New Note\n\nNot yet indexed.\n");
    let search_before = digest_files(&fx, "search.sqlite");
    let state_before = digest_files(&fx, "state.sqlite");
    let began = Instant::now();
    let c = owner_context(&fx, &Settings::default(), true);
    assert!(began.elapsed() < Duration::from_secs(5));
    assert!(!c.index.refreshed);
    // No stat walk: the working-tree edit is unseen and HEAD has not moved.
    assert!(!c.index.index_stale);
    assert_eq!(c.running_slices.len(), 1);
    assert_eq!(digest_files(&fx, "search.sqlite"), search_before);
    assert_eq!(digest_files(&fx, "state.sqlite"), state_before);
    drop(lock);
    // A person's commit moves HEAD past the index; the file-only HEAD lookup sees it.
    fx.human_commit("Add a note");
    let Context::Overview(o) =
        context_with(&fx.options(), &Settings::default(), None, None, true, T0).unwrap()
    else {
        panic!("an overview")
    };
    assert!(o.index.index_stale);
    assert_eq!(digest_files(&fx, "search.sqlite"), search_before);
}

#[test]
fn index_only_context_before_any_index() {
    let fx = Fixture::corpus(&[]);
    let Context::Overview(o) =
        context_with(&fx.options(), &Settings::default(), None, None, true, T0).unwrap()
    else {
        panic!("an overview")
    };
    assert!(!o.index.index_ready && o.owners.is_empty());
    assert!(!fx.state.path().join("state").exists());
    assert!(matches!(
        context_with(
            &fx.options(),
            &Settings::default(),
            Some("acme-api"),
            None,
            true,
            T0
        ),
        Err(QueryError::IndexNotReady)
    ));
}

#[test]
fn rules_resolve_live_files_and_the_role_card() {
    let plans = "# Plan Rules\n\nHow plans and slices move.\n";
    let fx = Fixture::corpus(&[("System/rules/plans.md", plans)]);
    use sb_core::rules::RuleFile;
    let paths = [TOKENIZER.into(), "Notes/a.md".into(), "Notes/b.md".into()];
    let answer = rules_with(&fx.root(), 8_000, 16_000, &paths, &[]).unwrap();
    let slice = &answer.paths[0];
    assert_eq!(
        slice.files,
        [
            "PRINCIPAL.md",
            "System/rules/shared.md",
            "System/rules/plans.md",
            "System/rules/Projects.md",
            "Projects/acme-api/RULES.md"
        ]
    );
    assert_eq!(slice.role, "slice");
    assert!(slice.card.starts_with("# Role: slice\n"));
    assert_eq!(answer.paths[1].role, "note");
    assert_eq!(
        answer.paths[1].files,
        [
            "PRINCIPAL.md",
            "System/rules/shared.md",
            "System/rules/Notes.md"
        ]
    );
    assert_eq!(answer.paths[1].files, answer.paths[2].files);
    assert_eq!(answer.files.len(), 6);
    assert_eq!(answer.files["System/rules/Projects.md"], RuleFile::Missing);
    assert_eq!(
        answer.files["System/rules/plans.md"],
        RuleFile::Included {
            revision: fx.rev("System/rules/plans.md"),
            text: plans.into()
        }
    );

    let shared = fx.rev("System/rules/shared.md");
    let known = [fx.rev("PRINCIPAL.md"), shared.clone()];
    let edited = "# Principal\n\nEdited just now.\n";
    fx.edit("PRINCIPAL.md", edited);
    std::fs::write(fx.root().join("System/rules/Notes.md"), [0xff]).unwrap();
    let answer = rules_with(&fx.root(), 8_000, 16_000, &paths[1..2], &known).unwrap();
    assert_eq!(
        answer.files["System/rules/shared.md"],
        RuleFile::Omitted { revision: shared }
    );
    assert_eq!(
        answer.files["PRINCIPAL.md"],
        RuleFile::Included {
            revision: fx.rev("PRINCIPAL.md"),
            text: edited.into()
        }
    );
    assert!(matches!(
        answer.files["System/rules/Notes.md"],
        RuleFile::Unreadable { .. }
    ));
    assert!(matches!(
        rules_with(&fx.root(), 8_000, 16_000, &["../x.md".into()], &[]),
        Err(QueryError::InvalidPath(_))
    ));
}

#[test]
fn history_follows_moves_and_retirements_newest_first() {
    let fx = indexed(&[]);
    let first = "Notes/draft.md";
    committed(&fx.write(&request(
        "h-1",
        vec![put(first, None, &note("Draft", "First words."))],
    )));
    committed(&fx.write(&request(
        "h-2",
        vec![put(
            first,
            Some(fx.rev(first)),
            &note("Draft", "Second words."),
        )],
    )));
    let moved = "Notes/final.md";
    committed(&fx.write(&request(
        "h-3",
        vec![Change::Move {
            path: first.into(),
            to: moved.into(),
            revision: fx.rev(first),
        }],
    )));
    let gone = "Notes/organization-chart.md";
    let retire = request(
        "h-4",
        vec![Change::Delete {
            path: gone.into(),
            revision: fx.rev(gone),
            successor: Some(moved.into()),
        }],
    );
    let mut ctx = fx.ctx();
    ctx.approval = Some(Approval {
        via: ApprovedVia::Tty,
        proposal_id: Some("prop-h4".into()),
        kinds: BTreeMap::from([(gone.to_owned(), BTreeSet::from([ApprovalKind::Deletion]))]),
        rewritten: Vec::<Rewritten>::new(),
    });
    committed(&fx.core().write(&retire, &ctx).unwrap());
    committed(&fx.write(&request(
        "h-5",
        vec![put(
            moved,
            Some(fx.rev(moved)),
            &note("Final", "Last words."),
        )],
    )));

    let h = history_with(&fx.options(), moved, 20).unwrap();
    let ids: Vec<String> = h
        .commits
        .iter()
        .map(|c| {
            c.trailers
                .iter()
                .find(|t| t.key == "Request-Id")
                .map_or_else(|| c.subject.clone(), |t| t.value.clone())
        })
        .collect();
    assert_eq!(
        ids,
        ["h-5", "h-4", "h-3", "h-2", "h-1", "Materialize fixture"]
    );
    assert!(h.commits[1].kinds.contains(&"retired".to_owned()));
    assert!(h.commits[1].paths.contains(&gone.to_owned()));
    assert!(
        h.commits[1]
            .trailers
            .iter()
            .any(|t| t.key == "Retired" && t.value == format!("{gone} -> {moved}"))
    );
    assert!(h.commits[1].trailers.iter().any(|t| t.key == "Approved"));
    assert!(h.commits[1].trailers.iter().any(|t| t.key == "Proposal-Id"));
    assert!(h.commits[2].kinds.contains(&"moved".to_owned()));
    assert_eq!(h.commits[2].paths, [first, moved]);
    assert_eq!(h.commits[4].kinds, ["created"]);
    assert_eq!(h.commits[0].author, "core");
    assert_eq!(h.commits[5].author, "principal");
    for key in ["Request-Id", "Input-Digest", "Session", "Reason"] {
        assert!(h.commits[0].trailers.iter().any(|t| t.key == key), "{key}");
    }
    assert!(!h.truncated);
    let short = history_with(&fx.options(), moved, 2).unwrap();
    assert_eq!(short.commits.len(), 2);
    assert!(short.truncated);
    // The old name keeps its departure and its own earlier life.
    let old = history_with(&fx.options(), first, 20).unwrap();
    assert_eq!(old.commits.len(), 3);
    assert!(old.commits[0].kinds.contains(&"moved".to_owned()));
    assert!(matches!(
        history_with(&fx.options(), "Notes/a.png", 5),
        Err(QueryError::InvalidPath(_))
    ));
}

/// The subjects of a history, newest first (Core commits by request id).
fn history_ids(fx: &Fixture, path: &str) -> Vec<String> {
    history_with(&fx.options(), path, 50)
        .unwrap()
        .commits
        .iter()
        .map(|c| {
            c.trailers
                .iter()
                .find(|t| t.key == "Request-Id")
                .map_or_else(|| c.subject.clone(), |t| t.value.clone())
        })
        .collect()
}

/// A merge commit that edits a document is part of its history, as `git log <path>` shows it.
#[test]
fn history_lists_a_merge_that_changes_the_document() {
    let fx = indexed(&[]);
    let path = "Notes/merged.md";
    let main = fx
        .git(&["rev-parse", "--abbrev-ref", "HEAD"])
        .trim()
        .to_owned();
    fx.edit(path, &note("Merged", "Line one."));
    fx.human_commit("initial merged note");
    fx.git(&["checkout", "-q", "-b", "topic"]);
    fx.edit(path, &note("Merged", "Line one. From topic."));
    fx.human_commit("topic edit");
    fx.git(&["checkout", "-q", &main]);
    fx.edit(path, &note("Merged", "Line one. From main."));
    fx.human_commit("main edit");
    fx.git(&[
        "merge",
        "-q",
        "--no-ff",
        "--no-commit",
        "-s",
        "ours",
        "topic",
    ]);
    fx.edit(path, &note("Merged", "Line one. Resolved in the merge."));
    fx.human_commit("merge topic with resolution");
    assert_eq!(
        history_ids(&fx, path),
        [
            "merge topic with resolution",
            "main edit",
            "topic edit",
            "initial merged note"
        ]
    );
    // A merge that takes one side unchanged did not change the document.
    let other = "Notes/side.md";
    fx.git(&["checkout", "-q", "-b", "side"]);
    fx.edit(other, &note("Side", "From side."));
    fx.human_commit("side note");
    fx.git(&["checkout", "-q", &main]);
    fx.git(&["merge", "-q", "--no-ff", "-m", "merge side", "side"]);
    assert_eq!(history_ids(&fx, other), ["side note"]);
}

/// A move creates its target name: an older, deleted file once stored there is another document
/// and stays out of the moved document's history.
#[test]
fn history_never_joins_an_older_document_at_a_move_target() {
    let fx = indexed(&[]);
    let (a, b) = ("Notes/a.md", "Notes/b.md");
    fx.edit(b, &note("Old B", "An unrelated earlier note."));
    fx.human_commit("create old unrelated B");
    fx.git(&["rm", "-q", b]);
    fx.human_commit("delete old unrelated B");
    committed(&fx.write(&request(
        "seed-a",
        vec![put(a, None, &note("Note A", "Lineage."))],
    )));
    committed(&fx.write(&request(
        "move-a-to-b",
        vec![Change::Move {
            path: a.into(),
            to: b.into(),
            revision: fx.rev(a),
        }],
    )));
    assert_eq!(history_ids(&fx, b), ["move-a-to-b", "seed-a"]);
}

/// A name holding ` -> ` is written quoted in its `Moved` trailer and followed across the move.
#[test]
fn history_follows_a_move_of_a_name_holding_an_arrow() {
    let fx = indexed(&[]);
    let (old, new) = ("Notes/a -> b.md", "Notes/dest.md");
    committed(&fx.write(&request(
        "arrow-1",
        vec![put(old, None, &note("Arrow", "One."))],
    )));
    committed(&fx.write(&request(
        "arrow-2",
        vec![put(old, Some(fx.rev(old)), &note("Arrow", "Two."))],
    )));
    committed(&fx.write(&request(
        "arrow-3",
        vec![Change::Move {
            path: old.into(),
            to: new.into(),
            revision: fx.rev(old),
        }],
    )));
    let h = history_with(&fx.options(), new, 20).unwrap();
    assert!(
        h.commits[0]
            .trailers
            .iter()
            .any(|t| t.key == "Moved" && t.value == "\"Notes/a -> b.md\" -> Notes/dest.md"),
        "{:?}",
        h.commits[0].trailers
    );
    assert_eq!(history_ids(&fx, new), ["arrow-3", "arrow-2", "arrow-1"]);
    assert_eq!(h.commits[0].paths, [old, new]);
}

#[test]
fn history_runs_one_batched_git_log() {
    // Ten commits on one path: the batched parser sees all of them from a single log.
    let fx = indexed(&[]);
    let path = "Notes/busy.md";
    committed(&fx.write(&request("b-0", vec![put(path, None, &note("Busy", "v0"))])));
    for i in 1..10 {
        committed(&fx.write(&request(
            &format!("b-{i}"),
            vec![put(
                path,
                Some(fx.rev(path)),
                &note("Busy", &format!("v{i}")),
            )],
        )));
    }
    let records = sb_core::history::batched_log(fx.core().repo(), "HEAD").unwrap();
    assert_eq!(records.len(), 11);
    let h = history_with(&fx.options(), path, 100).unwrap();
    assert_eq!(h.commits.len(), 10);
    assert_eq!(h.commits[0].trailers[0].value, "b-9", "newest first");
}

#[test]
fn rules_deliver_ordered_parts_even_for_known_parents() {
    use sb_core::rules::{RuleFile, SHARED};

    let owner = "Projects/acme-api/RULES.md";
    let format = "System/rules/shared/z.md";
    let links = "System/rules/shared/a.md";
    let local = "Projects/acme-api/rules/records.md";
    let shared_text =
        format!("---\nparts: [{format}, {links}]\n---\n# Shared\n\nShared obligations.\n");
    let owner_text = format!("---\nparts: [{local}]\n---\n# Local\n\nLocal obligations.\n");
    let fx = Fixture::corpus(&[
        (SHARED, &shared_text),
        (owner, &owner_text),
        (format, "# Format\n\nName each record.\n"),
        (links, "# Links\n\nLink the related records.\n"),
        (local, "# Records\n\nRecord project decisions.\n"),
    ]);
    let known = [fx.rev(SHARED), fx.rev(format)];
    let paths = ["Projects/acme-api/new.md".into(), "Notes/new.md".into()];
    let answer = rules_with(&fx.root(), 8000, 16000, &paths, &[]).unwrap();
    let expected = [
        "PRINCIPAL.md",
        SHARED,
        format,
        links,
        "System/rules/Projects.md",
        owner,
        local,
    ];
    assert_eq!(answer.paths[0].files, expected);
    assert_eq!(
        answer.paths[1].files,
        [
            "PRINCIPAL.md",
            SHARED,
            format,
            links,
            "System/rules/Notes.md"
        ]
    );
    let mut keys = expected.to_vec();
    keys.push("System/rules/Notes.md");
    let json = serde_json::to_value(&answer).unwrap();
    assert_eq!(
        json["files"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        keys
    );
    for path in [format, links, local] {
        assert_eq!(
            answer.files[path],
            RuleFile::Included {
                revision: fx.rev(path),
                text: fs::read_to_string(fx.path(path)).unwrap(),
            }
        );
    }
    fs::remove_file(fx.path(links)).unwrap();
    fs::write(fx.path(local), [0xff]).unwrap();
    let answer = rules_with(&fx.root(), 8000, 16000, &paths, &known).unwrap();
    assert_eq!(answer.paths[0].files, expected);
    assert_eq!(
        answer.files[format],
        RuleFile::Omitted {
            revision: known[1].clone()
        }
    );
    assert_eq!(answer.files[links], RuleFile::Missing);
    assert!(matches!(answer.files[local], RuleFile::Unreadable { .. }));
}

/// A part that names the roles it serves goes to the documents of those roles and is named for the
/// others, so nobody takes a shorter answer for the whole of the rules.
#[test]
fn a_rule_part_serves_the_roles_it_names() {
    use sb_core::rules::{PLANS, RuleFile};

    let (slices, all, mistyped) = (
        "System/rules/plans/slices.md",
        "System/rules/plans/everyone.md",
        "System/rules/plans/mistyped.md",
    );
    let parent =
        format!("---\nparts: [{all}, {slices}, {mistyped}]\n---\n# Plans\n\nObligations.\n");
    let fx = Fixture::corpus(&[
        (PLANS, &parent),
        (
            slices,
            "---\nroles: [plan, slice]\n---\n# Slices\n\nHow a slice moves.\n",
        ),
        (all, "# Everyone\n\nWhat holds for all.\n"),
        (
            mistyped,
            "---\nroles: [plans]\n---\n# Mistyped\n\nA rule is not lost to a typo.\n",
        ),
    ]);
    let log = "Projects/acme-api/logs/2026-01-05-new.md".to_owned();
    let slice = "Projects/acme-api/plans/p/slices/new.md".to_owned();
    let ask = |paths: &[String]| rules_with(&fx.root(), 8000, 16000, paths, &[]).unwrap();
    let answer = ask(std::slice::from_ref(&log));
    let has = |path: &str| answer.paths[0].files.iter().any(|f| f == path);
    assert!(has(PLANS) && has(all) && has(mistyped) && !has(slices));
    assert!(!answer.files.contains_key(slices));
    assert_eq!(answer.left_out, [slices]);
    // Asked for both, the file comes once and each document lists what applies to it.
    let answer = ask(&[log, slice]);
    assert!(!answer.paths[0].files.contains(&slices.to_owned()));
    assert!(answer.paths[1].files.contains(&slices.to_owned()));
    assert!(matches!(answer.files[slices], RuleFile::Included { .. }));
    let json = serde_json::to_value(&answer).unwrap();
    assert!(json.get("left_out").is_none(), "{json}");
}

/// Owner-scoped `health` must return the exact same findings and size notices as full-Vault
/// `health` filtered by `within(path, owner)`, including cross-owner shared paragraphs and
/// incoming body links from outside the owner.
#[test]
fn owner_scoped_health_matches_filtered_full_health() {
    let other_slice = "Projects/other/plans/import/slices/reader.md";
    let deleted_inside = "Projects/acme-api/deleted.md";
    let deleted_outside = "Notes/deleted.md";
    let cross_para =
        "This shared paragraph is longer than forty characters and spans owner and notes.";
    let notes_only_para =
        "This second duplicated paragraph lives only inside the Notes area outside acme.";
    let large_acme = sized("Large Acme Note", "acme", 8_200);
    let large_other = sized("Large Other Note", "other", 8_200);
    let fx = indexed(&[
        (
            "Projects/acme-api/shared-in-owner.md",
            &format!("# Shared In Owner\n\n{cross_para}\n"),
        ),
        (
            "Notes/shared-outside.md",
            &format!(
                "# Shared Outside\n\n{cross_para}\n\n## Link\n\n\
                 See [[Projects/acme-api/inbound-only|Inbound Only]].\n"
            ),
        ),
        ("Notes/dup-a.md", &format!("# Dup A\n\n{notes_only_para}\n")),
        ("Notes/dup-b.md", &format!("# Dup B\n\n{notes_only_para}\n")),
        (
            "Projects/acme-api/inbound-only.md",
            "# Inbound Only\n\nLinked only from a note outside the owner.\n",
        ),
        (
            "Projects/acme-api/orphan-in-owner.md",
            "# Orphan In Owner\n\nNo body links lead to or from this note.\n",
        ),
        (
            "Projects/acme-api/broken-anchor.md",
            "# Broken Anchor\n\nSee [[Projects/acme-api/acme-api#no-such-heading|Hub]].\n",
        ),
        (
            "Notes/broken-anchor-outside.md",
            "# Broken Outside\n\nSee [[Projects/acme-api/acme-api#missing-outside|Hub]].\n",
        ),
        (
            "Projects/acme-api/stale-verified.md",
            "---\nverified: 2025-01-01\n---\n# Stale Verified\n\nSee [[Projects/acme-api/acme-api]].\n",
        ),
        (
            "Notes/stale-verified-outside.md",
            "---\nverified: 2025-01-01\n---\n# Stale Outside\n\nOld note.\n",
        ),
        (
            "Projects/other/other.md",
            "---\nstatus: active\n---\n# Other\n\nHub for imports.\n",
        ),
        (
            "Projects/other/plans/import/import.md",
            "# Import\n\nImport archived entries.\n",
        ),
        (
            other_slice,
            "---\nstate: in_progress\n---\n# Reader\n\nRead archived entries.\n",
        ),
        (deleted_inside, "# Project Record\n\nA project record.\n"),
        (deleted_outside, "# General Record\n\nA general record.\n"),
        ("Projects/acme-api/large.md", &large_acme),
        ("Notes/large-outside.md", &large_other),
    ]);
    // Uncommitted edits both inside and outside the owner.
    fx.edit(
        "Projects/acme-api/orphan-in-owner.md",
        "# Orphan In Owner\n\nEdited without committing.\n",
    );
    fx.edit(
        "Notes/dup-a.md",
        &format!("# Dup A\n\n{notes_only_para}\n\nEdited.\n"),
    );

    fs::remove_file(fx.path(deleted_inside)).unwrap();
    fs::remove_file(fx.path(deleted_outside)).unwrap();

    let owner = "Projects/acme-api";
    let full = health_at(&fx, None, 100.0);
    let scoped = health_at(&fx, Some(owner), 100.0);

    assert_eq!(
        paths_of(&full.advisories, "stale_running_slice"),
        [[TOKENIZER], [other_slice]],
    );
    let full_uncommitted = paths_of(&full.errors, "uncommitted").concat();
    assert!(full_uncommitted.contains(&deleted_inside.to_owned()));
    assert!(full_uncommitted.contains(&deleted_outside.to_owned()));

    let keep = |f: &Finding| f.paths.iter().any(|p| within(p, owner));
    let expected_errors: Vec<Finding> = full.errors.into_iter().filter(keep).collect();
    let expected_advisories: Vec<Finding> = full.advisories.into_iter().filter(keep).collect();
    let expected_info: Vec<_> = full
        .information
        .into_iter()
        .filter(|e| within(&e.path, owner))
        .collect();

    assert_eq!(scoped.errors, expected_errors);
    assert_eq!(scoped.advisories, expected_advisories);
    assert_eq!(scoped.information, expected_info);

    // Sanity check that each category was genuinely exercised.
    assert!(!of_kind(&scoped.errors, "shared_paragraph").is_empty());
    let scoped_uncommitted = paths_of(&scoped.errors, "uncommitted").concat();
    assert!(scoped_uncommitted.contains(&"Projects/acme-api/orphan-in-owner.md".to_owned()));
    assert!(scoped_uncommitted.contains(&deleted_inside.to_owned()));
    assert!(!scoped_uncommitted.contains(&deleted_outside.to_owned()));
    assert!(!of_kind(&scoped.advisories, "stale_running_slice").is_empty());
    assert!(!of_kind(&scoped.advisories, "broken_anchor").is_empty());
    assert!(!of_kind(&scoped.advisories, "stale_verified").is_empty());
    assert!(!of_kind(&scoped.advisories, "doc_soft_limit").is_empty());
    let orphans: Vec<String> = paths_of(&scoped.advisories, "orphan_note").concat();
    assert!(orphans.contains(&"Projects/acme-api/orphan-in-owner.md".to_owned()));
    assert!(!orphans.contains(&"Projects/acme-api/inbound-only.md".to_owned()));
}

/// `hook_owner` matches `context::answer` on the fields rendered by `hook session-start`.
/// It returns the newest `min(max_logs, context_max_logs)` logs with their summaries, whatever
/// `context_max_bytes` leaves of a full context.
#[test]
fn hook_owner_matches_full_owner_context_fields() {
    let logs: Vec<(String, String)> = (1..=7)
        .map(|d| log(d, &format!("entry-{d}"), "Body text skipped by hook."))
        .collect();
    let extra: Vec<(&str, &str)> = logs.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
    let fx = indexed(&extra);
    let opts = fx.options();
    let settings = Settings::default();
    let view =
        view::open_index_only(&opts.vault_path, &opts.state_path, opts.proc.clone()).unwrap();
    let owner = "Projects/acme-api";
    let session = Some("s-1");
    let full_for = |settings: &Settings| {
        let Context::Owner(full) =
            context::answer(&view, settings, Some(owner), session, T0).unwrap()
        else {
            panic!("an owner context")
        };
        full
    };
    let hook_for =
        |settings: &Settings| hook_owner(&view, settings, owner, session, T0, 5).unwrap();
    let full = full_for(&settings);
    let compact = hook_for(&settings);
    assert_eq!(compact.owner, full.owner);
    assert_eq!(compact.hub, full.hub);
    assert_eq!(compact.running_slices, full.running_slices);
    assert_eq!(compact.plans, full.plans);
    assert_eq!(compact.health, full.health);
    assert_eq!(compact.open_followups, full.open_followups);
    assert_eq!(compact.index, full.index);
    let full_logs = compact.logs.clone();
    let named: Vec<Named> = full_logs.iter().cloned().map(Named::from).collect();
    assert_eq!(named, full.logs[..5]);
    assert!(
        full_logs
            .iter()
            .all(|l| l.summary.starts_with("What happened on day"))
    );

    let byte_limited = Settings {
        context_max_bytes: 500,
        ..settings
    };
    let full = full_for(&byte_limited);
    assert!(full.notes_truncated && full.notes.is_empty());
    assert!(full.logs_truncated && full.logs.is_empty());
    assert_eq!(hook_for(&byte_limited).logs, full_logs);

    let count_limited = Settings {
        context_max_logs: 2,
        ..byte_limited
    };
    assert_eq!(hook_for(&count_limited).logs, full_logs[..2]);
}
