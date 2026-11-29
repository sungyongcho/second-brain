//! A judged snapshot of the Vault working tree against Git `HEAD`.
//!
//! One walk lists the tree, every document is read through the safe reader, the readings are
//! judged as one corpus, and each read file is compared with its `HEAD` blob: `revision` is the
//! SHA-256 of the working-tree bytes, `head_revision` the SHA-256 of the `HEAD` bytes (`None`
//! when the path is untracked), and `committed` is `revision == head_revision`.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::documents::{Corpus, FileKind, JudgeRules, Reading, Source, place, survey_listing};
use crate::git::{GitError, Repo, Tree};
use crate::vault::{ReadError, Stat, Survey, Vault, VaultError, revision};

/// Why a snapshot was not taken.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error(transparent)]
    Vault(#[from] VaultError),
    #[error(transparent)]
    Git(#[from] GitError),
}

/// One read document file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileState {
    pub stat: Stat,
    pub revision: String,
    pub blob_id: String,
    pub head_revision: Option<String>,
}

impl FileState {
    /// Whether the working-tree bytes are the `HEAD` bytes.
    pub fn committed(&self) -> bool {
        self.head_revision.as_deref() == Some(self.revision.as_str())
    }
}

/// The Vault at one moment.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub survey: Survey,
    pub corpus: Corpus,
    pub head: String,
    pub head_tree: Tree,
    /// Every document read, by path.
    pub files: BTreeMap<String, FileState>,
    /// Documents that could not be read, with why.
    pub unreadable: BTreeMap<String, String>,
}

impl Snapshot {
    /// Walks, reads and judges the Vault.
    pub fn load(
        vault: &Vault,
        repo: &Repo,
        rules: Arc<JudgeRules>,
    ) -> Result<Snapshot, SnapshotError> {
        let head = repo.head()?;
        let head_tree = repo.tree(&head)?;
        let survey = vault.walk()?;
        let mut entries: Vec<(String, Source)> = Vec::new();
        let mut files = BTreeMap::new();
        let mut unreadable = BTreeMap::new();
        let mut differing: Vec<(String, String)> = Vec::new();
        for path in survey.files.keys() {
            let is_document = place(path).is_ok_and(|p| p.kind == FileKind::Document);
            if !is_document {
                entries.push((path.clone(), Source::Bytes(Vec::new())));
                continue;
            }
            match vault.read_settled(path) {
                Ok(read) => {
                    let blob_id = repo.blob_id(&read.data);
                    let rev = revision(&read.data);
                    let head_revision = match head_tree.get(path) {
                        None => None,
                        Some(e) if e.oid == blob_id => Some(rev.clone()),
                        Some(e) => {
                            differing.push((path.clone(), e.oid.clone()));
                            None
                        }
                    };
                    files.insert(
                        path.clone(),
                        FileState {
                            stat: read.stat,
                            revision: rev,
                            blob_id,
                            head_revision,
                        },
                    );
                    entries.push((path.clone(), Source::Bytes(read.data)));
                }
                Err(ReadError::Absent) => {}
                Err(e) => {
                    let detail = e.detail(path);
                    unreadable.insert(path.clone(), detail.clone());
                    entries.push((path.clone(), Source::Unreadable(detail)));
                }
            }
        }
        for (path, why) in &survey.skipped {
            if place(path).is_ok_and(|p| p.kind == FileKind::Document) {
                let detail = why.detail(path);
                unreadable.insert(path.clone(), detail.clone());
                entries.push((path.clone(), Source::Unreadable(detail)));
            }
        }
        if !differing.is_empty() {
            let oids: Vec<String> = differing.iter().map(|(_, oid)| oid.clone()).collect();
            for ((path, _), data) in differing.iter().zip(repo.cat_objects(&oids)?) {
                if let (Some(state), Some(data)) = (files.get_mut(path), data) {
                    state.head_revision = Some(revision(&data));
                }
            }
        }
        // Git's own names count when two spellings are compared: a name a person changed only
        // by case is still in `HEAD` under the old spelling, also where Git cannot see it.
        let tracked = head_tree.keys().cloned().collect();
        let corpus = survey_listing(
            entries,
            survey.closed(),
            survey.hidden.clone(),
            tracked,
            rules,
        );
        Ok(Snapshot {
            survey,
            corpus,
            head,
            head_tree,
            files,
            unreadable,
        })
    }

    /// The SHA-256 revision of the working-tree bytes at a path (`None` when absent or unread).
    pub fn revision(&self, path: &str) -> Option<&str> {
        self.files.get(path).map(|f| f.revision.as_str())
    }

    /// Why a path cannot be read or written: a skipped entry, an unreadable file, or a path under
    /// a skipped directory.
    pub fn blocked(&self, path: &str) -> Option<String> {
        if let Some(detail) = self.unreadable.get(path) {
            return Some(detail.clone());
        }
        if self.survey.hidden.contains(path) {
            return Some(format!("{path} is a hidden entry"));
        }
        self.survey.blocked(path).map(|(at, why)| why.detail(&at))
    }

    /// The reading at a path.
    pub fn reading(&self, path: &str) -> Option<&Reading> {
        self.corpus.reading(path)
    }

    /// Whether the working tree holds exactly the `HEAD` state of `path` (present with the
    /// same bytes, or absent from both).
    pub fn matches_head(&self, path: &str) -> bool {
        match (self.files.get(path), self.head_tree.get(path)) {
            (Some(f), Some(_)) => f.committed(),
            (None, None) => !self.survey.files.contains_key(path) && self.blocked(path).is_none(),
            _ => false,
        }
    }
}
