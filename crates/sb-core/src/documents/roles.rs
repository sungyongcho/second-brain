//! Role models: the fields and sections each role holds, field shapes, sign-in providers and
//! the judge's configurable rules.

use super::time::written_time;
use super::types::Role;
use super::yaml::Value;

/// The longest lead paragraph, in Unicode scalar values.
pub const LEAD_MAX_CHARS: usize = 300;

/// How a field's value is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    Status,
    Repositories,
    Links,
    LinkOrLinks,
    State,
    Text,
    TextOrTexts,
    Observed,
}

impl Shape {
    /// The shape as the judge words it.
    pub fn text(self) -> &'static str {
        match self {
            Shape::Status => {
                "one of `planned`, `active`, `paused`, `completed`, `cancelled`, or null"
            }
            Shape::Repositories => {
                "a list of mappings, each with `local`: the absolute path of a Git root (its other \
                 keys are the person's)"
            }
            Shape::Links => "a list of full-path wikilinks",
            Shape::LinkOrLinks => "a full-path wikilink or a list of them, or null",
            Shape::State => {
                "one of `planned`, `in_progress`, `implemented`, `deployed`, `observing`, `held`, \
                 `completed`, `cancelled`"
            }
            Shape::Text => "a non-empty text",
            Shape::TextOrTexts => "a text or a list of texts, or null",
            Shape::Observed => {
                "a date `YYYY-MM-DD` or an ISO 8601 timestamp with an offset, or null"
            }
        }
    }
}

/// A field of a role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Field {
    pub name: &'static str,
    pub shape: Shape,
    /// The role a link field's targets hold.
    pub target: Option<Role>,
    /// Whether the targets share the document's owner.
    pub same_owner: bool,
    pub required: bool,
}

const fn field(name: &'static str, shape: Shape) -> Field {
    Field {
        name,
        shape,
        target: None,
        same_owner: false,
        required: false,
    }
}

const fn link_field(name: &'static str, shape: Shape, target: Role, same_owner: bool) -> Field {
    Field {
        name,
        shape,
        target: Some(target),
        same_owner,
        required: false,
    }
}

const VERIFIED: Field = field("verified", Shape::Observed);

/// Fields shared by role checks. Rule manifests additionally own `parts`.
pub const FIELD_NAMES: [&str; 10] = [
    "status",
    "repositories",
    "order",
    "depends_on",
    "state",
    "login_method",
    "auth_account",
    "distinct_from",
    "verified",
    "kept_whole",
];

/// The roles on which `status` is the person's key.
pub const PERSON_STATUS: [Role; 2] = [Role::Account, Role::Note];

/// What a role holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoleModel {
    pub role: Role,
    pub fields: &'static [Field],
    pub sections: &'static [&'static str],
    pub sections_after_planning: &'static [&'static str],
    pub optional_sections: &'static [&'static str],
}

impl RoleModel {
    pub fn field(&self, name: &str) -> Option<&'static Field> {
        self.fields.iter().find(|f| f.name == name)
    }
}

const HUB_FIELDS: &[Field] = &[
    field("status", Shape::Status),
    field("repositories", Shape::Repositories),
];
const TODO_FIELDS: &[Field] = &[link_field("order", Shape::Links, Role::Plan, true)];
const PLAN_FIELDS: &[Field] = &[link_field("depends_on", Shape::Links, Role::Plan, true)];
const SLICE_FIELDS: &[Field] = &[
    Field {
        required: true,
        ..field("state", Shape::State)
    },
    link_field("depends_on", Shape::Links, Role::Slice, true),
];
const ACCOUNT_FIELDS: &[Field] = &[
    field("login_method", Shape::TextOrTexts),
    link_field("auth_account", Shape::LinkOrLinks, Role::Account, false),
    link_field("distinct_from", Shape::Links, Role::Account, false),
    VERIFIED,
];
const NOTE_FIELDS: &[Field] = &[VERIFIED, field("kept_whole", Shape::Text)];

/// The model of a role.
pub fn model(role: Role) -> RoleModel {
    let empty = RoleModel {
        role,
        fields: &[],
        sections: &[],
        sections_after_planning: &[],
        optional_sections: &[],
    };
    match role {
        Role::Hub => RoleModel {
            fields: HUB_FIELDS,
            ..empty
        },
        Role::Rules => empty,
        Role::Todo => RoleModel {
            fields: TODO_FIELDS,
            optional_sections: &["Order"],
            ..empty
        },
        Role::Plan => RoleModel {
            fields: PLAN_FIELDS,
            ..empty
        },
        Role::Slice => RoleModel {
            fields: SLICE_FIELDS,
            sections: &["Scope", "Done When"],
            sections_after_planning: &["State Changes"],
            ..empty
        },
        Role::Log => RoleModel {
            sections: &["Outcome"],
            ..empty
        },
        Role::Account => RoleModel {
            fields: ACCOUNT_FIELDS,
            ..empty
        },
        Role::Note => RoleModel {
            fields: NOTE_FIELDS,
            ..empty
        },
    }
}

/// Whether a value is an observation time: null, a date, a timestamp with an offset, or text
/// written as one.
pub fn observed(value: &Value) -> bool {
    match value {
        Value::Null | Value::Date(_) => true,
        Value::DateTime(t) => t.offset.is_some(),
        Value::Str(s) => written_time(s).is_some(),
        _ => false,
    }
}

/// An identity provider another service signs in with (`System/rules/Accounts.md`, Sign-in).
#[derive(Debug, Clone)]
pub struct SignInProvider {
    pub name: String,
    login: fancy_regex::Regex,
    own_services: regex::Regex,
}

/// A provider pattern that does not compile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternError {
    pub provider: String,
    pub detail: String,
}

impl std::fmt::Display for PatternError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "sign-in provider {}: {}", self.provider, self.detail)
    }
}

impl std::error::Error for PatternError {}

impl SignInProvider {
    /// A provider. `login` patterns match a `login_method` text where no ASCII letter or digit
    /// touches them (`_` does not count, so `google_oauth` names Google); `login_anywhere`
    /// patterns match anywhere, for scripts that join particles to a name; `services` patterns
    /// name the provider's own services. All match case-insensitively.
    pub fn new(
        name: &str,
        login: &[&str],
        login_anywhere: &[&str],
        services: &[&str],
    ) -> Result<SignInProvider, PatternError> {
        let error = |e: String| PatternError {
            provider: name.to_owned(),
            detail: e,
        };
        if login.is_empty() && login_anywhere.is_empty() {
            return Err(error("no login pattern".to_owned()));
        }
        if services.is_empty() {
            return Err(error("no service pattern".to_owned()));
        }
        let mut alternatives = Vec::new();
        if !login.is_empty() {
            alternatives.push(format!(
                "(?<![A-Za-z0-9])(?:{})(?![A-Za-z0-9])",
                login.join("|")
            ));
        }
        alternatives.extend(login_anywhere.iter().map(|p| format!("(?:{p})")));
        let login = fancy_regex::Regex::new(&format!("(?i){}", alternatives.join("|")))
            .map_err(|e| error(e.to_string()))?;
        let own_services = regex::Regex::new(&format!("(?i){}", services.join("|")))
            .map_err(|e| error(e.to_string()))?;
        Ok(SignInProvider {
            name: name.to_owned(),
            login,
            own_services,
        })
    }

    /// Whether a login method text names the provider.
    pub fn named_in(&self, method: &str) -> bool {
        self.login.is_match(method).unwrap_or(false)
    }

    /// Whether a service is the provider's own.
    pub fn is_own(&self, service: &str) -> bool {
        self.own_services.is_match(service)
    }
}

/// The built-in Latin providers: X, Apple ID, Google and GitHub.
pub fn default_providers() -> Vec<SignInProvider> {
    [
        ("X", &["X|Twitter"][..], &[r"\b(X|Twitter)\b"][..]),
        (
            "Apple ID",
            &[r"Apple(?:\s*ID)?"][..],
            &[r"\b(Apple|iCloud)\b"][..],
        ),
        ("Google", &["Google"][..], &[r"\bGoogle\b"][..]),
        ("GitHub", &["GitHub"][..], &[r"\bGitHub\b"][..]),
    ]
    .into_iter()
    .map(|(name, login, services)| {
        SignInProvider::new(name, login, &[], services).expect("built-in provider")
    })
    .collect()
}

/// The judge's configurable rules.
#[derive(Debug, Clone)]
pub struct JudgeRules {
    /// Above this many characters a written document draws a soft advisory.
    pub soft_doc_chars: usize,
    /// Maximum size of a newly created document.
    pub max_doc_chars: usize,
    /// Additional characters allowed when updating an existing document.
    pub grace_doc_chars: Option<usize>,
    pub providers: Vec<SignInProvider>,
}

impl Default for JudgeRules {
    fn default() -> JudgeRules {
        JudgeRules {
            soft_doc_chars: 8000,
            max_doc_chars: 16000,
            grace_doc_chars: None,
            providers: default_providers(),
        }
    }
}

impl JudgeRules {
    pub(crate) fn size_limits(&self) -> super::size::SizeLimits {
        super::size::SizeLimits::new(
            self.soft_doc_chars,
            self.max_doc_chars,
            self.grace_doc_chars,
        )
    }

    /// The providers other than the account's own service that its `login_method` signs in
    /// through.
    pub fn other_providers(
        &self,
        login_method: Option<&Value>,
        service: &str,
    ) -> Vec<&SignInProvider> {
        let methods: Vec<&str> = login_method
            .map(|v| v.items().into_iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        self.providers
            .iter()
            .filter(|p| methods.iter().any(|m| p.named_in(m)) && !p.is_own(service))
            .collect()
    }

    /// Adds a provider, replacing a built-in one of the same name.
    pub fn with_provider(mut self, provider: SignInProvider) -> JudgeRules {
        match self.providers.iter_mut().find(|p| p.name == provider.name) {
            Some(slot) => *slot = provider,
            None => self.providers.push(provider),
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(method: &str) -> Vec<String> {
        JudgeRules::default()
            .other_providers(Some(&Value::Str(method.into())), "gitlab")
            .into_iter()
            .map(|p| p.name.clone())
            .collect()
    }

    #[test]
    fn latin_providers_match_on_ascii_boundaries() {
        assert_eq!(named("Sign in with GitHub"), ["GitHub"]);
        assert_eq!(named("google_oauth"), ["Google"]);
        assert_eq!(named("Googler"), Vec::<String>::new());
        assert_eq!(named("Apple ID"), ["Apple ID"]);
        assert_eq!(named("x"), ["X"]);
        assert_eq!(named("xbox"), Vec::<String>::new());
        assert!(
            JudgeRules::default()
                .other_providers(Some(&Value::Str("GitHub".into())), "github")
                .is_empty()
        );
    }

    #[test]
    fn providers_extend_through_rules() {
        // A provider named in another script, matched wherever it appears.
        let name = "\u{30e9}\u{30a4}\u{30f3}";
        let rules = JudgeRules::default().with_provider(
            SignInProvider::new("Line", &["LINE"], &[name], &[r"\bLINE\b"]).unwrap(),
        );
        let method = Value::Str(format!("{name}\u{3067}"));
        let found = rules.other_providers(Some(&method), "slack");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "Line");
        assert!(SignInProvider::new("Bad", &["("], &[], &["x"]).is_err());
    }

    #[test]
    fn observed_values() {
        assert!(observed(&Value::Null));
        assert!(observed(&Value::Str("2026-01-02".into())));
        assert!(!observed(&Value::Str("yesterday".into())));
        assert!(!observed(&Value::Int(3)));
    }
}
