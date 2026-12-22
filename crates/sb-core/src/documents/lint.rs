//! The judge of one document: by itself ([`document_problems`]) and against the corpus
//! ([`corpus_problems`]).

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;

use super::corpus::Corpus;
use super::links::{self, Reason};
use super::markdown::is_blank;
use super::path::{Place, place};
use super::roles::{self, FIELD_NAMES, Field, JudgeRules, LEAD_MAX_CHARS, PERSON_STATUS, Shape};
use super::text::read_text;
use super::types::{Code, Effect, FileKind, Problem, Role, SliceState};
use super::yaml::Value;
use super::{Document, Reading, reading};
use crate::wording::{strip, thousands};

const STATUS: [&str; 5] = ["planned", "active", "paused", "completed", "cancelled"];

/// The roles of plan work.
pub const PLAN_WORK: [Role; 3] = [Role::Todo, Role::Plan, Role::Slice];

/// `size_exceeded` when a text is longer than `max` Unicode scalar values.
pub fn size_problem(path: &str, text: &str, max: usize) -> Option<Problem> {
    measured_size_problem(path, text.chars().count(), max)
}

pub(crate) fn measured_size_problem(path: &str, chars: usize, max: usize) -> Option<Problem> {
    (chars > max).then(|| {
        Problem::new(
            Code::SizeExceeded,
            path,
            format!("{} characters, over {}", thousands(chars), thousands(max)),
        )
        .quantity(chars)
    })
}

fn texts(value: &Value) -> bool {
    value
        .items()
        .iter()
        .all(|item| item.as_str().is_some_and(|s| !strip(s).is_empty()))
}

/// Why a value is not of the field's shape, `None` when it is.
pub fn shaped(field: &Field, value: &Value) -> Option<String> {
    let shape = field.shape;
    let not = || Some(format!("{} is not {}", value.shown(), shape.text()));
    let bad_link = |values: Vec<&Value>| {
        values
            .into_iter()
            .find(|item| links::value_path(item).is_none())
            .map(|item| format!("{} is not a full-path wikilink", item.shown()))
    };
    match shape {
        Shape::Status => match value {
            Value::Null => None,
            Value::Str(s) if STATUS.contains(&s.as_str()) => None,
            _ => not(),
        },
        Shape::State => match value.as_str().and_then(SliceState::from_name) {
            Some(_) => None,
            None => not(),
        },
        Shape::Observed => {
            if roles::observed(value) {
                None
            } else {
                not()
            }
        }
        Shape::Text => {
            if super::size::nonempty_text(value).is_some() {
                None
            } else {
                not()
            }
        }
        Shape::TextOrTexts => {
            if matches!(value, Value::Null)
                || (texts(value) && !matches!(value, Value::Seq(v) if v.is_empty()))
            {
                None
            } else {
                not()
            }
        }
        Shape::LinkOrLinks => match value {
            Value::Null => None,
            other => bad_link(other.items()),
        },
        Shape::Links => match value {
            Value::Null => None,
            Value::Seq(items) => bad_link(items.iter().collect()),
            _ => not(),
        },
        Shape::Repositories => match value {
            Value::Null => None,
            Value::Seq(items)
                if items.iter().all(|e| {
                    matches!(e, Value::Map(_)) && e.get("local").and_then(Value::as_str).is_some()
                }) =>
            {
                None
            }
            _ => not(),
        },
    }
}

/// A hub's Git roots as written, when its `repositories` field is of its shape.
pub fn repositories(doc: &Document) -> Vec<String> {
    if doc.role() != Role::Hub {
        return Vec::new();
    }
    let field = roles::model(Role::Hub)
        .field("repositories")
        .expect("hub field");
    let Some(value) = doc.field("repositories") else {
        return Vec::new();
    };
    if shaped(field, value).is_some() {
        return Vec::new();
    }
    match value {
        Value::Seq(items) => items
            .iter()
            .filter_map(|e| e.get("local").and_then(Value::as_str).map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    }
}

fn owned(role: Role) -> String {
    let names: Vec<&str> = roles::model(role).fields.iter().map(|f| f.name).collect();
    if names.is_empty() {
        "no field".to_owned()
    } else {
        names.join(", ")
    }
}

fn fields(doc: &Document) -> Vec<Problem> {
    let (model, path, role) = (roles::model(doc.role()), doc.path(), doc.role());
    let mut found = Vec::new();
    for name in FIELD_NAMES {
        if doc.field(name).is_none() || model.field(name).is_some() {
            continue;
        }
        if name == "status" && PERSON_STATUS.contains(&role) {
            continue;
        }
        found.push(
            Problem::new(
                Code::FieldMisplaced,
                path,
                format!(
                    "{name} is no field of a {role}; a {role} holds {}",
                    owned(role)
                ),
            )
            .field(name),
        );
    }
    for field in model.fields {
        let Some(value) = doc.field(field.name) else {
            if field.required {
                found.push(
                    Problem::new(
                        Code::FieldMissing,
                        path,
                        format!("{} is required: {}", field.name, field.shape.text()),
                    )
                    .field(field.name),
                );
            }
            continue;
        };
        if let Some(why) = shaped(field, value) {
            found.push(
                Problem::new(Code::FieldInvalid, path, format!("{}: {why}", field.name))
                    .field(field.name),
            );
        }
    }
    for root in repositories(doc) {
        if !root.starts_with('/') {
            found.push(
                Problem::new(
                    Code::RepositoryNotAbsolute,
                    path,
                    format!(
                        "repositories: {} is not an absolute path; a repository requires an absolute Git root",
                        crate::wording::quoted(&root)
                    ),
                )
                .field("repositories")
                .constraint(root),
            );
        }
    }
    found
}

/// The paragraph right under the title, stripped, or `None` when the first block under it is no
/// paragraph.
pub fn lead(doc: &Document) -> Option<String> {
    let body = &doc.body;
    let title = body.title()?;
    let first = body.lines[title.index + 1..]
        .iter()
        .find(|l| !is_blank(l.text(&doc.text)))?;
    let paragraph = body.paragraphs.iter().find(|p| p.start == first.start)?;
    Some(strip(&doc.text[paragraph.start..paragraph.end]).to_owned())
}

fn body_problems(doc: &Document) -> Vec<Problem> {
    let (path, body, role) = (doc.path(), &doc.body, doc.role());
    let Some(title) = body.title() else {
        return vec![Problem::new(
            Code::TitleMissing,
            path,
            "the first non-blank body line is not the only H1",
        )];
    };
    let mut found = Vec::new();
    match lead(doc) {
        None => found.push(
            Problem::new(
                Code::LeadMissing,
                path,
                format!(
                    "a lead paragraph of at most {LEAD_MAX_CHARS} characters saying what the document \
                     holds is required right under the title"
                ),
            )
            .at(Some(title.line)),
        ),
        Some(text) => {
            let chars = text.chars().count();
            if chars > LEAD_MAX_CHARS {
                found.push(
                    Problem::new(
                        Code::LeadTooLong,
                        path,
                        format!("the lead paragraph has {chars} characters, over {LEAD_MAX_CHARS}"),
                    )
                    .at(Some(title.line + 1))
                    .quantity(chars),
                );
            }
        }
    }
    let names: BTreeSet<&str> = body.sections().map(|h| h.text.as_str()).collect();
    let model = roles::model(role);
    let mut required: Vec<&str> = model.sections.to_vec();
    if !matches!(doc.state(), None | Some(SliceState::Planned)) {
        required.extend(model.sections_after_planning);
    }
    for name in required {
        if !names.contains(name) {
            found.push(
                Problem::new(
                    Code::SectionMissing,
                    path,
                    format!("## {name} is required in a {role}"),
                )
                .constraint(name),
            );
        }
    }
    found
}

static SCHEME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9+.\-]*:").expect("scheme regex"));

/// Percent-decoding: an invalid escape stays as written, and the decoded bytes read as UTF-8
/// with U+FFFD in place of an invalid sequence.
fn percent_decode(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && b[i + 1].is_ascii_hexdigit()
            && b[i + 2].is_ascii_hexdigit()
        {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).expect("ascii");
            out.push(u8::from_str_radix(hex, 16).expect("hex"));
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `posixpath.normpath` of a relative path.
fn normpath(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|p| *p != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    match (absolute, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".to_owned(),
        (false, false) => joined,
    }
}

fn dirname(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(d, _)| d)
}

fn reaches_vault_document(folder: &str, destination: &str) -> bool {
    let cut = destination.split('#').next().unwrap_or("");
    let cut = cut.split('?').next().unwrap_or("");
    let path = percent_decode(cut);
    if SCHEME.is_match(&path) || path.starts_with('/') || !path.ends_with(".md") {
        return false;
    }
    let joined = if folder.is_empty() {
        path
    } else {
        format!("{folder}/{path}")
    };
    let resolved = normpath(&joined);
    resolved != ".." && !resolved.starts_with("../")
}

fn markdown_links(doc: &Document) -> Vec<Problem> {
    let folder = dirname(doc.path());
    doc.body
        .markdown_links
        .iter()
        .filter(|l| reaches_vault_document(folder, &l.destination))
        .map(|l| {
            Problem::new(
                Code::MarkdownLink,
                doc.path(),
                format!(
                    "{} is a Markdown link to a Vault document; documents link only by full-path wikilinks",
                    l.written
                ),
            )
            .at(Some(l.line))
        })
        .collect()
}

/// The problems a document has by itself.
pub fn document_problems(doc: &Document, rules: &JudgeRules) -> Vec<Problem> {
    document_problems_at_limit(doc, rules.max_doc_chars)
}

fn document_problems_at_limit(doc: &Document, max: usize) -> Vec<Problem> {
    let mut found = fields(doc);
    if doc.role() == Role::Rules {
        found.extend(super::rule_parts::listed(doc.path(), &doc.header).problems);
        found.extend(super::rule_parts::serves(doc.path(), &doc.header).problems);
    }
    found.extend(body_problems(doc));
    found.extend(size_problem(doc.path(), &doc.text, max));
    found.extend(markdown_links(doc));
    found.extend(crate::evidence::problems(doc.path(), &doc.evidence));
    found
}

/// The owner's hub path.
pub fn hub_path(place: &Place) -> Option<String> {
    place.hub_path()
}

/// Whether a directory Core may not list could hold a document of the role, by the role's path.
pub fn could_hold(directory: &str, role: Role) -> bool {
    let parts: Vec<&str> = directory.split('/').collect();
    match role {
        Role::Account => parts[0] == "Accounts" && parts.len() <= 4,
        Role::Hub => {
            (parts[0] == "System" && parts.len() == 1)
                || (parts[0] == "Projects" && parts.len() <= 2)
        }
        Role::Todo | Role::Plan | Role::Slice => {
            let rest: &[&str] = match parts[0] {
                "Projects" => parts.get(2..).unwrap_or(&[]),
                "System" => &parts[1..],
                _ => return false,
            };
            let depth = match role {
                Role::Todo => 0,
                Role::Plan => 2,
                _ => 3,
            };
            rest.is_empty()
                || (rest.len() <= depth
                    && rest[0] == "plans"
                    && (rest.len() < 3 || rest[2] == "slices"))
        }
        _ => false,
    }
}

/// The roles whose documents a role's judgement reads.
pub fn reads(role: Option<Role>) -> &'static [Role] {
    match role {
        Some(Role::Account) => &[Role::Account],
        Some(Role::Hub) => &[Role::Hub],
        Some(Role::Todo | Role::Plan | Role::Slice) => &PLAN_WORK,
        _ => &[],
    }
}

/// The paths a document's judgement reads: the documents of the roles it reads and its links.
pub fn judgement_inputs<'a>(
    place: &Place,
    document: Option<&Document>,
    placed: impl IntoIterator<Item = (&'a String, &'a Place)>,
) -> BTreeSet<String> {
    let read = reads(place.role);
    let mut found: BTreeSet<String> = placed
        .into_iter()
        .filter(|(path, other)| {
            other.role.is_some_and(|r| read.contains(&r)) && **path != place.path
        })
        .map(|(path, _)| path.clone())
        .collect();
    if place.role == Some(Role::Rules) {
        if let Some((parent, _)) = super::path::part_location(&place.path) {
            found.insert(parent);
        } else if let Some(doc) = document {
            let parts = super::rule_parts::listed(doc.path(), &doc.header).paths;
            found.extend(parts.into_iter().map(str::to_owned));
        }
    }
    if let Some(doc) = document {
        found.extend(
            links::targets(&doc.occurrences)
                .into_iter()
                .filter(|p| *p != place.path),
        );
    }
    found
}

/// Whether an unlistable directory could hold an input of the place's judgement.
pub fn could_hold_input(directory: &str, place: &Place) -> bool {
    if place.role == Some(Role::Rules) && super::path::part_location(&place.path).is_none() {
        let folder = super::path::parts_folder(&place.path);
        return directory == folder || folder.starts_with(&format!("{directory}/"));
    }
    reads(place.role).iter().any(|r| could_hold(directory, *r))
}

fn targets(corpus: &Corpus, doc: &Document) -> Vec<Problem> {
    let mut found = Vec::new();
    for field in roles::model(doc.role()).fields {
        let Some(target_role) = field.target else {
            continue;
        };
        if doc.field(field.name).is_none() {
            continue;
        }
        let owner = doc.place.owner_root.as_deref().unwrap_or("None");
        let wanted = if field.same_owner {
            format!("a {target_role} of {owner}")
        } else {
            format!("a {target_role}")
        };
        let mut wrong: Vec<(String, usize)> = Vec::new();
        for target in doc.links(field.name) {
            match corpus.reading(&target) {
                None => found.push(
                    Problem::new(
                        Code::TargetRole,
                        doc.path(),
                        format!(
                            "{} names {target}, which holds no document; {} links to {wanted}",
                            field.name, field.name
                        ),
                    )
                    .field(field.name)
                    .constraint(target.clone()),
                ),
                Some(reading) => {
                    let held = reading.place();
                    if held.role != Some(target_role)
                        || (field.same_owner && held.owner_root != doc.place.owner_root)
                    {
                        match wrong.iter_mut().find(|(t, _)| *t == target) {
                            Some((_, count)) => *count += 1,
                            None => wrong.push((target, 1)),
                        }
                    }
                }
            }
        }
        for (target, count) in wrong {
            let held = corpus.reading(&target).expect("held").place();
            let role = held.role.map_or("None", |r| r.as_str());
            let of = match (&held.owner_root, held.area()) {
                (Some(root), _) => root.clone(),
                (None, Some(area)) => area.as_str().to_owned(),
                (None, None) => "None".to_owned(),
            };
            let mut problem = Problem::new(
                Code::TargetRole,
                doc.path(),
                format!(
                    "{} names {target}, a {role} of {of}; {} links to {wanted}",
                    field.name, field.name
                ),
            )
            .field(field.name)
            .constraint(target)
            .quantity(count);
            problem.holds = held.role;
            found.push(problem);
        }
    }
    found
}

fn held(corpus: &Corpus, doc: &Document) -> Vec<Problem> {
    let mine: BTreeSet<String> = repositories(doc)
        .iter()
        .filter(|r| r.starts_with('/'))
        .map(|r| normpath(r))
        .collect();
    let mut found = Vec::new();
    for (path, other) in &corpus.readings {
        let Some(other) = other.document() else {
            continue;
        };
        if path == doc.path() || other.role() != Role::Hub {
            continue;
        }
        let theirs: BTreeSet<String> = repositories(other)
            .iter()
            .filter(|r| r.starts_with('/'))
            .map(|r| normpath(r))
            .collect();
        for root in mine.intersection(&theirs) {
            found.push(
                Problem::new(
                    Code::RepositoryHeld,
                    doc.path(),
                    format!(
                        "repositories: {root} is also listed by {path}; no repository is listed by two hubs"
                    ),
                )
                .field("repositories")
                .constraint(root.clone()),
            );
        }
    }
    found
}

pub(super) fn reading_problems(reading: &Reading, max: usize) -> Vec<Problem> {
    match reading {
        Reading::Document(doc) => document_problems_at_limit(doc, max),
        Reading::Rejected(r) => {
            let mut found = r.problems.clone();
            if let Some(text) = &r.text {
                found.extend(size_problem(&r.place.path, text, max));
            }
            found
        }
    }
}

/// The REJECT and BLOCK problems of a file's own reading, without the corpus; for a Markdown file
/// that is not a document, its size.
pub fn own_problems(path: &str, data: &[u8], rules: &JudgeRules) -> Vec<Problem> {
    let placed = match place(path) {
        Ok(placed) => placed,
        Err(e) => return vec![Problem::new(Code::PathSyntax, path, e.to_string())],
    };
    if placed.kind == FileKind::Document {
        return reading_problems(&reading(placed, data), rules.max_doc_chars)
            .into_iter()
            .filter(|p| p.effect() != Effect::Report)
            .collect();
    }
    if !path.ends_with(".md") {
        return Vec::new();
    }
    match read_text(data) {
        Ok(text) => size_problem(path, text, rules.max_doc_chars)
            .into_iter()
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn account<'a>(corpus: &'a Corpus, path: &str) -> Option<&'a Document> {
    let doc = corpus.reading(path)?.document()?;
    (corpus.admitted(path) && doc.role() == Role::Account).then_some(doc)
}

fn sign_in(corpus: &Corpus, doc: &Document) -> Vec<Problem> {
    let path = doc.path();
    let targets: Vec<Option<&Document>> = doc
        .links("auth_account")
        .iter()
        .map(|t| if t == path { None } else { account(corpus, t) })
        .collect();
    let resolved: Vec<&Document> = targets.iter().flatten().copied().collect();
    let service = doc.place.service().unwrap_or("");
    let missing: Vec<String> = corpus
        .rules
        .other_providers(doc.field("login_method"), service)
        .into_iter()
        .filter(|p| {
            resolved
                .iter()
                .filter(|t| p.is_own(t.place.service().unwrap_or("")))
                .count()
                != 1
        })
        .map(|p| p.name.clone())
        .collect();
    let unresolved = |name: &str| {
        Problem::new(
            Code::AuthAccountUnresolved,
            path,
            format!(
                "For {path}, which {name} account do you sign in with, and what account identifier \
                 does the service itself show?"
            ),
        )
        .field("auth_account")
        .constraint(name)
    };
    if targets.iter().any(Option::is_none) {
        let names = if missing.is_empty() {
            "identity provider".to_owned()
        } else {
            missing.join(", ")
        };
        return vec![unresolved(&names)];
    }
    missing.iter().map(|n| unresolved(n)).collect()
}

/// `text` with case folded away, by the full lowercase mapping.
fn fold_case(text: &str) -> String {
    text.to_lowercase()
}

fn duplicates(corpus: &Corpus, doc: &Document) -> Vec<Problem> {
    let path = doc.path();
    let service = doc.place.service();
    let identifier = fold_case(doc.place.identifier().unwrap_or(""));
    let auth: BTreeSet<String> = doc.links("auth_account").into_iter().collect();
    let distinct = doc.links("distinct_from");
    let mut found = Vec::new();
    for (other_path, reading) in &corpus.readings {
        if other_path == path || reading.place().role != Some(Role::Account) {
            continue;
        }
        let Some(other) = account(corpus, other_path) else {
            continue;
        };
        if other.place.service() != service
            || distinct.contains(other_path)
            || other.links("distinct_from").iter().any(|p| p == path)
        {
            continue;
        }
        let theirs: BTreeSet<String> = other.links("auth_account").into_iter().collect();
        if fold_case(other.place.identifier().unwrap_or("")) == identifier
            || !auth.is_disjoint(&theirs)
        {
            found.push(
                Problem::new(
                    Code::PossibleDuplicate,
                    path,
                    format!("Do {path} and {other_path} describe the same account?"),
                )
                .constraint(other_path.clone()),
            );
        }
    }
    found
}

fn unresolved(corpus: &Corpus, doc: &Document) -> Vec<Problem> {
    let mut counted: Vec<((Option<String>, String), usize, links::Edge)> = Vec::new();
    for edge in links::edges(doc.path(), &doc.occurrences, corpus.names()) {
        if edge.reason.is_none() {
            continue;
        }
        let key = (edge.place.clone(), edge.target.clone().unwrap_or_default());
        match counted.iter_mut().find(|(k, _, _)| *k == key) {
            Some((_, count, _)) => *count += 1,
            None => counted.push((key, 1, edge)),
        }
    }
    counted
        .into_iter()
        .map(|((place, target), count, edge)| {
            let why = if edge.reason == Some(Reason::NotFullPath) {
                "is no full path; a link names a full path".to_owned()
            } else {
                format!(
                    "names {}, which no file holds",
                    edge.path.as_deref().unwrap_or("None")
                )
            };
            let place_text = match &place {
                None => "the body".to_owned(),
                Some(key) => format!("the property {key}"),
            };
            Problem::new(
                Code::LinkUnresolved,
                doc.path(),
                format!("a link in {place_text} to {target} {why}"),
            )
            .at(Some(edge.line))
            .field_opt(place)
            .constraint(target)
            .quantity(count)
        })
        .collect()
}

/// The names that are one with a name on the document's path where a file system ignores case.
fn collisions(corpus: &Corpus, doc: &Document) -> Vec<Problem> {
    let path = doc.path();
    let Some((mine, others)) = corpus.twins(path) else {
        return Vec::new();
    };
    others
        .iter()
        .map(|other| {
            Problem::new(
                Code::PathCaseCollision,
                path,
                super::corpus::collision_detail(mine, other, corpus.twin(mine, other)),
            )
            .constraint(other.clone())
        })
        .collect()
}

/// The problems a document has against the corpus.
pub fn corpus_problems(corpus: &Corpus, doc: &Document) -> Vec<Problem> {
    let mut found = targets(corpus, doc);
    found.extend(unresolved(corpus, doc));
    found.extend(collisions(corpus, doc));
    match doc.role() {
        Role::Account => {
            found.extend(sign_in(corpus, doc));
            found.extend(duplicates(corpus, doc));
        }
        Role::Hub => found.extend(held(corpus, doc)),
        _ => {}
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_link_reach() {
        assert!(reaches_vault_document("Notes", "other.md"));
        assert!(reaches_vault_document("Notes", "../Life/x%20y.md#h"));
        assert!(!reaches_vault_document("Notes", "../../x.md"));
        assert!(!reaches_vault_document("", "../x.md"));
        assert!(!reaches_vault_document("Notes", "https://example.com/a.md"));
        assert!(!reaches_vault_document("Notes", "/abs.md"));
        assert!(!reaches_vault_document("Notes", "image.png"));
    }

    #[test]
    fn paths_normalize() {
        assert_eq!(normpath("a/./b/../c"), "a/c");
        assert_eq!(normpath("../a"), "../a");
        assert_eq!(normpath("a/.."), ".");
        assert_eq!(normpath("/x//y/"), "/x/y");
        assert_eq!(percent_decode("a%20b%zz%"), "a b%zz%");
    }

    #[test]
    fn could_hold_by_path() {
        assert!(could_hold("Accounts/dev", Role::Account));
        assert!(could_hold("Projects/acme/plans", Role::Plan));
        assert!(!could_hold("Projects/acme/logs", Role::Plan));
        assert!(could_hold("System", Role::Hub));
        assert!(!could_hold("Notes", Role::Hub));
    }

    #[test]
    fn size_counts_scalars() {
        let text = "\u{e9}".repeat(10);
        assert!(size_problem("Notes/a.md", &text, 10).is_none());
        let p = size_problem("Notes/a.md", &format!("{text}x"), 10).unwrap();
        assert_eq!(p.quantity, Some(11));
        assert_eq!(p.detail, "11 characters, over 10");
    }
}
