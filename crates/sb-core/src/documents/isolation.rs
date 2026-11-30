//! Isolation in the proposed corpus and in its persisted index.

use std::collections::BTreeSet;

use rusqlite::Connection;

use super::{Corpus, links};

pub(super) const REPAIR: &str = "In the same change set, add a body wikilink to the owner's hub, plan, \
    slice, topic or earlier record that the document concerns, or link back from one of them.";

pub(super) fn requires_link(role: &str, area: &str) -> bool {
    !matches!(role, "hub" | "rules") && !matches!(area, "Accounts" | "Life")
}

#[derive(Default)]
struct Connections(BTreeSet<String>);

impl Connections {
    fn observe(&mut self, source: &str, place: Option<&str>, resolved: Option<&str>) {
        if place.is_none()
            && let Some(target) = resolved
            && target != source
        {
            self.0.insert(source.to_owned());
            self.0.insert(target.to_owned());
        }
    }

    fn isolated(&self, path: &str, role: &str, area: &str) -> bool {
        requires_link(role, area) && !self.0.contains(path)
    }
}

pub(super) fn in_corpus(corpus: &Corpus) -> BTreeSet<String> {
    let mut connections = Connections::default();
    for doc in corpus.documents() {
        for edge in links::edges(doc.path(), &doc.occurrences, corpus.names()) {
            connections.observe(doc.path(), edge.place.as_deref(), edge.resolved());
        }
    }
    corpus
        .documents()
        .filter(|doc| {
            connections.isolated(
                doc.path(),
                doc.role().as_str(),
                doc.place.area().map_or("root", |a| a.as_str()),
            )
        })
        .map(|doc| doc.path().to_owned())
        .collect()
}

/// Paths reported by health and counted in the graph summary.
pub fn indexed(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    // Both scans must see the same index generation, even during a concurrent refresh.
    let _snapshot = if conn.is_autocommit() {
        Some(conn.unchecked_transaction()?)
    } else {
        None
    };
    let mut connections = Connections::default();
    let mut statement = conn.prepare("SELECT source, place, resolved_path FROM edges")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        connections.observe(
            row.get_ref(0)?.as_str()?,
            row.get_ref(1)?.as_str_or_null()?,
            row.get_ref(2)?.as_str_or_null()?,
        );
    }
    let mut isolated = Vec::new();
    let mut statement = conn.prepare("SELECT path, role, area FROM notes ORDER BY path")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let path = row.get_ref(0)?.as_str()?;
        if connections.isolated(path, row.get_ref(1)?.as_str()?, row.get_ref(2)?.as_str()?) {
            isolated.push(path.to_owned());
        }
    }
    Ok(isolated)
}
