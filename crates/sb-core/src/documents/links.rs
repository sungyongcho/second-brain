//! Link resolution and rewriting.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use regex::Regex;

use super::markdown::Link;
use super::path::place;
use super::types::{Code, FileKind, Problem};
use super::yaml::{Style, Value};
use crate::wording::{json_escape, strip};

/// The extension of an Obsidian Bases file, a link target that keeps its extension.
pub const BASE_EXTENSION: &str = ".base";
const WRITTEN_EXTENSIONS: [&str; 2] = [".md", BASE_EXTENSION];

static VALUE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[\[([^\[\]|#]+)(?:\|[^\[\]]*)?\]\]$").expect("value regex"));

/// Why a link does not resolve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Reason {
    Missing,
    NotFullPath,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Missing => "missing",
            Reason::NotFullPath => "not_full_path",
        }
    }
}

fn written(target: &str) -> String {
    if WRITTEN_EXTENSIONS.iter().any(|e| target.ends_with(e)) {
        target.to_owned()
    } else {
        format!("{target}.md")
    }
}

/// The Vault path a full-path target names (`.md` added unless it ends in `.md` or `.base`):
/// a document or a target under an area.
pub fn path_of(target: &str) -> Option<String> {
    let found = place(&written(target)).ok()?;
    (found.kind == FileKind::Document || found.area().is_some()).then_some(found.path)
}

fn at_root(target: &str) -> Option<String> {
    let name = written(target);
    if name.contains('/') {
        return None;
    }
    place(&name).ok().map(|p| p.path)
}

/// Resolves a target against the listed paths: a root-level name resolves only when listed.
pub fn resolve(target: &str, listed: &BTreeSet<String>) -> (Option<String>, Option<Reason>) {
    let mut path = path_of(target);
    if path.is_none()
        && let Some(root) = at_root(target)
        && listed.contains(&root)
    {
        path = Some(root);
    }
    let reason = match &path {
        None => Some(Reason::NotFullPath),
        Some(p) if listed.contains(p) => None,
        Some(_) => Some(Reason::Missing),
    };
    (path, reason)
}

/// One link of a source, resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
    pub source: String,
    pub ordinal: usize,
    pub place: Option<String>,
    pub line: usize,
    pub target: Option<String>,
    pub anchor: Option<String>,
    pub embed: bool,
    /// The canonical path (the source itself for a self-anchor), also when it is missing.
    pub path: Option<String>,
    pub reason: Option<Reason>,
}

impl Edge {
    /// The path, only when it resolves.
    pub fn resolved(&self) -> Option<&str> {
        if self.reason.is_none() {
            self.path.as_deref()
        } else {
            None
        }
    }
}

/// The edges of a source's links.
pub fn edges(source: &str, links: &[Link], listed: &BTreeSet<String>) -> Vec<Edge> {
    links
        .iter()
        .enumerate()
        .map(|(ordinal, link)| {
            let (path, reason) = match &link.target {
                None => (Some(source.to_owned()), None),
                Some(target) => resolve(target, listed),
            };
            Edge {
                source: source.to_owned(),
                ordinal,
                place: link.place.clone(),
                line: link.line,
                target: link.target.clone(),
                anchor: link.anchor.clone(),
                embed: link.embed,
                path,
                reason,
            }
        })
        .collect()
}

/// The path a target names, full or at the root.
pub fn named(target: &str) -> Option<String> {
    path_of(target).or_else(|| at_root(target))
}

/// The paths the links name.
pub fn targets(links: &[Link]) -> BTreeSet<String> {
    links
        .iter()
        .filter_map(|l| l.target.as_deref().and_then(named))
        .collect()
}

/// The document path of a frontmatter value written as one full-path wikilink.
pub fn value_path(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    let found = VALUE.captures(strip(text))?;
    let path = path_of(strip(&found[1]))?;
    (place(&path).ok()?.kind == FileKind::Document).then_some(path)
}

/// The target a link to a moved document is rewritten to: the new path, without `.md` unless the
/// target was written with its extension.
pub(crate) fn rewritten_target(new: &str, target: &str) -> String {
    if WRITTEN_EXTENSIONS.iter().any(|e| target.ends_with(e)) {
        new.to_owned()
    } else {
        new.strip_suffix(".md").unwrap_or(new).to_owned()
    }
}

fn quoted(text: &str, style: Option<Style>) -> String {
    match style {
        Some(Style::SingleQuoted) => text.replace('\'', "''"),
        Some(Style::DoubleQuoted) => json_escape(text),
        _ => text.to_owned(),
    }
}

/// Rewrites every link of `text` to a moved path, in place. A frontmatter link without a span
/// is `link_unrewritable`.
pub fn rewrite(
    source: &str,
    text: &str,
    moved: &BTreeMap<String, String>,
    links: &[Link],
) -> (String, Vec<Problem>) {
    let mut found: Vec<((usize, usize), String)> = Vec::new();
    let mut unrewritable = Vec::new();
    for link in links {
        let Some(target) = &link.target else { continue };
        let Some(new) = path_of(target).and_then(|p| moved.get(&p)) else {
            continue;
        };
        let Some(span) = link.span else {
            let place = link.place.clone().unwrap_or_else(|| "None".to_owned());
            unrewritable.push(
                Problem::new(
                    Code::LinkUnrewritable,
                    source,
                    format!(
                        "a link in the property {place} to {target} is folded across lines or written \
                         with an escape, so step 5 cannot rewrite it in place; write it on one line \
                         without an escape"
                    ),
                )
                .at(Some(link.line))
                .field_opt(link.place.clone())
                .constraint(target.clone()),
            );
            continue;
        };
        found.push((span, quoted(&rewritten_target(new, target), link.style)));
    }
    found.sort_by(|a, b| b.cmp(a));
    let mut out = text.to_owned();
    for ((start, end), written) in found {
        out.replace_range(start..end, &written);
    }
    (out, unrewritable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_of_targets() {
        assert_eq!(path_of("Notes/a").as_deref(), Some("Notes/a.md"));
        assert_eq!(path_of("PRINCIPAL").as_deref(), Some("PRINCIPAL.md"));
        assert_eq!(path_of("Notes/x.base").as_deref(), Some("Notes/x.base"));
        assert_eq!(path_of("a"), None);
        assert_eq!(path_of("Elsewhere/a"), None);
        let listed: BTreeSet<String> = ["README.md".to_owned()].into();
        assert_eq!(resolve("README", &listed), (Some("README.md".into()), None));
        assert_eq!(resolve("other", &listed), (None, Some(Reason::NotFullPath)));
        assert_eq!(
            resolve("Notes/gone", &listed),
            (Some("Notes/gone.md".into()), Some(Reason::Missing))
        );
    }

    #[test]
    fn value_paths() {
        let v = |s: &str| value_path(&Value::Str(s.into()));
        assert_eq!(v(" [[Notes/a|A]] ").as_deref(), Some("Notes/a.md"));
        assert_eq!(v("[[Notes/a#H]]"), None);
        assert_eq!(v("[[Notes/x.base]]"), None);
        assert_eq!(value_path(&Value::Int(1)), None);
    }

    #[test]
    fn rewrites_in_place() {
        let text = "---\nsee: '[[Notes/it''s]]'\n---\n# T\n\nL [[Notes/it's|x]] [[Notes/b]].\n";
        let links = super::super::link_occurrences(text);
        let moved: BTreeMap<String, String> =
            [("Notes/it's.md".to_owned(), "Notes/it's new.md".to_owned())].into();
        let (out, problems) = rewrite("Notes/s.md", text, &moved, &links);
        assert!(problems.is_empty());
        assert_eq!(
            out,
            "---\nsee: '[[Notes/it''s new]]'\n---\n# T\n\nL [[Notes/it's new|x]] [[Notes/b]].\n"
        );
    }
}
