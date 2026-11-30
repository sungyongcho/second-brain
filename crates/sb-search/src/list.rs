//! Folder inventories from the live Vault reader used by pull.

use sb_core::documents::path::PRINCIPAL_PARTS;
use sb_core::documents::{Area, FileKind, check_syntax, place};
use sb_core::documents::{markdown::parse_body, text::split};
use sb_core::turn::CoreOptions;
use sb_core::vault::Vault;
use sb_core::view::QueryError;
use serde::Serialize;

use crate::search::{SearchError, role_names};

#[derive(Serialize)]
pub struct Entry {
    path: String,
    role: String,
    title: String,
}

#[derive(Serialize)]
pub struct Page {
    documents: Vec<Entry>,
    total: usize,
    next_offset: Option<usize>,
}

pub fn list_documents(
    opts: &CoreOptions,
    prefix: &str,
    role: Option<&str>,
    offset: usize,
    limit: Option<usize>,
) -> Result<Page, SearchError> {
    let prefix = prefix.strip_suffix('/').unwrap_or(prefix);
    check_syntax(prefix).map_err(|e| SearchError::InvalidRequest(e.to_string()))?;
    if prefix != PRINCIPAL_PARTS
        && Area::from_name(prefix.split('/').next().unwrap_or_default()).is_none()
    {
        return Err(SearchError::InvalidRequest(format!(
            "{prefix} is outside the Vault layout"
        )));
    }
    if let Some(role) = role
        && !role_names().contains(&role)
    {
        return Err(SearchError::InvalidRequest(format!(
            "unknown document role: {role}"
        )));
    }
    let vault = Vault::open(&opts.vault_path).map_err(QueryError::from)?;
    let survey = vault.walk().map_err(QueryError::from)?;
    let folder = format!("{prefix}/");
    let mut documents = Vec::new();
    let mut total = 0;
    for (path, _) in survey.files.range(folder.clone()..) {
        if !path.starts_with(&folder) {
            break;
        }
        let Ok(location) = place(path) else { continue };
        if location.kind != FileKind::Document {
            continue;
        }
        let document_role = location.role().as_str();
        if role.is_some_and(|wanted| wanted != document_role) {
            continue;
        }
        let Ok(file) = vault.read_listed(path) else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&file.data) else {
            continue;
        };
        if total >= offset && limit.is_none_or(|n| documents.len() < n) {
            let body = parse_body(text, split(text).body_start());
            documents.push(Entry {
                path: path.clone(),
                role: document_role.to_owned(),
                title: body.title().map(|h| h.text.clone()).unwrap_or_default(),
            });
        }
        total += 1;
    }
    let end = offset.saturating_add(documents.len());
    Ok(Page {
        documents,
        total,
        next_offset: (end < total).then_some(end),
    })
}
