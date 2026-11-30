//! A temporary Git Vault, a state directory and a Core over them.

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use sb_core::session::SessionIdentity;
use sb_core::storage::Db;
use sb_core::turn::{Change, Core, CoreOptions, Outcome, TurnContext, WriteRequest};
use sb_core::vault::revision;
use sb_testkit::{TempVault, corpus_dir};
use tempfile::TempDir;

pub struct Fixture {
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

/// A completed slice of the corpus plan that links to a note.
pub const FINISHED_SLICE: &str = "Projects/acme-api/plans/search-index/slices/old-parser.md";
pub const FINISHED_SLICE_TEXT: &str = "---\nstate: completed\n---\n# Old Parser\n\nSlice that \
replaced the old query parser of the search index.\n\n## Scope\n\nSwap the parser; the terms are in \
[[Notes/embedding-models]].\n\n## Done When\n\nThe new parser passes every query fixture.\n\n## State \
Changes\n\nStarted when the plan was posted.\n\nCompleted once every query fixture passed.\n";

impl Fixture {
    /// The synthetic corpus (without its manifest) plus `extra` files, committed.
    pub fn corpus(extra: &[(&str, &str)]) -> Fixture {
        let src = tempfile::tempdir().unwrap();
        copy_tree(&corpus_dir(), src.path());
        fs::remove_file(src.path().join("manifest.json")).unwrap();
        for (path, text) in extra {
            let full = src.path().join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, text).unwrap();
        }
        Fixture {
            vault: TempVault::materialize(src.path()),
            state: tempfile::tempdir().unwrap(),
        }
    }

    pub fn root(&self) -> PathBuf {
        fs::canonicalize(self.vault.path()).unwrap()
    }

    pub fn options(&self) -> CoreOptions {
        let mut opts = CoreOptions::new(self.root(), self.state.path().join("state"));
        opts.git_env = self
            .vault
            .env()
            .vars()
            .iter()
            .map(|(k, v)| (k.into(), v.clone()))
            .collect();
        opts
    }

    pub fn core(&self) -> Core {
        Core::open(self.options()).unwrap()
    }

    pub fn ctx(&self) -> TurnContext {
        TurnContext::new(SessionIdentity::persistent("test-session"))
    }

    pub fn write(&self, request: &WriteRequest) -> Outcome {
        self.core().write(request, &self.ctx()).unwrap()
    }

    pub fn path(&self, path: &str) -> PathBuf {
        self.root().join(path)
    }

    pub fn read(&self, path: &str) -> String {
        fs::read_to_string(self.path(path)).unwrap()
    }

    pub fn exists(&self, path: &str) -> bool {
        self.path(path).exists()
    }

    pub fn rev(&self, path: &str) -> String {
        revision(&fs::read(self.path(path)).unwrap())
    }

    /// Writes a file as a person would, without committing.
    pub fn edit(&self, path: &str, text: &str) {
        let full = self.path(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, text).unwrap();
    }

    pub fn git(&self, args: &[&str]) -> String {
        self.vault.git(args)
    }

    pub fn head(&self) -> String {
        self.git(&["rev-parse", "HEAD"]).trim().to_owned()
    }

    pub fn git_ref(&self, name: &str) -> Option<String> {
        let out = self
            .vault
            .git_output(&["rev-parse", "--verify", "-q", name]);
        out.status
            .success()
            .then(|| String::from_utf8(out.stdout).unwrap().trim().to_owned())
    }

    /// Commits everything as a person.
    pub fn human_commit(&self, message: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--no-gpg-sign", "-m", message]);
        self.head()
    }

    pub fn db(&self, db: Db) -> Connection {
        self.core().storage().unwrap().open(db).unwrap()
    }

    pub fn ledger(&self, request_id: &str) -> Option<(String, String)> {
        self.db(Db::State)
            .query_row(
                "SELECT input_digest, commit_sha FROM request_ledger WHERE request_id = ?1",
                [request_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok()
    }

    pub fn indexed_commit(&self) -> String {
        sb_core::index::meta(&self.db(Db::Search), "indexed_commit")
            .unwrap()
            .unwrap_or_default()
    }
}

pub fn request(id: &str, changes: Vec<Change>) -> WriteRequest {
    WriteRequest {
        request_id: id.to_owned(),
        reason: format!("Test change {id}"),
        observed: None,
        sources: Vec::new(),
        changes,
    }
}

pub fn put(path: &str, revision: Option<String>, text: &str) -> Change {
    Change::Put {
        path: path.to_owned(),
        revision,
        text: text.to_owned(),
    }
}

pub fn note(title: &str, body: &str) -> String {
    format!("# {title}\n\nA short lead for {title}.\n\n[[PRINCIPAL]]\n\n## Details\n\n{body}\n")
}

pub fn committed(outcome: &Outcome) -> &sb_core::turn::CommittedReceipt {
    match outcome {
        Outcome::Committed(r) => r,
        Outcome::Refused(r) => panic!("refused: {:?} {} {:?}", r.code, r.detail, r.problems),
    }
}

pub fn refusal(outcome: &Outcome) -> &sb_core::turn::Refusal {
    match outcome {
        Outcome::Refused(r) => r,
        Outcome::Committed(r) => panic!("committed: {r:?}"),
    }
}
