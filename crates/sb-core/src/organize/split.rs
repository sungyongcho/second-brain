//! Choose disjoint source sections and bind related extraction candidates through resolved links.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::documents::markdown::{OVERVIEW_HEADINGS, marked_overview, read_heading};
use crate::documents::path::parts_folder;
use crate::turn::request::MAX_CHANGES;

pub(super) fn framing(heading: &str) -> bool {
    [
        "Rationale",
        "Verification",
        "Sources",
        "References",
        "Done When",
        "State Changes",
        "Configuration",
        "Operations",
        "Background",
        "Context",
    ]
    .iter()
    .chain(OVERVIEW_HEADINGS)
    .any(|s| heading.eq_ignore_ascii_case(s))
}

#[derive(Default)]
struct Section {
    profile: SectionProfile,
    pinned: bool,
    targets: BTreeSet<usize>,
    neighbors: BTreeSet<String>,
    callers: BTreeSet<String>,
}

struct Heading {
    name: String,
    level: usize,
    line: usize,
    offset: usize,
    end: usize,
    section: Option<usize>,
}

#[derive(Default)]
struct Outline {
    sections: Vec<Section>,
    headings: Vec<Heading>,
    by_name: BTreeMap<String, Vec<usize>>,
    block_lines: BTreeMap<String, usize>,
    local_shortlinks: BTreeSet<usize>,
    preamble_chars: usize,
}

fn indexed_lines(db: &Connection, note_id: i64) -> rusqlite::Result<Vec<String>> {
    let mut lines = Vec::new();
    let mut stmt =
        db.prepare("SELECT start_line, text FROM chunks WHERE note_id = ?1 ORDER BY ord")?;
    let mut chunks = stmt.query([note_id])?;
    while let Some(row) = chunks.next()? {
        let start = row.get::<_, i64>(0)? as usize - 1;
        let text: String = row.get(1)?;
        for (i, piece) in text.split('\n').enumerate() {
            if lines.len() <= start + i {
                lines.resize_with(start + i + 1, String::new);
            }
            lines[start + i].push_str(piece);
        }
    }
    Ok(lines)
}

fn heading_from_chunk_start(line: &str) -> rusqlite::Result<(usize, &str)> {
    read_heading(line.trim_end_matches('\r')).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            "indexed heading offset and chunk text disagree".into(),
        )
    })
}

impl Outline {
    fn read(db: &Connection, note: &Note, soft_limit: usize) -> rusqlite::Result<Self> {
        let mut outline = Self {
            preamble_chars: note.chars,
            ..Self::default()
        };
        if !crate::index::projection_current(db)? {
            return Ok(outline);
        }
        let Some(raw) = crate::index::meta(db, &format!("heading_offsets:{}", note.path))? else {
            return Ok(outline);
        };
        let offsets: Vec<(usize, usize)> = serde_json::from_str(&raw).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, e.into())
        })?;
        let Some((&(end_line, end_offset), starts)) = offsets.split_last() else {
            return Ok(outline);
        };
        let lines = indexed_lines(db, note.id)?;
        let mut stack: Vec<usize> = Vec::new();
        for (i, &(line, offset)) in starts.iter().enumerate() {
            let (level, name) =
                heading_from_chunk_start(lines.get(line - 1).map_or("", String::as_str))?;
            while stack
                .last()
                .is_some_and(|&j| outline.headings[j].level >= level)
            {
                outline.headings[stack.pop().unwrap()].end = i;
            }
            if level >= 2 {
                outline.by_name.entry(name.to_owned()).or_default().push(i);
            }
            outline.headings.push(Heading {
                name: name.into(),
                level,
                line,
                offset,
                end: starts.len(),
                section: None,
            });
            stack.push(i);
        }
        let model = crate::documents::roles::model(note.role);
        let mut units = Vec::new();
        let headings = &outline.headings;
        for (i, h2) in headings.iter().enumerate().filter(|(_, h)| h.level == 2) {
            let required = model
                .sections
                .iter()
                .chain(model.sections_after_planning)
                .chain(model.optional_sections)
                .any(|s| h2.name.eq_ignore_ascii_case(s));
            let end = headings.get(h2.end).map_or(end_line, |h| h.line) - 1;
            let frame = framing(&h2.name)
                || lines
                    .get(h2.line..end.min(lines.len()))
                    .is_some_and(|body| marked_overview(&body.join("\n")).is_some());
            units.push((i, required || frame, h2.name.clone()));
            if !frame || required {
                continue;
            }
            let children: Vec<_> = (i + 1..h2.end)
                .filter(|&j| headings[j].level == 3)
                .map(|j| {
                    let child = &headings[j];
                    let stop = headings.get(child.end).map_or(end_line, |h| h.line) - 1;
                    let substantive = !framing(&child.name)
                        && lines[child.line..stop.min(lines.len())].iter().any(|l| {
                            !l.trim().is_empty() && read_heading(l.trim_end_matches('\r')).is_none()
                        });
                    (j, substantive)
                })
                .collect();
            let chars = headings.get(h2.end).map_or(end_offset, |h| h.offset) - h2.offset;
            if chars > soft_limit / 2
                || children
                    .iter()
                    .filter(|(_, substantive)| *substantive)
                    .count()
                    >= 2
            {
                units.extend(children.into_iter().map(|(j, substantive)| {
                    (j, !substantive, format!("{}#{}", h2.name, headings[j].name))
                }));
            }
        }
        for (section, (i, pinned, anchor)) in units.iter().enumerate() {
            let h = &outline.headings[*i];
            let end = units.get(section + 1).map_or(h.end, |u| h.end.min(u.0));
            let after = outline.headings.get(end);
            let chars = after.map_or(end_offset, |h| h.offset) - h.offset;
            outline.preamble_chars -= chars;
            outline.sections.push(Section {
                profile: SectionProfile {
                    heading: h.name.clone(),
                    anchor: anchor.clone(),
                    start_line: h.line,
                    end_line: after.map_or(end_line, |h| h.line) - 1,
                    chars,
                    ..SectionProfile::default()
                },
                pinned: *pinned,
                ..Section::default()
            });
            for h in &mut outline.headings[*i..end] {
                h.section = Some(section);
            }
        }
        for (i, line) in lines.iter().enumerate() {
            if let Some((_, block)) = line.trim_end().rsplit_once('^') {
                outline
                    .block_lines
                    .entry(format!("^{block}"))
                    .or_insert(i + 1);
            }
        }
        Ok(outline)
    }

    fn section_at(&self, line: usize) -> Option<usize> {
        let i = self.sections.partition_point(|s| s.profile.end_line < line);
        self.sections
            .get(i)
            .filter(|s| s.profile.start_line <= line)
            .map(|_| i)
    }

    /// The parser resolves each part against descendants of the first matching heading.
    fn resolve_anchor_section(&self, anchor: &str) -> Option<usize> {
        if anchor.starts_with('^') {
            return self.section_at(*self.block_lines.get(anchor)?);
        }
        let mut parts = anchor.split('#');
        let mut i = *self.by_name.get(parts.next()?)?.first()?;
        for part in parts {
            let hits = self.by_name.get(part)?;
            let child = *hits.get(hits.partition_point(|j| *j <= i))?;
            if child >= self.headings[i].end {
                return None;
            }
            i = child;
        }
        self.headings[i].section
    }

    fn links(&mut self, db: &Connection, path: &str) -> rusqlite::Result<()> {
        for (line, resolved, role) in rows(
            db,
            "SELECT e.line, e.resolved_path, n.role
             FROM edges e LEFT JOIN notes n ON n.path = e.resolved_path
             WHERE e.source = ?1 AND e.place IS NULL AND e.resolved_path != ?1",
            [path],
            |r| {
                Ok((
                    r.get::<_, i64>(0)? as usize,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )? {
            if let Some(i) = self.section_at(line) {
                if !matches!(role.as_deref(), Some("hub" | "todo" | "rules")) {
                    self.sections[i].neighbors.insert(resolved.clone());
                }
                self.sections[i].profile.outbound_links.push(resolved);
            }
        }
        let inbound = rows(
            db,
            "SELECT e.source,e.line,e.ordinal,e.anchor,e.place,n.role,n.standing,e.target = ''
             FROM edges e JOIN notes n ON n.path = e.source WHERE e.resolved_path = ?1
             AND e.anchor IS NOT NULL AND e.anchor_valid",
            [path],
            |r| {
                Ok((
                    AnchorCaller {
                        source: r.get(0)?,
                        line: r.get::<_, i64>(1)? as usize,
                        ordinal: r.get::<_, i64>(2)? as usize,
                        anchor: r.get(3)?,
                        place: r.get(4)?,
                    },
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, bool>(7)?,
                ))
            },
        )?;
        for (caller, role, standing, shorthand) in inbound {
            let Some(target) = self.resolve_anchor_section(&caller.anchor) else {
                continue;
            };
            if caller.source == path {
                if let Some(source) = self.section_at(caller.line) {
                    let name = self.sections[target].profile.heading.clone();
                    self.sections[source].profile.internal_targets.push(name);
                    self.sections[source].targets.insert(target);
                }
                if shorthand {
                    self.local_shortlinks.insert(caller.ordinal);
                }
            } else {
                if role == "slice" && standing == "finished" {
                    self.sections[target].pinned = true;
                }
                if !matches!(role.as_str(), "hub" | "todo" | "rules") {
                    self.sections[target].callers.insert(caller.source.clone());
                }
            }
            self.sections[target].profile.inbound_anchors.push(caller);
        }
        for section in &mut self.sections {
            let p = &mut section.profile;
            p.outbound_links = sorted(std::mem::take(&mut p.outbound_links));
            p.internal_targets = sorted(std::mem::take(&mut p.internal_targets));
            p.inbound_anchors.sort();
        }
        Ok(())
    }

    fn callers_to_move(&self, path: &str, ids: &[usize]) -> Vec<AnchorCaller> {
        sorted(
            ids.iter()
                .flat_map(|&i| {
                    let profile = &self.sections[i].profile;
                    profile
                        .inbound_anchors
                        .iter()
                        .filter(|c| {
                            c.source != path
                                || !self.local_shortlinks.contains(&c.ordinal)
                                || self
                                    .section_at(c.line)
                                    .is_none_or(|j| ids.binary_search(&j).is_err())
                                || profile.anchor.strip_suffix(&profile.heading).is_some_and(
                                    |prefix| !prefix.is_empty() && c.anchor.starts_with(prefix),
                                )
                        })
                        .cloned()
                })
                .collect(),
        )
    }
}

fn bind_jaccard_neighborhoods(
    sections: &[Section],
    candidates: &[usize],
    bind: &mut impl FnMut(usize, usize, String),
) {
    // Identical sets need one representative. Index rare targets first. Two sets
    // meeting the Jaccard threshold must share a target in both ordered prefixes.
    let mut representatives = BTreeMap::new();
    let mut counts = BTreeMap::<&str, usize>::new();
    let mut unique = Vec::new();
    for &i in candidates {
        let links = &sections[i].neighbors;
        if links.is_empty() {
            continue;
        }
        if let Some(&j) = representatives.get(links) {
            bind(
                i,
                j,
                format!("shared link neighborhood: {}", links.first().unwrap()),
            );
        } else {
            representatives.insert(links, i);
            unique.push(i);
            for link in links {
                *counts.entry(link).or_default() += 1;
            }
        }
    }
    let mut postings: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for i in unique {
        let links = &sections[i].neighbors;
        let mut prefix: Vec<_> = links.iter().map(String::as_str).collect();
        prefix.sort_by_key(|s| (counts[s], *s));
        prefix.truncate(links.len() + 1 - (34 * links.len()).div_ceil(100));
        let peers: BTreeSet<_> = prefix
            .iter()
            .filter_map(|s| postings.get(s))
            .flatten()
            .copied()
            .collect();
        for j in peers {
            let other = &sections[j].neighbors;
            if links.len().min(other.len()) * 100 < links.len().max(other.len()) * 34 {
                continue;
            }
            let mut shared = links.intersection(other);
            if let Some(first) = shared.next() {
                let common = 1 + shared.count();
                if common * 100 >= 34 * (links.len() + other.len() - common) {
                    bind(i, j, format!("shared link neighborhood: {first}"));
                }
            }
        }
        for s in prefix {
            postings.entry(s).or_default().push(i);
        }
    }
}

fn split_groups(sections: &[Section]) -> (Vec<Vec<usize>>, Vec<BTreeSet<String>>) {
    let candidates: Vec<_> = (0..sections.len())
        .filter(|&i| !sections[i].pinned)
        .collect();
    let candidate_set: BTreeSet<_> = candidates.iter().copied().collect();
    let mut components = Components::new(sections.len());
    let mut reasons = vec![BTreeSet::new(); sections.len()];
    let mut bind = |i, j, reason: String| {
        if i != j {
            components.bind(i, j);
            reasons[i].insert(reason);
        }
    };
    let mut callers = BTreeMap::new();
    for &i in &candidates {
        for &j in sections[i].targets.intersection(&candidate_set) {
            bind(i, j, "internal anchor reference".into());
        }
        for caller in &sections[i].callers {
            if let Some(&j) = callers.get(caller) {
                bind(i, j, "dedicated inbound anchor callers".into());
            } else {
                callers.insert(caller, i);
            }
        }
    }
    bind_jaccard_neighborhoods(sections, &candidates, &mut bind);
    (components.groups(candidates.into_iter()), reasons)
}

fn destination(note: &Note, names: &Names) -> (String, Role, SplitStrategy) {
    match note.role {
        Role::Rules => (
            parts_folder(&note.path),
            Role::Rules,
            SplitStrategy::RuleParts,
        ),
        Role::Hub | Role::Plan | Role::Todo | Role::Slice | Role::Account => {
            let dir = place(&note.path)
                .ok()
                .and_then(|p| p.owner_root)
                .map(|p| format!("{p}/knowledge"))
                .unwrap_or_else(|| note.folder.clone());
            (dir, Role::Note, SplitStrategy::DelegateDetail)
        }
        _ => {
            let topic = format!("{}/{}", note.folder, numbered(&note.stem, 1, ""));
            let child = format!("{topic}/topic.md");
            let dir = if note
                .folder
                .rsplit('/')
                .next()
                .is_some_and(|p| fold_name(p) == fold_name(&note.stem))
                || !names.usable_parents(&child)
                || !place(&child)
                    .is_ok_and(|p| p.role == Some(Role::Note) && p.scope() == note.scope)
            {
                note.folder.clone()
            } else {
                topic
            };
            (dir, Role::Note, SplitStrategy::ExtractTopics)
        }
    }
}

pub(super) fn plan(
    db: &Connection,
    note: &Note,
    opts: OrganizeOptions,
    cache: &mut Option<Names>,
) -> Result<Option<SplitPlan>, QueryError> {
    if !opts.eligible_size(note.chars) || !note.editable() {
        return Ok(None);
    }
    let mut outline = Outline::read(db, note, opts.soft_doc_chars)?;
    outline.links(db, &note.path)?;
    let (components, reasons) = split_groups(&outline.sections);
    let mut extracted = BTreeSet::new();
    let mut proposed = Vec::new();
    let mut strategy = SplitStrategy::ReviewWhole;
    if components.len() >= 2 {
        let names = names(cache, db)?;
        let (dir, role, action) = destination(note, names);
        let mut reserved = BTreeSet::new();
        let mut caller_files = BTreeSet::from([note.path.clone()]);
        for ids in components {
            let callers = outline.callers_to_move(&note.path, &ids);
            let added: BTreeSet<_> = callers
                .iter()
                .map(|c| c.source.as_str())
                .filter(|p| !caller_files.contains(*p))
                .collect();
            if proposed.len() + 1 + caller_files.len() + added.len() > MAX_CHANGES {
                continue;
            }
            let primary = *ids
                .iter()
                .max_by_key(|&&i| (outline.sections[i].profile.chars, Reverse(i)))
                .unwrap();
            let label = outline.sections[primary].profile.heading.clone();
            let scope = (action == SplitStrategy::ExtractTopics).then_some(note.scope.as_str());
            let Some(path) = names.file(&dir, &label, role, scope, &mut reserved) else {
                break;
            };
            caller_files.extend(added.into_iter().map(str::to_owned));
            extracted.extend(ids.iter().copied());
            let sections = || ids.iter().map(|&i| &outline.sections[i].profile);
            let mut binding_reasons = sorted(
                ids.iter()
                    .flat_map(|&i| reasons[i].iter().cloned())
                    .collect(),
            );
            if binding_reasons.is_empty() {
                binding_reasons.push("independent topic section".into());
            }
            proposed.push(SplitGroup {
                label,
                suggested_path: path,
                headings: sections().map(|s| s.heading.clone()).collect(),
                chars: sections().map(|s| s.chars).sum(),
                outbound_links: sorted(sections().flat_map(|s| s.outbound_links.clone()).collect()),
                inbound_anchor_callers: callers,
                binding_reasons,
            });
        }
        if proposed.len() >= 2 {
            for group in &proposed {
                names.record_file(&group.suggested_path);
            }
            strategy = action;
        }
    }
    if strategy == SplitStrategy::ReviewWhole {
        if note.chars <= opts.soft_doc_chars {
            return Ok(None);
        }
        proposed.clear();
        extracted.clear();
    }
    let retained = || {
        outline
            .sections
            .iter()
            .enumerate()
            .filter(|(i, _)| !extracted.contains(i))
            .map(|(_, s)| &s.profile)
    };
    let remaining_parent_chars =
        outline.preamble_chars + retained().map(|s| s.chars).sum::<usize>();
    let keep = retained().map(|s| s.heading.clone()).collect();
    let summary_hint = if proposed.is_empty() {
        "Review the document as a whole. Its indexed sections do not yield two independent extraction targets.".into()
    } else {
        let examples = proposed
            .iter()
            .take(3)
            .map(|g| format!("{} chars -> {}", g.chars, brief(&g.suggested_path, 120)))
            .collect::<Vec<_>>()
            .join(", ");
        let count = proposed
            .iter()
            .map(|g| g.inbound_anchor_callers.len())
            .sum::<usize>();
        let action = match strategy {
            SplitStrategy::RuleParts => "List the parts in the parent rule file",
            SplitStrategy::DelegateDetail => "Link the owning knowledge notes from the parent",
            _ => "Link the extracted topics from the parent",
        };
        format!(
            "{} topic groups ({examples}). {action} and update {count} inbound anchor links in the same change.",
            proposed.len()
        )
    };
    Ok(Some(SplitPlan {
        path: note.path.clone(),
        chars: note.chars,
        strategy,
        preamble_chars: outline.preamble_chars,
        sections: outline.sections.into_iter().map(|s| s.profile).collect(),
        keep_in_parent: keep,
        proposed_groups: proposed,
        remaining_parent_chars,
        summary_hint,
    }))
}
