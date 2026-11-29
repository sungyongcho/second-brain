//! Embedded starter templates.
//!
//! `project add <slug>` creates `Projects/<slug>/RULES.md` from
//! [`OWNER_RULES_TEMPLATE`]. A write turn exempts that one creation from `rule_change` when the
//! caller names the path in [`crate::turn::TurnContext::scaffold`], the path does not exist yet,
//! and the bytes are exactly the template; every later edit of the file is gated.

/// The starter `<owner>/RULES.md`. Every paragraph stays under the 40-character duplicate
/// threshold, so any number of scaffolded owners share it without a `duplicate_paragraph`
/// finding; `examples/starter-vault/Projects/acme-api/RULES.md` holds the same bytes.
pub const OWNER_RULES_TEMPLATE: &str = "# Rules\n\nOwner-specific working rules.\n\n## Working Rules\n\nNone yet; the shared rules apply.\n";
