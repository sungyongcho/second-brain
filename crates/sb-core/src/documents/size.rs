//! The soft size measures the whole source. Its meaning depends on what the document owns.

use serde::{Deserialize, Serialize};

use super::yaml::Value;
use super::{Role, SliceState};

pub(crate) fn nonempty_text(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

const REVIEW: &str = "Review whether this document holds more than one responsibility. If it does, \
    split it by responsibility, moving all content.";
const PLAN: &str = "Review whether this document holds more than one responsibility. If it does, \
    move detail that another document owns to that document and link it here.";
const RULES: &str = "Propose a revision for the principal's approval that keeps the obligations \
    in the rule file or its listed parts and moves procedure to the topic that owns it.";

enum Guidance<'a> {
    Advisory {
        step: &'static str,
        exception: &'static str,
    },
    Information(&'a str),
}

/// The role-specific reason to preserve an oversized source, shared with the index analyzer.
pub(crate) fn whole_reason<'a>(
    role: Role,
    path: &str,
    finished: bool,
    kept_whole: Option<&'a str>,
) -> Option<&'a str> {
    if role == Role::Note
        && let Some(reason) = kept_whole.map(str::trim).filter(|s| !s.is_empty())
    {
        return Some(reason);
    }
    if path.starts_with("Life/") {
        return Some("Life records preserve their original material.");
    }
    match role {
        Role::Log => Some("A log records one event."),
        Role::Slice if finished => {
            Some("Completed and cancelled slices keep their state and content.")
        }
        _ => None,
    }
}

fn guidance<'a>(role: Role, path: &str, header: Option<&'a Value>) -> Guidance<'a> {
    let field = |key| header.and_then(|h| h.get(key));
    let finished = field("state")
        .and_then(Value::as_str)
        .and_then(SliceState::from_name)
        .is_some_and(SliceState::is_finished);
    if let Some(reason) = whole_reason(
        role,
        path,
        finished,
        field("kept_whole").and_then(Value::as_str),
    ) {
        return Guidance::Information(reason);
    }
    let (step, exception) = match role {
        Role::Log => unreachable!("logs are informational"),
        Role::Slice => (
            REVIEW,
            "For completed and cancelled slices `health` reports the size as information. Otherwise ",
        ),
        Role::Note => (
            REVIEW,
            "For Life records and notes with a `kept_whole` reason `health` reports the size as information. Otherwise ",
        ),
        Role::Rules => (RULES, ""),
        Role::Plan | Role::Todo => (PLAN, ""),
        Role::Account | Role::Hub => (REVIEW, ""),
    };
    Guidance::Advisory { step, exception }
}

pub(super) fn card_text(role: Role, path: &str) -> String {
    match guidance(role, path, None) {
        Guidance::Information(reason) => {
            format!("`health` reports the size as information. {reason}")
        }
        Guidance::Advisory { step, exception } => {
            format!("{exception}`health` gives this advisory. {step}")
        }
    }
}

/// A measured document and the role-specific action or reason for keeping it whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SizeNotice {
    pub path: String,
    pub chars: usize,
    pub soft_limit: usize,
    pub detail: String,
}

impl SizeNotice {
    pub fn measurement(&self) -> String {
        format!(
            "The document has {} characters, over the soft limit of {}.",
            self.chars, self.soft_limit
        )
    }
}

#[derive(Debug, Clone, Default)]
pub struct SizeReport {
    pub advisories: Vec<SizeNotice>,
    pub information: Vec<SizeNotice>,
}

impl SizeReport {
    pub(crate) fn check(
        &mut self,
        role: Role,
        path: &str,
        header: Option<&Value>,
        chars: usize,
        soft_limit: usize,
    ) {
        if chars <= soft_limit {
            return;
        }
        let (entries, detail) = match guidance(role, path, header) {
            Guidance::Advisory { step, .. } => (&mut self.advisories, step),
            Guidance::Information(reason) => (&mut self.information, reason),
        };
        entries.push(SizeNotice {
            path: path.to_owned(),
            chars,
            soft_limit,
            detail: detail.to_owned(),
        });
    }
}
