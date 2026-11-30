//! `rules`: the rule documents that apply to a path, read live from disk, and the role card.
//!
//! For a document path the answer reads, in order, `PRINCIPAL.md`, `System/rules/shared.md`,
//! `System/rules/plans.md` (for a `todo`, `plan`, `slice` or `log`), `System/rules/<Area>.md`
//! (for a path under an area) and the owner's `RULES.md` (for an owned path). Every file but
//! the owner's `RULES.md` that is absent is marked as missing; the owner's is read only where
//! it exists. No Git call, no index and no lock is involved.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use serde::Serialize;

use crate::config::Config;
use crate::documents::card::card_for;
use crate::documents::{FileKind, PRINCIPAL, Role, place};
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
    pub files: BTreeMap<String, RuleFile>,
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
    rules_with(
        &config.vault_path,
        config.soft_doc_chars,
        config.max_doc_chars,
        paths,
        known,
    )
}

fn read_rule(vault: &Vault, path: &str, known: &HashSet<&String>) -> RuleFile {
    match vault.read(path) {
        Ok(read) => match String::from_utf8(read.data) {
            Ok(text) => {
                let revision = revision(text.as_bytes());
                if known.contains(&revision) {
                    RuleFile::Omitted { revision }
                } else {
                    RuleFile::Included { revision, text }
                }
            }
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

/// Read each candidate once, including absent optional owner rules.
pub fn rules_with(
    vault_path: &Path,
    soft_doc_chars: usize,
    max_doc_chars: usize,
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
    let mut files = BTreeMap::new();
    let mut absent_owners = HashSet::new();
    let mut targets = Vec::with_capacity(paths.len());
    for path in paths {
        let (role, mut applicable, owner) = rule_paths(path)?;
        for rule in &applicable {
            files
                .entry(rule.clone())
                .or_insert_with(|| read_rule(&vault, rule, &known));
        }
        if let Some(owner) = owner
            && !absent_owners.contains(&owner)
        {
            match files
                .entry(owner.clone())
                .or_insert_with(|| read_rule(&vault, &owner, &known))
            {
                RuleFile::Missing => {
                    files.remove(&owner);
                    absent_owners.insert(owner);
                }
                _ => applicable.push(owner),
            }
        }
        targets.push(PathRules {
            path: path.clone(),
            role: role.as_str().into(),
            files: applicable,
            card: card_for(role, path, soft_doc_chars, max_doc_chars),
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
