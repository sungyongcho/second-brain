//! Canonical Vault paths and their place in the fixed layout.

use std::fmt;

use unicode_normalization::is_nfc;

use super::text::forbidden_in_names;
use super::types::{Area, FileKind, Role};
use crate::wording::quoted;

/// The root principles document.
pub const PRINCIPAL: &str = "PRINCIPAL.md";
/// The only root folder outside the areas that holds Vault documents.
pub const PRINCIPAL_PARTS: &str = "principal";

/// The wikilink delimiters: a name holding one cannot be linked (`[[a|b]]`, `[[a#b]]`,
/// `[[a^b]]`), Obsidian refuses them in note names, and a link rewrite could not spell it.
pub const LINK_DELIMITERS: [char; 5] = ['[', ']', '|', '#', '^'];
const RULE_FILES: [&str; 9] = [
    "shared",
    "plans",
    "Projects",
    "Accounts",
    "Deployments",
    "Devices",
    "Life",
    "Notes",
    "System",
];

/// A path that is not a canonical Vault path. `detail` names the fault; NFD paths are refused
/// with `not NFC` (normalize the name to Unicode NFC).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathSyntaxError {
    pub path: String,
    pub detail: String,
}

impl PathSyntaxError {
    fn new(path: &str, detail: impl Into<String>) -> PathSyntaxError {
        PathSyntaxError {
            path: path.to_owned(),
            detail: detail.into(),
        }
    }

    /// Whether the path was refused only because it is not NFC-normalized.
    pub fn is_not_nfc(&self) -> bool {
        self.detail == "not NFC"
    }
}

impl fmt::Display for PathSyntaxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", quoted(&self.path), self.detail)
    }
}

impl std::error::Error for PathSyntaxError {}

/// The place of a path: its kind, role and owner, from the path alone.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Place {
    pub path: String,
    pub kind: FileKind,
    pub role: Option<Role>,
    /// `Projects/<project>` or `System` for owned paths.
    pub owner_root: Option<String>,
}

impl Place {
    /// The project, device, account, or area to which the lexical index assigns this path.
    pub fn scope(&self) -> String {
        if let Some(root) = &self.owner_root {
            return root.clone();
        }
        let parts: Vec<_> = self.path.split('/').collect();
        match self.area() {
            Some(Area::Devices) if parts.len() > 2 => parts[..2].join("/"),
            Some(Area::Accounts) if self.role == Some(Role::Account) => parts[..4].join("/"),
            Some(area) => area.as_str().to_owned(),
            None => "root".to_owned(),
        }
    }

    /// The area of the path's first segment, when the path has more than one segment.
    pub fn area(&self) -> Option<Area> {
        area_of(&self.path)
    }

    /// The role, for a document.
    pub fn role(&self) -> Role {
        self.role.expect("a document place has a role")
    }

    /// The service segment of an account path.
    pub fn service(&self) -> Option<&str> {
        (self.role == Some(Role::Account)).then(|| self.path.split('/').nth(2).unwrap_or(""))
    }

    /// The identifier segment of an account path.
    pub fn identifier(&self) -> Option<&str> {
        (self.role == Some(Role::Account)).then(|| self.path.split('/').nth(3).unwrap_or(""))
    }

    /// The owner's hub path.
    pub fn hub_path(&self) -> Option<String> {
        self.owner_root.as_deref().map(hub_of)
    }
}

/// The hub path of the owner rooted at `root` (`Projects/<project>` or `System`).
pub fn hub_of(root: &str) -> String {
    let name = root.rsplit('/').next().unwrap_or(root);
    format!("{root}/{name}.md")
}

/// The area of a path's first segment (`None` for a single-segment path).
pub fn area_of(path: &str) -> Option<Area> {
    let (first, _) = path.split_once('/')?;
    Area::from_name(first)
}

/// Refuses a path that is not canonical: empty, absolute, with a backslash, a forbidden
/// character, not NFC, an empty, `.` or `..` segment, a hidden segment (one starting with `.`,
/// which the Vault walk never lists) or a wikilink delimiter (`[ ] | # ^`) in a segment.
pub fn check_syntax(path: &str) -> Result<(), PathSyntaxError> {
    if path.is_empty() {
        return Err(PathSyntaxError::new(path, "empty or not a string"));
    }
    if path.starts_with('/') || path.contains('\\') {
        return Err(PathSyntaxError::new(
            path,
            "absolute, or contains a backslash",
        ));
    }
    if let Some(c) = path.chars().find(|&c| forbidden_in_names(c)) {
        return Err(PathSyntaxError::new(
            path,
            format!("U+{:04X} is not allowed in a name", c as u32),
        ));
    }
    if !is_nfc(path) {
        return Err(PathSyntaxError::new(path, "not NFC"));
    }
    for part in path.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(PathSyntaxError::new(path, "empty, . or .. segment"));
        }
        if part.starts_with('.') {
            return Err(PathSyntaxError::new(
                path,
                format!("hidden segment {}", quoted(part)),
            ));
        }
        if let Some(c) = part.chars().find(|c| LINK_DELIMITERS.contains(c)) {
            return Err(PathSyntaxError::new(
                path,
                format!("the wikilink delimiter {c:?} is not allowed in a name"),
            ));
        }
    }
    Ok(())
}

fn is_log_name(name: &str) -> bool {
    let b = name.as_bytes();
    if b.len() < 15 || !name.ends_with(".md") {
        return false;
    }
    let date_ok = b[..10].iter().enumerate().all(|(i, c)| {
        if i == 4 || i == 7 {
            *c == b'-'
        } else {
            c.is_ascii_digit()
        }
    });
    date_ok && b[10] == b'-' && !name[11..name.len() - 3].is_empty()
}

/// The rule file that reserves this directory for its parts, and the remaining relative path.
pub(crate) fn part_location(path: &str) -> Option<(String, &str)> {
    if let Some((PRINCIPAL_PARTS, part)) = path.split_once('/') {
        return Some((PRINCIPAL.into(), part));
    }
    if let Some(rest) = path.strip_prefix("System/rules/") {
        let (folder, part) = rest.split_once('/')?;
        if folder == "owner" {
            return Some(("System/RULES.md".into(), part));
        }
        let stem = RULE_FILES
            .iter()
            .find(|stem| stem.to_ascii_lowercase() == folder)?;
        return Some((format!("System/rules/{stem}.md"), part));
    }
    let (project, rest) = path.strip_prefix("Projects/")?.split_once('/')?;
    let part = rest.strip_prefix("rules/")?;
    Some((format!("Projects/{project}/RULES.md"), part))
}

/// The flat parts directory of a rule file or one of its parts. System uses its rules folder for
/// shared, plan and area rules, so its owner rules have their own subdirectory.
pub(crate) fn parts_folder(parent: &str) -> String {
    if let Some((parent, _)) = part_location(parent) {
        return parts_folder(&parent);
    }
    if parent == "System/RULES.md" {
        return "System/rules/owner".into();
    }
    let stem = parent.strip_suffix(".md").expect("a rule document");
    match stem.rsplit_once('/') {
        Some((dir, name)) => format!("{dir}/{}", name.to_ascii_lowercase()),
        None => stem.to_ascii_lowercase(),
    }
}

pub(super) fn is_part_name(name: &str) -> bool {
    !name.contains('/') && name.ends_with(".md")
}

fn owner(parts: &[&str]) -> Option<(String, usize)> {
    match parts[0] {
        "Projects" if parts.len() > 2 => Some((format!("Projects/{}", parts[1]), 2)),
        "System" if parts.len() > 1 => Some(("System".to_owned(), 1)),
        _ => None,
    }
}

fn owned_role(root: &str, rest: &[&str]) -> Option<Role> {
    let name = root.rsplit('/').next().unwrap_or(root);
    match rest {
        [file] if *file == format!("{name}.md") => Some(Role::Hub),
        ["RULES.md"] => Some(Role::Rules),
        ["TODO.md"] => Some(Role::Todo),
        ["plans", plan, file] if *file == format!("{plan}.md") => Some(Role::Plan),
        ["plans", _, "slices", _] => Some(Role::Slice),
        ["logs", file] if is_log_name(file) => Some(Role::Log),
        ["rules", file]
            if root == "System"
                && file
                    .strip_suffix(".md")
                    .is_some_and(|stem| RULE_FILES.contains(&stem)) =>
        {
            Some(Role::Rules)
        }
        _ => None,
    }
}

/// The place of a path. A non-canonical path is a [`PathSyntaxError`].
pub fn place(path: &str) -> Result<Place, PathSyntaxError> {
    check_syntax(path)?;
    let path_owned = path.to_owned();
    if path == PRINCIPAL {
        return Ok(Place {
            path: path_owned,
            kind: FileKind::Document,
            role: Some(Role::Rules),
            owner_root: None,
        });
    }
    let parts: Vec<&str> = path.split('/').collect();
    if let Some((_, name)) = part_location(path) {
        let valid = is_part_name(name);
        return Ok(Place {
            path: path_owned,
            kind: if valid {
                FileKind::Document
            } else {
                FileKind::OutsideLayout
            },
            role: valid.then_some(Role::Rules),
            owner_root: owner(&parts).map(|(root, _)| root),
        });
    }
    if !path.ends_with(".md") || parts.len() == 1 {
        return Ok(Place {
            path: path_owned,
            kind: FileKind::NotDocument,
            role: None,
            owner_root: None,
        });
    }
    if Area::from_name(parts[0]).is_none() {
        return Ok(Place {
            path: path_owned,
            kind: FileKind::OutsideLayout,
            role: None,
            owner_root: None,
        });
    }
    let owned = owner(&parts);
    if let Some((root, skip)) = &owned
        && let Some(role) = owned_role(root, &parts[*skip..])
    {
        return Ok(Place {
            path: path_owned,
            kind: FileKind::Document,
            role: Some(role),
            owner_root: Some(root.clone()),
        });
    }
    if parts[0] == "Accounts" && parts.len() == 5 && parts[4] == "account.md" {
        return Ok(Place {
            path: path_owned,
            kind: FileKind::Document,
            role: Some(Role::Account),
            owner_root: None,
        });
    }
    Ok(Place {
        path: path_owned,
        kind: FileKind::Document,
        role: Some(Role::Note),
        owner_root: owned.map(|(root, _)| root),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn role(path: &str) -> Option<Role> {
        place(path).unwrap().role
    }

    #[test]
    fn roles_from_paths() {
        assert_eq!(role("PRINCIPAL.md"), Some(Role::Rules));
        assert_eq!(role("System/System.md"), Some(Role::Hub));
        assert_eq!(role("System/rules/Life.md"), Some(Role::Rules));
        assert_eq!(role("System/rules/other.md"), Some(Role::Note));
        assert_eq!(role("Projects/a/plans/p/p.md"), Some(Role::Plan));
        assert_eq!(role("Projects/a/plans/p/slices/s.md"), Some(Role::Slice));
        assert_eq!(role("Projects/a/logs/2026-01-02-x.md"), Some(Role::Log));
        assert_eq!(role("Projects/a/logs/2026-01-02-.md"), Some(Role::Note));
        assert_eq!(role("Accounts/a/b/c/account.md"), Some(Role::Account));
        assert_eq!(
            place("Elsewhere/a.md").unwrap().kind,
            FileKind::OutsideLayout
        );
        assert_eq!(place("README.md").unwrap().kind, FileKind::NotDocument);
    }

    #[test]
    fn rule_parts_have_one_parent_and_keep_its_owner() {
        for (path, parent) in [
            ("principal/authority.md", PRINCIPAL),
            (
                "System/rules/projects/metadata.md",
                "System/rules/Projects.md",
            ),
            ("System/rules/plans/order.md", "System/rules/plans.md"),
            ("System/rules/owner/work.md", "System/RULES.md"),
            ("Projects/a/rules/work.md", "Projects/a/RULES.md"),
        ] {
            assert_eq!(part_location(path).unwrap().0, parent);
            assert_eq!(parts_folder(parent), path.rsplit_once('/').unwrap().0);
            assert_eq!(parts_folder(path), parts_folder(parent));
            let part = place(path).unwrap();
            assert_eq!(part.role(), Role::Rules);
            assert_eq!(part.owner_root, place(parent).unwrap().owner_root);
        }
        for path in ["principal/overview.txt", "Projects/a/rules/nested/work.md"] {
            assert_eq!(place(path).unwrap().kind, FileKind::OutsideLayout);
        }
    }

    #[test]
    fn nfd_paths_name_nfc() {
        let err = place("Notes/cafe\u{301}.md").unwrap_err();
        assert!(err.is_not_nfc());
        assert_eq!(err.to_string(), "\"Notes/cafe\u{301}.md\": not NFC");
        assert!(place("Notes/caf\u{e9}.md").is_ok());
    }
}
