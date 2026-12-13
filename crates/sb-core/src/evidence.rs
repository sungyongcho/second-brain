//! Evidence records: the sourced, dated facts and open questions a note states.
//!
//! A note opts in with a top-level fenced block whose info string is `sb-evidence`, holding one
//! strict JSON object per non-blank line:
//!
//! ````text
//! ```sb-evidence
//! {"key":"contract.price","value":"44.00","source":"agreement p.4","valid_from":"2024-05-13","valid_to":"2024-09-09","kind":"decision"}
//! {"key":"contract.price","question":"Which value applies?","source":"agreement p.4","valid_from":"2024-09-09"}
//! ```
//! ````
//!
//! Every record names its `key`, its `source` and the day its period starts (`valid_from`), and
//! holds a `value` (a fact) or a `question` (an open question), never both. `valid_to` ends the
//! period and is exclusive; without it the period is open. A fact has a `kind`
//! ([`KINDS`], [`DEFAULT_KIND`] when not written). `resolution` and `resolved_source` come
//! together and say what closed a period: a fact may carry them when it has a `valid_to`, and a
//! question is closed by exactly the three of them. `observed_at` is the day the record was
//! observed, which is not the day it took effect. A record never replaces another: an earlier
//! period is closed by writing its `valid_to`, and two records of one key whose periods overlap
//! both stand for the reader to resolve.
//!
//! [`read`] reads the blocks of a text leniently (the valid records and every [`Fault`]),
//! [`parse`] strictly, and [`problems`] gives the faults as the judge's findings, so a write or a
//! proposal that adds a malformed record is refused like any other blocked change. Only a fence
//! Core reads as top-level code opens a block: a fence inside a quote, a list item or a longer
//! fence is an example, and so is the frontmatter. The index holds the records of every admitted
//! note in `note_evidence`; [`load`] reads them back.

use std::fmt;

use rusqlite::{Connection, params};
use serde::Serialize;
use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use serde_json::Value as Json;

use crate::documents::markdown::{Body, is_blank, parse_body};
use crate::documents::text::{forbidden, split};
use crate::documents::time::parse_date;
use crate::documents::{Code, Problem, Role, revision};
use crate::wording::{quoted, strip};

/// The info string of an evidence block, and the field its findings name.
pub const INFO: &str = "sb-evidence";

/// The kinds of a fact.
pub const KINDS: [&str; 4] = ["observation", "decision", "inference", "absence"];

/// The kind of a fact that writes none.
pub const DEFAULT_KIND: &str = "observation";

/// The most Unicode scalar values of a `key`.
pub const MAX_KEY_CHARS: usize = 128;

/// The most Unicode scalar values of a `value`, `question`, `source`, `resolution` or
/// `resolved_source`.
pub const MAX_TEXT_CHARS: usize = 512;

/// The most records one note holds.
pub const MAX_RECORDS: usize = 128;

/// The code of a malformed record's finding.
pub const FAULT_CODE: Code = Code::FieldInvalid;

/// The fields of a record, in the order a record is written.
pub const FIELDS: [&str; 10] = [
    "key",
    "value",
    "question",
    "kind",
    "source",
    "valid_from",
    "valid_to",
    "observed_at",
    "resolution",
    "resolved_source",
];

/// One record. A fact holds `value` and `kind`, a question holds `question`; dates are
/// `YYYY-MM-DD`. Serialized without its absent fields, a record is the line that reads as it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct Record {
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    /// The fact's kind, [`DEFAULT_KIND`] when the record writes none; `None` on a question.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub source: String,
    /// The first day of the period.
    pub valid_from: String,
    /// The day the period ends, exclusive; `None` while it is open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_to: Option<String>,
    /// The day the record was observed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_source: Option<String>,
}

impl Record {
    /// Whether the record is a question.
    pub fn is_question(&self) -> bool {
        self.question.is_some()
    }

    /// Whether the period has no end.
    pub fn is_open(&self) -> bool {
        self.valid_to.is_none()
    }
}

/// Why a line of an evidence block is no record, or why the note holds too many.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Fault {
    /// The 1-based physical line.
    pub line: usize,
    pub detail: String,
    /// What names the fault wherever its line moves: a digest of the line, or `records` for the
    /// bound on their number.
    pub identity: String,
    /// What the fault measures: 1 for a line, the number of records for the bound.
    pub quantity: usize,
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{INFO} line {}: {}", self.line, self.detail)
    }
}

/// The faults that refuse a strict [`parse`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub faults: Vec<Fault>,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, fault) in self.faults.iter().enumerate() {
            if i > 0 {
                f.write_str("; ")?;
            }
            fault.fmt(f)?;
        }
        Ok(())
    }
}

impl std::error::Error for ParseError {}

/// The evidence blocks of a text as they read: the valid records among the first
/// [`MAX_RECORDS`], and every fault.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reading {
    /// Each record with its 1-based physical line, in text order.
    pub records: Vec<(usize, Record)>,
    pub faults: Vec<Fault>,
}

/// The members of one JSON object in written order, repeats kept.
struct Members(Vec<(String, Json)>);

impl<'de> Deserialize<'de> for Members {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Members, D::Error> {
        struct Read;

        impl<'de> Visitor<'de> for Read {
            type Value = Members;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Members, A::Error> {
                let mut found = Vec::new();
                while let Some(member) = map.next_entry::<String, Json>()? {
                    found.push(member);
                }
                Ok(Members(found))
            }
        }

        deserializer.deserialize_map(Read)
    }
}

/// A written text as a fault shows it: quoted, and cut when long.
fn shown(text: &str) -> String {
    const SHOWN_CHARS: usize = 48;
    match text.char_indices().nth(SHOWN_CHARS) {
        Some((cut, _)) => format!("{}...", quoted(&text[..cut])),
        None => quoted(text),
    }
}

/// Why a field's text is refused: empty, padded, out of the character range or too long.
fn text_fault(name: &str, text: &str, max: usize) -> Option<String> {
    if text.is_empty() {
        return Some(format!("{name} is empty"));
    }
    if strip(text) != text {
        return Some(format!("{name} starts or ends with white space"));
    }
    if let Some(c) = text.chars().find(|c| c.is_control() || forbidden(*c)) {
        return Some(format!(
            "{name} holds U+{:04X}, a control character or one outside the character range",
            c as u32
        ));
    }
    let chars = text.chars().count();
    (chars > max).then(|| format!("{name} has {chars} characters, over {max}"))
}

/// The same bounded identifier is used when writing and looking up a record.
pub fn valid_key(text: &str) -> bool {
    let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    text.len() <= MAX_KEY_CHARS
        && text.bytes().next().is_some_and(plain)
        && text
            .bytes()
            .all(|b| plain(b) || matches!(b, b'.' | b'-' | b'_'))
}

/// Reads one line of a block: the record, or every reason it is none.
fn record(line: &str) -> Result<Record, Vec<String>> {
    let members = match serde_json::from_str::<Members>(line) {
        Ok(Members(members)) => members,
        Err(e) => {
            let why = e.to_string();
            let why = why.split(" at line ").next().unwrap_or_default();
            return Err(vec![format!(
                "the line is not one JSON object: {why} (column {})",
                e.column()
            )]);
        }
    };
    let mut why: Vec<String> = Vec::new();
    let mut held: [Option<String>; FIELDS.len()] = Default::default();
    // The fields the line writes with a value, well or not: one refused here is not also
    // reported as missing.
    let mut written = [false; FIELDS.len()];
    let mut seen = [false; FIELDS.len()];
    for (name, value) in members {
        let Some(at) = FIELDS.iter().position(|f| *f == name) else {
            why.push(format!("{} is no field of a record", shown(&name)));
            continue;
        };
        if std::mem::replace(&mut seen[at], true) {
            why.push(format!("{name} is written twice"));
            continue;
        }
        match value {
            // A null is a field left out.
            Json::Null => {}
            Json::String(text) => {
                written[at] = true;
                let max = if name == "key" {
                    MAX_KEY_CHARS
                } else {
                    MAX_TEXT_CHARS
                };
                match text_fault(&name, &text, max) {
                    Some(fault) => why.push(fault),
                    None => held[at] = Some(text),
                }
            }
            _ => {
                written[at] = true;
                why.push(format!("{name} is not a string"));
            }
        }
    }
    let has = |name: &str| {
        FIELDS
            .iter()
            .position(|f| *f == name)
            .is_some_and(|at| written[at])
    };
    for name in ["key", "source", "valid_from"] {
        if !has(name) {
            why.push(format!("{name} is required"));
        }
    }
    let (fact, question) = (has("value"), has("question"));
    match (fact, question) {
        (true, true) => why.push("a record holds a value or a question, never both".into()),
        (false, false) => why.push("a record holds a value (a fact) or a question".into()),
        _ => {}
    }
    if has("kind") && question && !fact {
        why.push("kind belongs to a fact; a question holds none".into());
    }
    match (has("resolution"), has("resolved_source")) {
        (true, false) | (false, true) => {
            why.push("resolution and resolved_source come together".into());
        }
        (true, true) if !has("valid_to") => why.push(
            "resolution and resolved_source close a period; valid_to is required with them".into(),
        ),
        (false, false) if question && !fact && has("valid_to") => why
            .push("a question that valid_to closes requires resolution and resolved_source".into()),
        _ => {}
    }
    let [
        key,
        value,
        question,
        kind,
        source,
        valid_from,
        valid_to,
        observed_at,
        resolution,
        resolved_source,
    ] = held;
    if let Some(key) = &key
        && !valid_key(key)
    {
        why.push(format!(
            "key {} is not lower-case ASCII letters, digits, \".\", \"-\" and \"_\" after a \
             first letter or digit",
            shown(key)
        ));
    }
    if let Some(kind) = &kind
        && !KINDS.contains(&kind.as_str())
    {
        why.push(format!(
            "kind {} is not one of {}",
            shown(kind),
            KINDS.join(", ")
        ));
    }
    let mut dated = true;
    for (name, field) in [
        ("valid_from", &valid_from),
        ("valid_to", &valid_to),
        ("observed_at", &observed_at),
    ] {
        if let Some(text) = field
            && parse_date(text).is_none()
        {
            dated = false;
            why.push(format!(
                "{name} {} is not a calendar date written YYYY-MM-DD",
                shown(text)
            ));
        }
    }
    // Two dates written YYYY-MM-DD order as their texts do.
    if dated
        && let (Some(from), Some(to)) = (&valid_from, &valid_to)
        && to <= from
    {
        why.push(format!(
            "valid_to {to} is not later than valid_from {from}; a period ends on a later day, \
             which it leaves out"
        ));
    }
    if !why.is_empty() {
        return Err(why);
    }
    let (Some(key), Some(source), Some(valid_from)) = (key, source, valid_from) else {
        return Err(vec!["key, source and valid_from are required".into()]);
    };
    let kind = match (&value, kind) {
        (Some(_), kind) => Some(kind.unwrap_or_else(|| DEFAULT_KIND.to_owned())),
        (None, _) => None,
    };
    Ok(Record {
        key,
        value,
        question,
        kind,
        source,
        valid_from,
        valid_to,
        observed_at,
        resolution,
        resolved_source,
    })
}

/// Reads a standalone text using the same fences as a placed document.
pub fn read(text: &str) -> Reading {
    read_body(text, &parse_body(text, split(text).body_start()))
}

/// The Markdown reader owns fence boundaries, including nested examples and line numbering.
pub fn read_body(text: &str, body: &Body) -> Reading {
    let mut reading = Reading::default();
    let (mut written, mut over): (usize, Option<usize>) = (0, None);
    for source in body
        .fences
        .iter()
        .filter(|b| b.info == INFO)
        .flat_map(|b| &body.lines[b.lines.clone()])
    {
        let line = source.text(text);
        let at = source.number;
        if is_blank(line) {
            continue;
        }
        written += 1;
        if written > MAX_RECORDS {
            over.get_or_insert(at);
            continue;
        }
        let line = line.trim_matches([' ', '\t']);
        match record(line) {
            Ok(record) => reading.records.push((at, record)),
            Err(why) => reading.faults.push(Fault {
                line: at,
                detail: why.join("; "),
                identity: revision(line.as_bytes())[..16].to_owned(),
                quantity: 1,
            }),
        }
    }
    if let Some(line) = over {
        reading.faults.push(Fault {
            line,
            detail: format!("the note holds {written} records, over {MAX_RECORDS}"),
            identity: "records".to_owned(),
            quantity: written,
        });
    }
    reading
}

/// The records of a text with their 1-based physical lines, in text order; refused when any
/// line of an evidence block is no record or the note holds more than [`MAX_RECORDS`].
pub fn parse(text: &str) -> Result<Vec<(usize, Record)>, ParseError> {
    let reading = read(text);
    if reading.faults.is_empty() {
        Ok(reading.records)
    } else {
        Err(ParseError {
            faults: reading.faults,
        })
    }
}

/// The faults of a document's evidence blocks as the judge's findings: one for each distinct
/// faulty line (its `quantity` the times the line is written) and one for the bound on records,
/// all on the field [`INFO`]. A finding keeps its identity when its line moves, so a write
/// that leaves a standing fault as it is passes, and one that adds or repeats a fault is refused.
pub fn problems(path: &str, reading: &Reading) -> Vec<Problem> {
    let mut found: Vec<Problem> = Vec::new();
    for fault in &reading.faults {
        if let Some(standing) = found
            .iter_mut()
            .find(|p| p.constraint.as_deref() == Some(fault.identity.as_str()))
        {
            standing.quantity = Some(standing.quantity.unwrap_or(0) + fault.quantity);
            continue;
        }
        found.push(
            Problem::new(FAULT_CODE, path, fault.to_string())
                .at(Some(fault.line))
                .field(INFO)
                .constraint(fault.identity.clone())
                .quantity(fault.quantity),
        );
    }
    found
}

/// This is a property of the source, independent of both its prose and the claim's dates.
pub fn historical_source(role: &str, finished: bool) -> bool {
    role == Role::Log.as_str() || finished
}

/// One indexed record: the note that states it, that note's revision, and its line there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Row {
    pub note_id: i64,
    pub path: String,
    pub historical_source: bool,
    /// SHA-256 hex of the note's bytes the record was read from.
    pub revision: String,
    /// The 1-based physical line of the record in the note.
    pub line: usize,
    pub record: Record,
}

/// Whether the index has the evidence table: an index an earlier build created has none until
/// it is next opened for writing.
pub(crate) fn has_table(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'note_evidence')",
        [],
        |r| r.get(0),
    )
}

/// Replaces the records the index holds for a note.
pub(crate) fn store(
    conn: &Connection,
    note_id: i64,
    records: &[(usize, Record)],
) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM note_evidence WHERE note_id = ?1", [note_id])?;
    if records.is_empty() {
        return Ok(());
    }
    let mut insert = conn.prepare(
        "INSERT INTO note_evidence(note_id, ord, line, key, value, question, kind, source, \
             valid_from, valid_to, observed_at, resolution, resolved_source) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
    )?;
    for (ord, (line, r)) in records.iter().enumerate() {
        insert.execute(params![
            note_id,
            ord as i64,
            *line as i64,
            r.key,
            r.value,
            r.question,
            r.kind,
            r.source,
            r.valid_from,
            r.valid_to,
            r.observed_at,
            r.resolution,
            r.resolved_source,
        ])?;
    }
    Ok(())
}

/// Every record of the index (`search.sqlite`), by note path and then in note order. Empty on
/// an index an earlier build created, which has no evidence table.
pub fn load(conn: &Connection) -> rusqlite::Result<Vec<Row>> {
    load_key(conn, None)
}

/// Indexed claims for one key, or all keys for the queue and Health.
pub fn load_key(conn: &Connection, key: Option<&str>) -> rusqlite::Result<Vec<Row>> {
    match key {
        Some(key) => select(conn, "WHERE e.key = ?1", [key]),
        None => select(conn, "", []),
    }
}

/// Include peers of a candidate's claims, but only inside the search's eligibility mask.
/// A compact preview can then warn of a conflict even if the other note missed the cut.
pub fn related(conn: &Connection, candidates: &str, eligible: &str) -> rusqlite::Result<Vec<Row>> {
    select(
        conn,
        "WHERE e.key IN (SELECT key FROM note_evidence WHERE note_id IN (SELECT value FROM json_each(?1))) \
           AND e.note_id IN (SELECT value FROM json_each(?2))",
        [candidates, eligible],
    )
}

fn select(
    conn: &Connection,
    filter: &str,
    params: impl rusqlite::Params,
) -> rusqlite::Result<Vec<Row>> {
    // An older writer may have advanced the index without touching existing evidence rows.
    if !has_table(conn)? || !crate::index::projection_current(conn)? {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(&format!(
        "SELECT n.id, n.path, n.revision, e.line, e.key, e.value, e.question, e.kind, e.source, \
             e.valid_from, e.valid_to, e.observed_at, e.resolution, e.resolved_source, \
             n.role, n.standing \
         FROM note_evidence e JOIN notes n ON n.id = e.note_id {filter} ORDER BY n.path, e.ord",
    ))?;
    let rows = stmt.query_map(params, |r| {
        Ok(Row {
            note_id: r.get(0)?,
            path: r.get(1)?,
            historical_source: historical_source(
                &r.get::<_, String>("role")?,
                r.get::<_, String>("standing")? != "active",
            ),
            revision: r.get(2)?,
            line: r.get::<_, i64>(3)? as usize,
            record: Record {
                key: r.get(4)?,
                value: r.get(5)?,
                question: r.get(6)?,
                kind: r.get(7)?,
                source: r.get(8)?,
                valid_from: r.get(9)?,
                valid_to: r.get(10)?,
                observed_at: r.get(11)?,
                resolution: r.get(12)?,
                resolved_source: r.get(13)?,
            },
        })
    })?;
    rows.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FACT: &str = r#"{"key":"contract.price","value":"44.00","source":"agreement p.4","valid_from":"2024-05-13","valid_to":"2024-09-09","kind":"decision"}"#;
    const QUESTION: &str = r#"{"key":"contract.price","question":"Which value applies?","source":"agreement p.4","valid_from":"2024-05-13"}"#;

    fn block(lines: &[&str]) -> String {
        format!(
            "# Contract\n\nLead.\n\n```sb-evidence\n{}\n```\n",
            lines.join("\n")
        )
    }

    fn one(line: &str) -> Record {
        let mut found = parse(&block(&[line])).unwrap();
        assert_eq!(found.len(), 1);
        found.remove(0).1
    }

    fn fault(line: &str) -> String {
        let faults = parse(&block(&[line])).unwrap_err().faults;
        assert_eq!(faults.len(), 1, "{faults:?}");
        assert_eq!(faults[0].line, 6);
        faults[0].detail.clone()
    }

    #[test]
    fn a_fact_and_a_question_read_with_their_lines() {
        let found = parse(&block(&[FACT, "", QUESTION])).unwrap();
        assert_eq!(found.len(), 2);
        let (line, fact) = &found[0];
        assert_eq!(*line, 6);
        assert_eq!(fact.key, "contract.price");
        assert_eq!(fact.value.as_deref(), Some("44.00"));
        assert_eq!(fact.kind.as_deref(), Some("decision"));
        assert_eq!(fact.source, "agreement p.4");
        assert_eq!(fact.valid_from, "2024-05-13");
        assert_eq!(fact.valid_to.as_deref(), Some("2024-09-09"));
        assert!(!fact.is_question() && !fact.is_open());
        let (line, question) = &found[1];
        assert_eq!(*line, 8);
        assert_eq!(question.question.as_deref(), Some("Which value applies?"));
        assert_eq!(question.kind, None);
        assert!(question.is_question() && question.is_open());
    }

    #[test]
    fn a_fact_defaults_to_an_observation_and_a_null_is_a_field_left_out() {
        let fact = one(
            r#"{"key":"a","value":"v","source":"s","valid_from":"2024-01-01","valid_to":null,"kind":null,"observed_at":"2024-02-29"}"#,
        );
        assert_eq!(fact.kind.as_deref(), Some(DEFAULT_KIND));
        assert_eq!(fact.valid_to, None);
        assert_eq!(fact.observed_at.as_deref(), Some("2024-02-29"));
        for kind in KINDS {
            let line = format!(
                r#"{{"key":"a","value":"v","source":"s","valid_from":"2024-01-01","kind":"{kind}"}}"#
            );
            assert_eq!(one(&line).kind.as_deref(), Some(kind));
        }
    }

    #[test]
    fn a_serialized_record_is_the_line_that_reads_as_it() {
        for line in [FACT, QUESTION] {
            let record = one(line);
            let written = serde_json::to_string(&record).unwrap();
            assert_eq!(one(&written), record);
            assert!(!written.contains("null"), "{written}");
        }
        assert_eq!(
            serde_json::to_string(&one(QUESTION)).unwrap(),
            r#"{"key":"contract.price","question":"Which value applies?","source":"agreement p.4","valid_from":"2024-05-13"}"#
        );
    }

    #[test]
    fn a_line_that_is_not_one_strict_object_is_refused() {
        for (line, part) in [
            ("not json", "not one JSON object"),
            (r#"["key"]"#, "not one JSON object"),
            (r#""text""#, "not one JSON object"),
            (
                r#"{"key":"a","value":"v","source":"s","valid_from":"2024-01-01"} {}"#,
                "not one JSON object",
            ),
            (
                r#"{"key":"a","value":"v","source":"s","valid_from":"2024-01-01",}"#,
                "not one JSON object",
            ),
            (
                r#"{"key":"a","key":"b","value":"v","source":"s","valid_from":"2024-01-01"}"#,
                "key is written twice",
            ),
            (
                r#"{"key":"a","value":"v","value":"v","source":"s","valid_from":"2024-01-01"}"#,
                "value is written twice",
            ),
            (
                r#"{"key":"a","value":"v","source":"s","valid_from":"2024-01-01","note":"x"}"#,
                "\"note\" is no field of a record",
            ),
            (
                r#"{"key":"a","value":44,"source":"s","valid_from":"2024-01-01"}"#,
                "value is not a string",
            ),
            (
                r#"{"key":"a","value":{"v":1,"v":2},"source":"s","valid_from":"2024-01-01"}"#,
                "value is not a string",
            ),
        ] {
            let detail = fault(line);
            assert!(detail.contains(part), "{line}: {detail}");
        }
    }

    #[test]
    fn texts_are_trimmed_bounded_and_inside_the_character_range() {
        let with = |name: &str, text: &str| {
            let mut fields = vec![
                ("key", "a".to_owned()),
                ("value", "v".to_owned()),
                ("source", "s".to_owned()),
                ("valid_from", "2024-01-01".to_owned()),
            ];
            fields.retain(|(n, _)| *n != name);
            fields.push((name, text.to_owned()));
            let object: serde_json::Map<String, Json> = fields
                .into_iter()
                .map(|(n, v)| (n.to_owned(), Json::String(v)))
                .collect();
            Json::Object(object).to_string()
        };
        assert_eq!(fault(&with("value", "")), "value is empty");
        assert_eq!(
            fault(&with("source", " s")),
            "source starts or ends with white space"
        );
        assert_eq!(
            fault(&with("value", "v\u{3000}")),
            "value starts or ends with white space"
        );
        assert!(fault(&with("value", "a\nb")).starts_with("value holds U+000A"));
        assert!(fault(&with("source", "a\u{0}b")).starts_with("source holds U+0000"));
        assert!(fault(&with("value", "a\u{a0}b")).starts_with("value holds U+00A0"));
        let long = "\u{e9}".repeat(MAX_TEXT_CHARS);
        assert_eq!(
            one(&with("value", &long)).value.as_deref(),
            Some(long.as_str())
        );
        assert_eq!(
            fault(&with("value", &format!("{long}x"))),
            "value has 513 characters, over 512"
        );
        let key = "k".repeat(MAX_KEY_CHARS);
        assert_eq!(one(&with("key", &key)).key, key);
        assert_eq!(
            fault(&with("key", &format!("{key}k"))),
            "key has 129 characters, over 128"
        );
        for key in ["a.b-c_d", "0", "9lives"] {
            assert_eq!(one(&with("key", key)).key, key);
        }
        for key in ["A", ".a", "-a", "_a", "a b", "a/b", "caf\u{e9}"] {
            assert!(fault(&with("key", key)).starts_with("key "), "{key}");
        }
    }

    #[test]
    fn periods_are_calendar_dates_and_end_strictly_later() {
        let dated = |from: &str, rest: &str| {
            format!(r#"{{"key":"a","value":"v","source":"s","valid_from":"{from}"{rest}}}"#)
        };
        for from in [
            "2024-02-30",
            "2023-02-29",
            "2024-5-13",
            "20240513",
            "2024-05-13T00:00:00Z",
            "0000-01-01",
        ] {
            let detail = fault(&dated(from, ""));
            assert!(detail.starts_with("valid_from "), "{from}: {detail}");
        }
        assert!(
            fault(r#"{"key":"a","value":"v","source":"s"}"#).contains("valid_from is required")
        );
        for to in ["2024-05-13", "2024-05-12", "2023-12-31"] {
            let detail = fault(&dated("2024-05-13", &format!(r#","valid_to":"{to}""#)));
            assert!(
                detail.contains("is not later than valid_from 2024-05-13"),
                "{detail}"
            );
        }
        one(&dated("2024-05-13", r#","valid_to":"2024-05-14""#));
        // The day of observation stands apart from the period.
        one(&dated("2024-05-13", r#","observed_at":"2020-01-01""#));
        assert!(
            fault(&dated("2024-05-13", r#","observed_at":"yesterday""#))
                .starts_with("observed_at ")
        );
    }

    #[test]
    fn a_record_is_a_fact_or_a_question() {
        assert_eq!(
            fault(
                r#"{"key":"a","value":"v","question":"q","source":"s","valid_from":"2024-01-01"}"#
            ),
            "a record holds a value or a question, never both"
        );
        assert_eq!(
            fault(r#"{"key":"a","source":"s","valid_from":"2024-01-01"}"#),
            "a record holds a value (a fact) or a question"
        );
        assert_eq!(
            fault(
                r#"{"key":"a","question":"q","source":"s","valid_from":"2024-01-01","kind":"decision"}"#
            ),
            "kind belongs to a fact; a question holds none"
        );
        assert!(
            fault(
                r#"{"key":"a","value":"v","source":"s","valid_from":"2024-01-01","kind":"guess"}"#
            )
            .starts_with("kind \"guess\" is not one of observation, decision")
        );
        let missing = fault(r#"{"value":"v"}"#);
        for name in ["key", "source", "valid_from"] {
            assert!(
                missing.contains(&format!("{name} is required")),
                "{missing}"
            );
        }
    }

    #[test]
    fn a_resolution_closes_a_period() {
        let question = |rest: &str| {
            format!(r#"{{"key":"a","question":"q","source":"s","valid_from":"2024-01-01"{rest}}}"#)
        };
        let fact = |rest: &str| {
            format!(r#"{{"key":"a","value":"v","source":"s","valid_from":"2024-01-01"{rest}}}"#)
        };
        let closed = r#","valid_to":"2024-03-01","resolution":"44.00 applies","resolved_source":"amendment p.2""#;
        let resolved = one(&question(closed));
        assert_eq!(resolved.resolution.as_deref(), Some("44.00 applies"));
        assert_eq!(resolved.resolved_source.as_deref(), Some("amendment p.2"));
        assert_eq!(
            fault(&question(r#","valid_to":"2024-03-01""#)),
            "a question that valid_to closes requires resolution and resolved_source"
        );
        for rest in [
            r#","resolution":"r","resolved_source":"s2""#,
            r#","valid_to":null,"resolution":"r","resolved_source":"s2""#,
        ] {
            for line in [question(rest), fact(rest)] {
                assert_eq!(
                    fault(&line),
                    "resolution and resolved_source close a period; valid_to is required with them"
                );
            }
        }
        for rest in [
            r#","valid_to":"2024-03-01","resolution":"r""#,
            r#","valid_to":"2024-03-01","resolved_source":"s2""#,
        ] {
            for line in [question(rest), fact(rest)] {
                assert_eq!(fault(&line), "resolution and resolved_source come together");
            }
        }
        // A fact's period closes with or without a resolution.
        assert_eq!(one(&fact(r#","valid_to":"2024-03-01""#)).resolution, None);
        assert!(one(&fact(closed)).resolution.is_some());
        assert!(
            fault(&fact(
                r#","valid_to":"2024-03-01","resolution":"","resolved_source":"s2""#
            ))
            .contains("resolution is empty")
        );
    }

    #[test]
    fn only_a_top_level_evidence_fence_is_read() {
        let text = format!(
            "---\nexample: '```sb-evidence'\n---\n# Title\n\nLead with `sb-evidence` in it.\n\n\
             ```json\n{FACT}\n```\n\n\
             ````markdown\n```sb-evidence\n{FACT}\n```\n````\n\n\
             > ```sb-evidence\n> {FACT}\n> ```\n\n\
             - item\n\n  ```sb-evidence\n  {FACT}\n  ```\n\n\
             ```sb-evidence extra\n{FACT}\n```\n\n\
             ```SB-EVIDENCE\n{FACT}\n```\n\n\
             ~~~sb-evidence\n{QUESTION}\n~~~\n\n\
             ``` sb-evidence \n\n  {FACT}  \n\n```\n"
        );
        let found = parse(&text).unwrap();
        let lines: Vec<usize> = found.iter().map(|(line, _)| *line).collect();
        let physical = |needle: &str, nth: usize| {
            text.lines()
                .enumerate()
                .filter(|(_, l)| l.trim() == needle)
                .map(|(i, _)| i + 1)
                .nth(nth)
                .unwrap()
        };
        assert_eq!(lines, vec![physical(QUESTION, 0), physical(FACT, 5)]);
        assert!(found[0].1.is_question());
        assert_eq!(found[1].1.value.as_deref(), Some("44.00"));
        // Nothing without a block, and nothing in a frontmatter alone.
        assert_eq!(parse("# T\n\nLead.\n").unwrap(), Vec::new());
        assert_eq!(
            parse(&format!(
                "---\nnote: |\n  ```sb-evidence\n  {FACT}\n  ```\n---\n# T\n"
            ))
            .unwrap(),
            Vec::new()
        );
    }

    #[test]
    fn lines_are_physical_across_frontmatter_and_line_endings() {
        let text = format!(
            "---\r\ntags: [a]\r\n---\r\n# T\r\n\r\nLead.\r\n\r\n```sb-evidence\r\n{FACT}\r\n{QUESTION}\r\n```\r\n"
        );
        let found = parse(&text).unwrap();
        assert_eq!(
            found.iter().map(|(line, _)| *line).collect::<Vec<_>>(),
            vec![9, 10]
        );
        // A block the text never closes runs to its end.
        let open = format!("# T\n\n```sb-evidence\n{FACT}");
        assert_eq!(parse(&open).unwrap()[0].0, 4);
    }

    #[test]
    fn a_fault_keeps_the_valid_records_and_its_identity() {
        let bad = r#"{"key":"A","value":"v","source":"s","valid_from":"2024-01-01"}"#;
        let reading = read(&block(&[FACT, bad, QUESTION, bad]));
        assert_eq!(reading.records.len(), 2);
        assert_eq!(
            reading.faults.iter().map(|f| f.line).collect::<Vec<_>>(),
            vec![7, 9]
        );
        assert_eq!(reading.faults[0].identity, reading.faults[1].identity);
        let shifted = read(&format!("\n\n{}", block(&[bad])));
        assert_eq!(shifted.faults[0].line, 8);
        assert_eq!(shifted.faults[0].identity, reading.faults[0].identity);

        let found = problems("Notes/a.md", &reading);
        assert_eq!(found.len(), 1);
        let problem = &found[0];
        assert_eq!(problem.code, FAULT_CODE);
        assert_eq!(problem.line, Some(7));
        assert_eq!(problem.field.as_deref(), Some(INFO));
        assert_eq!(problem.quantity, Some(2));
        assert!(
            problem.detail.starts_with("sb-evidence line 7: key \"A\""),
            "{}",
            problem.detail
        );
        assert!(problems("Notes/a.md", &read(&block(&[FACT, QUESTION]))).is_empty());
        let error = parse(&block(&[bad, "{}"])).unwrap_err().to_string();
        assert!(
            error.starts_with("sb-evidence line 6: key ")
                && error.contains("; sb-evidence line 7: "),
            "{error}"
        );
    }

    #[test]
    fn a_note_holds_a_bounded_number_of_records() {
        let lines: Vec<String> = (0..MAX_RECORDS + 2)
            .map(|i| {
                format!(r#"{{"key":"k{i}","value":"v","source":"s","valid_from":"2024-01-01"}}"#)
            })
            .collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert_eq!(
            parse(&block(&lines[..MAX_RECORDS])).unwrap().len(),
            MAX_RECORDS
        );
        let reading = read(&block(&lines));
        assert_eq!(reading.records.len(), MAX_RECORDS);
        assert_eq!(reading.faults.len(), 1);
        let fault = &reading.faults[0];
        assert_eq!(fault.line, 6 + MAX_RECORDS);
        assert_eq!(fault.identity, "records");
        assert_eq!(fault.quantity, MAX_RECORDS + 2);
        assert_eq!(fault.detail, "the note holds 130 records, over 128");
    }

    fn index() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::storage::ddl::SEARCH).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
        conn.execute(
            "INSERT INTO meta(key, value) VALUES ('projection_version', ?1), \
             ('projection_generation', (SELECT value FROM meta WHERE key = 'index_generation'))",
            [crate::index::PROJECTION_VERSION],
        )
        .unwrap();
        conn
    }

    fn note(conn: &Connection, path: &str, revision: &str) -> i64 {
        conn.execute(
            "INSERT INTO notes(path, folder, stem, title, role, area, scope, summary, char_count, \
                 signature, revision, mtime_ns, ctime_ns, size) \
             VALUES (?1, 'Notes', 'n', 'N', 'note', 'Notes', 'Notes', '', 1, 's', ?2, 0, 0, 1)",
            [path, revision],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    #[test]
    fn stored_records_load_by_path_and_order() {
        let conn = index();
        let (b, a) = (
            note(&conn, "Notes/b.md", "rb"),
            note(&conn, "Notes/a.md", "ra"),
        );
        let records = parse(&block(&[FACT, QUESTION])).unwrap();
        store(&conn, b, &records).unwrap();
        store(&conn, a, &records[1..]).unwrap();
        let rows = load(&conn).unwrap();
        assert_eq!(
            rows.iter()
                .map(|r| (r.path.as_str(), r.line, r.note_id))
                .collect::<Vec<_>>(),
            vec![
                ("Notes/a.md", 7, a),
                ("Notes/b.md", 6, b),
                ("Notes/b.md", 7, b)
            ]
        );
        assert_eq!(rows[0].revision, "ra");
        assert_eq!(rows[1].record, records[0].1);
        assert_eq!(rows[2].record, records[1].1);
        let json = serde_json::to_value(&rows[1]).unwrap();
        assert_eq!(json["record"]["value"], "44.00");
        assert_eq!(json["path"], "Notes/b.md");
        // Storing again replaces, and removing the note removes its records.
        store(&conn, b, &records[..1]).unwrap();
        assert_eq!(load(&conn).unwrap().len(), 2);
        conn.execute("DELETE FROM notes WHERE id = ?1", [b])
            .unwrap();
        assert_eq!(load(&conn).unwrap().len(), 1);
    }

    #[test]
    fn a_writer_with_an_incompatible_projection_cannot_leave_current_claims() {
        let conn = index();
        let id = note(&conn, "Notes/a.md", "ra");
        store(&conn, id, &parse(&block(&[FACT])).unwrap()).unwrap();
        assert_eq!(load(&conn).unwrap().len(), 1);
        conn.execute(
            "UPDATE meta SET value = '2' WHERE key = 'index_generation'",
            [],
        )
        .unwrap();
        assert!(load(&conn).unwrap().is_empty());
        assert!(load_key(&conn, Some("contract.price")).unwrap().is_empty());
        assert!(related(&conn, "[1]", "[1]").unwrap().is_empty());
    }

    #[test]
    fn an_index_without_the_table_loads_nothing() {
        let conn = index();
        let id = note(&conn, "Notes/a.md", "ra");
        store(&conn, id, &parse(&block(&[FACT])).unwrap()).unwrap();
        conn.execute_batch("DROP TABLE note_evidence").unwrap();
        assert!(!has_table(&conn).unwrap());
        assert_eq!(load(&conn).unwrap(), Vec::new());
    }
}
