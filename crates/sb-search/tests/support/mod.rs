//! An indexed temporary Git Vault: the synthetic corpus plus the search fixtures below.

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use sb_core::config::{Config, Environment};
use sb_core::storage::{self, Db};
use sb_core::turn::{Core, CoreOptions};
use sb_core::view;
use sb_search::search::{RankContext, rank};
use sb_search::{Filters, GraphCache, SearchRequest, SearchResponse, Services};
use sb_testkit::{TempVault, corpus_dir, fixtures_dir};
use tempfile::TempDir;

pub const DEPLOYMENT: &str = "Deployments/acme-api-production.md";
pub const HUB: &str = "Projects/acme-api/acme-api.md";
pub const OUTAGE_LOG: &str = "Projects/acme-api/logs/2026-01-15-tokenizer-outage.md";
pub const UTF8_NOTE: &str = "Notes/utf8-neutrality.md";

// Korean words of the UTF-8 neutrality fixture, escaped: the repository keeps Hangul in that
// fixture alone.
/// Two syllables, "search": a prefix of [`HANGUL_SEARCH_ENGINE`], never a whole token.
pub const HANGUL_SEARCH: &str = "\u{ac80}\u{c0c9}";
/// One syllable: too short for a prefix.
pub const HANGUL_ONE: &str = "\u{ac80}";
/// "Search engine": one whole token of the fixture.
pub const HANGUL_SEARCH_ENGINE: &str = "\u{ac80}\u{c0c9}\u{c5d4}\u{c9c4}";
/// `sqlite` followed by a Korean particle: one mixed-script token.
pub const SQLITE_MIXED: &str = "sqlite\u{c5d0}\u{c11c}";

pub struct Fx {
    pub vault: TempVault,
    pub state: TempDir,
}

fn copy_tree(from: &Path, to: &Path) {
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            fs::create_dir_all(&dest).unwrap();
            copy_tree(&entry.path(), &dest);
        } else {
            fs::copy(entry.path(), &dest).unwrap();
        }
    }
}

/// A note built from the "Body Round-Trip" section of the UTF-8 neutrality fixture: mixed
/// scripts, with [`SQLITE_MIXED`] and [`HANGUL_SEARCH_ENGINE`] as whole tokens.
pub fn utf8_note() -> String {
    let fixture = fs::read_to_string(fixtures_dir().join("utf8_neutrality.md")).unwrap();
    let body = fixture
        .split("## Body Round-Trip\n\n")
        .nth(1)
        .and_then(|rest| rest.split("\n\n").next())
        .unwrap()
        .to_owned();
    assert!(body.contains(SQLITE_MIXED) && body.contains(HANGUL_SEARCH_ENGINE));
    format!(
        "# UTF-8 Neutrality\n\nNon-English prose kept byte for byte in the index.\n\n## Body Round-Trip\n\n{body}\n"
    )
}

fn note(title: &str, lead: &str, heading: &str, body: &str) -> String {
    format!("# {title}\n\n{lead}\n\n## {heading}\n\n{body}\n")
}

/// The documents the ranking tests add to the corpus.
pub fn extras() -> Vec<(&'static str, String)> {
    vec![
        (
            "Notes/job-scheduling.md",
            note(
                "Job Scheduling",
                "How the nightly batch scheduler works.",
                "Timing",
                "The scheduler will run each batch job once per night.",
            ),
        ),
        (
            "Notes/runtime-limits.md",
            note(
                "Runtime Limits",
                "Memory caps for the batch runtime.",
                "Caps",
                "The runtime caps memory per batch job.",
            ),
        ),
        (
            "Notes/rune-alphabet.md",
            note(
                "Rune Alphabet",
                "Notes on old carved runes.",
                "Stones",
                "Old runes were carved in stone.",
            ),
        ),
        (
            "Notes/repository-layout.md",
            note(
                "Repository Layout",
                "How the source repository is organized into crates.",
                "Crates",
                "Each crate owns one responsibility.",
            ),
        ),
        (
            "Notes/authentication-flow.md",
            note(
                "Authentication Flow",
                "How sign-in authentication works for the service.",
                "Tokens",
                "Short-lived tokens are refreshed by the client.",
            ),
        ),
        (UTF8_NOTE, utf8_note()),
        (
            "Projects/acme/acme.md",
            "---\nstatus: active\n---\n# Acme\n\nHub of the Acme website project.\n\n## Work\n\n\
             - Order of open plans: [[Projects/acme/TODO]].\n- Project rules: [[Projects/acme/RULES]].\n"
                .to_owned(),
        ),
        (
            "Projects/acme/RULES.md",
            note(
                "Acme Rules",
                "Project-specific rules for the Acme website.",
                "Releases",
                "Publish the Acme website only from a clean checkout.",
            ),
        ),
        (
            "Projects/acme/TODO.md",
            "---\norder: []\n---\n# Acme TODO\n\nUnfinished Acme website plans in dependency \
             order.\n\n## Order\n\nThere is no open plan.\n"
                .to_owned(),
        ),
        (
            "Devices/laptop/laptop.md",
            note(
                "Laptop",
                "Current configuration of the travel laptop.",
                "Toolchain",
                "Git 2.47 and Rust stable are installed.",
            ),
        ),
        (
            "Devices/laptop/laptop-change-history.md",
            "# Laptop Change History\n\nDated record of configuration changes on \
             [[Devices/laptop/laptop|the laptop]].\n\n## 2026-02-01\n\nUpgraded Git from 2.45 to \
             2.47 on the laptop.\n"
                .to_owned(),
        ),
    ]
}

impl Fx {
    /// The corpus plus `extra`, committed and indexed.
    pub fn new(extra: &[(&str, String)]) -> Fx {
        let src = tempfile::tempdir().unwrap();
        copy_tree(&corpus_dir(), src.path());
        fs::remove_file(src.path().join("manifest.json")).unwrap();
        for (path, text) in extra {
            let full = src.path().join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, text).unwrap();
        }
        let fx = Fx {
            vault: TempVault::materialize(src.path()),
            state: tempfile::tempdir().unwrap(),
        };
        let out = fx.core().index(false).unwrap();
        assert!(out.is_ok(), "{out:?}");
        fx
    }

    /// The corpus plus [`extras`].
    pub fn search_fixture() -> Fx {
        Fx::new(&extras())
    }

    pub fn root(&self) -> PathBuf {
        fs::canonicalize(self.vault.path()).unwrap()
    }

    pub fn state_path(&self) -> PathBuf {
        self.state.path().join("state")
    }

    pub fn options(&self) -> CoreOptions {
        let mut opts = CoreOptions::new(self.root(), self.state_path());
        opts.git_env = self
            .vault
            .env()
            .vars()
            .iter()
            .map(|(k, v)| (k.into(), v.clone()))
            .collect();
        opts
    }

    pub fn config(&self) -> Config {
        Config::from_paths(
            &self.root(),
            Some(&self.state_path()),
            &Environment::default(),
        )
        .unwrap()
    }

    pub fn core(&self) -> Core {
        Core::open(self.options()).unwrap()
    }

    pub fn vault_id(&self) -> String {
        let (_, common) = view::fs_git_dirs(&self.root()).unwrap();
        view::stored_vault_id(&common).unwrap()
    }

    pub fn storage(&self) -> storage::Storage {
        storage::Storage {
            state_path: self.state_path(),
            vault_id: self.vault_id(),
        }
    }

    /// A read-only connection to `search.sqlite`.
    pub fn search_db(&self) -> Connection {
        self.storage().open_read_only(Db::Search).unwrap()
    }

    /// A writable connection to a database.
    pub fn db(&self, db: Db) -> Connection {
        self.storage().open(db).unwrap()
    }

    /// `search_vault` with fresh services.
    pub fn search(&self, req: &SearchRequest) -> SearchResponse {
        sb_search::search_vault(&self.config(), &self.options(), req, &Services::new()).unwrap()
    }

    /// Ranks directly over the index (no refresh).
    pub fn rank(&self, req: &SearchRequest, cache: &GraphCache) -> SearchResponse {
        rank(&self.search_db(), req, &RankContext::with_graph(cache)).unwrap()
    }

    pub fn edit(&self, path: &str, text: &str) {
        let full = self.root().join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, text).unwrap();
    }

    pub fn human_commit(&self, message: &str) {
        self.vault.git(&["add", "-A"]);
        self.vault
            .git(&["commit", "-q", "--no-gpg-sign", "-m", message]);
    }
}

/// A request with a limit.
pub fn req(query: &str, limit: usize) -> SearchRequest {
    SearchRequest {
        query: query.to_owned(),
        filters: Filters::default(),
        limit,
    }
}

/// A request with filters.
pub fn req_with(query: &str, limit: usize, filters: Filters) -> SearchRequest {
    SearchRequest {
        query: query.to_owned(),
        filters,
        limit,
    }
}

pub fn paths(resp: &SearchResponse) -> Vec<String> {
    resp.results.iter().map(|h| h.path.clone()).collect()
}

/// Whether every extra document was admitted into the index.
pub fn assert_indexed(fx: &Fx, paths: &[&str]) {
    let conn = fx.search_db();
    for path in paths {
        let n: i64 = conn
            .query_row("SELECT count(*) FROM notes WHERE path = ?1", [path], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(n, 1, "{path} is not indexed");
    }
}
