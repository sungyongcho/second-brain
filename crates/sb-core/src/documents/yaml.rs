//! Strict, position-preserving frontmatter YAML.
//!
//! Events come from `saphyr-parser`; composition refuses anchors, aliases, explicit tags, more
//! than one document and nesting deeper than [`MAX_DEPTH`]. Plain scalars resolve by YAML 1.1
//! rules (`yes`/`no`/`on`/`off` booleans, `0x`/`0o`/`0b`/sexagesimal integers, dotted floats,
//! `~`/`null`, timestamps), and construction refuses merge keys, non-string or duplicate keys
//! and impossible dates. Every node keeps its character span, so frontmatter links can be
//! rewritten in place.

use std::sync::LazyLock;

use regex::Regex;
use saphyr_parser::{Event, Parser, ScalarStyle, ScanError};

use super::time::{Date, DateTime, WrittenTime, written_time};

/// Composition depth bound: a node with this many ancestors is refused.
pub const MAX_DEPTH: usize = 32;
/// Bound on flow collections open at once, checked on the raw text before parsing.
pub const MAX_FLOW_DEPTH: usize = 20_000;

/// A YAML error. `line` is 1-based and counts in the text the YAML was cut from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YamlError {
    pub detail: String,
    pub line: Option<usize>,
}

/// How a scalar was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Style {
    Plain,
    SingleQuoted,
    DoubleQuoted,
    Literal,
    Folded,
}

impl Style {
    /// The style's indicator (`'`, `"`, `|`, `>`), `None` for plain.
    pub fn indicator(self) -> Option<&'static str> {
        match self {
            Style::Plain => None,
            Style::SingleQuoted => Some("'"),
            Style::DoubleQuoted => Some("\""),
            Style::Literal => Some("|"),
            Style::Folded => Some(">"),
        }
    }
}

/// A composed node. `start`/`end` are character indices into the YAML text, `line` its 1-based
/// line there.
#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    pub kind: NodeKind,
    pub start: usize,
    pub end: usize,
    pub line: usize,
}

/// A node's content.
#[derive(Debug, Clone, PartialEq)]
pub enum NodeKind {
    Scalar { value: String, style: Style },
    Seq(Vec<Node>),
    Map(Vec<(Node, Node)>),
}

/// A constructed value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i128),
    Float(f64),
    Str(String),
    Date(Date),
    DateTime(DateTime),
    Seq(Vec<Value>),
    Map(Vec<(String, Value)>),
}

impl Value {
    /// The string, for a string value.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    /// The value under `key`, for a mapping.
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Map(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// The items of a list, or the value itself as one item.
    pub fn items(&self) -> Vec<&Value> {
        match self {
            Value::Seq(items) => items.iter().collect(),
            other => vec![other],
        }
    }

    /// The value as a finding quotes it: `null`, `true`, a number, a quoted text
    /// ([`crate::wording::quoted`]), a date or a timestamp in its ISO form, `[...]`, `{...}`.
    pub fn shown(&self) -> String {
        use crate::wording::quoted;
        match self {
            Value::Null => "null".to_owned(),
            Value::Bool(b) => b.to_string(),
            Value::Int(i) => i.to_string(),
            Value::Float(f) => format!("{f:?}"),
            Value::Str(s) => quoted(s),
            Value::Date(d) => d.to_string(),
            Value::DateTime(t) => iso_datetime(t),
            Value::Seq(items) => format!(
                "[{}]",
                items
                    .iter()
                    .map(Value::shown)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Value::Map(entries) => format!(
                "{{{}}}",
                entries
                    .iter()
                    .map(|(k, v)| format!("{}: {}", quoted(k), v.shown()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    /// The JSON form of the value (dates and timestamps as their written ISO text).
    pub fn to_json(&self) -> serde_json::Value {
        use serde_json::Value as J;
        match self {
            Value::Null => J::Null,
            Value::Bool(b) => J::Bool(*b),
            Value::Int(i) => i64::try_from(*i)
                .map(J::from)
                .unwrap_or_else(|_| J::String(i.to_string())),
            Value::Float(f) => serde_json::Number::from_f64(*f)
                .map(J::Number)
                .unwrap_or_else(|| J::String(format!("{f:?}"))),
            Value::Str(s) => J::String(s.clone()),
            Value::Date(d) => J::String(d.to_string()),
            Value::DateTime(t) => J::String(iso_datetime(t)),
            Value::Seq(items) => J::Array(items.iter().map(Value::to_json).collect()),
            Value::Map(entries) => J::Object(
                entries
                    .iter()
                    .map(|(k, v)| (k.clone(), v.to_json()))
                    .collect(),
            ),
        }
    }
}

fn iso_datetime(t: &DateTime) -> String {
    let mut out = format!("{}T{:02}:{:02}:{:02}", t.date, t.hour, t.minute, t.second);
    if t.microsecond != 0 {
        out.push_str(&format!(".{:06}", t.microsecond));
    }
    match t.offset {
        None => {}
        Some(0) => out.push_str("+00:00"),
        Some(o) => {
            let sign = if o < 0 { '-' } else { '+' };
            let o = o.unsigned_abs();
            out.push_str(&format!("{sign}{:02}:{:02}", o / 3600, (o % 3600) / 60));
        }
    }
    out
}

/// What a plain scalar resolves to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resolved {
    Null,
    Bool,
    Int,
    Float,
    Timestamp,
    Merge,
    ValueTag,
    Str,
}

static BOOL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:yes|Yes|YES|no|No|NO|true|True|TRUE|false|False|FALSE|on|On|ON|off|Off|OFF)$")
        .expect("bool")
});
static FLOAT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:[-+]?(?:[0-9][0-9_]*)\.[0-9_]*(?:[eE][-+][0-9]+)?|\.[0-9][0-9_]*(?:[eE][-+][0-9]+)?|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN))$",
    )
    .expect("float")
});
static INT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:[-+]?0b[0-1_]+|[-+]?0[0-7_]+|[-+]?(?:0|[1-9][0-9_]*)|[-+]?0x[0-9a-fA-F_]+|[-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+)$",
    )
    .expect("int")
});
static NULL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:~|null|Null|NULL|)$").expect("null"));
static TIMESTAMP_RESOLVE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]|[0-9][0-9][0-9][0-9]-[0-9][0-9]?-[0-9][0-9]?(?:[Tt]|[ \t]+)[0-9][0-9]?:[0-9][0-9]:[0-9][0-9](?:\.[0-9]*)?(?:[ \t]*(?:Z|[-+][0-9][0-9]?(?::[0-9][0-9])?))?)$",
    )
    .expect("timestamp resolver")
});
static TIMESTAMP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^([0-9][0-9][0-9][0-9])-([0-9][0-9]?)-([0-9][0-9]?)(?:(?:[Tt]|[ \t]+)([0-9][0-9]?):([0-9][0-9]):([0-9][0-9])(?:\.([0-9]*))?(?:[ \t]*(Z|([-+])([0-9][0-9]?)(?::([0-9][0-9]))?))?)?$",
    )
    .expect("timestamp")
});

fn resolve(value: &str) -> Resolved {
    let first = value.chars().next();
    let in_set = |set: &str| first.is_some_and(|c| set.contains(c));
    if in_set("yYnNtTfFoO") && BOOL_RE.is_match(value) {
        return Resolved::Bool;
    }
    if in_set("-+0123456789.") && FLOAT_RE.is_match(value) {
        return Resolved::Float;
    }
    if in_set("-+0123456789") && INT_RE.is_match(value) {
        return Resolved::Int;
    }
    if value == "<<" {
        return Resolved::Merge;
    }
    if (value.is_empty() || in_set("~nN")) && NULL_RE.is_match(value) {
        return Resolved::Null;
    }
    if in_set("0123456789") && TIMESTAMP_RESOLVE_RE.is_match(value) {
        return Resolved::Timestamp;
    }
    if value == "=" {
        return Resolved::ValueTag;
    }
    Resolved::Str
}

fn resolved(node: &Node) -> Resolved {
    match &node.kind {
        NodeKind::Scalar {
            value,
            style: Style::Plain,
        } => resolve(value),
        NodeKind::Scalar { .. } => Resolved::Str,
        _ => Resolved::Str,
    }
}

/// An upper bound of the flow collections open at once in `text`, and the character index at
/// which it first passes [`MAX_FLOW_DEPTH`]; brackets in quotes or comments are not counted.
pub fn flow_depth(text: &str) -> (usize, Option<usize>) {
    let (mut depth, mut deepest) = (0usize, 0usize);
    let mut crossing = None;
    let (mut quote, mut escaped, mut comment, mut previous) = (None, false, false, '\n');
    for (index, c) in text.chars().enumerate() {
        if comment {
            comment = c != '\n';
        } else if quote == Some('"') {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                quote = None;
            }
        } else if quote == Some('\'') {
            if c == '\'' {
                quote = None;
            }
        } else if c == '"' || c == '\'' {
            quote = Some(c);
        } else if c == '#' && matches!(previous, ' ' | '\t' | '\n') {
            comment = true;
        } else if c == '[' || c == '{' {
            depth += 1;
            deepest = deepest.max(depth);
            if crossing.is_none() && depth > MAX_FLOW_DEPTH {
                crossing = Some(index);
            }
        } else if c == ']' || c == '}' {
            depth = depth.saturating_sub(1);
        }
        previous = c;
    }
    (deepest, crossing)
}

/// Line offsets so composition errors and nodes report lines in the enclosing text.
struct Lines<'a> {
    yaml: &'a str,
    first_line: usize,
}

impl Lines<'_> {
    fn text_line(&self, yaml_line: usize) -> usize {
        self.first_line + yaml_line.saturating_sub(1)
    }

    fn line_of_char(&self, index: usize) -> usize {
        self.yaml.chars().take(index).filter(|c| *c == '\n').count() + 1
    }
}

fn scan_detail(error: &ScanError, yaml_chars: usize) -> String {
    let info = error.info();
    if error.marker().index() >= yaml_chars {
        format!("YAML error: {info} at the end of the frontmatter")
    } else {
        format!("YAML error: {info}")
    }
}

enum Open {
    Seq(Vec<Node>, usize, usize),
    Map(Vec<Node>, usize, usize),
}

/// Composes the single document of `yaml` (the text between the frontmatter fences).
/// `first_line` is the line of `yaml`'s first character in the enclosing text. An empty document
/// composes to `None`.
pub fn compose(yaml: &str, first_line: usize) -> Result<Option<Node>, YamlError> {
    let lines = Lines { yaml, first_line };
    let (depth, crossing) = flow_depth(yaml);
    if let Some(at) = crossing {
        return Err(YamlError {
            detail: format!(
                "YAML error: flow collections nested {depth} deep, over the bound of {MAX_FLOW_DEPTH}"
            ),
            line: Some(lines.text_line(lines.line_of_char(at))),
        });
    }
    let yaml_chars = yaml.chars().count();
    let mut stack: Vec<Open> = Vec::new();
    let mut root: Option<Node> = None;
    let mut documents = 0;
    let refuse = |detail: &str, line: usize| YamlError {
        detail: format!("YAML error: {detail}"),
        line: Some(lines.text_line(line)),
    };
    for item in Parser::new_from_str(yaml) {
        let (event, span) = item.map_err(|e| YamlError {
            detail: scan_detail(&e, yaml_chars),
            line: Some(lines.text_line(e.marker().line())),
        })?;
        let line = span.start.line();
        let (start, end) = (span.start.index(), span.end.index());
        let check = |anchor: usize, tagged: bool, depth: usize| -> Result<(), YamlError> {
            if anchor > 0 {
                Err(refuse("anchors and aliases are not allowed", line))
            } else if tagged {
                Err(refuse("explicit tags are not allowed", line))
            } else if depth >= MAX_DEPTH {
                Err(refuse(
                    &format!("nested deeper than {MAX_DEPTH} levels"),
                    line,
                ))
            } else {
                Ok(())
            }
        };
        let finished: Option<Node> = match event {
            Event::StreamStart | Event::StreamEnd | Event::DocumentEnd | Event::Nothing => None,
            Event::DocumentStart(_) => {
                documents += 1;
                if documents > 1 {
                    return Err(refuse("but found another document", line));
                }
                None
            }
            Event::Alias(_) => return Err(refuse("anchors and aliases are not allowed", line)),
            Event::Scalar(value, style, anchor, tag) => {
                check(anchor, tag.is_some(), stack.len())?;
                let style = match style {
                    ScalarStyle::Plain => Style::Plain,
                    ScalarStyle::SingleQuoted => Style::SingleQuoted,
                    ScalarStyle::DoubleQuoted => Style::DoubleQuoted,
                    ScalarStyle::Literal => Style::Literal,
                    ScalarStyle::Folded => Style::Folded,
                };
                Some(Node {
                    kind: NodeKind::Scalar {
                        value: value.into_owned(),
                        style,
                    },
                    start,
                    end,
                    line,
                })
            }
            Event::SequenceStart(anchor, tag) => {
                check(anchor, tag.is_some(), stack.len())?;
                stack.push(Open::Seq(Vec::new(), start, line));
                None
            }
            Event::MappingStart(anchor, tag) => {
                check(anchor, tag.is_some(), stack.len())?;
                stack.push(Open::Map(Vec::new(), start, line));
                None
            }
            Event::SequenceEnd | Event::MappingEnd => match stack.pop() {
                Some(Open::Seq(items, s, l)) => Some(Node {
                    kind: NodeKind::Seq(items),
                    start: s,
                    end,
                    line: l,
                }),
                Some(Open::Map(items, s, l)) => {
                    let mut pairs = Vec::with_capacity(items.len() / 2);
                    let mut it = items.into_iter();
                    while let (Some(k), Some(v)) = (it.next(), it.next()) {
                        pairs.push((k, v));
                    }
                    Some(Node {
                        kind: NodeKind::Map(pairs),
                        start: s,
                        end,
                        line: l,
                    })
                }
                None => None,
            },
        };
        if let Some(node) = finished {
            match stack.last_mut() {
                Some(Open::Seq(items, ..)) | Some(Open::Map(items, ..)) => items.push(node),
                None => root = Some(node),
            }
        }
    }
    Ok(root)
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Int(_) => "integer",
        Value::Float(_) => "float",
        Value::Str(_) => "string",
        Value::Date(_) => "date",
        Value::DateTime(_) => "timestamp",
        Value::Seq(_) => "sequence",
        Value::Map(_) => "mapping",
    }
}

struct Constructor<'a> {
    lines: Lines<'a>,
}

impl Constructor<'_> {
    fn error(&self, detail: String, node: &Node) -> YamlError {
        YamlError {
            detail: format!("YAML error: {detail}"),
            line: Some(self.lines.text_line(node.line)),
        }
    }

    fn scalar(&self, node: &Node) -> Result<Value, YamlError> {
        let NodeKind::Scalar { value, .. } = &node.kind else {
            unreachable!("scalar node")
        };
        Ok(match resolved(node) {
            Resolved::Str => Value::Str(value.clone()),
            Resolved::Null => Value::Null,
            Resolved::Bool => Value::Bool(matches!(
                value.to_ascii_lowercase().as_str(),
                "yes" | "true" | "on"
            )),
            Resolved::Int => Value::Int(parse_int(value).ok_or_else(|| YamlError {
                detail: format!(
                    "YAML error: integer {} is out of range",
                    crate::wording::quoted(value)
                ),
                line: None,
            })?),
            Resolved::Float => Value::Float(parse_float(value)),
            Resolved::Timestamp => timestamp(value)?,
            Resolved::Merge => {
                return Err(self.error(
                    "a plain << is the merge key and no value; quote it to write the text"
                        .to_owned(),
                    node,
                ));
            }
            Resolved::ValueTag => {
                return Err(self.error(
                    "a plain = is the value key and no value; quote it to write the text"
                        .to_owned(),
                    node,
                ));
            }
        })
    }

    /// Validates breadth first: a mapping's keys before its values, scalars at once, nested
    /// collections after their parent. The first fault found this way is the one reported.
    fn validate(&self, root: &Node) -> Result<(), YamlError> {
        let mut queue = std::collections::VecDeque::from([root]);
        while let Some(node) = queue.pop_front() {
            match &node.kind {
                NodeKind::Scalar { .. } => {
                    self.scalar(node)?;
                }
                NodeKind::Seq(items) => {
                    for item in items {
                        if matches!(item.kind, NodeKind::Scalar { .. }) {
                            self.scalar(item)?;
                        } else {
                            queue.push_back(item);
                        }
                    }
                }
                NodeKind::Map(pairs) => {
                    let mut seen: Vec<String> = Vec::new();
                    for (key, _) in pairs {
                        if resolved(key) == Resolved::Merge {
                            return Err(self.error("merge keys are not allowed".to_owned(), key));
                        }
                        let constructed = self.build(key)?;
                        let Value::Str(name) = constructed else {
                            let written = match &key.kind {
                                NodeKind::Scalar { value, .. } => value.clone(),
                                NodeKind::Seq(_) => "sequence".to_owned(),
                                NodeKind::Map(_) => "mapping".to_owned(),
                            };
                            return Err(self.error(
                                format!(
                                    "mapping key {} is not a string ({})",
                                    crate::wording::quoted(&written),
                                    type_name(&constructed)
                                ),
                                key,
                            ));
                        };
                        if seen.contains(&name) {
                            return Err(self.error(
                                format!("duplicate key {}", crate::wording::quoted(&name)),
                                key,
                            ));
                        }
                        seen.push(name);
                    }
                    for (_, value) in pairs {
                        if matches!(value.kind, NodeKind::Scalar { .. }) {
                            self.scalar(value)?;
                        } else {
                            queue.push_back(value);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn build(&self, node: &Node) -> Result<Value, YamlError> {
        match &node.kind {
            NodeKind::Scalar { .. } => self.scalar(node),
            NodeKind::Seq(items) => Ok(Value::Seq(
                items
                    .iter()
                    .map(|i| self.build(i))
                    .collect::<Result<_, _>>()?,
            )),
            NodeKind::Map(pairs) => {
                let mut entries = Vec::with_capacity(pairs.len());
                for (k, v) in pairs {
                    let key = match self.build(k)? {
                        Value::Str(s) => s,
                        other => other.shown(),
                    };
                    entries.push((key, self.build(v)?));
                }
                Ok(Value::Map(entries))
            }
        }
    }
}

fn parse_int(written: &str) -> Option<i128> {
    let mut value: String = written.chars().filter(|c| *c != '_').collect();
    let mut sign = 1i128;
    if let Some(rest) = value.strip_prefix('-') {
        sign = -1;
        value = rest.to_owned();
    } else if let Some(rest) = value.strip_prefix('+') {
        value = rest.to_owned();
    }
    let magnitude = if value == "0" {
        0
    } else if let Some(bin) = value.strip_prefix("0b") {
        i128::from_str_radix(bin, 2).ok()?
    } else if let Some(hex) = value.strip_prefix("0x") {
        i128::from_str_radix(hex, 16).ok()?
    } else if value.starts_with('0') {
        i128::from_str_radix(&value, 8).ok()?
    } else if value.contains(':') {
        let mut total: i128 = 0;
        for part in value.split(':') {
            total = total
                .checked_mul(60)?
                .checked_add(part.parse::<i128>().ok()?)?;
        }
        total
    } else {
        value.parse::<i128>().ok()?
    };
    Some(sign * magnitude)
}

fn parse_float(written: &str) -> f64 {
    let mut value: String = written
        .chars()
        .filter(|c| *c != '_')
        .collect::<String>()
        .to_lowercase();
    let mut sign = 1.0;
    if let Some(rest) = value.strip_prefix('-') {
        sign = -1.0;
        value = rest.to_owned();
    } else if let Some(rest) = value.strip_prefix('+') {
        value = rest.to_owned();
    }
    if value == ".inf" {
        return sign * f64::INFINITY;
    }
    if value == ".nan" {
        return f64::NAN;
    }
    if value.contains(':') {
        let mut total = 0.0;
        for part in value.split(':') {
            total = total * 60.0 + part.parse::<f64>().unwrap_or(0.0);
        }
        return sign * total;
    }
    let normalized = if value.ends_with('.') {
        format!("{value}0")
    } else if value.starts_with('.') {
        format!("0{value}")
    } else {
        value.replace(".e", ".0e")
    };
    sign * normalized.parse::<f64>().unwrap_or(f64::NAN)
}

fn timestamp(written: &str) -> Result<Value, YamlError> {
    let invalid = || YamlError {
        detail: format!(
            "YAML error: invalid date or time {}",
            crate::wording::quoted(written)
        ),
        line: None,
    };
    let c = TIMESTAMP_RE.captures(written).ok_or_else(invalid)?;
    let pad2 = |s: &str| format!("{s:0>2}");
    let mut canonical = format!("{}-{}-{}", &c[1], pad2(&c[2]), pad2(&c[3]));
    if let Some(hour) = c.get(4) {
        canonical.push_str(&format!("T{}:{}:{}", pad2(hour.as_str()), &c[5], &c[6]));
        if let Some(fraction) = c.get(7) {
            canonical.push('.');
            canonical.push_str(fraction.as_str());
        }
        match c.get(9) {
            Some(sign) => {
                canonical.push_str(sign.as_str());
                canonical.push_str(&pad2(&c[10]));
                canonical.push(':');
                canonical.push_str(c.get(11).map_or("00", |m| m.as_str()));
            }
            None => canonical.push('Z'),
        }
    }
    match written_time(&canonical).ok_or_else(invalid)? {
        WrittenTime::Date(date) => Ok(Value::Date(date)),
        WrittenTime::DateTime(mut t) => {
            // A written `Z` is UTC; no zone at all is a naive time.
            if c.get(8).is_none() {
                t.offset = None;
            }
            Ok(Value::DateTime(t))
        }
    }
}

/// Constructs a composed document. `None` (an empty document) constructs to [`Value::Null`].
pub fn construct(root: Option<&Node>, yaml: &str, first_line: usize) -> Result<Value, YamlError> {
    let Some(root) = root else {
        return Ok(Value::Null);
    };
    let constructor = Constructor {
        lines: Lines { yaml, first_line },
    };
    constructor.validate(root)?;
    constructor.build(root)
}

/// Composes and constructs `yaml` in one step.
pub fn load(yaml: &str, first_line: usize) -> Result<(Option<Node>, Value), YamlError> {
    let root = compose(yaml, first_line)?;
    let value = construct(root.as_ref(), yaml, first_line)?;
    Ok((root, value))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detail(yaml: &str) -> (String, Option<usize>) {
        let e = load(yaml, 2).unwrap_err();
        (e.detail, e.line)
    }

    #[test]
    fn strict_refusals() {
        assert_eq!(
            detail("base: &a 1\n"),
            (
                "YAML error: anchors and aliases are not allowed".into(),
                Some(2)
            )
        );
        assert_eq!(
            detail("a: !!str x\n").0,
            "YAML error: explicit tags are not allowed"
        );
        assert_eq!(
            detail("v: 1\nv: 2\n"),
            ("YAML error: duplicate key \"v\"".into(), Some(3))
        );
        assert_eq!(
            detail("1: one\n").0,
            "YAML error: mapping key \"1\" is not a string (integer)"
        );
        assert_eq!(
            detail("v: 2026-02-31\n"),
            (
                "YAML error: invalid date or time \"2026-02-31\"".into(),
                None
            )
        );
        assert_eq!(
            detail("key: [unclosed\n"),
            (
                "YAML error: while parsing a flow sequence, expected ',' or ']' at the end of \
                 the frontmatter"
                    .into(),
                Some(3)
            )
        );
    }

    #[test]
    fn yaml_one_one_resolution() {
        let (_, v) = load("a: yes\nb: 0x1F\nc: 017\nd: 1:30\ne: 1.5\nf: ~\ng: 1e3\nh: 2026-01-02\ni: 2026-01-02 03:04:05\n", 1).unwrap();
        assert_eq!(v.get("a"), Some(&Value::Bool(true)));
        assert_eq!(v.get("b"), Some(&Value::Int(31)));
        assert_eq!(v.get("c"), Some(&Value::Int(15)));
        assert_eq!(v.get("d"), Some(&Value::Int(90)));
        assert_eq!(v.get("e"), Some(&Value::Float(1.5)));
        assert_eq!(v.get("f"), Some(&Value::Null));
        assert_eq!(v.get("g"), Some(&Value::Str("1e3".into())));
        assert_eq!(v.get("h").unwrap().shown(), "2026-01-02");
        assert_eq!(v.get("i").unwrap().shown(), "2026-01-02T03:04:05");
        let (_, v) = load("t: 2026-01-02T03:04:00+01:00\n", 1).unwrap();
        assert_eq!(v.get("t").unwrap().shown(), "2026-01-02T03:04:00+01:00");
    }
}
