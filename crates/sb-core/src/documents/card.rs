//! The role card: a deterministic Markdown summary of what one role holds, written for the
//! session about to author a document of that role.

use super::roles::{FIELD_NAMES, Field, LEAD_MAX_CHARS, PERSON_STATUS, model};
use super::size::SizeLimits;
use super::types::{ApprovalKind, Role};

/// Where documents of a role live.
pub fn where_of(role: Role) -> &'static str {
    match role {
        Role::Hub => "`Projects/<project>/<project>.md` or `System/System.md`",
        Role::Rules => {
            "`PRINCIPAL.md`, `System/rules/<shared|plans|Area>.md` or `<owner>/RULES.md`, and the Markdown parts listed by those files"
        }
        Role::Todo => "`<owner>/TODO.md`",
        Role::Plan => "`<owner>/plans/<plan>/<plan>.md`",
        Role::Slice => "`<owner>/plans/<plan>/slices/<slice>.md`",
        Role::Log => "`<owner>/logs/YYYY-MM-DD-<slug>.md`",
        Role::Account => "`Accounts/<category>/<service>/<identifier>/account.md`",
        Role::Note => "any other Markdown document under an area",
    }
}

fn meaning(role: Role, field: &Field) -> &'static str {
    match (field.name, role) {
        ("status", _) => "the owner's lifecycle status",
        ("repositories", _) => "the Git roots whose work this owner records; each root has one hub",
        ("order", _) => "every unfinished plan of the owner, in dependency order",
        ("depends_on", Role::Plan) => "the plans that must finish before this one",
        ("depends_on", _) => "the slices that must finish before this one",
        ("state", _) => "the slice's lifecycle state",
        ("login_method", _) => "how the account signs in",
        ("auth_account", _) => "the account this one signs in through",
        ("distinct_from", _) => "the accounts this one must not be confused with",
        ("kept_whole", _) => {
            "why the note is kept whole. Up to the new-document limit, health reports its soft-limit notice as information"
        }
        ("verified", _) => "when the content was last checked against its sources",
        _ => "a machine-read field",
    }
}

fn approval_meaning(kind: ApprovalKind) -> &'static str {
    match kind {
        ApprovalKind::Deletion => "deleting or retiring the document",
        ApprovalKind::RuleChange => "any change to a rule document",
        ApprovalKind::LogChange => "changing or deleting a committed log",
        ApprovalKind::EvidenceLoss => {
            "removing dated evidence, changing its visibility or closing a claim without a sourced resolution"
        }
        _ => "a change the principal approves",
    }
}

/// The approval kinds a local write of a role is gated on.
pub fn approvals(role: Role) -> Vec<ApprovalKind> {
    let mut kinds = Vec::new();
    match role {
        Role::Rules => kinds.push(ApprovalKind::RuleChange),
        Role::Log => kinds.push(ApprovalKind::LogChange),
        _ => {}
    }
    kinds.push(ApprovalKind::Deletion);
    kinds.push(ApprovalKind::EvidenceLoss);
    kinds
}

/// What no approval allows: Core refuses it in a proposal as in a write.
fn never(role: Role) -> Option<&'static str> {
    match role {
        Role::Slice => Some(
            "A finished slice is never deleted, moved or changed, and none is retired with a \
             successor: no approval allows it.",
        ),
        Role::Plan | Role::Todo => {
            Some("It is never retired with a successor: no approval allows that.")
        }
        _ => None,
    }
}

/// What the owner decides about a document of a role although Core commits it without asking.
fn owners_word(role: Role) -> Option<&'static str> {
    match role {
        Role::Slice => Some(
            "- cancellation, hold, revival (a new slice in a completed plan): the owner decides \
             them. Core commits such a change without asking, so make it only on the owner's word \
             and quote it in `reason` and `sources`. A cancelled slice is finished and never \
             changes again.",
        ),
        Role::Todo => Some(
            "- order_move: the owner decides when a plan moves in `order`. Core commits it without \
             asking, so make it only on the owner's word and quote it in `reason` and `sources`. \
             Adding a new plan and removing a finished one are no move.",
        ),
        _ => None,
    }
}

fn article(word: &str) -> String {
    let an = word.starts_with(['a', 'e', 'i', 'o', 'u']);
    format!("{} {word}", if an { "an" } else { "a" })
}

/// The card of a role, with the soft and hard document size bounds.
pub fn card(role: Role, soft_doc_chars: usize, max_doc_chars: usize) -> String {
    card_for(
        role,
        "",
        SizeLimits::new(soft_doc_chars, max_doc_chars, None),
    )
}

pub(crate) fn card_for(role: Role, path: &str, limits: SizeLimits) -> String {
    let m = model(role);
    let mut lines = vec![
        format!("# Role: {}", role.as_str()),
        String::new(),
        format!("Where: {}.", where_of(role)),
        String::new(),
        "## Fields".to_owned(),
        String::new(),
    ];
    for f in m.fields {
        let mut line = format!("- `{}`: {}. {}.", f.name, f.shape.text(), {
            let text = meaning(role, f);
            let mut chars = text.chars();
            match chars.next() {
                Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        });
        if let Some(target) = f.target {
            line.push_str(&format!(" Each target is {}", article(target.as_str())));
            line.push_str(if f.same_owner {
                " of the same owner."
            } else {
                "."
            });
        }
        if f.required {
            line.push_str(" Required.");
        }
        lines.push(line);
    }
    if role == Role::Rules {
        lines.push("- A rule file may continue in the parts it lists. Use `parts` for the full Vault paths in reading order. Each part belongs to one rule file and cannot list parts of its own.".into());
        lines.push("- A part may name in `roles` the document roles it serves, such as `[plan, slice]`: `rules` then leaves it out of the answer for any other document and names it there. Without `roles` a part serves every document its rule file applies to.".into());
        if let Some((parent, _)) = super::path::part_location(path) {
            lines.push(format!("This part must be listed by `{parent}`."));
        } else if path.ends_with(".md") {
            lines.push(format!(
                "List each Markdown file directly in `{}/` once.",
                super::path::parts_folder(path)
            ));
        }
    } else if m.fields.is_empty() {
        lines.push("- none".to_owned());
    }
    let others: Vec<String> = FIELD_NAMES
        .iter()
        .filter(|n| m.field(n).is_none() && !(**n == "status" && PERSON_STATUS.contains(&role)))
        .map(|n| format!("`{n}`"))
        .collect();
    lines.push(String::new());
    lines.push(format!("Not on this role: {}.", others.join(", ")));
    if PERSON_STATUS.contains(&role) {
        lines.push("`status` here is the person's own, read by no judge.".to_owned());
    }
    lines.push(
        "Every other frontmatter key is the person's own: never required, judged or rewritten."
            .to_owned(),
    );
    lines.push(String::new());
    lines.push("## Body".to_owned());
    lines.push(String::new());
    lines.push(format!(
        "- An H1 title, then a lead: one paragraph right under the title, at most \
         {LEAD_MAX_CHARS} characters."
    ));
    // A card without a path describes every document of the role.
    let area = super::path::area_of(path).map_or("", |area| area.as_str());
    if role != Role::Account && super::isolation::requires_link(role.as_str(), area) {
        let instruction = match role {
            Role::Log => {
                "Link the documents this event concerns in the log body, or link to \
                the log from one of them."
            }
            Role::Note if path.is_empty() => {
                "Outside Accounts and Life, connect this note to a \
                related document with a body wikilink in either direction."
            }
            _ => {
                "Connect this document to a related document with a body wikilink in either direction."
            }
        };
        lines.push(format!("- {instruction}"));
    }
    for s in m.sections {
        lines.push(format!("- `## {s}`."));
    }
    for s in m.sections_after_planning {
        lines.push(format!(
            "- `## {s}` once the state is not `planned`: one paragraph added for each change of \
             state, earlier ones kept."
        ));
    }
    for s in m.optional_sections {
        lines.push(format!("- `## {s}`, optional."));
    }
    lines.push(format!(
        "- Optional dated claims: put one JSON object per line in a top-level `{}` fence. \
         Use a stable lowercase `key`, `source`, `valid_from` (YYYY-MM-DD) and either `value` \
         or `question`. Facts may set `kind` to {}. Keep disagreements. To resolve a record, \
         add an exclusive `valid_to`, `resolution` and `resolved_source`. A source is not a body link.",
        crate::evidence::INFO,
        crate::evidence::KINDS.join(", ")
    ));
    match role {
        Role::Log => lines.push(
            "- Log records are historical. Put a continuing fact in the note that owns it.".into(),
        ),
        Role::Plan | Role::Slice => lines.push(
            "- Finished records are historical. Finishing the last slice also affects the plan. \
             Move continuing facts to their owning notes in the same change."
                .into(),
        ),
        Role::Note | Role::Account => lines.push(
            "- `verified` dates the check of this document, not the start or end of a fact.".into(),
        ),
        _ => {}
    }
    lines.push(format!(
        "- New documents may contain at most {} characters, frontmatter included. The soft limit is {} characters. {}",
        thousands(limits.max),
        thousands(limits.soft),
        super::size::card_text(role, path)
    ));
    if limits.existing_max > limits.max {
        lines.push(format!(
            "- Existing documents may grow to {} characters. Above the new-document limit, \
             writes in this grace band receive a split advisory. Above the ceiling, an edit \
             must preserve or reduce the character count.",
            thousands(limits.existing_max)
        ));
    } else {
        lines.push("- Existing documents above the new-document limit may only stay the same size or shrink.".into());
    }
    lines.push(String::new());
    lines.push("## Needs approval".to_owned());
    lines.push(String::new());
    for kind in approvals(role) {
        let mut line = format!("- {}: {}.", kind.as_str(), approval_meaning(kind));
        if let Some(words) = never(role).filter(|_| kind == ApprovalKind::Deletion) {
            line.push(' ');
            line.push_str(words);
        }
        lines.push(line);
    }
    if let Some(words) = owners_word(role) {
        lines.push(String::new());
        lines.push("## Needs the owner's word".to_owned());
        lines.push(String::new());
        lines.push(words.to_owned());
    }
    lines.join("\n") + "\n"
}

fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cards_are_deterministic_and_complete() {
        for role in Role::ALL {
            let a = card(role, 8000, 16000);
            assert_eq!(a, card(role, 8000, 16000));
            assert!(a.starts_with(&format!("# Role: {}\n", role.as_str())));
            assert!(a.contains("- deletion: deleting or retiring the document."));
            assert_eq!(
                a.contains("no approval allows"),
                matches!(role, Role::Slice | Role::Plan | Role::Todo)
            );
            // What the owner decides and Core does not gate is named where it can happen.
            assert_eq!(
                a.contains("## Needs the owner's word"),
                matches!(role, Role::Slice | Role::Todo)
            );
            assert!(a.contains("New documents may contain at most 16,000 characters"));
            assert!(a.contains("Existing documents may grow to 20,000 characters"));
            assert!(a.contains("The soft limit is 8,000 characters"));
        }
        let slice = card(Role::Slice, 8000, 16000);
        assert!(slice.contains("- `state`: one of `planned`"));
        assert!(slice.contains("Required."));
        assert!(slice.contains("- `## Done When`."));
        assert!(slice.contains("- `## State Changes` once the state is not `planned`"));
        assert!(slice.contains("Each target is a slice of the same owner."));
        let rules = card(Role::Rules, 8000, 16000);
        assert!(rules.contains("full Vault paths in reading order"));
        assert!(rules.contains("- rule_change: any change to a rule document."));
        let note = card(Role::Note, 8000, 16000);
        assert!(note.contains("`status` here is the person's own"));
        assert!(card(Role::Account, 8000, 16000).contains("Each target is an account."));
        assert!(card(Role::Log, 8000, 16000).contains("- log_change:"));
        assert_eq!(thousands(1_000_000), "1,000,000");
        assert_eq!(thousands(999), "999");
    }
}
