//! `search.sqlite`: the canonical chunker ([`chunker`]), a judged snapshot of the Vault
//! ([`snapshot`]) and the synchronous projection into the index ([`sync`]).

pub mod chunker;
pub mod snapshot;
pub mod sync;

use std::collections::BTreeSet;

use rusqlite::Connection;
use serde_json::Value as Json;

pub use self::chunker::{Chunk, chunk};
pub use self::snapshot::{FileState, Snapshot, SnapshotError};
pub use self::sync::{
    IndexError, IndexReport, PROJECTION_VERSION, dirty_paths, logical_dump, meta,
    projection_current, rebuild, survey_json, sync_paths,
};
use crate::git::Repo;

/// Read an optional frontmatter chunk without coercing YAML dates to strings.
pub(crate) fn read_header(
    row: &rusqlite::Row<'_>,
    column: usize,
) -> rusqlite::Result<Option<crate::documents::yaml::Value>> {
    row.get::<_, Option<String>>(column)?
        .map(|raw| {
            crate::documents::load_header(&raw, crate::documents::text::split(&raw)).map_err(
                |(why, _)| {
                    rusqlite::Error::FromSqlConversionFailure(
                        column,
                        rusqlite::types::Type::Text,
                        why.into(),
                    )
                },
            )
        })
        .transpose()
}

/// The paths a survey entry names: the keys of an object or the strings of a list.
pub fn survey_keys(value: &Json) -> BTreeSet<String> {
    match value {
        Json::Object(map) => map.keys().cloned().collect(),
        Json::Array(items) => items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        _ => BTreeSet::new(),
    }
}

/// Brings the index up to a snapshot: a rebuild when the index names no commit or one that is
/// not an ancestor of `HEAD`, or when it holds rows another build projected
/// ([`PROJECTION_VERSION`]), else an incremental sync of the paths changed since the indexed
/// commit plus every dirty working-tree path. `None` when neither a note nor the survey
/// changed.
pub fn refresh(
    conn: &mut Connection,
    snap: &Snapshot,
    repo: &Repo,
    also: &BTreeSet<String>,
) -> Result<Option<IndexReport>, IndexError> {
    let indexed = meta(conn, "indexed_commit")?.unwrap_or_default();
    if indexed.is_empty()
        || !projection_current(conn)?
        || !repo.is_commit(&indexed)
        || !repo.is_ancestor(&indexed, &snap.head)
    {
        return rebuild(conn, snap, repo).map(Some);
    }
    let mut changed = dirty_paths(conn, snap)?;
    if indexed != snap.head {
        changed.extend(repo.changed_paths(&indexed, &snap.head)?);
    }
    changed.extend(also.iter().cloned());
    // Hidden, skipped, rejected, outside and non-document entries live only in the survey, so a
    // survey that moved needs a sync even when no note did. A file that is not a note can
    // still be a link target: one that appeared or disappeared re-resolves the notes linking
    // to it.
    let recorded: Json = meta(conn, "survey_json")?
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Json::Null);
    let current = survey_json(snap);
    for key in ["others", "outside"] {
        changed.extend(
            survey_keys(&recorded[key])
                .symmetric_difference(&survey_keys(&current[key]))
                .cloned(),
        );
    }
    let survey_moved = recorded != current;
    if changed.is_empty() && indexed == snap.head && !survey_moved {
        return Ok(None);
    }
    sync_paths(conn, snap, repo, &changed).map(Some)
}
