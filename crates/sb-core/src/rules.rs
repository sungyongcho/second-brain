//! `rules`: the rule documents that apply to a path, read live from disk, and the role card.
//!
//! For a document path the answer reads, in order, `PRINCIPAL.md`, `System/rules/shared.md`,
//! `System/rules/plans.md` (for a `todo`, `plan`, `slice` or `log`), `System/rules/<Area>.md`
//! (for a path under an area) and the owner's `RULES.md` (for an owned path). Every file but
//! the owner's `RULES.md` that is absent is named in `missing`; the owner's is read only where
//! it exists. No Git call, no index and no lock is involved.

use std::path::Path;

use serde::Serialize;

use crate::config::Config;
use crate::documents::card::card;
use crate::documents::{FileKind, PRINCIPAL, Role, place};
use crate::vault::{ReadError, Vault, revision};
use crate::view::QueryError;

/// Vault-wide shared rules.
pub const SHARED: &str = "System/rules/shared.md";
/// Plan lifecycle rules.
pub const PLANS: &str = "System/rules/plans.md";

/// One rule document as read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RuleFile {
    pub path: String,
    pub revision: String,
    pub text: String,
}

/// A rule document that exists but cannot be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Unread {
    pub path: String,
    pub detail: String,
}

/// The answer of `rules`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RulesAnswer {
    pub path: String,
    pub role: String,
    pub files: Vec<RuleFile>,
    pub missing: Vec<String>,
    pub unreadable: Vec<Unread>,
    pub card: String,
}

/// The rule paths a document path's answer reads, and its owner's `RULES.md`, if any.
pub fn rule_paths(path: &str) -> Result<(Vec<String>, Option<String>), QueryError> {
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
    Ok((unique, owner))
}

/// `rules` for a path of the Vault a configuration names.
pub fn rules(config: &Config, path: &str) -> Result<RulesAnswer, QueryError> {
    rules_with(
        &config.vault_path,
        config.soft_doc_chars,
        config.max_doc_chars,
        path,
    )
}

/// `rules` for a path of the Vault at `vault_path`.
pub fn rules_with(
    vault_path: &Path,
    soft_doc_chars: usize,
    max_doc_chars: usize,
    path: &str,
) -> Result<RulesAnswer, QueryError> {
    let (paths, owner) = rule_paths(path)?;
    let vault = Vault::open(vault_path)?;
    let mut files = Vec::new();
    let mut missing = Vec::new();
    let mut unreadable = Vec::new();
    let candidates = paths
        .into_iter()
        .map(|p| (p, true))
        .chain(owner.map(|o| (o, false)));
    for (rule, required) in candidates {
        match vault.read(&rule) {
            Ok(read) => match String::from_utf8(read.data) {
                Ok(text) => files.push(RuleFile {
                    revision: revision(text.as_bytes()),
                    path: rule,
                    text,
                }),
                Err(_) => unreadable.push(Unread {
                    detail: format!("{rule} is not UTF-8 text"),
                    path: rule,
                }),
            },
            Err(ReadError::Absent) => {
                if required {
                    missing.push(rule);
                }
            }
            Err(e) => unreadable.push(Unread {
                detail: e.detail(&rule),
                path: rule,
            }),
        }
    }
    let role = place(path)
        .map_err(|e| QueryError::InvalidPath(e.to_string()))?
        .role();
    Ok(RulesAnswer {
        path: path.to_owned(),
        role: role.as_str().to_owned(),
        files,
        missing,
        unreadable,
        card: card(role, soft_doc_chars, max_doc_chars),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_by_role_and_owner() {
        let (p, o) = rule_paths("Projects/acme/plans/p/slices/s.md").unwrap();
        assert_eq!(
            p,
            ["PRINCIPAL.md", SHARED, PLANS, "System/rules/Projects.md"]
        );
        assert_eq!(o.as_deref(), Some("Projects/acme/RULES.md"));
        let (p, o) = rule_paths("Notes/a.md").unwrap();
        assert_eq!(p, ["PRINCIPAL.md", SHARED, "System/rules/Notes.md"]);
        assert_eq!(o, None);
        let (p, o) = rule_paths("PRINCIPAL.md").unwrap();
        assert_eq!(p, ["PRINCIPAL.md", SHARED]);
        assert_eq!(o, None);
        let (p, o) = rule_paths("System/RULES.md").unwrap();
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
