//! The order and dependency rules of plans and slices.

use std::collections::{BTreeMap, BTreeSet};

use super::states::{
    PlanStatus, added_state_changes_paragraphs, first_start, has_started, plan_of, slices_of,
    status,
};
use super::{Docs, Item};
use crate::documents::{ApprovalKind, Code, Document, Paragraph, Problem, Role, SliceState, links};

pub const ORDER_SECTION: &str = "Order";

/// An owner's TODO path.
pub fn todo_of(owner: &str) -> String {
    format!("{owner}/TODO.md")
}

fn owners(docs: &Docs<'_>) -> BTreeSet<String> {
    docs.values()
        .filter(|d| matches!(d.role(), Some(Role::Todo | Role::Plan | Role::Slice)))
        .filter_map(|d| d.place.owner_root.clone())
        .collect()
}

fn shown(path: &str) -> String {
    format!("[[{}]]", path.strip_suffix(".md").unwrap_or(path))
}

fn role(docs: &Docs<'_>, path: &str) -> Option<Role> {
    docs.get(path).and_then(Item::role)
}

/// The findings of the order and dependency rules on `after`, read against `before` where a rule
/// speaks of the change. `started` tells for each slice held before the change whether it has
/// started. The caller keeps only the findings it does not already have.
pub fn judge(
    before: &Docs<'_>,
    after: &Docs<'_>,
    changed: &BTreeSet<String>,
    started: &BTreeMap<String, bool>,
) -> Vec<Problem> {
    let mut found = Vec::new();
    for owner in owners(after) {
        found.extend(order(before, after, &owner));
    }
    found.extend(dependencies(after, changed));
    found.extend(starts(before, after, changed, started));
    found.extend(on_cancelled(before, after, changed));
    found.extend(followers_unhandled(before, after, changed));
    found
}

fn plans<'a>(docs: &Docs<'a>, owner: &str) -> Vec<Item<'a>> {
    docs.values()
        .filter(|d| d.role() == Some(Role::Plan) && d.place.owner_root.as_deref() == Some(owner))
        .copied()
        .collect()
}

/// The plans a plan waits for: its own `depends_on` plans and the plans of its slices' `depends_on`
/// slices.
pub fn predecessors(docs: &Docs<'_>, plan: &str) -> BTreeSet<String> {
    let mut found: BTreeSet<String> = docs[plan]
        .links("depends_on")
        .into_iter()
        .filter(|t| role(docs, t) == Some(Role::Plan))
        .collect();
    for member in slices_of(docs, plan) {
        for target in member.links("depends_on") {
            if role(docs, &target) == Some(Role::Slice) {
                found.insert(plan_of(&target));
            }
        }
    }
    found
        .into_iter()
        .filter(|t| t != plan && role(docs, t) == Some(Role::Plan))
        .collect()
}

fn order(before: &Docs<'_>, after: &Docs<'_>, owner: &str) -> Vec<Problem> {
    let mut found = Vec::new();
    let todo_path = todo_of(owner);
    let todo = after.get(&todo_path);
    let entries: Vec<String> = todo.map(|t| t.links("order")).unwrap_or_default();
    let mut counts: BTreeMap<&String, usize> = BTreeMap::new();
    for target in &entries {
        *counts.entry(target).or_default() += 1;
    }
    for (target, count) in &counts {
        if *count > 1 {
            found.push(
                Problem::new(
                    Code::OrderDuplicated,
                    &todo_path,
                    format!(
                        "order: {} is listed {count} times; a plan stands once in the order",
                        shown(target)
                    ),
                )
                .constraint((*target).clone())
                .quantity(*count),
            );
        }
    }
    let all = plans(after, owner);
    for plan in &all {
        if status(after, plan.path(), None).is_some_and(PlanStatus::is_finished)
            || entries.iter().any(|e| e == plan.path())
        {
            continue;
        }
        let where_ = if todo.is_some() {
            todo_path.as_str()
        } else {
            plan.path()
        };
        found.push(
            Problem::new(
                Code::OrderMissing,
                where_,
                format!(
                    "the unfinished plan {} stands in no order of {todo_path}",
                    shown(plan.path())
                ),
            )
            .constraint(plan.path()),
        );
    }
    let mut rank: BTreeMap<&str, usize> = BTreeMap::new();
    for (index, target) in entries.iter().enumerate() {
        rank.entry(target).or_insert(index);
    }
    for plan in &all {
        for first in predecessors(after, plan.path()) {
            if let (Some(p), Some(f)) = (rank.get(plan.path()), rank.get(first.as_str()))
                && f > p
            {
                found.push(
                    Problem::new(
                        Code::RankInvertsDependency,
                        &todo_path,
                        format!(
                            "{} stands before {}, which it waits for",
                            shown(plan.path()),
                            shown(&first)
                        ),
                    )
                    .constraint(format!("{} {first}", plan.path())),
                );
            }
        }
    }
    for plan in &all {
        if slices_of(after, plan.path()).is_empty() {
            found.push(Problem::new(
                Code::PlanWithoutSlices,
                plan.path(),
                "a plan is posted with at least one slice in slices/",
            ));
        }
    }
    let old_todo = before.get(&todo_path);
    let was: Vec<String> = old_todo.map(|t| t.links("order")).unwrap_or_default();
    for target in misplaced(after, &entries, &was) {
        found.push(
            Problem::new(
                Code::NewPlanPlacement,
                &todo_path,
                format!(
                    "{}, which the order did not hold before this change set, stands at the last \
                     place the rank rule allows: last when no entry depends on it, otherwise \
                     immediately before the first entry that depends on it",
                    shown(&target)
                ),
            )
            .constraint(target),
        );
    }
    if let (Some(old), Some(new)) = (old_todo.and_then(|t| t.doc), todo.and_then(|t| t.doc))
        && moved(&was, &entries)
    {
        let now = reasons(new);
        if now.is_empty() || reasons(old) == now {
            found.push(Problem::new(
                Code::MoveWhyUnchanged,
                &todo_path,
                format!(
                    "a move in the order writes its reason anew in ## {ORDER_SECTION}, which this \
                     change set leaves as it was or without a reason"
                ),
            ));
        }
    }
    found
}

/// The plans new to the order that do not stand at the last place the rank rule allows.
pub fn misplaced(docs: &Docs<'_>, order: &[String], was: &[String]) -> BTreeSet<String> {
    let held: BTreeSet<&String> = was.iter().collect();
    let mut first_at: Vec<(&String, usize)> = Vec::new();
    for (index, target) in order.iter().enumerate() {
        if !first_at.iter().any(|(t, _)| *t == target) {
            first_at.push((target, index));
        }
    }
    let mut found = BTreeSet::new();
    for (target, index) in &first_at {
        if held.contains(target) || role(docs, target) != Some(Role::Plan) {
            continue;
        }
        let bound = first_at
            .iter()
            .filter(|(entry, _)| {
                entry != target
                    && role(docs, entry) == Some(Role::Plan)
                    && predecessors(docs, entry).contains(*target)
            })
            .map(|(_, at)| *at)
            .min()
            .unwrap_or(order.len());
        let start = (index + 1).min(order.len());
        let between = if bound > start {
            &order[start..bound]
        } else {
            &[][..]
        };
        if bound < *index || between.iter().any(|e| held.contains(e)) {
            found.insert((*target).clone());
        }
    }
    found
}

fn first_seen(entries: &[String]) -> Vec<&String> {
    let mut seen = BTreeSet::new();
    entries.iter().filter(|e| seen.insert(*e)).collect()
}

/// Whether two orders place the entries they share differently.
pub fn moved(was: &[String], now: &[String]) -> bool {
    let a: BTreeSet<&String> = was.iter().collect();
    let b: BTreeSet<&String> = now.iter().collect();
    let both: BTreeSet<&&String> = a.intersection(&b).collect();
    let left: Vec<&String> = first_seen(was)
        .into_iter()
        .filter(|p| both.contains(p))
        .collect();
    let right: Vec<&String> = first_seen(now)
        .into_iter()
        .filter(|p| both.contains(p))
        .collect();
    left != right
}

/// The reasons of a TODO's order.
pub fn reasons(todo: &Document) -> String {
    todo.body.joined_sections_folded(&todo.text, ORDER_SECTION)
}

fn dependencies(docs: &Docs<'_>, changed: &BTreeSet<String>) -> Vec<Problem> {
    let mut found = Vec::new();
    let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut named: Vec<(String, String)> = Vec::new();
    for (path, doc) in docs {
        let Some(own_role) = doc.role() else { continue };
        if !matches!(own_role, Role::Plan | Role::Slice) {
            continue;
        }
        if own_role == Role::Slice && !docs.contains_key(&plan_of(path)) {
            found.push(Problem::new(
                Code::SliceWithoutPlan,
                path,
                format!("the slice has no plan at {}", plan_of(path)),
            ));
        }
        for target in doc.links("depends_on") {
            if target == *path {
                found.push(Problem::new(
                    Code::DependencySelf,
                    path,
                    "depends_on names the document itself",
                ));
            } else if role(docs, &target) == Some(own_role) {
                edges
                    .entry(path.clone())
                    .or_default()
                    .insert(target.clone());
                named.push((path.clone(), target));
            }
        }
        if own_role == Role::Plan {
            let members: Vec<String> = slices_of(docs, path)
                .iter()
                .map(|m| m.path().to_owned())
                .collect();
            edges.entry(path.clone()).or_default().extend(members);
        } else if let Some(plan) = docs.get(&plan_of(path)) {
            let waits: Vec<String> = plan
                .links("depends_on")
                .into_iter()
                .filter(|t| t != plan.path() && role(docs, t) == Some(Role::Plan))
                .collect();
            edges.entry(path.clone()).or_default().extend(waits);
        } else {
            edges.entry(path.clone()).or_default();
        }
    }
    let component = components(&edges);
    let mut cycles: Vec<(usize, Vec<(String, String)>)> = Vec::new();
    for (source, target) in named {
        if let (Some(a), Some(b)) = (component.get(&source), component.get(&target))
            && a == b
        {
            match cycles.iter_mut().find(|(c, _)| c == a) {
                Some((_, closing)) => closing.push((source, target)),
                None => cycles.push((*a, vec![(source, target)])),
            }
        }
    }
    for (_, closing) in cycles {
        let own: Vec<&(String, String)> = closing
            .iter()
            .filter(|(s, _)| changed.contains(s))
            .collect();
        let shown_edges: Vec<&(String, String)> = if own.is_empty() {
            closing.iter().collect()
        } else {
            own
        };
        for (source, target) in shown_edges {
            found.push(
                Problem::new(
                    Code::DependencyCycle,
                    source,
                    format!(
                        "depends_on: {} closes a cycle through the plans and their slices",
                        shown(target)
                    ),
                )
                .constraint(target.clone()),
            );
        }
    }
    found
}

/// Tarjan's strongly connected components of more than one node, each named by an index.
fn components(edges: &BTreeMap<String, BTreeSet<String>>) -> BTreeMap<String, usize> {
    let empty = BTreeSet::new();
    let targets_of = |node: &str| {
        edges
            .get(node)
            .unwrap_or(&empty)
            .iter()
            .cloned()
            .collect::<Vec<_>>()
    };
    let mut index: BTreeMap<String, usize> = BTreeMap::new();
    let mut low: BTreeMap<String, usize> = BTreeMap::new();
    let mut stack: Vec<String> = Vec::new();
    let mut on_stack: BTreeSet<String> = BTreeSet::new();
    let mut result: BTreeMap<String, usize> = BTreeMap::new();
    let mut next_component = 0usize;
    for root in edges.keys() {
        if index.contains_key(root) {
            continue;
        }
        let mut work: Vec<(String, Vec<String>, usize)> = vec![(root.clone(), targets_of(root), 0)];
        let at = index.len();
        index.insert(root.clone(), at);
        low.insert(root.clone(), at);
        stack.push(root.clone());
        on_stack.insert(root.clone());
        while let Some((node, targets, position)) = work.last_mut() {
            if *position < targets.len() {
                let target = targets[*position].clone();
                *position += 1;
                let node = node.clone();
                if !index.contains_key(&target) {
                    let at = index.len();
                    index.insert(target.clone(), at);
                    low.insert(target.clone(), at);
                    stack.push(target.clone());
                    on_stack.insert(target.clone());
                    let next_targets = targets_of(&target);
                    work.push((target, next_targets, 0));
                } else if on_stack.contains(&target) {
                    let value = low[&node].min(index[&target]);
                    low.insert(node, value);
                }
                continue;
            }
            let node = node.clone();
            work.pop();
            if let Some((parent, _, _)) = work.last() {
                let value = low[parent].min(low[&node]);
                low.insert(parent.clone(), value);
            }
            if low[&node] == index[&node] {
                let mut members = Vec::new();
                loop {
                    let top = stack.pop().expect("stack");
                    on_stack.remove(&top);
                    let done = top == node;
                    members.push(top);
                    if done {
                        break;
                    }
                }
                if members.len() > 1 {
                    for member in members {
                        result.insert(member, next_component);
                    }
                    next_component += 1;
                }
            }
        }
    }
    result
}

fn completed(docs: &Docs<'_>, target: &str) -> bool {
    match docs.get(target) {
        None => false,
        Some(doc) if doc.role() == Some(Role::Slice) => doc.state() == Some(SliceState::Completed),
        Some(_) => status(docs, target, None) == Some(PlanStatus::Completed),
    }
}

fn unsatisfied(docs: &Docs<'_>, target: &str) -> String {
    let doc = docs[target];
    if doc.unread() && doc.role() == Some(Role::Slice) {
        return format!("{} cannot be read, so it is not completed", shown(target));
    }
    let members = if doc.role() == Some(Role::Plan) {
        slices_of(docs, target)
    } else {
        Vec::new()
    };
    let unread: Vec<&str> = members
        .iter()
        .filter(|m| m.unread())
        .map(|m| m.path())
        .collect();
    if !unread.is_empty()
        && members
            .iter()
            .filter_map(Item::state)
            .all(SliceState::is_finished)
    {
        let names: Vec<String> = unread.iter().map(|p| shown(p)).collect();
        return format!(
            "{} is not completed: {} cannot be read",
            shown(target),
            names.join(", ")
        );
    }
    format!("{} is not completed", shown(target))
}

fn named_in(doc: &Document, paragraphs: &[Paragraph]) -> BTreeSet<String> {
    doc.body
        .links
        .iter()
        .filter(|l| {
            l.start
                .is_some_and(|s| paragraphs.iter().any(|p| p.start <= s && s < p.end))
        })
        .filter_map(|l| l.target.as_deref().and_then(links::path_of))
        .collect()
}

fn starts(
    before: &Docs<'_>,
    after: &Docs<'_>,
    changed: &BTreeSet<String>,
    started: &BTreeMap<String, bool>,
) -> Vec<Problem> {
    let mut found = Vec::new();
    for path in changed {
        let (Some(old), Some(new)) = (before.get(path), after.get(path)) else {
            continue;
        };
        if new.role() != Some(Role::Slice) {
            continue;
        }
        let Some(old) = old.doc else { continue };
        let began = started.get(path).copied().unwrap_or(false);
        if !first_start(Some(old), new.doc, began) {
            if has_started(old, began) {
                let kept: BTreeSet<String> = old.links("depends_on").into_iter().collect();
                for target in new.links("depends_on") {
                    if !kept.contains(&target)
                        && role(after, &target) == Some(Role::Slice)
                        && !completed(after, &target)
                    {
                        found.push(
                            Problem::new(
                                Code::DependencyUnsatisfied,
                                path,
                                format!(
                                    "{}; a slice that has started adds to depends_on only a completed slice",
                                    unsatisfied(after, &target)
                                ),
                            )
                            .constraint(target),
                        );
                    }
                }
            }
            continue;
        }
        let new_doc = new.doc.expect("a first start reads");
        let mut waits: Vec<String> = new
            .links("depends_on")
            .into_iter()
            .filter(|t| role(after, t) == Some(Role::Slice))
            .collect();
        let plan = after.get(&plan_of(path));
        if let Some(plan) = plan {
            waits.extend(
                plan.links("depends_on")
                    .into_iter()
                    .filter(|t| t != plan.path() && role(after, t) == Some(Role::Plan)),
            );
        }
        let named = named_in(new_doc, &added_state_changes_paragraphs(old, new_doc));
        if let Some(plan) = plan
            && plan.unread()
            && !named.contains(plan.path())
        {
            found.push(
                Problem::new(
                    Code::DependencyUnsatisfied,
                    path,
                    format!(
                        "{} cannot be read, so the dependencies of its slices cannot be checked; a \
                         first start waits until it can be read or names it in a paragraph added to \
                         ## State Changes",
                        shown(plan.path())
                    ),
                )
                .constraint(plan.path()),
            );
        }
        for target in waits {
            if !completed(after, &target) && !named.contains(&target) {
                found.push(
                    Problem::new(
                        Code::DependencyUnsatisfied,
                        path,
                        format!(
                            "{}; a first start waits for it or names it in a paragraph added to ## State Changes",
                            unsatisfied(after, &target)
                        ),
                    )
                    .constraint(target),
                );
            }
        }
    }
    found
}

fn cancelled_before(before: &Docs<'_>, target: &str) -> bool {
    match before.get(target) {
        None => false,
        Some(doc) if doc.role() == Some(Role::Slice) => doc.state() == Some(SliceState::Cancelled),
        Some(doc) => {
            doc.role() == Some(Role::Plan)
                && status(before, target, None) == Some(PlanStatus::Cancelled)
        }
    }
}

fn on_cancelled(before: &Docs<'_>, after: &Docs<'_>, changed: &BTreeSet<String>) -> Vec<Problem> {
    let mut found = Vec::new();
    for path in changed {
        let Some(new) = after.get(path) else { continue };
        if !matches!(new.role(), Some(Role::Plan | Role::Slice)) {
            continue;
        }
        if new.state().is_some_and(SliceState::is_finished)
            || (new.role() == Some(Role::Plan)
                && status(after, path, None).is_some_and(PlanStatus::is_finished))
        {
            continue;
        }
        for target in new.links("depends_on") {
            if cancelled_before(before, &target) {
                found.push(
                    Problem::new(
                        Code::DependencyCancelled,
                        path,
                        format!(
                            "depends_on: {} was cancelled before this change set; unfinished work \
                             keeps no dependency on it",
                            shown(&target)
                        ),
                    )
                    .constraint(target),
                );
            }
        }
    }
    found
}

fn unfinished(docs: &Docs<'_>, path: &str) -> bool {
    let doc = docs[path];
    if doc.role() == Some(Role::Slice) {
        return !doc.state().is_some_and(SliceState::is_finished);
    }
    !status(docs, path, None).is_some_and(PlanStatus::is_finished)
}

/// Every plan and slice unfinished before the change that depends on `path` on the graph before
/// the change, by its own `depends_on`, by its plan's, and transitively.
pub fn followers(before: &Docs<'_>, path: &str) -> Vec<String> {
    let mut dependents: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (source, doc) in before {
        let Some(own_role) = doc.role() else { continue };
        if matches!(own_role, Role::Plan | Role::Slice) {
            for target in doc.links("depends_on") {
                if role(before, &target) == Some(own_role) {
                    dependents.entry(target).or_default().insert(source.clone());
                }
            }
        }
    }
    let step = |node: &str| -> BTreeSet<String> {
        let mut found: BTreeSet<String> = dependents.get(node).cloned().unwrap_or_default();
        if before[node].role() == Some(Role::Slice) && before.contains_key(&plan_of(node)) {
            found.extend(dependents.get(&plan_of(node)).cloned().unwrap_or_default());
        }
        let members: Vec<String> = found
            .iter()
            .filter(|p| before[p.as_str()].role() == Some(Role::Plan))
            .flat_map(|p| {
                slices_of(before, p)
                    .into_iter()
                    .map(|m| m.path().to_owned())
            })
            .collect();
        found.extend(members);
        found
    };
    let mut reached: BTreeSet<String> = BTreeSet::new();
    let mut queue: Vec<String> = if before.contains_key(path) {
        vec![path.to_owned()]
    } else {
        Vec::new()
    };
    while let Some(node) = queue.pop() {
        for next in step(&node) {
            if reached.contains(&next) || next == path {
                continue;
            }
            if unfinished(before, &next) {
                reached.insert(next.clone());
                queue.push(next);
            }
        }
    }
    reached.into_iter().collect()
}

fn followers_unhandled(
    before: &Docs<'_>,
    after: &Docs<'_>,
    changed: &BTreeSet<String>,
) -> Vec<Problem> {
    let removed: BTreeSet<String> = changed
        .iter()
        .filter(|path| {
            before.get(*path).is_some_and(|old| {
                matches!(old.role(), Some(Role::Plan | Role::Slice))
                    && unfinished(before, path)
                    && after
                        .get(*path)
                        .is_none_or(|new| new.state() == Some(SliceState::Cancelled))
            })
        })
        .cloned()
        .collect();
    let whole: BTreeSet<String> = removed
        .iter()
        .filter(|p| before[p.as_str()].role() == Some(Role::Slice))
        .map(|p| plan_of(p))
        .filter(|plan| {
            after.contains_key(plan)
                && status(after, plan, None) == Some(PlanStatus::Cancelled)
                && status(before, plan, None) != Some(PlanStatus::Cancelled)
        })
        .collect();
    let mut causes: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for root in removed.union(&whole) {
        for follower in followers(before, root) {
            causes.entry(follower).or_default().insert(root.clone());
        }
    }
    let mut found: BTreeMap<(String, String), String> = BTreeMap::new();
    for (path, roots) in &causes {
        let old = before[path.as_str()];
        if let Some(new) = after.get(path)
            && new.state() == Some(SliceState::Held)
            && old.state() != Some(SliceState::Held)
        {
            for root in roots {
                found.insert(
                    (path.clone(), root.clone()),
                    format!(
                        "{} is cancelled or deleted in this change set; its follower is cancelled or \
                         rewritten in the same change set, never newly held",
                        shown(root)
                    ),
                );
            }
        }
    }
    let mut tainted: BTreeMap<String, BTreeSet<String>> = removed
        .iter()
        .filter(|p| after.contains_key(*p))
        .map(|p| (p.clone(), BTreeSet::from([p.clone()])))
        .collect();
    for plan in &whole {
        tainted.insert(plan.clone(), BTreeSet::from([plan.clone()]));
    }
    let open_work: Vec<(&String, &Item)> = after
        .iter()
        .filter(|(path, doc)| {
            matches!(doc.role(), Some(Role::Plan | Role::Slice))
                && (!before.contains_key(*path) || unfinished(before, path))
                && !tainted.contains_key(*path)
                && doc.state() != Some(SliceState::Cancelled)
                && !(doc.role() == Some(Role::Plan)
                    && status(after, path, None) == Some(PlanStatus::Cancelled))
        })
        .collect();
    let mut grown = true;
    while grown {
        grown = false;
        for (path, doc) in &open_work {
            let reach: BTreeSet<String> = doc
                .links("depends_on")
                .iter()
                .flat_map(|t| tainted.get(t).cloned().unwrap_or_default())
                .collect();
            let mine = tainted.get(*path).cloned().unwrap_or_default();
            if !reach.is_subset(&mine) {
                tainted.entry((*path).clone()).or_default().extend(reach);
                grown = true;
            }
        }
    }
    for (path, _) in &open_work {
        for root in tainted.get(*path).cloned().unwrap_or_default() {
            found.entry(((*path).clone(), root.clone())).or_insert_with(|| {
                format!(
                    "{} is cancelled in this change set; its unfinished follower is cancelled or \
                     rewritten in the same change set, never left depending on it",
                    shown(&root)
                )
            });
        }
    }
    found
        .into_iter()
        .map(|((path, root), detail)| {
            Problem::new(Code::FollowerUnhandled, &path, detail).constraint(root)
        })
        .collect()
}

/// A move in the order: any change of the relative places of the entries the order held before.
pub fn approvals(
    before: &Docs<'_>,
    after: &Docs<'_>,
    changed: &BTreeSet<String>,
) -> BTreeMap<String, BTreeSet<ApprovalKind>> {
    let mut found = BTreeMap::new();
    for path in changed {
        let (Some(old), Some(new)) = (before.get(path), after.get(path)) else {
            continue;
        };
        if new.role() != Some(Role::Todo) {
            continue;
        }
        if moved(&old.links("order"), &new.links("order")) {
            found.insert(path.clone(), BTreeSet::from([ApprovalKind::OrderMove]));
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|i| (*i).to_owned()).collect()
    }

    #[test]
    fn moves_compare_shared_entries() {
        assert!(!moved(&s(&["a", "b"]), &s(&["a", "c", "b"])));
        assert!(moved(&s(&["a", "b"]), &s(&["b", "a"])));
        assert!(!moved(&s(&["a", "b", "c"]), &s(&["a", "c"])));
    }

    #[test]
    fn components_find_cycles() {
        let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        edges.insert("a".into(), ["b".to_owned()].into());
        edges.insert("b".into(), ["a".to_owned()].into());
        edges.insert("c".into(), ["a".to_owned()].into());
        let c = components(&edges);
        assert_eq!(c.len(), 2);
        assert_eq!(c["a"], c["b"]);
        assert!(!c.contains_key("c"));
    }
}
