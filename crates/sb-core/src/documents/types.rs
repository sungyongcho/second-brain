//! Roles, areas, finding codes and problems shared by the document judge and the plan gate.

use std::fmt;

/// The seven fixed top-level areas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Area {
    Projects,
    Accounts,
    Deployments,
    Devices,
    Life,
    Notes,
    System,
}

impl Area {
    /// Every area, in layout order.
    pub const ALL: [Area; 7] = [
        Area::Projects,
        Area::Accounts,
        Area::Deployments,
        Area::Devices,
        Area::Life,
        Area::Notes,
        Area::System,
    ];

    /// The folder name.
    pub fn as_str(self) -> &'static str {
        match self {
            Area::Projects => "Projects",
            Area::Accounts => "Accounts",
            Area::Deployments => "Deployments",
            Area::Devices => "Devices",
            Area::Life => "Life",
            Area::Notes => "Notes",
            Area::System => "System",
        }
    }

    /// The area named by a folder.
    pub fn from_name(name: &str) -> Option<Area> {
        Area::ALL.into_iter().find(|a| a.as_str() == name)
    }
}

impl fmt::Display for Area {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a Vault path holds, from the path alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileKind {
    /// A Markdown document under the fixed layout.
    Document,
    /// Any other file (not Markdown, or Markdown at the root other than `PRINCIPAL.md`).
    NotDocument,
    /// A Markdown file outside the layout, or an invalid entry in a rule parts folder.
    OutsideLayout,
}

impl FileKind {
    /// The kind's name.
    pub fn as_str(self) -> &'static str {
        match self {
            FileKind::Document => "document",
            FileKind::NotDocument => "not_document",
            FileKind::OutsideLayout => "outside_layout",
        }
    }
}

impl fmt::Display for FileKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The eight document roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Role {
    Hub,
    Rules,
    Todo,
    Plan,
    Slice,
    Log,
    Account,
    Note,
}

impl Role {
    /// Every role.
    pub const ALL: [Role; 8] = [
        Role::Hub,
        Role::Rules,
        Role::Todo,
        Role::Plan,
        Role::Slice,
        Role::Log,
        Role::Account,
        Role::Note,
    ];

    /// The role's name.
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Hub => "hub",
            Role::Rules => "rules",
            Role::Todo => "todo",
            Role::Plan => "plan",
            Role::Slice => "slice",
            Role::Log => "log",
            Role::Account => "account",
            Role::Note => "note",
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How a finding acts on a change set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Effect {
    /// The document is unreadable as a document: never indexed, any write naming it refused.
    Reject,
    /// A write that adds or worsens it is refused; a pre-existing one is reported as existing.
    Block,
    /// Never refuses; reported on written documents only.
    Report,
}

impl Effect {
    /// The effect's name.
    pub fn as_str(self) -> &'static str {
        match self {
            Effect::Reject => "reject",
            Effect::Block => "block",
            Effect::Report => "report",
        }
    }
}

macro_rules! codes {
    ($($variant:ident => $slug:literal, $effect:ident;)*) => {
        /// Every finding code: the 30 document-judge codes and the 19 plan-gate codes.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum Code {
            $($variant,)*
        }

        impl Code {
            /// Every code, judge codes first.
            pub const ALL: &'static [Code] = &[$(Code::$variant,)*];

            /// The code's slug.
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Code::$variant => $slug,)*
                }
            }

            /// The code's effect.
            pub fn effect(self) -> Effect {
                match self {
                    $(Code::$variant => Effect::$effect,)*
                }
            }

            /// The code named by a slug.
            pub fn from_slug(slug: &str) -> Option<Code> {
                match slug {
                    $($slug => Some(Code::$variant),)*
                    _ => None,
                }
            }
        }
    };
}

codes! {
    PathSyntax => "path_syntax", Reject;
    OutsideLayout => "outside_layout", Reject;
    Unreadable => "unreadable", Reject;
    TextInvalid => "text_invalid", Reject;
    FrontmatterInvalid => "frontmatter_invalid", Reject;
    StructureForm => "structure_form", Reject;
    NestingTooDeep => "nesting_too_deep", Reject;
    BodyUnparsed => "body_unparsed", Reject;
    NotWritable => "not_writable", Reject;
    TitleMissing => "title_missing", Block;
    LeadMissing => "lead_missing", Block;
    LeadTooLong => "lead_too_long", Block;
    FieldMissing => "field_missing", Block;
    FieldInvalid => "field_invalid", Block;
    FieldMisplaced => "field_misplaced", Block;
    TargetRole => "target_role", Block;
    RepositoryNotAbsolute => "repository_not_absolute", Block;
    RepositoryHeld => "repository_held", Block;
    SectionMissing => "section_missing", Block;
    SizeExceeded => "size_exceeded", Block;
    AuthAccountUnresolved => "auth_account_unresolved", Block;
    PossibleDuplicate => "possible_duplicate", Block;
    LinkUnresolved => "link_unresolved", Block;
    LinkUnrewritable => "link_unrewritable", Block;
    SuccessorMissing => "successor_missing", Block;
    RetirementNotAllowed => "retirement_not_allowed", Block;
    MarkdownLink => "markdown_link", Report;
    PathCaseCollision => "path_case_collision", Block;
    OrphanNote => "orphan_note", Block;
    BrokenAnchor => "broken_anchor", Block;
    TransitionInvalid => "transition_invalid", Block;
    BackToPlanned => "back_to_planned", Block;
    StateReasonMissing => "state_reason_missing", Block;
    FinishedChanged => "finished_changed", Block;
    DoneWhenMissing => "done_when_missing", Block;
    DoneWhenChanged => "done_when_changed", Block;
    DependencySelf => "dependency_self", Block;
    DependencyCycle => "dependency_cycle", Block;
    OrderMissing => "order_missing", Block;
    OrderDuplicated => "order_duplicated", Block;
    RankInvertsDependency => "rank_inverts_dependency", Block;
    PlanWithoutSlices => "plan_without_slices", Block;
    SliceWithoutPlan => "slice_without_plan", Block;
    DependencyUnsatisfied => "dependency_unsatisfied", Block;
    DependencyCancelled => "dependency_cancelled", Block;
    NewPlanPlacement => "new_plan_placement", Block;
    FollowerUnhandled => "follower_unhandled", Block;
    MoveWhyUnchanged => "move_why_unchanged", Block;
    SliceInCancelledPlan => "slice_in_cancelled_plan", Block;
}

impl Code {
    /// The 30 document-judge codes.
    pub fn judge_codes() -> &'static [Code] {
        &Code::ALL[..Code::TransitionInvalid as usize]
    }

    /// The 19 plan-gate codes.
    pub fn gate_codes() -> &'static [Code] {
        &Code::ALL[Code::TransitionInvalid as usize..]
    }

    /// Whether the code belongs to the plan gate.
    pub fn is_gate(self) -> bool {
        self >= Code::TransitionInvalid
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One finding. `quantity` is a measured size, length or count the constraint is about; it sits
/// beside the finding's identity, which is `(code, path, field, constraint, holds)`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Problem {
    pub code: Code,
    pub path: String,
    pub detail: String,
    pub line: Option<usize>,
    pub field: Option<String>,
    pub constraint: Option<String>,
    pub quantity: Option<usize>,
    /// For a field link's target, the role of the document the target holds.
    pub holds: Option<Role>,
}

impl Problem {
    /// A problem with only a code, a path and a detail.
    pub fn new(code: Code, path: impl Into<String>, detail: impl Into<String>) -> Problem {
        Problem {
            code,
            path: path.into(),
            detail: detail.into(),
            line: None,
            field: None,
            constraint: None,
            quantity: None,
            holds: None,
        }
    }

    /// Sets the line.
    pub fn at(mut self, line: Option<usize>) -> Problem {
        self.line = line;
        self
    }

    /// Sets the field.
    pub fn field(mut self, field: impl Into<String>) -> Problem {
        self.field = Some(field.into());
        self
    }

    /// Sets the field when there is one.
    pub fn field_opt(mut self, field: Option<String>) -> Problem {
        self.field = field;
        self
    }

    /// Sets the constraint.
    pub fn constraint(mut self, constraint: impl Into<String>) -> Problem {
        self.constraint = Some(constraint.into());
        self
    }

    /// Sets the quantity.
    pub fn quantity(mut self, quantity: usize) -> Problem {
        self.quantity = Some(quantity);
        self
    }

    /// The code's effect.
    pub fn effect(&self) -> Effect {
        self.code.effect()
    }

    /// The identity two findings share when one stands in for the other across a change.
    pub fn key(&self) -> ProblemKey {
        (
            self.code,
            self.path.clone(),
            self.field.clone(),
            self.constraint.clone(),
            self.holds,
        )
    }
}

/// See [`Problem::key`].
pub type ProblemKey = (Code, String, Option<String>, Option<String>, Option<Role>);

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.path)?;
        if let Some(line) = self.line {
            write!(f, ":{line}")?;
        }
        write!(f, ": {}: {}", self.code, self.detail)
    }
}

/// Slice states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SliceState {
    Planned,
    InProgress,
    Implemented,
    Deployed,
    Observing,
    Held,
    Completed,
    Cancelled,
}

impl SliceState {
    /// Every state, in table order.
    pub const ALL: [SliceState; 8] = [
        SliceState::Planned,
        SliceState::InProgress,
        SliceState::Implemented,
        SliceState::Deployed,
        SliceState::Observing,
        SliceState::Held,
        SliceState::Completed,
        SliceState::Cancelled,
    ];

    /// The state's name.
    pub fn as_str(self) -> &'static str {
        match self {
            SliceState::Planned => "planned",
            SliceState::InProgress => "in_progress",
            SliceState::Implemented => "implemented",
            SliceState::Deployed => "deployed",
            SliceState::Observing => "observing",
            SliceState::Held => "held",
            SliceState::Completed => "completed",
            SliceState::Cancelled => "cancelled",
        }
    }

    /// The state named.
    pub fn from_name(name: &str) -> Option<SliceState> {
        SliceState::ALL.into_iter().find(|s| s.as_str() == name)
    }

    /// `completed` or `cancelled`.
    pub fn is_finished(self) -> bool {
        matches!(self, SliceState::Completed | SliceState::Cancelled)
    }

    /// `in_progress`, `implemented`, `deployed` or `observing`.
    pub fn is_running(self) -> bool {
        matches!(
            self,
            SliceState::InProgress
                | SliceState::Implemented
                | SliceState::Deployed
                | SliceState::Observing
        )
    }
}

impl fmt::Display for SliceState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Kinds of change a role card names. Local governance gates some of them ([`is_gated`]).
///
/// [`is_gated`]: ApprovalKind::is_gated
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ApprovalKind {
    Posting,
    Revival,
    Hold,
    OrderMove,
    Cancellation,
    Deletion,
    RuleChange,
    LogChange,
    EvidenceLoss,
    /// Every write under `[governance] gate_all_writes = true`.
    ManualReview,
}

impl ApprovalKind {
    /// The kind's name.
    pub fn as_str(self) -> &'static str {
        match self {
            ApprovalKind::Posting => "posting",
            ApprovalKind::Revival => "revival",
            ApprovalKind::Hold => "hold",
            ApprovalKind::OrderMove => "order_move",
            ApprovalKind::Cancellation => "cancellation",
            ApprovalKind::Deletion => "deletion",
            ApprovalKind::RuleChange => "rule_change",
            ApprovalKind::LogChange => "log_change",
            ApprovalKind::EvidenceLoss => "evidence_loss",
            ApprovalKind::ManualReview => "manual_review",
        }
    }

    /// The kinds a local write is gated on: a rule document change, a written log change,
    /// evidence loss, every deletion, and every write in strict mode (`manual_review`).
    pub fn is_gated(self) -> bool {
        matches!(
            self,
            ApprovalKind::RuleChange
                | ApprovalKind::LogChange
                | ApprovalKind::EvidenceLoss
                | ApprovalKind::Deletion
                | ApprovalKind::ManualReview
        )
    }

    /// Every kind.
    pub const ALL: [ApprovalKind; 10] = [
        ApprovalKind::Posting,
        ApprovalKind::Revival,
        ApprovalKind::Hold,
        ApprovalKind::OrderMove,
        ApprovalKind::Cancellation,
        ApprovalKind::Deletion,
        ApprovalKind::RuleChange,
        ApprovalKind::LogChange,
        ApprovalKind::EvidenceLoss,
        ApprovalKind::ManualReview,
    ];

    /// The kind named `name`.
    pub fn parse(name: &str) -> Option<ApprovalKind> {
        ApprovalKind::ALL.into_iter().find(|k| k.as_str() == name)
    }
}

impl fmt::Display for ApprovalKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
