//! The Plan Gate: slice state transitions ([`states`]) and the order and dependency rules of plans
//! and slices ([`order`]).

pub mod order;
pub mod states;

use std::collections::BTreeMap;

use crate::documents::{Document, Place, Role, SliceState};

pub use states::{PlanStatus, inputs};

/// A plan-gate input: a document that reads, or a plan or slice Core cannot read.
#[derive(Debug, Clone, Copy)]
pub struct Item<'a> {
    pub place: &'a Place,
    pub revision: Option<&'a str>,
    pub doc: Option<&'a Document>,
}

impl<'a> Item<'a> {
    pub fn path(&self) -> &'a str {
        &self.place.path
    }

    pub fn role(&self) -> Option<Role> {
        self.place.role
    }

    /// Whether Core cannot read the document.
    pub fn unread(&self) -> bool {
        self.doc.is_none()
    }

    /// A slice's state; `None` for an unread document.
    pub fn state(&self) -> Option<SliceState> {
        self.doc.and_then(Document::state)
    }

    /// The paths a link field names; none for an unread document.
    pub fn links(&self, name: &str) -> Vec<String> {
        self.doc.map(|d| d.links(name)).unwrap_or_default()
    }
}

/// The plan-gate inputs by path.
pub type Docs<'a> = BTreeMap<String, Item<'a>>;

/// A plan's standing in the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    Active,
    Finished,
}

impl Standing {
    pub fn as_str(self) -> &'static str {
        match self {
            Standing::Active => "active",
            Standing::Finished => "finished",
        }
    }
}

/// A plan is finished when it has at least one slice and every slice is completed or cancelled.
pub fn plan_standing(states: &[SliceState]) -> Standing {
    if !states.is_empty() && states.iter().all(|s| s.is_finished()) {
        Standing::Finished
    } else {
        Standing::Active
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standing_needs_a_slice_and_all_finished() {
        use SliceState::*;
        assert_eq!(plan_standing(&[]), Standing::Active);
        assert_eq!(plan_standing(&[Completed, Cancelled]), Standing::Finished);
        assert_eq!(plan_standing(&[Completed, Held]), Standing::Active);
        assert_eq!(plan_standing(&[Cancelled]), Standing::Finished);
    }
}
