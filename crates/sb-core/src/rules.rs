//! `rules`: the rule documents that apply to a path, read live from disk, and the role card.
//!
//! For a document path the answer reads, in order, `PRINCIPAL.md`, `System/rules/shared.md`,
//! `System/rules/plans.md` (for a `todo`, `plan`, `slice` or `log`), `System/rules/<Area>.md`
//! (for a path under an area) and the owner's `RULES.md` (for an owned path). Every file but
//! the owner's `RULES.md` that is absent is marked as missing; the owner's is read only where
//! it exists. Each parent is followed by its listed parts. A part whose `roles` property leaves out
//! the document's role is named and not sent. No Git call, index or lock is involved.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use indexmap::IndexMap;
use serde::Serialize;

use crate::config::Config;
use crate::documents::card::card_for;
use crate::documents::rule_parts::{self, Serves};
use crate::documents::size::SizeLimits;
use crate::documents::yaml::Value;
use crate::documents::{FileKind, PRINCIPAL, Role, load_header, place, text};
use crate::vault::{ReadError, Vault, revision};
use crate::view::QueryError;

/// Vault-wide shared rules.
pub const SHARED: &str = "System/rules/shared.md";
/// Plan lifecycle rules.
pub const PLANS: &str = "System/rules/plans.md";

/// A rule file shared by every target that references its path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RuleFile {
    Included { revision: String, text: String },
    Omitted { revision: String },
    Missing,
    Unreadable { detail: String },
}

#[derive(Debug, Serialize)]
pub struct PathRules {
    pub path: String,
    pub role: String,
    pub files: Vec<String>,
    pub card: String,
}

#[derive(Debug, Serialize)]
pub struct RulesAnswer {
    pub paths: Vec<PathRules>,
    pub files: IndexMap<String, RuleFile>,
    /// The listed parts that serve other document roles than the asked ones.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<String>,
}

/// A rule file and what follows it, read once for every target.
struct Parent {
    file: RuleFile,
    parts: Vec<(String, RuleFile, Serves)>,
}

/// The rule paths a document path's answer reads, and its owner's `RULES.md`, if any.
fn rule_paths(path: &str) -> Result<(Role, Vec<String>, Option<String>), QueryError> {
    let pl = place(path).map_err(|e| QueryError::InvalidPath(e.to_string()))?;
    if pl.kind != FileKind::Document {
        return Err(QueryError::InvalidPath(format!(
            "{path} is not a Vault document ({})",
            pl.kind.as_str()
        )));
    }
    let mut paths = vec![PRINCIPAL.to_owned(), SHARED.to_owned()];
    if matches!(pl.role(), Role::Todo | Role::Plan | Role::Slice | Role::Log) {
        paths.push(PLANS.to_owned());
    }
    if let Some(area) = pl.area() {
        paths.push(format!("System/rules/{}.md", area.as_str()));
    }
    let mut unique = Vec::new();
    for p in paths {
        if !unique.contains(&p) {
            unique.push(p);
        }
    }
    let owner = pl
        .owner_root
        .as_ref()
        .map(|root| format!("{root}/RULES.md"))
        .filter(|o| !unique.contains(o));
    Ok((pl.role(), unique, owner))
}

/// Resolve one batch using the configured Vault and role card limits.
pub fn rules(
    config: &Config,
    paths: &[String],
    known: &[String],
) -> Result<RulesAnswer, QueryError> {
    rules_with_limits(
        &config.vault_path,
        SizeLimits::new(
            config.soft_doc_chars,
            config.max_doc_chars,
            config.grace_doc_chars,
        ),
        paths,
        known,
    )
}

fn read_rule(vault: &Vault, path: &str) -> RuleFile {
    match vault.read(path) {
        Ok(read) => match String::from_utf8(read.data) {
            Ok(text) => RuleFile::Included {
                revision: revision(text.as_bytes()),
                text,
            },
            Err(_) => RuleFile::Unreadable {
                detail: format!("{path} is not UTF-8 text"),
            },
        },
        Err(ReadError::Absent) => RuleFile::Missing,
        Err(e) => RuleFile::Unreadable {
            detail: e.detail(path),
        },
    }
}

fn omit_known(file: RuleFile, known: &HashSet<&String>) -> RuleFile {
    match file {
        RuleFile::Included { revision, .. } if known.contains(&revision) => {
            RuleFile::Omitted { revision }
        }
        other => other,
    }
}

fn header_of(file: &RuleFile) -> Result<Option<Value>, String> {
    let RuleFile::Included { text, .. } = file else {
        return Ok(None);
    };
    load_header(text, text::split(text))
        .map(Some)
        .map_err(|(detail, _)| detail)
}

fn read_parent(vault: &Vault, path: &str) -> Parent {
    let file = read_rule(vault, path);
    let header = match header_of(&file) {
        Ok(Some(header)) => header,
        Ok(None) => {
            return Parent {
                file,
                parts: Vec::new(),
            };
        }
        Err(detail) => {
            return Parent {
                file: RuleFile::Unreadable { detail },
                parts: Vec::new(),
            };
        }
    };
    let listed = rule_parts::listed(path, &header);
    let file = match listed.problems.into_iter().next() {
        Some(problem) => RuleFile::Unreadable {
            detail: problem.detail,
        },
        None => file,
    };
    let parts = listed
        .paths
        .into_iter()
        .map(|part| {
            let file = read_rule(vault, part);
            // A part whose properties cannot be read serves everyone, as its text is sent whole.
            let header = header_of(&file).ok().flatten();
            let serves = header.map(|h| rule_parts::serves(part, &h));
            (part.to_owned(), file, serves.unwrap_or_default())
        })
        .collect();
    Parent { file, parts }
}

/// Read each candidate once, including absent optional owner rules.
pub fn rules_with(
    vault_path: &Path,
    soft_doc_chars: usize,
    max_doc_chars: usize,
    paths: &[String],
    known: &[String],
) -> Result<RulesAnswer, QueryError> {
    rules_with_limits(
        vault_path,
        SizeLimits::new(soft_doc_chars, max_doc_chars, None),
        paths,
        known,
    )
}

fn rules_with_limits(
    vault_path: &Path,
    limits: SizeLimits,
    paths: &[String],
    known: &[String],
) -> Result<RulesAnswer, QueryError> {
    if paths.is_empty() {
        return Err(QueryError::InvalidPath(
            "rules needs at least one path".into(),
        ));
    }
    let vault = Vault::open(vault_path)?;
    let known: HashSet<&String> = known.iter().collect();
    let mut read: BTreeMap<String, Parent> = BTreeMap::new();
    let mut files: IndexMap<String, RuleFile> = IndexMap::new();
    let mut targets = Vec::with_capacity(paths.len());
    for path in paths {
        let (role, parents, owner) = rule_paths(path)?;
        let mut applicable = Vec::new();
        for parent in parents.into_iter().chain(owner.iter().cloned()) {
            let found = read
                .entry(parent.clone())
                .or_insert_with(|| read_parent(&vault, &parent));
            if owner.as_ref() == Some(&parent) && found.file == RuleFile::Missing {
                continue;
            }
            let serving = found
                .parts
                .iter()
                .filter(|(_, _, serves)| serves.applies_to(role))
                .map(|(part, file, _)| (part, file));
            for (name, file) in std::iter::once((&parent, &found.file)).chain(serving) {
                applicable.push(name.clone());
                if !files.contains_key(name) {
                    files.insert(name.clone(), omit_known(file.clone(), &known));
                }
            }
        }
        targets.push(PathRules {
            path: path.clone(),
            role: role.as_str().into(),
            files: applicable,
            card: card_for(role, path, limits),
        });
    }
    let left_out = read
        .values()
        .flat_map(|parent| &parent.parts)
        .map(|(part, ..)| part.clone())
        .filter(|part| !files.contains_key(part))
        .collect();
    Ok(RulesAnswer {
        paths: targets,
        files,
        left_out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_by_role_and_owner() {
        let (_, p, o) = rule_paths("Projects/acme/plans/p/slices/s.md").unwrap();
        assert_eq!(
            p,
            ["PRINCIPAL.md", SHARED, PLANS, "System/rules/Projects.md"]
        );
        assert_eq!(o.as_deref(), Some("Projects/acme/RULES.md"));
        let (_, p, o) = rule_paths("Notes/a.md").unwrap();
        assert_eq!(p, ["PRINCIPAL.md", SHARED, "System/rules/Notes.md"]);
        assert_eq!(o, None);
        let (_, p, o) = rule_paths("PRINCIPAL.md").unwrap();
        assert_eq!(p, ["PRINCIPAL.md", SHARED]);
        assert_eq!(o, None);
        let (_, p, o) = rule_paths("System/RULES.md").unwrap();
        assert_eq!(p, ["PRINCIPAL.md", SHARED, "System/rules/System.md"]);
        assert_eq!(o.as_deref(), Some("System/RULES.md"));
        assert!(matches!(
            rule_paths("Stray/a.md"),
            Err(QueryError::InvalidPath(_))
        ));
        assert!(matches!(
            rule_paths("Notes/a.png"),
            Err(QueryError::InvalidPath(_))
        ));
    }
}
