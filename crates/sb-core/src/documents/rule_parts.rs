//! An ordered, one-level continuation of a rule file. Directory ownership is determined
//! by placement, so a second rule file can never claim a part belonging to the first.
use std::collections::BTreeSet;

use super::path::part_location;
use super::yaml::Value;
use super::{Code, Corpus, Problem, Reading, Role, check_syntax, lint};

#[derive(Default)]
pub(crate) struct Parts<'a> {
    pub paths: Vec<&'a str>,
    pub problems: Vec<Problem>,
}

pub(crate) fn listed<'a>(parent: &str, header: &'a Value) -> Parts<'a> {
    let mut list = Parts::default();
    let invalid = |detail: String| Problem::new(Code::FieldInvalid, parent, detail).field("parts");
    let Some(value) = header.get("parts") else {
        return list;
    };
    if part_location(parent).is_some() {
        list.problems
            .push(invalid("a rule part cannot declare parts".into()));
        return list;
    }
    let Value::Seq(items) = value else {
        list.problems
            .push(invalid("parts must be a list of full Vault paths".into()));
        return list;
    };
    let mut seen = BTreeSet::new();
    for item in items {
        let Some(path) = item.as_str() else {
            list.problems
                .push(invalid("each part must be a full Vault path".into()));
            continue;
        };
        if check_syntax(path).is_err()
            || !part_location(path)
                .is_some_and(|(source, name)| source == parent && super::path::is_part_name(name))
        {
            list.problems.push(
                invalid(format!("{path} is not a Markdown part of {parent}")).constraint(path),
            );
        } else if seen.insert(path) {
            list.paths.push(path);
        } else {
            list.problems
                .push(invalid(format!("parts lists {path} more than once")).constraint(path));
        }
    }
    list
}

/// The roles of the documents a rule part serves, as its `roles` property names them.
#[derive(Default)]
pub(crate) struct Serves {
    /// None when the part serves every document, as one without the property does. So does one
    /// whose property is wrong: a mistake there must not hide a rule.
    pub roles: Option<Vec<Role>>,
    pub problems: Vec<Problem>,
}

impl Serves {
    pub fn applies_to(&self, role: Role) -> bool {
        self.roles
            .as_ref()
            .is_none_or(|roles| roles.contains(&role))
    }
}

pub(crate) fn serves(path: &str, header: &Value) -> Serves {
    let mut found = Serves::default();
    let Some(value) = header.get("roles") else {
        return found;
    };
    let invalid = |detail: String| Problem::new(Code::FieldInvalid, path, detail).field("roles");
    if part_location(path).is_none() {
        found.problems.push(invalid(
            "only a rule part names the roles it serves; a rule file serves every document it \
             applies to"
                .into(),
        ));
        return found;
    }
    let names: Vec<&str> = Role::ALL.iter().map(|role| role.as_str()).collect();
    let roles: Option<Vec<Role>> = match value {
        Value::Seq(items) if !items.is_empty() => items
            .iter()
            .map(|item| {
                let name = item.as_str()?;
                Role::ALL.into_iter().find(|role| role.as_str() == name)
            })
            .collect(),
        _ => None,
    };
    match roles {
        Some(roles) => found.roles = Some(roles),
        None => found.problems.push(invalid(format!(
            "roles must list one or more of {}",
            names.join(", ")
        ))),
    }
    found
}

/// Compare declarations with the proposed inventory, including parts that failed to parse.
pub(super) fn membership_problems(corpus: &Corpus) -> Vec<Problem> {
    let mut found = Vec::new();
    let mut declared = BTreeSet::new();
    for doc in corpus.readings.values().filter_map(|r| r.document()) {
        if doc.role() != Role::Rules || doc.field("parts").is_none() {
            continue;
        }
        for path in listed(doc.path(), &doc.header).paths {
            declared.insert(path);
            if !corpus.unjudged.contains_key(doc.path())
                && corpus
                    .reading(path)
                    .and_then(Reading::document)
                    .and_then(lint::lead)
                    .is_none()
            {
                found.push(
                    Problem::new(
                        Code::FieldInvalid,
                        doc.path(),
                        format!("listed part {path} must exist with an H1 and a lead"),
                    )
                    .field("parts")
                    .constraint(path),
                );
            }
        }
    }
    for reading in corpus.readings.values() {
        let path = reading.path();
        if reading.place().role == Some(Role::Rules)
            && !declared.contains(path)
            && let Some((parent, _)) = part_location(path)
            && !corpus.unreadable.contains(&parent)
        {
            found.push(
                Problem::new(
                    Code::FieldMissing,
                    path,
                    format!("{parent} must list {path} once in parts"),
                )
                .field("parts")
                .constraint(parent),
            );
        }
    }
    found
}
