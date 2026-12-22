//! Scheduled work is measured from Health, not from the agent's description of its edits.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::{AuditError, Scan};
use crate::health::{Finding, HealthReport};
use crate::organize::OrganizeReport;
use crate::turn::{CommittedReceipt, Core};
use crate::vault::ReadError;

pub(super) const HEALTH_LIMIT: usize = 40;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    pub errors: usize,
    pub shared_paragraphs: usize,
    pub unresolved_links: usize,
    pub broken_anchors: usize,
    #[serde(default)]
    pub orphan_notes: usize,
    pub conflicts: usize,
    pub open_questions: usize,
    pub oversized: usize,
    pub stale_running_slices: usize,
}

impl Counts {
    pub(super) fn from_health(report: &HealthReport) -> Self {
        let count =
            |findings: &[Finding], kind: &str| findings.iter().filter(|f| f.kind == kind).count();
        Self {
            errors: report.error_count,
            shared_paragraphs: count(&report.errors, "shared_paragraph"),
            unresolved_links: count(&report.errors, "unresolved_link"),
            broken_anchors: count(&report.advisories, "broken_anchor"),
            orphan_notes: count(&report.advisories, "orphan_note"),
            conflicts: count(&report.advisories, "evidence_conflict"),
            open_questions: count(&report.advisories, "open_question"),
            oversized: count(&report.advisories, "doc_soft_limit"),
            stale_running_slices: count(&report.advisories, "stale_running_slice"),
        }
    }

    fn worsened(self, before: Self) -> bool {
        self.errors > before.errors
            || self.shared_paragraphs > before.shared_paragraphs
            || self.unresolved_links > before.unresolved_links
            || self.broken_anchors > before.broken_anchors
            || self.orphan_notes > before.orphan_notes
            || self.conflicts > before.conflicts
            || self.open_questions > before.open_questions
        // Not `oversized`: a correction nearly always makes its note a little longer, and one
        // that crosses the soft limit is no worse for it.
    }
}

/// A receipt proves the branch advanced, not that the working tree and its projection
/// still hold the judged result. Include implicit rewrites and the old names of moves. Other
/// sessions go on writing: a path a later commit changed is theirs, and Health is compared only
/// when nothing but this commit stands between the two scans.
pub(super) fn verify_commit(
    core: &Core,
    receipt: &CommittedReceipt,
    before: &Scan,
    after: &Scan,
) -> Result<(), AuditError> {
    let repo = core.repo();
    if !repo.is_ancestor(&receipt.commit_sha, &after.vault_head) {
        return Err(AuditError::Process(
            "the audit commit left the Vault's history".into(),
        ));
    }
    let parent = repo.resolve_ref(&format!("{}^", receipt.commit_sha))?;
    let alone = after.vault_head == receipt.commit_sha
        && parent.as_deref() == Some(before.vault_head.as_str())
        && after.day == before.day;
    let tree = repo.tree(&receipt.commit_sha)?;
    let now = repo.tree(&after.vault_head)?;
    for path in &receipt.changed_paths {
        if tree.get(path) != now.get(path) {
            continue;
        }
        match (tree.get(path), core.vault().read(path)) {
            (Some(entry), Ok(bytes)) if core.repo().blob_id(&bytes.data) == entry.oid => {}
            (None, Err(ReadError::Absent)) => {}
            _ => {
                return Err(AuditError::Process(
                    "a published document no longer matches the audit commit".into(),
                ));
            }
        }
    }
    if alone && Counts::from_health(&after.health).worsened(Counts::from_health(&before.health)) {
        return Err(AuditError::Process(
            "the Health recheck found a regression after a scheduled fix".into(),
        ));
    }
    Ok(())
}

/// A page advances only on a verified timer run. Old run files have no measurements.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Maintenance {
    pub page: usize,
    #[serde(default)]
    pub repairs_only: bool,
    pub before: Counts,
    pub after: Option<Counts>,
}

impl Maintenance {
    pub fn summary(&self) -> Option<String> {
        let after = self.after?;
        let mut counts = Vec::new();
        for (label, before, remaining) in [
            ("errors", self.before.errors, after.errors),
            (
                "shared paragraphs",
                self.before.shared_paragraphs,
                after.shared_paragraphs,
            ),
            (
                "unresolved links",
                self.before.unresolved_links,
                after.unresolved_links,
            ),
            (
                "broken anchors",
                self.before.broken_anchors,
                after.broken_anchors,
            ),
            ("orphan notes", self.before.orphan_notes, after.orphan_notes),
            ("conflicts", self.before.conflicts, after.conflicts),
            (
                "open questions",
                self.before.open_questions,
                after.open_questions,
            ),
            ("over soft limit", self.before.oversized, after.oversized),
            (
                "stale slices",
                self.before.stale_running_slices,
                after.stale_running_slices,
            ),
        ] {
            if before != 0 || remaining != 0 {
                counts.push(format!("{label}: {before} to {remaining}"));
            }
        }
        (!counts.is_empty()).then(|| format!("Health check: {}", counts.join(", ")))
    }
}

/// Do not spend quota retrying a human's save, pending review or a question with no new source.
pub(super) fn needs_repair(
    health: &HealthReport,
    organization: &OrganizeReport,
    pending: &BTreeSet<String>,
) -> bool {
    let unavailable: BTreeSet<_> = health
        .errors
        .iter()
        .filter(|f| matches!(f.kind.as_str(), "uncommitted" | "held_save" | "unreadable"))
        .flat_map(|f| &f.paths)
        .chain(pending)
        .collect();
    health.errors.iter().chain(&health.advisories).any(|f| {
        let repair = match f.kind.as_str() {
            "shared_paragraph" | "evidence_conflict" | "unresolved_link" | "broken_anchor"
            | "missing_lead" | "orphan_note" | "document_problem" => true,
            "doc_soft_limit" => organization
                .split_plans
                .iter()
                .any(|p| f.paths.contains(&p.path)),
            _ => false,
        };
        repair && !f.paths.iter().any(|p| unavailable.contains(p))
    })
}

/// Interleave the queues so neither a flood of questions nor old lint errors can hide
/// every duplicate, conflict or large note. Rotate a bounded excerpt on successive passes.
pub(super) fn findings<'a>(
    errors: &'a [Finding],
    advisories: &'a [Finding],
    page: usize,
) -> impl Iterator<Item = (&'static str, &'a Finding)> {
    let mut seen = [0_usize; 6];
    let mut ranked = Vec::with_capacity(errors.len() + advisories.len());
    for (severity, items) in [("error", errors), ("advisory", advisories)] {
        for f in items {
            let lane = match f.kind.as_str() {
                "shared_paragraph" => 0,
                "evidence_conflict" => 1,
                _ if severity == "error" => 2,
                "open_question" => 3,
                "doc_soft_limit" => 4,
                _ => 5,
            };
            ranked.push(((seen[lane], lane), severity, f));
            seen[lane] += 1;
        }
    }
    ranked.sort_unstable_by_key(|item| item.0);
    if ranked.len() > HEALTH_LIMIT {
        let offset = page % ranked.len().div_ceil(HEALTH_LIMIT) * HEALTH_LIMIT;
        ranked.rotate_left(offset);
    }
    ranked.into_iter().map(|(_, severity, f)| (severity, f))
}
