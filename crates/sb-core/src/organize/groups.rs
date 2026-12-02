//! Sibling affinity from direct body links and independently corroborated signals.

use std::cmp::Reverse;

use super::*;
use crate::turn::request::MAX_CHANGES;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Signal<'a> {
    Neighbor(&'a str),
    Tag(&'a str),
    Prefix(&'a str),
}

impl Signal<'_> {
    fn reason(self) -> String {
        match self {
            Self::Neighbor(n) => format!("shared neighbor {n}"),
            Self::Tag(t) => format!("shared tag #{t}"),
            Self::Prefix(p) => format!("shared prefix {p}-"),
        }
    }
}

fn prefix(stem: &str) -> Option<&str> {
    stem.split_once('-')
        .map(|(p, _)| p)
        .filter(|p| p.chars().count() >= 3)
}

type Pair = (usize, usize);

fn pair(a: usize, b: usize) -> Pair {
    (a.min(b), a.max(b))
}

#[derive(Default)]
struct Links {
    neighbors: BTreeSet<String>,
    inbound: BTreeSet<String>,
    outbound: BTreeSet<String>,
    tags: BTreeSet<String>,
}

fn read_links(db: &Connection, notes: &[&Note]) -> rusqlite::Result<(Vec<Links>, BTreeSet<Pair>)> {
    let ids: BTreeMap<_, _> = notes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.path.as_str(), i))
        .collect();
    let mut links: Vec<_> = (0..notes.len()).map(|_| Links::default()).collect();
    let mut direct = BTreeSet::new();
    let folder = &notes[0].folder;
    let outbound = rows(
        db,
        "SELECT n.path, e.resolved_path, neighbor.role, e.place IS NULL FROM notes n
         JOIN edges e ON e.source = n.path LEFT JOIN notes neighbor ON neighbor.path = e.resolved_path
         WHERE n.folder = ?1 AND e.resolved_path != n.path",
        [folder],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, bool>(3)?)),
    )?;
    for (member, target, role, body) in outbound {
        let Some(&i) = ids.get(member.as_str()) else {
            continue;
        };
        if body && let Some(&j) = ids.get(target.as_str()) {
            direct.insert(pair(i, j));
        }
        if !matches!(role.as_deref(), Some("hub" | "todo" | "rules")) {
            links[i].neighbors.insert(target.clone());
        }
        links[i].outbound.insert(target);
    }
    let inbound = rows(
        db,
        "SELECT n.path, e.source, neighbor.role FROM notes n JOIN edges e ON e.resolved_path = n.path
         JOIN notes neighbor ON neighbor.path = e.source WHERE n.folder = ?1 AND e.source != n.path",
        [folder],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
    )?;
    for (member, source, role) in inbound {
        let Some(&i) = ids.get(member.as_str()) else {
            continue;
        };
        if !matches!(role.as_str(), "hub" | "todo" | "rules") {
            links[i].neighbors.insert(source.clone());
        }
        links[i].inbound.insert(source);
    }
    for (member, tag) in rows(
        db,
        "SELECT n.path,t.tag FROM notes n JOIN tags t ON t.note_id=n.id WHERE n.folder=?1",
        [folder],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
    )? {
        if let Some(&i) = ids.get(member.as_str()) {
            links[i].tags.insert(tag);
        }
    }
    Ok((links, direct))
}

struct Evidence {
    points: usize,
    reasons: Vec<String>,
}

fn evidence(a: &BTreeSet<Signal<'_>>, b: &BTreeSet<Signal<'_>>, direct: bool) -> Evidence {
    let mut points = if direct { 6 } else { 0 };
    let mut reasons = Vec::new();
    if direct {
        reasons.push("direct link".into());
    }
    let mut neighbors = 0;
    for s in a.intersection(b) {
        points += match s {
            Signal::Neighbor(_) => {
                neighbors += 1;
                if neighbors > 3 {
                    continue;
                }
                3
            }
            Signal::Prefix(_) => 3,
            Signal::Tag(_) => 2,
        };
        if reasons.len() < 8 {
            reasons.push(s.reason());
        }
    }
    Evidence { points, reasons }
}

#[derive(Default)]
struct SignalPostings<'a> {
    members: BTreeMap<Signal<'a>, BTreeMap<usize, Vec<usize>>>,
    signals: BTreeMap<usize, BTreeSet<Signal<'a>>>,
}

impl<'a> SignalPostings<'a> {
    fn insert(&mut self, signal: Signal<'a>, root: usize, member: usize) {
        self.members
            .entry(signal)
            .or_default()
            .entry(root)
            .or_default()
            .push(member);
        self.signals.entry(root).or_default().insert(signal);
    }

    fn merge(&mut self, root: usize, absorbed: usize) {
        if let Some(signals) = self.signals.remove(&absorbed) {
            for s in signals {
                let roots = self.members.get_mut(&s).expect("indexed signal");
                let members = roots.remove(&absorbed).expect("indexed component");
                roots.entry(root).or_default().extend(members);
                self.signals.entry(root).or_default().insert(s);
            }
        }
    }
}

/// A direct link or two distinct shared signals join a cluster. Fragments require
/// a direct link or two shared neighbors. Each successful union needs just one witness.
fn corroborated_spanning_edges(
    signals: &[BTreeSet<Signal<'_>>],
    direct: &BTreeSet<Pair>,
    tiny: &[bool],
    kind: GroupKind,
) -> (Components, Vec<Pair>) {
    let fragments = kind == GroupKind::ConsolidateFragments;
    let eligible = |i: usize| !fragments || tiny[i];
    let mut components = Components::new(signals.len());
    let mut edges = Vec::new();
    let mut remaining = (0..signals.len()).filter(|&i| eligible(i)).count();
    for &(a, b) in direct {
        if eligible(a) && eligible(b) && components.bind(a, b).is_some() {
            edges.push((a, b));
            remaining -= 1;
        }
    }
    if remaining < 2 {
        return (components, edges);
    }

    // Each prior member is visited at most twice per new member. Its second shared
    // signal joins their components, so later postings can skip that entire bucket.
    let mut postings = SignalPostings::default();
    let mut seen = vec![None; signals.len()];
    for (i, features) in signals.iter().enumerate().filter(|(i, _)| eligible(*i)) {
        let usable = || {
            features
                .iter()
                .copied()
                .filter(|s| !fragments || matches!(s, Signal::Neighbor(_)))
        };
        let mut root = components.root(i);
        for s in usable() {
            let Some(buckets) = postings.members.get(&s) else {
                continue;
            };
            let mut matching = Vec::new();
            for (&peer, members) in buckets {
                if peer != root
                    && let Some(&j) = members.iter().find(|&&j| seen[j].replace(i) == Some(i))
                {
                    matching.push(j);
                }
            }
            for j in matching {
                let (kept, absorbed) = components.bind(i, j).expect("distinct matching components");
                postings.merge(kept, absorbed);
                root = kept;
                edges.push((j, i));
                remaining -= 1;
                if remaining == 1 {
                    return (components, edges);
                }
            }
        }
        for s in usable() {
            postings.insert(s, root, i);
        }
    }
    (components, edges)
}

fn witnessed_groups(
    notes: &[&Note],
    signals: &[BTreeSet<Signal<'_>>],
    direct: &BTreeSet<Pair>,
    tiny: &[bool],
    kind: GroupKind,
) -> Vec<(Vec<usize>, Vec<ConnectingEdge>)> {
    let (mut components, edges) = corroborated_spanning_edges(signals, direct, tiny, kind);
    let mut witnesses: BTreeMap<usize, Vec<ConnectingEdge>> = BTreeMap::new();
    for (a, b) in edges {
        let sample = witnesses.entry(components.root(a)).or_default();
        let evidence = evidence(&signals[a], &signals[b], direct.contains(&(a, b)));
        let edge = ConnectingEdge {
            source: notes[a].path.clone(),
            target: notes[b].path.clone(),
            weight_half_points: evidence.points,
            reasons: evidence.reasons,
        };
        let rank = |e: &ConnectingEdge| Reverse(e.weight_half_points);
        let at = sample.partition_point(|e| {
            (rank(e), &e.source, &e.target) < (rank(&edge), &edge.source, &edge.target)
        });
        if at < 8 {
            sample.insert(at, edge);
            sample.truncate(8);
        }
    }
    components
        .groups(0..notes.len())
        .into_iter()
        .filter(|ids| (2..=MAX_CHANGES).contains(&ids.len()))
        .map(|ids| {
            let edges = witnesses
                .remove(&components.root(ids[0]))
                .expect("a connected group has a witness");
            (ids, edges)
        })
        .collect()
}

fn popular<'a>(values: impl Iterator<Item = &'a str>, minimum: usize) -> Option<&'a str> {
    let mut counts = BTreeMap::<_, usize>::new();
    for value in values {
        *counts.entry(value).or_default() += 1;
    }
    counts
        .into_iter()
        .filter(|(_, count)| *count >= minimum)
        .max_by_key(|(name, count)| (*count, Reverse(*name)))
        .map(|(name, _)| name)
}

fn cluster_folder(
    names: &mut Names,
    folder: &str,
    label: &str,
    scope: &str,
    members: &[String],
) -> Option<(String, String)> {
    let basenames: BTreeSet<_> = members
        .iter()
        .map(|m| fold_name(m.rsplit('/').next().unwrap()))
        .collect();
    if basenames.len() != members.len() {
        return None;
    }
    let base = slug(label);
    for n in 1.. {
        let label = numbered(&base, n, "");
        let dir = format!("{folder}/{label}");
        if !names.usable_parents(&dir) {
            return None;
        }
        if !names.available(&dir) {
            continue;
        }
        let valid = members.iter().all(|m| {
            let name = m.rsplit('/').next().unwrap();
            place(&format!("{dir}/{name}"))
                .is_ok_and(|p| p.role == Some(Role::Note) && p.scope() == scope)
        });
        if !valid {
            if n == 1 {
                continue;
            }
            return None;
        }
        names.record_dir(&dir);
        return Some((label, dir));
    }
    unreachable!()
}

/// Differently named topical H2s or disjoint topical tags can identify independent
/// responsibilities, even in two tiny notes that link directly to each other.
fn have_compatible_topics(
    db: &Connection,
    ids: &[usize],
    notes: &[&Note],
    signals: &[BTreeSet<Signal<'_>>],
) -> rusqlite::Result<bool> {
    let mut common_tags: Option<BTreeSet<_>> = None;
    let mut common_headings: Option<BTreeSet<_>> = None;
    for &i in ids {
        let tags = signals[i]
            .iter()
            .filter_map(|s| match s {
                Signal::Tag(t) => Some(*t),
                _ => None,
            })
            .collect();
        let headings = rows(
            db,
            "SELECT DISTINCT breadcrumb FROM chunks WHERE note_id = ?1 AND level = 2",
            [notes[i].id],
            |r| r.get::<_, String>(0),
        )?
        .into_iter()
        .filter_map(|s| {
            let name = s.rsplit(" > ").next()?.to_lowercase();
            (!split::framing(&name) && !matches!(name.as_str(), "details" | "notes" | "background"))
                .then_some(name)
        })
        .collect();
        if !consistent(&mut common_tags, tags) || !consistent(&mut common_headings, headings) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn consistent<T: Ord>(common: &mut Option<BTreeSet<T>>, values: BTreeSet<T>) -> bool {
    if values.is_empty() {
        return true;
    }
    if let Some(common) = common {
        common.retain(|v| values.contains(v));
        !common.is_empty()
    } else {
        *common = Some(values);
        true
    }
}

pub(super) fn suggest(
    db: &Connection,
    notes: &[&Note],
    opts: OrganizeOptions,
    cache: &mut Option<Names>,
) -> Result<Vec<GroupSuggestion>, QueryError> {
    let folder = &notes[0].folder;
    let tiny: Vec<_> = notes
        .iter()
        .map(|n| n.chars <= opts.fragment_max_chars)
        .collect();
    let cluster = notes.len() >= opts.min_folder_notes.max(3);
    if !cluster && tiny.iter().filter(|t| **t).count() < 2 {
        return Ok(Vec::new());
    }
    let (links, direct) = read_links(db, notes)?;
    let mut postings: BTreeMap<Signal<'_>, Vec<usize>> = BTreeMap::new();
    for (i, n) in notes.iter().enumerate() {
        for signal in links[i]
            .neighbors
            .iter()
            .map(|n| Signal::Neighbor(n))
            .chain(links[i].tags.iter().map(|t| Signal::Tag(t)))
            .chain(prefix(&n.stem).map(Signal::Prefix))
        {
            postings.entry(signal).or_default().push(i);
        }
    }
    let mut signals = vec![BTreeSet::new(); notes.len()];
    let mut specific_tags = vec![BTreeSet::new(); notes.len()];
    for (s, ids) in postings {
        if matches!(s, Signal::Tag(_)) && ids.len() * 5 <= notes.len() * 3 {
            for &i in &ids {
                specific_tags[i].insert(s);
            }
        }
        if ids.len() < 2
            || match s {
                Signal::Tag(_) => ids.len() * 5 > notes.len() * 3,
                Signal::Prefix(_) => ids.len() == notes.len(),
                Signal::Neighbor(_) => false,
            }
        {
            continue;
        }
        for i in ids {
            signals[i].insert(s);
        }
    }
    let mut result = Vec::new();
    let mut consolidated = BTreeSet::new();
    for kind in [GroupKind::ConsolidateFragments, GroupKind::SubfolderCluster] {
        if kind == GroupKind::SubfolderCluster && !cluster {
            continue;
        }
        for (ids, connecting_edges) in witnessed_groups(notes, &signals, &direct, &tiny, kind) {
            let total_chars = ids.iter().map(|&i| notes[i].chars).sum();
            let members: Vec<_> = ids.iter().map(|&i| notes[i].path.clone()).collect();
            let (suggested_label, suggested_folder, successor, rationale) = match kind {
                GroupKind::SubfolderCluster => {
                    if ids.iter().any(|i| consolidated.contains(i)) {
                        continue;
                    }
                    let p = popular(
                        ids.iter().filter_map(|&i| prefix(&notes[i].stem)),
                        (3 * ids.len()).div_ceil(5),
                    );
                    if ids.len() == notes.len()
                        && !(p.is_some()
                            && ids.iter().all(|&i| prefix(&notes[i].stem) == p)
                            && p.map(fold_name) != folder.rsplit('/').next().map(fold_name))
                    {
                        continue;
                    }
                    let tag = popular(
                        ids.iter().flat_map(|&i| {
                            signals[i].iter().filter_map(|s| match s {
                                Signal::Tag(t) => Some(*t),
                                _ => None,
                            })
                        }),
                        2,
                    );
                    let anchor = *ids
                        .iter()
                        .max_by_key(|&&i| {
                            (
                                links[i].inbound.union(&links[i].outbound).count(),
                                Reverse(i),
                            )
                        })
                        .unwrap();
                    let label = p.or(tag).unwrap_or(&notes[anchor].stem);
                    let Some((label, dir)) =
                        cluster_folder(names(cache, db)?, folder, label, &notes[0].scope, &members)
                    else {
                        continue;
                    };
                    let reasons = connecting_edges[0]
                        .reasons
                        .iter()
                        .take(2)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ");
                    let rationale =
                        format!("Group {} sibling notes in {dir} ({reasons}).", ids.len());
                    (label, Some(dir), None, rationale)
                }
                GroupKind::ConsolidateFragments => {
                    if total_chars > opts.soft_doc_chars / 2
                        || !have_compatible_topics(db, &ids, notes, &specific_tags)?
                    {
                        continue;
                    }
                    let i = *ids
                        .iter()
                        .max_by_key(|&&i| (links[i].inbound.len(), Reverse(i)))
                        .unwrap();
                    consolidated.extend(ids.iter().copied());
                    let successor = notes[i].path.clone();
                    let rationale = format!(
                        "Merge {} fragments ({total_chars} chars) into {successor}. Retire the other members with delete {{ successor }} to rewrite their inbound links.",
                        ids.len()
                    );
                    (notes[i].stem.clone(), None, Some(successor), rationale)
                }
            };
            result.push(GroupSuggestion {
                kind,
                folder: folder.clone(),
                suggested_label,
                suggested_folder,
                successor,
                members,
                connecting_edges,
                total_chars,
                rationale,
            });
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dense_shared_neighbors_need_only_a_spanning_tree_of_witnesses() {
        let names: Vec<_> = (0..256).map(|i| format!("neighbor-{i}")).collect();
        let dense: BTreeSet<_> = names.iter().map(|n| Signal::Neighbor(n)).collect();
        let mut signals = vec![dense; 256];
        signals.push(BTreeSet::new());
        let tiny = vec![true; signals.len()];
        for direct in [BTreeSet::new(), (1..256).map(|i| (i - 1, i)).collect()] {
            let (mut components, edges) = corroborated_spanning_edges(
                &signals,
                &direct,
                &tiny,
                GroupKind::ConsolidateFragments,
            );
            assert_eq!(edges.len(), 255);
            assert_eq!(
                components
                    .groups(0..257)
                    .iter()
                    .map(Vec::len)
                    .collect::<Vec<_>>(),
                [256, 1]
            );
        }
    }
}
