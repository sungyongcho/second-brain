//! `rules`: the rule documents that apply to a path, read live from disk, and the role card.
//!
//! For a document path the answer reads, in order, `PRINCIPAL.md`, `System/rules/shared.md`,
//! `System/rules/plans.md` (for a `todo`, `plan`, `slice` or `log`), `System/rules/<Area>.md`
//! (for a path under an area) and the owner's `RULES.md` (for an owned path). Every file but
//! the owner's `RULES.md` that is absent is marked as missing; the owner's is read only where
//! it exists. Each parent is followed by its listed parts. No Git call, index or lock is involved.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use indexmap::IndexMap;
use serde::Serialize;

use crate::config::Config;
use crate::documents::card::card_for;
use crate::documents::size::SizeLimits;
use crate::documents::{FileKind, PRINCIPAL, Role, load_header, place, rule_parts, text};
use crate::vault::{ReadError, Vault, revision};
use crate::view::QueryError;

/// Vault-wide shared rules.
pub const SHARED: &str = "System/rules/shared.md";
/// Plan lifecycle rules.
pub const PLANS: &str = "System/rules/plans.md";

/// A rule file shared by every target that references its path.
#[derive(Debug, PartialEq, Eq, Serialize)]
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

fn read_parent(vault: &Vault, path: &str) -> (RuleFile, Vec<String>) {
    let file = read_rule(vault, path);
    let RuleFile::Included { text, .. } = &file else {
        return (file, Vec::new());
    };
    let header = match load_header(text, text::split(text)) {
        Ok(header) => header,
        Err((detail, _)) => return (RuleFile::Unreadable { detail }, Vec::new()),
    };
    let parts = rule_parts::listed(path, &header);
    let status = match parts.problems.into_iter().next() {
        Some(problem) => RuleFile::Unreadable {
            detail: problem.detail,
        },
        None => file,
    };
    (status, parts.paths.into_iter().map(str::to_owned).collect())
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
    let known = known.iter().collect();
    let mut files = IndexMap::new();
    let mut continuations = HashMap::new();
    let mut targets = Vec::with_capacity(paths.len());
    for path in paths {
        let (role, parents, owner) = rule_paths(path)?;
        let mut applicable = Vec::new();
        for parent in parents.into_iter().chain(owner.iter().cloned()) {
            let parts = continuations.entry(parent.clone()).or_insert_with(|| {
                let (file, parts) = read_parent(&vault, &parent);
                if owner.as_ref() == Some(&parent) && file == RuleFile::Missing {
                    return Vec::new();
                }
                files.insert(parent.clone(), omit_known(file, &known));
                for part in &parts {
                    files.insert(part.clone(), omit_known(read_rule(&vault, part), &known));
                }
                parts
            });
            if files.contains_key(&parent) {
                applicable.push(parent);
                applicable.extend(parts.iter().cloned());
            }
        }
        targets.push(PathRules {
            path: path.clone(),
            role: role.as_str().into(),
            files: applicable,
            card: card_for(role, path, limits),
        });
    }
    Ok(RulesAnswer {
        paths: targets,
        files,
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
