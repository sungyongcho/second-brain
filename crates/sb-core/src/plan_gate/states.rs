//! Slice state transitions and the approvals plan and slice changes need.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::{Docs, Item};
use crate::documents::paragraphs::paragraph_key;
use crate::documents::{
    ApprovalKind, Code, Document, Paragraph, Problem, Reading, Role, SliceState, place,
};

pub const STATE_CHANGES: &str = "State Changes";
pub const DONE_WHEN: &str = "Done When";

/// A plan's status from its slices (the Plans section of `System/rules/plans.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanStatus {
    Active,
    Held,
    Completed,
    Cancelled,
}

impl PlanStatus {
    /// The status of a plan whose slices are in `states` (not empty).
    pub fn of(states: &[SliceState]) -> PlanStatus {
        let remaining: Vec<&SliceState> = states.iter().filter(|s| !s.is_finished()).collect();
        if remaining.is_empty() {
            return if states.contains(&SliceState::Completed) {
                PlanStatus::Completed
            } else {
                PlanStatus::Cancelled
            };
        }
        if remaining.iter().all(|s| **s == SliceState::Held) {
            PlanStatus::Held
        } else {
            PlanStatus::Active
        }
    }

    pub fn is_finished(self) -> bool {
        matches!(self, PlanStatus::Completed | PlanStatus::Cancelled)
    }
}

/// The states a slice in `state` may go to (once started, for a held slice).
pub fn next(state: SliceState) -> Vec<SliceState> {
    use SliceState::*;
    let running = [InProgress, Implemented, Deployed, Observing];
    match state {
        Planned => vec![InProgress, Held, Cancelled],
        Held => vec![InProgress, Implemented, Deployed, Observing, Cancelled],
        Completed | Cancelled => Vec::new(),
        running_state => running
            .into_iter()
            .filter(|s| *s != running_state)
            .chain([Completed, Held, Cancelled])
            .collect(),
    }
}

const NOT_STARTED: [SliceState; 2] = [SliceState::InProgress, SliceState::Cancelled];

/// Whether the transition table allows `from` to `to`, reading a held slice as one that has not
/// started (it goes only to `in_progress` or `cancelled`): 29 legal moves.
pub fn legal(from: SliceState, to: SliceState) -> bool {
    if from == SliceState::Held {
        NOT_STARTED.contains(&to)
    } else {
        next(from).contains(&to)
    }
}

/// Whether a held slice that has started may go to `to`: back to any running state, or cancelled.
pub fn legal_after_start(to: SliceState) -> bool {
    next(SliceState::Held).contains(&to)
}

/// The plan-gate inputs of a corpus's readings: every document that reads, and each plan or slice
/// that does not, as unread.
pub fn inputs(readings: &BTreeMap<String, Arc<Reading>>) -> Docs<'_> {
    readings
        .iter()
        .filter(|(_, r)| {
            matches!(r.as_ref(), Reading::Document(_))
                || matches!(r.place().role, Some(Role::Plan | Role::Slice))
        })
        .map(|(path, r)| {
            (
                path.clone(),
                Item {
                    place: r.place(),
                    revision: r.revision(),
                    doc: r.document(),
                },
            )
        })
        .collect()
}

/// The plan a slice path belongs to.
pub fn plan_of(slice_path: &str) -> String {
    let folder = slice_path
        .rsplit_once("/slices/")
        .map_or(slice_path, |(f, _)| f);
    let name = folder.rsplit('/').next().unwrap_or(folder);
    format!("{folder}/{name}.md")
}

/// The other document whose standing a change at this path can affect.
pub fn parent_plan(path: &str) -> Option<String> {
    (place(path).ok()?.role == Some(Role::Slice)).then(|| plan_of(path))
}

/// The slices of a plan.
pub fn slices_of<'a>(docs: &Docs<'a>, plan: &str) -> Vec<Item<'a>> {
    let folder = format!("{}/slices/", plan.rsplit_once('/').map_or("", |(f, _)| f));
    docs.iter()
        .filter(|(path, item)| item.role() == Some(Role::Slice) && path.starts_with(&folder))
        .map(|(_, item)| *item)
        .collect()
}

/// A plan's status from its slices; `None` when one is unread or none has a state.
pub fn status(docs: &Docs<'_>, plan: &str, without: Option<&str>) -> Option<PlanStatus> {
    let members: Vec<Item> = slices_of(docs, plan)
        .into_iter()
        .filter(|m| Some(m.path()) != without)
        .collect();
    if members.iter().any(Item::unread) {
        return None;
    }
    let states: Vec<SliceState> = members.iter().filter_map(Item::state).collect();
    (!states.is_empty()).then(|| PlanStatus::of(&states))
}

fn keyed(doc: &Document, section: &str) -> Vec<(String, Paragraph)> {
    doc.body
        .sections_named(section)
        .flat_map(|h| doc.body.paragraphs_in(h))
        .filter_map(|p| {
            let key = paragraph_key(&doc.text[p.start..p.end]);
            (!key.is_empty()).then_some((key, p))
        })
        .collect()
}

fn paragraph_keys(doc: &Document, section: &str) -> BTreeSet<String> {
    keyed(doc, section).into_iter().map(|(k, _)| k).collect()
}

/// The paragraphs of a document's `## State Changes`.
pub fn state_changes_paragraphs(doc: &Document) -> Vec<Paragraph> {
    keyed(doc, STATE_CHANGES)
        .into_iter()
        .map(|(_, p)| p)
        .collect()
}

/// Whether a slice had started before the change.
pub fn has_started(old: &Document, began: bool) -> bool {
    old.state().is_some_and(SliceState::is_running)
        || (old.state() == Some(SliceState::Held) && began)
}

/// Whether the change starts the slice for the first time.
pub fn first_start(old: Option<&Document>, new: Option<&Document>, began: bool) -> bool {
    let (Some(old), Some(new)) = (old, new) else {
        return false;
    };
    new.state().is_some_and(SliceState::is_running)
        && (old.state() == Some(SliceState::Planned)
            || (old.state() == Some(SliceState::Held) && !began))
}

/// The paragraphs of the new `## State Changes` the old one did not hold.
pub fn added_state_changes_paragraphs(old: &Document, new: &Document) -> Vec<Paragraph> {
    let kept = paragraph_keys(old, STATE_CHANGES);
    keyed(new, STATE_CHANGES)
        .into_iter()
        .filter(|(k, _)| !kept.contains(k))
        .map(|(_, p)| p)
        .collect()
}

fn finding(code: Code, path: &str, detail: impl Into<String>) -> Problem {
    Problem::new(code, path, detail)
}

/// The findings of each changed slice. A refused pair names one code: `finished_changed`, then
/// `back_to_planned`, then `transition_invalid`. A path resubmitted as the same bytes is no
/// change, and neither is a slice in `rewritten`.
pub fn judge(
    before: &Docs<'_>,
    after: &Docs<'_>,
    changed: &BTreeSet<String>,
    started: &BTreeMap<String, bool>,
    rewritten: &BTreeSet<String>,
) -> Vec<Problem> {
    let mut found = Vec::new();
    for path in changed {
        let (old, new) = (before.get(path), after.get(path));
        if let (Some(o), Some(n)) = (old, new)
            && o.revision == n.revision
        {
            continue;
        }
        if rewritten.contains(path) {
            continue;
        }
        let old_doc = old.and_then(|o| o.doc);
        let new_item = new;
        let role = match (old_doc, new_item) {
            (Some(o), _) => Some(o.role()),
            (None, Some(n)) => n.role(),
            (None, None) => None,
        };
        if role != Some(Role::Slice) {
            continue;
        }
        if old_doc.is_none() {
            let plan = plan_of(path);
            if status(before, &plan, Some(path)) == Some(PlanStatus::Cancelled) {
                found.push(
                    finding(
                        Code::SliceInCancelledPlan,
                        path,
                        format!(
                            "every slice of {plan} was cancelled; a cancelled plan is revived as a new plan"
                        ),
                    )
                    .constraint(plan),
                );
            }
        }
        found.extend(slice(
            path,
            old_doc,
            new_item.and_then(|n| n.doc),
            started.get(path).copied().unwrap_or(false),
        ));
    }
    found
}

fn slice(path: &str, old: Option<&Document>, new: Option<&Document>, began: bool) -> Vec<Problem> {
    let mut found = Vec::new();
    if let Some(old) = old
        && let Some(state) = old.state()
        && state.is_finished()
    {
        found.push(finding(
            Code::FinishedChanged,
            path,
            format!("a {state} slice keeps its state, content and path"),
        ));
        return found;
    }
    let Some(new) = new else { return found };
    let Some(state) = new.state() else {
        return found;
    };
    let Some(old) = old else {
        if state != SliceState::Planned {
            found.push(finding(
                Code::TransitionInvalid,
                path,
                format!("a slice is posted planned, not {state}"),
            ));
        }
        return found;
    };
    let Some(before) = old.state() else {
        return found;
    };
    let begun = has_started(old, began);
    let old_reasons = paragraph_keys(old, STATE_CHANGES);
    let new_reasons = paragraph_keys(new, STATE_CHANGES);
    if state == before {
        if begun {
            found.extend(done_when(
                old,
                new,
                &format!("the ## {DONE_WHEN} of a slice that has started never changes"),
            ));
        }
        if state != SliceState::Planned && !old_reasons.is_subset(&new_reasons) {
            found.push(finding(
                Code::StateReasonMissing,
                path,
                format!(
                    "a {state} write removes a paragraph from ## {STATE_CHANGES}; reasons are appended"
                ),
            ));
        }
        return found;
    }
    if state == SliceState::Planned {
        found.push(finding(
            Code::BackToPlanned,
            path,
            format!("{before} does not return to planned"),
        ));
        return found;
    }
    let not_started = !begun && before == SliceState::Held;
    let allowed = if not_started {
        NOT_STARTED.to_vec()
    } else {
        next(before)
    };
    if !allowed.contains(&state) {
        let tail = if not_started {
            "; a held slice that has not started goes only to in_progress"
        } else {
            ""
        };
        found.push(finding(
            Code::TransitionInvalid,
            path,
            format!("{before} does not go to {state}{tail}"),
        ));
        return found;
    }
    if (state.is_running() || state == SliceState::Completed)
        && old
            .body
            .joined_sections_folded(&old.text, DONE_WHEN)
            .is_empty()
    {
        found.push(finding(
            Code::DoneWhenMissing,
            path,
            format!(
                "{before} to {state} needs the criteria of ## {DONE_WHEN} written by an earlier \
                 write; an empty section holds none"
            ),
        ));
    } else if first_start(Some(old), Some(new), began) {
        found.extend(done_when(
            old,
            new,
            &format!("a first start keeps the ## {DONE_WHEN} an earlier write set"),
        ));
    } else if begun {
        found.extend(done_when(
            old,
            new,
            &format!("the ## {DONE_WHEN} of a slice that has started never changes"),
        ));
    }
    if !old_reasons.is_subset(&new_reasons) || added_state_changes_paragraphs(old, new).is_empty() {
        found.push(finding(
            Code::StateReasonMissing,
            path,
            format!(
                "{before} to {state} adds no paragraph to ## {STATE_CHANGES} or removes an earlier \
                 one; a state change appends its reason there"
            ),
        ));
    }
    found
}

fn done_when(old: &Document, new: &Document, detail: &str) -> Option<Problem> {
    (old.body.joined_sections_folded(&old.text, DONE_WHEN)
        != new.body.joined_sections_folded(&new.text, DONE_WHEN))
    .then(|| finding(Code::DoneWhenChanged, new.path(), detail))
}

/// Posting, revival, hold and cancellation, by the changed plan or slice that makes them.
pub fn approvals(
    before: &Docs<'_>,
    after: &Docs<'_>,
    changed: &BTreeSet<String>,
) -> BTreeMap<String, BTreeSet<ApprovalKind>> {
    let mut found: BTreeMap<String, BTreeSet<ApprovalKind>> = BTreeMap::new();
    for path in changed {
        let Some(new) = after.get(path) else { continue };
        if !matches!(new.role(), Some(Role::Slice | Role::Plan)) {
            continue;
        }
        let old = before.get(path);
        let unread = old.is_some_and(Item::unread);
        let old = old.filter(|o| !o.unread());
        let mut kinds = BTreeSet::new();
        if unread || (old.is_none() && new.role() == Some(Role::Plan)) {
            kinds.insert(ApprovalKind::Posting);
        }
        if old.is_none()
            && new.role() == Some(Role::Slice)
            && status(before, &plan_of(path), Some(path)) == Some(PlanStatus::Completed)
        {
            kinds.insert(ApprovalKind::Revival);
        }
        let state = new.state();
        if new.role() == Some(Role::Slice)
            && state.is_some()
            && old.is_none_or(|o| o.state() != state)
        {
            if state == Some(SliceState::Held) {
                kinds.insert(ApprovalKind::Hold);
            }
            if state == Some(SliceState::Cancelled) {
                kinds.insert(ApprovalKind::Cancellation);
            }
        }
        if !kinds.is_empty() {
            found.insert(path.clone(), kinds);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transition_table_has_29_legal_moves() {
        let legal_count = SliceState::ALL
            .iter()
            .flat_map(|a| SliceState::ALL.iter().map(move |b| (*a, *b)))
            .filter(|(a, b)| a != b && legal(*a, *b))
            .count();
        assert_eq!(legal_count, 29);
        assert!(legal(SliceState::Planned, SliceState::InProgress));
        assert!(!legal(SliceState::Planned, SliceState::Completed));
        assert!(!legal(SliceState::Completed, SliceState::Cancelled));
        assert!(!legal(SliceState::Held, SliceState::Implemented));
        assert!(legal_after_start(SliceState::Implemented));
    }

    #[test]
    fn plan_status_from_slices() {
        use SliceState::*;
        assert_eq!(
            PlanStatus::of(&[Completed, Cancelled]),
            PlanStatus::Completed
        );
        assert_eq!(PlanStatus::of(&[Cancelled]), PlanStatus::Cancelled);
        assert_eq!(PlanStatus::of(&[Held, Completed]), PlanStatus::Held);
        assert_eq!(PlanStatus::of(&[Held, Planned]), PlanStatus::Active);
        assert_eq!(
            plan_of("Projects/a/plans/p/slices/s.md"),
            "Projects/a/plans/p/p.md"
        );
    }
}
