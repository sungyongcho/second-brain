//! The single eligible document set of a query, computed once and applied before ranking on
//! every axis: lexical lanes, the graph, the vector scan, candidate path hints and outbound
//! links.
//!
//! - `scope` is segment-aware: `path = scope OR path LIKE escaped(scope) || '/%' ESCAPE '\'`,
//!   with `%`, `_` and `\` escaped, and a byte-exact prefix check beside the `LIKE` (SQLite's
//!   `LIKE` folds ASCII case), so `Projects/acme` never matches `Projects/acme-api`,
//!   `Projects/acme-old` or `projects/acme/x.md`.
//! - `area`, `role`, `tag` and `standing = 'active'` (unless `include_finished`).
//! - `System` is left out unless `scope` or `area` names it; the System documents the other
//!   filters would admit are kept aside so the query can report how many of them match
//!   (`unsearched.System`).

use std::collections::BTreeSet;

use rusqlite::Connection;
use rusqlite::types::Value;
use sb_core::documents::Role;

use crate::fuse::file_date;

/// The area left out of a search unless named.
pub const SYSTEM: &str = "System";

/// The filters of a search.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filters {
    pub scope: Option<String>,
    pub area: Option<String>,
    pub role: Option<String>,
    pub tag: Option<String>,
    pub include_finished: bool,
}

/// A set of note ids, sorted, with its JSON form for `json_each`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IdSet {
    pub ids: Vec<i64>,
    pub json: String,
}

impl IdSet {
    pub fn new(ids: Vec<i64>) -> IdSet {
        let json = serde_json::to_string(&ids).expect("ids serialize");
        IdSet { ids, json }
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    pub fn contains(&self, id: i64) -> bool {
        self.ids.binary_search(&id).is_ok()
    }

    pub fn as_set(&self) -> BTreeSet<i64> {
        self.ids.iter().copied().collect()
    }
}

/// The eligible set of a query.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Eligible {
    pub notes: IdSet,
    /// Whether `System` was left out by default.
    pub system_excluded: bool,
    /// The System notes every other filter admits (empty unless `system_excluded`).
    pub system: IdSet,
}

/// Escapes SQL `LIKE` wildcards with `\`.
pub fn escape_like(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A scope without surrounding blanks and trailing slashes; `None` when nothing remains.
pub fn clean_scope(scope: Option<&str>) -> Option<String> {
    let s = scope?.trim().trim_end_matches('/');
    (!s.is_empty()).then(|| s.to_owned())
}

/// Whether a filter names `System`.
fn names_system(filters: &Filters) -> bool {
    let scope = clean_scope(filters.scope.as_deref());
    scope
        .as_deref()
        .is_some_and(|s| s == SYSTEM || s.starts_with("System/"))
        || filters.area.as_deref().map(str::trim) == Some(SYSTEM)
}

/// Whether the request asks for records of a day: logs by role, a `logs` folder, or a scope whose
/// own name is dated.
pub fn asks_for_records(filters: &Filters) -> bool {
    filters.role.as_deref().map(str::trim) == Some(Role::Log.as_str())
        || clean_scope(filters.scope.as_deref()).is_some_and(|scope| {
            scope
                .split('/')
                .any(|part| part == "logs" || file_date(part).is_some())
        })
}

/// Whether the filters would let a document at `path` into a search, as far as its path tells: a
/// document the index could not read has no tag and no standing.
pub fn admits(filters: &Filters, path: &str) -> bool {
    let Ok(place) = sb_core::documents::place(path) else {
        return false;
    };
    let area = place.area().map_or("root", |area| area.as_str());
    clean_scope(filters.scope.as_deref()).is_none_or(|scope| sb_core::view::within(path, &scope))
        && filters.area.as_deref().is_none_or(|a| a.trim() == area)
        && filters
            .role
            .as_deref()
            .is_none_or(|r| place.role.is_some_and(|role| role.as_str() == r.trim()))
        && (area != SYSTEM || names_system(filters))
}

fn select(conn: &Connection, filters: &Filters, system: Option<bool>) -> rusqlite::Result<IdSet> {
    let mut sql = String::from("SELECT id FROM notes WHERE 1 = 1");
    let mut params: Vec<Value> = Vec::new();
    let mut bind = |sql: &mut String, clause: &str, value: String| {
        params.push(Value::Text(value));
        let n = params.len();
        sql.push_str(&clause.replace("?#", &format!("?{n}")));
    };
    if let Some(scope) = clean_scope(filters.scope.as_deref()) {
        bind(&mut sql, " AND (path = ?#", scope.clone());
        bind(
            &mut sql,
            " OR (path LIKE ?# || '/%' ESCAPE '\\'",
            escape_like(&scope),
        );
        bind(
            &mut sql,
            " AND substr(path, 1, length(?#)) = ?#))",
            format!("{scope}/"),
        );
    }
    if let Some(area) = filters.area.as_deref().map(str::trim) {
        bind(&mut sql, " AND area = ?#", area.to_owned());
    }
    if let Some(role) = filters.role.as_deref().map(str::trim) {
        bind(&mut sql, " AND role = ?#", role.to_owned());
    }
    if let Some(tag) = filters.tag.as_deref() {
        let tag = tag.trim().trim_start_matches('#').to_owned();
        bind(
            &mut sql,
            " AND id IN (SELECT note_id FROM tags WHERE tag = ?#)",
            tag,
        );
    }
    if !filters.include_finished {
        sql.push_str(" AND standing = 'active'");
    }
    match system {
        Some(true) => sql.push_str(" AND area = 'System'"),
        Some(false) => sql.push_str(" AND area != 'System'"),
        None => {}
    }
    sql.push_str(" ORDER BY id");
    let mut stmt = conn.prepare(&sql)?;
    let ids = stmt
        .query_map(rusqlite::params_from_iter(params.iter()), |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    Ok(IdSet::new(ids))
}

/// Every indexed note a pull may name, finished ones included; `System` only when asked.
pub fn readable(conn: &Connection, include_system: bool) -> rusqlite::Result<IdSet> {
    let filters = Filters {
        include_finished: true,
        ..Filters::default()
    };
    select(conn, &filters, (!include_system).then_some(false))
}

/// Computes the eligible set of a query.
pub fn eligible(conn: &Connection, filters: &Filters) -> rusqlite::Result<Eligible> {
    if names_system(filters) {
        return Ok(Eligible {
            notes: select(conn, filters, None)?,
            system_excluded: false,
            system: IdSet::default(),
        });
    }
    Ok(Eligible {
        notes: select(conn, filters, Some(false))?,
        system_excluded: true,
        system: select(conn, filters, Some(true))?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE notes (id INTEGER PRIMARY KEY, path TEXT, area TEXT, role TEXT, \
             standing TEXT); CREATE TABLE tags (note_id INTEGER, tag TEXT);",
        )
        .unwrap();
        for (i, (path, area, role, standing)) in [
            ("Projects/acme/acme.md", "Projects", "hub", "active"),
            ("Projects/acme/notes/x.md", "Projects", "note", "active"),
            ("Projects/acme-api/acme-api.md", "Projects", "hub", "active"),
            ("Projects/acme-old/acme-old.md", "Projects", "hub", "active"),
            ("Projects/acmeXapi/acmeXapi.md", "Projects", "hub", "active"),
            ("Projects/ACME/ACME.md", "Projects", "hub", "active"),
            ("Projects/a%b/a%b.md", "Projects", "hub", "active"),
            (
                "Projects/acme/plans/p/slices/s.md",
                "Projects",
                "slice",
                "finished",
            ),
            ("System/System.md", "System", "hub", "active"),
        ]
        .iter()
        .enumerate()
        {
            conn.execute(
                "INSERT INTO notes VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![i as i64 + 1, path, area, role, standing],
            )
            .unwrap();
        }
        conn.execute("INSERT INTO tags VALUES (2, 'db')", [])
            .unwrap();
        conn
    }

    fn paths(conn: &Connection, set: &IdSet) -> Vec<String> {
        set.ids
            .iter()
            .map(|id| {
                conn.query_row("SELECT path FROM notes WHERE id = ?1", [id], |r| r.get(0))
                    .unwrap()
            })
            .collect()
    }

    fn scoped(scope: &str) -> Filters {
        Filters {
            scope: Some(scope.to_owned()),
            ..Filters::default()
        }
    }

    #[test]
    fn scope_respects_segments_wildcards_and_case() {
        let conn = db();
        let got = eligible(&conn, &scoped("Projects/acme/")).unwrap();
        assert_eq!(
            paths(&conn, &got.notes),
            ["Projects/acme/acme.md", "Projects/acme/notes/x.md"]
        );
        assert!(
            eligible(&conn, &scoped("Projects/acme_api"))
                .unwrap()
                .notes
                .is_empty()
        );
        assert!(
            eligible(&conn, &scoped("Projects/acme%"))
                .unwrap()
                .notes
                .is_empty()
        );
        assert_eq!(
            paths(
                &conn,
                &eligible(&conn, &scoped("Projects/a%b")).unwrap().notes
            ),
            ["Projects/a%b/a%b.md"]
        );
        assert_eq!(
            paths(
                &conn,
                &eligible(&conn, &scoped("Projects/acme/acme.md"))
                    .unwrap()
                    .notes
            ),
            ["Projects/acme/acme.md"]
        );
        assert_eq!(escape_like("a%b_c\\d"), "a\\%b\\_c\\\\d");
    }

    #[test]
    fn system_is_excluded_unless_named() {
        let conn = db();
        let all = eligible(&conn, &Filters::default()).unwrap();
        assert!(all.system_excluded);
        assert_eq!(paths(&conn, &all.system), ["System/System.md"]);
        assert!(!paths(&conn, &all.notes).contains(&"System/System.md".to_owned()));
        let named = eligible(&conn, &scoped("System")).unwrap();
        assert!(!named.system_excluded && named.system.is_empty());
        assert_eq!(paths(&conn, &named.notes), ["System/System.md"]);
        let area = Filters {
            area: Some("System".into()),
            ..Filters::default()
        };
        assert!(!eligible(&conn, &area).unwrap().system_excluded);
        // Another scope leaves no System document that would have matched.
        assert!(
            eligible(&conn, &scoped("Projects"))
                .unwrap()
                .system
                .is_empty()
        );
    }

    #[test]
    fn role_tag_and_standing() {
        let conn = db();
        let f = Filters {
            scope: Some("Projects/acme".into()),
            include_finished: true,
            ..Filters::default()
        };
        assert_eq!(eligible(&conn, &f).unwrap().notes.ids.len(), 3);
        let f = Filters {
            role: Some("hub".into()),
            ..scoped("Projects/acme")
        };
        assert_eq!(eligible(&conn, &f).unwrap().notes.ids, [1]);
        let f = Filters {
            tag: Some("#db".into()),
            ..Filters::default()
        };
        assert_eq!(eligible(&conn, &f).unwrap().notes.ids, [2]);
    }
}
