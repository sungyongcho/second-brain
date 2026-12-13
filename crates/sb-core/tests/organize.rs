//! Exercise the organizer through the real index projection, write turn, and read views.

mod support;

use rusqlite::Connection;
use sb_core::documents::{Role, place};
use sb_core::health::health_read_only;
use sb_core::lock::WriterLock;
use sb_core::organize::*;
use sb_core::storage::Db;
use sb_core::turn::Core;
use sb_core::view::{QueryError, Settings};
use std::fs;
use std::sync::Arc;
use support::*;

const TOPIC: &str = "Notes/field-guide.md";
const CALLER: &str = "Notes/flight-log.md";
const RULE: &str = "Projects/acme-api/RULES.md";
const FOLDER: &str = "Projects/acme-api/bench";

fn indexed(extra: &[(&str, &str)]) -> Fixture {
    let fx = Fixture::corpus(extra);
    fx.core().index(false).unwrap().unwrap();
    fx
}

fn topic() -> String {
    format!(
        "# Field Guide\n\nField procedures for a test flight.\n\n## Launch\n\nCheck [[#Burn#Ignition]] and [[Notes/search-glossary]].\n\n{}\n\n## Burn\n\n### Ignition\n\nUse [[#Launch]] and [[Notes/search-glossary]].\n\n## Chutes\n\n### Packing\n\nSee [[Notes/embedding-models]].\n\n## Sources\n\nThe flight record.\n\n## Verification\n\nCheck the results.\n",
        "Record the pressure. ".repeat(110)
    )
}

fn caller() -> &'static str {
    "# Flight Log\n\nRecord the recovery procedure.\n\nSee [[Notes/field-guide#Chutes]] and [[Notes/field-guide#Chutes#Packing]].\n"
}

fn plan(db: &Connection, path: &str, limit: usize) -> SplitPlan {
    analyze_split(db, path, OrganizeOptions::from_soft_limit(limit))
        .unwrap()
        .unwrap()
}

#[test]
fn a_linked_chain_stays_together_and_framing_stays_in_the_parent() {
    let text = topic();
    let fx = indexed(&[
        (TOPIC, &text),
        (CALLER, caller()),
        (
            "Notes/field-guide/existing.md",
            "# Existing\n\nA prior extraction.\n",
        ),
        (
            "Notes/field-guide/CHUTES.md",
            "# Prior chutes\n\nA separate note.\n",
        ),
    ]);
    let db = fx.db(Db::Search);
    let p = plan(&db, TOPIC, 1000);
    assert_eq!(p.strategy, SplitStrategy::ExtractTopics);
    assert_eq!(p.keep_in_parent, ["Sources", "Verification"]);
    assert_eq!(p.proposed_groups.len(), 2);
    assert_eq!(p.sections.len(), 5);
    assert!(p.preamble_chars > 0);
    assert_eq!(p.proposed_groups[0].headings, ["Launch", "Burn"]);
    assert_eq!(p.proposed_groups[0].label, "Launch");
    assert_eq!(p.sections[0].internal_targets, ["Burn"]);
    assert_eq!(p.sections[1].internal_targets, ["Launch"]);
    assert_eq!(
        p.proposed_groups[0].outbound_links,
        ["Notes/search-glossary.md"]
    );
    assert!(
        p.proposed_groups[0]
            .binding_reasons
            .iter()
            .any(|r| r == "internal anchor reference")
    );
    assert!(
        p.proposed_groups[0]
            .binding_reasons
            .iter()
            .any(|r| r.contains("shared link neighborhood"))
    );
    let chutes = &p.proposed_groups[1];
    assert_eq!(chutes.headings, ["Chutes"]);
    assert_eq!(chutes.suggested_path, "Notes/field-guide/chutes-2.md");
    assert_eq!(
        chutes.inbound_anchor_callers,
        vec![
            AnchorCaller {
                source: CALLER.into(),
                line: 5,
                ordinal: 0,
                anchor: "Chutes".into(),
                place: None
            },
            AnchorCaller {
                source: CALLER.into(),
                line: 5,
                ordinal: 1,
                anchor: "Chutes#Packing".into(),
                place: None
            },
        ]
    );
    for group in &p.proposed_groups {
        assert_eq!(place(&group.suggested_path).unwrap().role(), Role::Note);
    }
    assert_eq!(
        p.remaining_parent_chars + p.proposed_groups.iter().map(|g| g.chars).sum::<usize>(),
        text.chars().count()
    );
    assert!(p.summary_hint.contains("2 inbound anchor links"));
    assert_eq!(p, plan(&db, TOPIC, 1000));
}

#[test]
fn an_explicit_overview_stays_with_the_parent_whatever_its_heading() {
    let text = topic().replace(
        "## Launch",
        "## Flight Deck\n\n<!-- sb-overview -->\n\nRead the checklist first.\n\n## Launch",
    );
    let fx = indexed(&[(TOPIC, &text)]);
    let p = plan(&fx.db(Db::Search), TOPIC, 1000);
    assert_eq!(p.keep_in_parent, ["Flight Deck", "Sources", "Verification"]);
    assert_eq!(p.proposed_groups.len(), 2);
}

#[test]
fn near_limit_requires_independent_topics_and_shared_callers_bind_sections() {
    let text = "# Reading\n\nA reading list.\n\n## One\n\nFirst.\n\n## Two\n\nSecond.\n\n## Three\n\nThird.\n";
    let fx = indexed(&[
        (TOPIC, text),
        (
            CALLER,
            "# Reader\n\nRead [[Notes/field-guide#One]] and [[Notes/field-guide#Two]].\n",
        ),
        (
            "Notes/cohesive.md",
            "# Cohesive\n\nOne responsibility.\n\n## Task\n\nDo it.\n",
        ),
    ]);
    let db = fx.db(Db::Search);
    let mut opts = OrganizeOptions::from_soft_limit(text.len() + 8);
    assert!(analyze_split(&db, TOPIC, opts).unwrap().is_none());
    opts.include_near_limit = true;
    let p = analyze_split(&db, TOPIC, opts).unwrap().unwrap();
    assert_eq!(p.proposed_groups[0].headings, ["One", "Two"]);
    assert_eq!(
        p.proposed_groups[0].binding_reasons,
        ["dedicated inbound anchor callers"]
    );
    opts.soft_doc_chars = 51;
    assert!(
        analyze_split(&db, "Notes/cohesive.md", opts)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        plan(&db, "Notes/cohesive.md", 10).strategy,
        SplitStrategy::ReviewWhole
    );
}

#[test]
fn rule_parts_delegated_detail_and_preserved_sources_follow_role_policy() {
    let rule = "# Acme API Rules\n\nProject obligations.\n\n## Builds\n\nUse clean inputs.\n\n## Releases\n\nVerify each artifact.\n";
    let fx = indexed(&[
        (RULE, rule),
        (FINISHED_SLICE, FINISHED_SLICE_TEXT),
        (
            "Notes/original.md",
            "---\nkept_whole: ' Original '\n---\n# Original\n\nRetain this note.\n",
        ),
    ]);
    let db = fx.db(Db::Search);
    let rules = plan(&db, RULE, 20);
    assert_eq!(rules.strategy, SplitStrategy::RuleParts);
    for g in &rules.proposed_groups {
        assert_eq!(
            g.suggested_path.rsplit_once('/').unwrap().0,
            "Projects/acme-api/rules"
        );
        assert_eq!(place(&g.suggested_path).unwrap().role(), Role::Rules);
    }
    let hub = plan(&db, "Projects/acme-api/acme-api.md", 10);
    assert_eq!(hub.strategy, SplitStrategy::DelegateDetail);
    assert!(
        hub.proposed_groups
            .iter()
            .all(|g| g.suggested_path.starts_with("Projects/acme-api/knowledge/"))
    );
    for path in [
        "Projects/acme-api/logs/2026-01-15-tokenizer-outage.md",
        FINISHED_SLICE,
        "Life/reading-list.md",
        "Notes/original.md",
    ] {
        let exists: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM notes WHERE path=?1)",
                [path],
                |r| r.get(0),
            )
            .unwrap();
        assert!(exists, "{path}");
        assert!(
            analyze_split(&db, path, OrganizeOptions::from_soft_limit(5))
                .unwrap()
                .is_none(),
            "{path}"
        );
    }
}

#[test]
fn two_sibling_clusters_discount_hubs_and_generic_tags() {
    let mut extra = Vec::new();
    for (p, tag) in [("radio", "spectrum"), ("cable", "wiring")] {
        for suffix in ["check", "log", "spares"] {
            extra.push((format!("{FOLDER}/{p}-{suffix}.md"),format!("---\ntags: [bench, {tag}]\n---\n# {p} {suffix}\n\nRead the [[Projects/acme-api/acme-api]] hub.\n")));
        }
    }
    extra.push((
        format!("{FOLDER}/RADIO/other.md"),
        "# Existing\n\nExisting destination.\n".into(),
    ));
    let fx = indexed(
        &extra
            .iter()
            .map(|(p, s)| (p.as_str(), s.as_str()))
            .collect::<Vec<_>>(),
    );
    let db = fx.db(Db::Search);
    let opts = OrganizeOptions::from_soft_limit(8000);
    let groups = analyze_folder_groups(&db, FOLDER, opts).unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(
        groups
            .iter()
            .map(|g| g.suggested_label.as_str())
            .collect::<Vec<_>>(),
        ["cable", "radio-2"]
    );
    for g in &groups {
        assert_eq!(g.kind, GroupKind::SubfolderCluster);
        assert_eq!(g.members.len(), 3);
        assert!(!g.connecting_edges.is_empty());
        for edge in &g.connecting_edges {
            assert_eq!(edge.weight_half_points, 5);
            assert!(edge.reasons.iter().any(|r| r.starts_with("shared prefix")));
            assert!(edge.reasons.iter().any(|r| r.starts_with("shared tag")));
        }
        for m in &g.members {
            assert_eq!(
                place(&format!(
                    "{}/{}",
                    g.suggested_folder.as_ref().unwrap(),
                    m.rsplit('/').next().unwrap()
                ))
                .unwrap()
                .role(),
                Role::Note
            );
        }
    }
    let vault = analyze_vault(&db, opts, Some("acme-api")).unwrap();
    assert_eq!(vault.owner.as_deref(), Some("Projects/acme-api"));
    assert!(
        vault
            .group_suggestions
            .iter()
            .all(|g| g.folder.starts_with("Projects/acme-api"))
    );
    assert_eq!(
        groups,
        vault
            .group_suggestions
            .into_iter()
            .filter(|g| g.folder == FOLDER)
            .collect::<Vec<_>>()
    );
    assert!(matches!(
        analyze_vault(&db, opts, Some("absent")),
        Err(QueryError::UnknownOwner(_))
    ));
}

#[test]
fn tiny_fragments_choose_the_most_referenced_successor_below_the_folder_minimum() {
    let fx = indexed(&[
        (
            "Notes/radio/alpha.md",
            "# Alpha\n\nUse [[Notes/radio/beta]].\n",
        ),
        (
            "Notes/radio/beta.md",
            "# Beta\n\nSee [[Notes/radio/alpha]].\n",
        ),
        ("Notes/reader.md", "# Reader\n\nUse [[Notes/radio/beta]].\n"),
        (
            "Notes/other/one.md",
            "# One\n\nUses [[Notes/other/two]].\n\n## Storage\n\nDisk.\n",
        ),
        (
            "Notes/other/two.md",
            "# Two\n\nUses [[Notes/other/one]].\n\n## Scheduling\n\nClock.\n",
        ),
    ]);
    let db = fx.db(Db::Search);
    let opts = OrganizeOptions::from_soft_limit(500);
    let groups = analyze_folder_groups(&db, "Notes/radio", opts).unwrap();
    assert_eq!(groups.len(), 1);
    let g = &groups[0];
    assert_eq!(g.kind, GroupKind::ConsolidateFragments);
    assert_eq!(g.members, ["Notes/radio/alpha.md", "Notes/radio/beta.md"]);
    assert_eq!(g.successor.as_deref(), Some("Notes/radio/beta.md"));
    assert!(g.rationale.contains("delete { successor }"));
    assert_eq!(g.connecting_edges[0].reasons, ["direct link"]);
    assert!(
        analyze_folder_groups(&db, "Notes/other", opts)
            .unwrap()
            .is_empty()
    );
    assert!(
        analyze_folder_groups(&db, "Notes/radio", OrganizeOptions::from_soft_limit(50))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn write_and_replay_stay_compact_while_health_and_organize_analyze_the_graph() {
    let base =
        "# Field Guide\n\nA flight procedure.\n\n## Chutes\n\n### Packing\n\nPack for launch.\n";
    let fx = indexed(&[(TOPIC, base), (CALLER, caller())]);
    let mut opts = fx.options();
    Arc::make_mut(&mut opts.rules).soft_doc_chars = 1000;
    let core = Core::open(opts.clone()).unwrap();
    let req = request(
        "organize-guide",
        vec![put(TOPIC, Some(fx.rev(TOPIC)), &topic())],
    );
    let outcome = core.write(&req, &fx.ctx()).unwrap();
    let receipt = committed(&outcome);
    assert!(!receipt.replayed && receipt.pending.is_empty());
    let p = plan(&fx.db(Db::Search), TOPIC, 1000);
    assert_eq!(p.proposed_groups.len(), 2);
    assert_eq!(p.proposed_groups[1].inbound_anchor_callers.len(), 2);
    assert!(receipt.split_hints.is_empty());
    assert!(receipt.to_json().get("split_hints").is_none());
    let detail = &receipt
        .advisories
        .iter()
        .find(|a| a.code == "doc_soft_limit" && a.path == TOPIC)
        .unwrap()
        .detail;
    assert!(detail.starts_with("The document has "));
    assert_eq!(detail.lines().count(), 1);
    assert!(detail.len() < 250 && !detail.contains(&p.summary_hint));
    let settings = Settings {
        soft_doc_chars: 1000,
        ..Settings::default()
    };
    let health = health_read_only(&opts, &settings, None, 0.).unwrap();
    let step = &health
        .advisories
        .iter()
        .find(|a| a.kind == "doc_soft_limit" && a.paths == [TOPIC])
        .unwrap()
        .next_step;
    assert!(step.starts_with("Review whether this document holds more than one responsibility."));
    assert!(step.ends_with(&p.summary_hint));
    let change = request(
        "retire-anchor",
        vec![put(
            CALLER,
            Some(fx.rev(CALLER)),
            "# Flight Log\n\nSee [[Notes/field-guide]].\n",
        )],
    );
    let small = core.write(&change, &fx.ctx()).unwrap();
    assert!(committed(&small).to_json().get("split_hints").is_none());
    let replay = core.write(&req, &fx.ctx()).unwrap();
    let replay = committed(&replay);
    assert!(replay.replayed);
    assert_eq!(replay.split_hints, receipt.split_hints);
    assert_eq!(replay.advisories, receipt.advisories);

    // A ledger written by an earlier release replays the split plan it recorded.
    let db = fx.db(Db::State);
    let key = sb_core::turn::recover::receipt_key(&req.request_id);
    let stored = sb_core::index::meta(&db, &key).unwrap().unwrap();
    let mut stored: serde_json::Value = serde_json::from_str(&stored).unwrap();
    assert!(stored.get("split_hints").is_none());
    stored["split_hints"] = serde_json::json!([p]);
    db.execute(
        "UPDATE meta SET value = ?1 WHERE key = ?2",
        [stored.to_string(), key],
    )
    .unwrap();
    let outcome = core.write(&req, &fx.ctx()).unwrap();
    let replay = committed(&outcome);
    assert!(replay.replayed);
    assert_eq!(replay.split_hints, [p]);
}

#[test]
fn index_only_uses_the_persisted_snapshot_with_an_active_writer() {
    let fx = indexed(&[(TOPIC, &topic()), (CALLER, caller())]);
    let opts = fx.options();
    let settings = Settings {
        soft_doc_chars: 1000,
        ..Settings::default()
    };
    let organize_opts = OrganizeOptions::from_settings(&settings);
    let writer = fx.db(Db::Search);
    let indexed = analyze_vault(&writer, organize_opts, None).unwrap();
    fx.edit(TOPIC, "# Replacement\n\nA small working tree edit.\n");
    let core = fx.core();
    let _lock = WriterLock::try_acquire(core.repo().common_dir())
        .unwrap()
        .unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    writer
        .execute("UPDATE notes SET char_count = 1 WHERE path = ?1", [TOPIC])
        .unwrap();
    let digests = || {
        ["search.sqlite", "search.sqlite-wal"]
            .map(|file| sb_core::vault::revision(&fs::read(opts.state_path.join(file)).unwrap()))
    };
    let before = digests();
    let report = organize_read_only(&opts, &settings, None, organize_opts).unwrap();
    assert_eq!(before, digests());
    assert_eq!(indexed, report);
    assert!(report.split_plans.iter().any(|p| p.path == TOPIC));
    assert_eq!(report_digest(&indexed), report_digest(&report));
}

#[test]
fn specialized_overlap_binds_sections_only_above_the_jaccard_threshold() {
    let text = "# Field Guide\n\nFlight equipment.\n\n## One\n\n[[Notes/search-glossary]] [[Notes/embedding-models]].\n\n## Two\n\n[[Notes/search-glossary]] [[Notes/embedding-models]] [[Notes/organization-chart]].\n\n## Three\n\n[[Notes/search-glossary]] [[Notes/configuration-files]].\n\n## Summary\n\n### Launch\n\nThe flight gear.\n\n### Landing\n\nThe ground gear.\n";
    let fx = indexed(&[(TOPIC, text)]);
    let p = plan(&fx.db(Db::Search), TOPIC, 30);
    assert_eq!(p.proposed_groups.len(), 4);
    assert_eq!(p.proposed_groups[0].headings, ["One", "Two"]);
    assert_eq!(p.proposed_groups[1].headings, ["Three"]);
    assert_eq!(p.keep_in_parent, ["Summary"]);
    assert_eq!(p.proposed_groups[2].headings, ["Launch"]);
    assert_eq!(p.proposed_groups[3].headings, ["Landing"]);
}

#[test]
fn two_independent_neighbors_support_fragments_but_one_weak_bridge_does_not() {
    let fx = indexed(&[
        (
            "Notes/radio/alpha.md",
            "# Alpha\n\nUse [[Notes/search-glossary]].\n",
        ),
        (
            "Notes/radio/beta.md",
            "# Beta\n\nUse [[Notes/search-glossary]].\n",
        ),
        (
            "Notes/radio/gamma.md",
            "# Gamma\n\nUse [[Notes/search-glossary]].\n",
        ),
        (
            "Notes/models.md",
            "# Models\n\nCheck [[Notes/radio/alpha]] and [[Notes/radio/beta]].\n",
        ),
    ]);
    let db = fx.db(Db::Search);
    let opts = OrganizeOptions {
        min_folder_notes: 1,
        ..OrganizeOptions::from_soft_limit(1000)
    };
    let groups = analyze_folder_groups(&db, "Notes/radio", opts).unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].kind, GroupKind::ConsolidateFragments);
    for group in groups {
        assert_eq!(
            group.members,
            ["Notes/radio/alpha.md", "Notes/radio/beta.md"]
        );
        assert_eq!(group.connecting_edges[0].weight_half_points, 6);
        assert_eq!(
            group.connecting_edges[0].reasons,
            [
                "shared neighbor Notes/models.md",
                "shared neighbor Notes/search-glossary.md"
            ]
        );
    }
}

#[test]
fn device_configuration_keeps_its_intro_and_measures_original_source_spans() {
    let path = "Devices/tower/guide.md";
    let intro = "---\r\nverified: 2026-01-01\r\n---\r\n# Device Guide\r\n\r\nOperating notes.\r\n\r\n## Current Configuration\r\n\r\nShared configuration.\r\n  \r\n";
    let network = format!(
        "### Networking\r\n\r\n{}\r\n   \r\n{}\r\n\t\r\n",
        "a".repeat(1450),
        "b".repeat(800)
    );
    let storage = "### Storage\r\n\r\nCheck the disk.\r\n \t \r\n";
    let verification = "## Verification\r\n\r\nRun checks.\r\n\r\n";
    let text = format!("{intro}{network}{storage}{verification}");
    let fx = indexed(&[(path, &text)]);
    let p = plan(&fx.db(Db::Search), path, 1000);
    assert_eq!(p.strategy, SplitStrategy::ExtractTopics);
    assert_eq!(p.keep_in_parent, ["Current Configuration", "Verification"]);
    assert_eq!(p.proposed_groups.len(), 2);
    assert_eq!(p.proposed_groups[0].headings, ["Networking"]);
    assert_eq!(p.proposed_groups[0].chars, network.chars().count());
    assert_eq!(p.proposed_groups[1].headings, ["Storage"]);
    assert_eq!(p.proposed_groups[1].chars, storage.chars().count());
    assert_eq!(p.sections[1].anchor, "Current Configuration#Networking");
    assert_eq!(
        p.remaining_parent_chars,
        format!("{intro}{verification}").chars().count()
    );
    assert_eq!(
        p.preamble_chars,
        intro.split_once("## Current").unwrap().0.chars().count()
    );
}

#[test]
fn deployment_template_sections_stay_with_the_service() {
    let path = "Deployments/local/host/service.md";
    let text = format!(
        "# Service\n\nDeployment of the service.\n\n## Configuration\n\n{}\n\n## Observed State\n\nHealthy.\n\n## Operations\n\nRestart the service.\n\n## Sources\n\nThe service manual.\n",
        "Use the configured port. ".repeat(350)
    );
    let fx = indexed(&[(path, &text)]);
    let p = plan(&fx.db(Db::Search), path, 8000);
    assert_eq!(p.strategy, SplitStrategy::ReviewWhole);
    assert!(p.proposed_groups.is_empty());
    assert_eq!(
        p.keep_in_parent,
        ["Configuration", "Observed State", "Operations", "Sources"]
    );
    assert_eq!(p.remaining_parent_chars, p.chars);
}

#[test]
fn deployment_topics_reuse_the_services_existing_parts_folder() {
    let path = "Deployments/local/host/service.md";
    let text = format!(
        "# Service\n\nDeployment of the service.\n\n## Billing\n\n{}\n\n## Caching\n\nCache responses.\n",
        "Record the monthly invoice. ".repeat(300)
    );
    let fx = indexed(&[
        (path, &text),
        (
            "Deployments/local/host/service/access.md",
            "# Access\n\nService access.\n",
        ),
    ]);
    let p = plan(&fx.db(Db::Search), path, 8000);
    assert_eq!(p.strategy, SplitStrategy::ExtractTopics);
    assert_eq!(
        p.proposed_groups
            .iter()
            .map(|g| g.suggested_path.as_str())
            .collect::<Vec<_>>(),
        [
            "Deployments/local/host/service/billing.md",
            "Deployments/local/host/service/caching.md"
        ]
    );
}

#[test]
fn required_slice_sections_and_frozen_external_anchor_targets_stay_in_place() {
    let path = "Projects/acme-api/plans/search-index/slices/work.md";
    let body = format!(
        "{}\n## Design\n\nDesign detail.\n\n## Runbook\n\nRun the checks.\n",
        FINISHED_SLICE_TEXT.replace("state: completed", "state: in_progress")
    );
    let frozen = format!(
        "{FINISHED_SLICE_TEXT}\n[[Notes/field-guide#History#Record]] and [[Notes/field-guide#^static]].\n"
    );
    let text = "# Field Guide\n\nFlight procedures.\n\n## History\n\n### Record\n\nOriginal record.\n\n## Reading\n\nSaved fact. ^static\n\n## Blue\n\nFirst.\n\n## Green\n\nSecond.\n";
    let planned = "Projects/acme-api/plans/search-index/slices/next.md";
    let fx = indexed(&[
        (path, &body),
        (
            planned,
            &body.replace("state: in_progress", "state: planned"),
        ),
        (FINISHED_SLICE, &frozen),
        (TOPIC, text),
    ]);
    let db = fx.db(Db::Search);
    for slice_path in [path, planned] {
        let slice = plan(&db, slice_path, 20);
        assert_eq!(
            slice.keep_in_parent,
            ["Scope", "Done When", "State Changes"]
        );
        assert_eq!(slice.proposed_groups.len(), 2);
    }
    let guide = plan(&db, TOPIC, 20);
    assert_eq!(guide.keep_in_parent, ["History", "Reading"]);
    assert_eq!(guide.proposed_groups.len(), 2);
    assert!(
        guide
            .proposed_groups
            .iter()
            .all(|g| g.inbound_anchor_callers.is_empty())
    );
}

#[test]
fn full_path_self_links_and_parent_occurrences_survive_chunk_boundaries() {
    let text = format!(
        "# Field Guide\n\nRead [[#Result]] and [[Notes/field-guide#Result]].\n\n## Setup\n\nSee [[Notes/field-guide#Result]].\n\n## Result\n\n{} ^cross-boundary\n\n## Blue\n\nIndependent topic.\n\n## Verification\n\nCompare [[#Result]].\n",
        "x".repeat(1996)
    );
    let fx = indexed(&[
        (TOPIC, &text),
        (
            CALLER,
            "# Flight Log\n\nSee [[Notes/field-guide#^cross-boundary]].\n",
        ),
    ]);
    let p = plan(&fx.db(Db::Search), TOPIC, 500);
    assert_eq!(p.sections[0].internal_targets, ["Result"]);
    assert_eq!(p.proposed_groups[0].headings, ["Setup", "Result"]);
    let calls = &p.proposed_groups[0].inbound_anchor_callers;
    let own: Vec<_> = calls
        .iter()
        .filter(|c| c.source == TOPIC)
        .map(|c| (c.line, c.ordinal))
        .collect();
    assert_eq!(own, [(3, 0), (3, 1), (7, 2), (19, 3)]);
    assert!(
        calls
            .iter()
            .any(|c| c.source == CALLER && c.anchor == "^cross-boundary")
    );
}

#[test]
fn inventory_reserves_rejected_files_and_empty_directories_after_a_live_refresh() {
    let text = "# Field Guide\n\nRecorded topics.\n\n## Alpha\n\nFirst.\n\n## Beta\n\nSecond.\n";
    let fx = indexed(&[(TOPIC, text), ("Notes/ALPHA.md", "---\nbroken: [")]);
    let db = fx.db(Db::Search);
    assert!(
        plan(&db, TOPIC, 20).proposed_groups[0]
            .suggested_path
            .contains("/field-guide/")
    );
    fs::create_dir(fx.path("Notes/FIELD-GUIDE")).unwrap();
    fs::create_dir(fx.path("Notes/BETA.md")).unwrap();
    let live = sb_core::view::open_live(&fx.options()).unwrap();
    let survey = live.survey().unwrap();
    assert!(survey["rejected"].get("Notes/ALPHA.md").is_some());
    assert!(
        survey["directories"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d == "Notes/FIELD-GUIDE")
    );
    let p = plan(live.search().unwrap(), TOPIC, 20);
    assert_eq!(p.proposed_groups[0].suggested_path, "Notes/alpha-2.md");
    assert_eq!(p.proposed_groups[1].suggested_path, "Notes/beta-2.md");
}

#[test]
fn generated_components_fit_the_byte_limit_and_preserve_project_and_device_scope() {
    let label = "\u{6c34}".repeat(85);
    let text = format!(
        "# Guide\n\nOperating notes.\n\n## {label}\n\nFirst.\n\n## {label} Extra\n\nSecond.\n"
    );
    let mut extra = vec![
        ("Projects/loose.md".to_string(), text.clone()),
        ("Devices/loose.md".into(), text),
    ];
    for folder in ["Projects", "Devices", "Notes/bench"] {
        for suffix in ["alpha", "beta"] {
            let neighbor = if suffix == "alpha" { "beta" } else { "alpha" };
            let prefix = "\u{6c34}".repeat(65);
            extra.push((
                format!("{folder}/{prefix}-{suffix}.md"),
                format!("# {suffix}\n\nSee [[{folder}/{prefix}-{neighbor}]].\n"),
            ));
        }
        extra.push((
            format!("{folder}/third.md"),
            "# Third\n\nA separate subject.\n".into(),
        ));
    }
    let fx = indexed(
        &extra
            .iter()
            .map(|(p, t)| (p.as_str(), t.as_str()))
            .collect::<Vec<_>>(),
    );
    let db = fx.db(Db::Search);
    let opts = OrganizeOptions {
        min_folder_notes: 3,
        fragment_max_chars: 0,
        ..OrganizeOptions::from_soft_limit(50)
    };
    for folder in ["Projects", "Devices"] {
        let path = format!("{folder}/loose.md");
        let p = plan(&db, &path, 20);
        assert_eq!(p.strategy, SplitStrategy::ExtractTopics);
        for g in &p.proposed_groups {
            let (dir, basename) = g.suggested_path.rsplit_once('/').unwrap();
            assert_eq!(dir, folder);
            assert!(basename.len() <= 180);
            assert_eq!(
                place(&g.suggested_path).unwrap().scope(),
                place(&path).unwrap().scope()
            );
        }
        assert!(analyze_folder_groups(&db, folder, opts).unwrap().is_empty());
    }
    let groups = analyze_folder_groups(&db, "Notes/bench", opts).unwrap();
    assert_eq!(groups.len(), 1);
    let label = &groups[0].suggested_label;
    assert!(!label.is_empty() && label.len() <= 180);
}

#[test]
fn a_yaml_date_is_not_a_kept_whole_reason() {
    let text = "---\nkept_whole: 2026-01-01\n---\n# Guide\n\nFlight procedures.\n\n## Launch\n\nFirst.\n\n## Landing\n\nSecond.\n";
    let fx = indexed(&[
        (TOPIC, text),
        (CALLER, &text.replace("2026-01-01", "'2026-01-01'")),
    ]);
    let db = fx.db(Db::Search);
    assert_eq!(plan(&db, TOPIC, 20).strategy, SplitStrategy::ExtractTopics);
    assert!(
        analyze_split(&db, CALLER, OrganizeOptions::from_soft_limit(20))
            .unwrap()
            .is_none()
    );
}

#[test]
fn oversized_components_are_omitted_and_split_budgets_include_distinct_caller_files() {
    use sb_core::turn::request::MAX_CHANGES;
    let folder = "Notes/ring";
    let count = MAX_CHANGES + 1;
    let mut extra = Vec::new();
    for i in 0..count {
        let next = (i + 1) % count;
        extra.push((
            format!("{folder}/ring-{i}.md"),
            format!(
                "# Ring {i}\n\nUse [[{folder}/ring-{next}]] and [[Notes/field-guide#First]].\n"
            ),
        ));
    }
    extra.push((
        format!("{folder}/one.md"),
        format!("# One\n\nSee [[{folder}/two]].\n"),
    ));
    extra.push((format!("{folder}/two.md"), "# Two\n\nOperations.\n".into()));
    let mut guide =
        String::from("# Guide\n\nOperating notes.\n\n## First\n\nReferenced by the entire ring.\n");
    for i in 0..count {
        guide.push_str(&format!("\n## Topic {i}\n\nDetail {i}.\n"));
    }
    extra.push((TOPIC.into(), guide));
    extra.push((
        "Projects/acme-api/acme-api.md".into(),
        "# Acme API\n\nRead [[Notes/field-guide#Topic 0]] and [[Notes/field-guide#Topic 1]].\n"
            .into(),
    ));
    let fx = indexed(
        &extra
            .iter()
            .map(|(p, t)| (p.as_str(), t.as_str()))
            .collect::<Vec<_>>(),
    );
    let db = fx.db(Db::Search);
    for fragment_max_chars in [0, 1000] {
        let opts = OrganizeOptions {
            fragment_max_chars,
            ..OrganizeOptions::from_soft_limit(50_000)
        };
        let groups = analyze_folder_groups(&db, folder, opts).unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(
            groups[0].members,
            [format!("{folder}/one.md"), format!("{folder}/two.md")]
        );
        assert!(groups[0].connecting_edges.len() <= 8);
    }
    let p = plan(&db, TOPIC, 500);
    assert_eq!(p.proposed_groups.len(), MAX_CHANGES - 2);
    assert_eq!(
        p.keep_in_parent,
        ["First", "Topic 98", "Topic 99", "Topic 100"]
    );
}

#[test]
fn a_concurrent_save_or_failed_receipt_settlement_cannot_publish_new_hints() {
    let base = "# Field Guide\n\nFlight procedures.\n";
    for concurrent in [true, false] {
        let fx = indexed(&[(TOPIC, base)]);
        let mut opts = fx.options();
        Arc::make_mut(&mut opts.rules).soft_doc_chars = 1000;
        let core = Core::open(opts).unwrap();
        let req = request("size-race", vec![put(TOPIC, Some(fx.rev(TOPIC)), &topic())]);
        let mut ctx = fx.ctx();
        let editor = topic().replace("Chutes", "Editor Topic");
        if concurrent {
            ctx.faults.concurrent_save = Some((TOPIC.into(), editor.clone().into_bytes()));
        } else {
            ctx.faults.fail_settlement = true;
        }
        let outcome = core.write(&req, &ctx).unwrap();
        let receipt = committed(&outcome);
        assert!(receipt.split_hints.is_empty());
        assert_eq!(receipt.pending.is_empty(), concurrent);
        assert!(
            receipt
                .advisories
                .iter()
                .any(|a| a.code == "doc_soft_limit")
        );
        assert!(
            !receipt
                .advisories
                .iter()
                .any(|a| a.detail.contains("topic groups"))
        );
        if concurrent {
            assert_eq!(fx.read(TOPIC), editor);
            assert!(
                plan(&fx.db(Db::Search), TOPIC, 1000)
                    .sections
                    .iter()
                    .any(|s| s.heading == "Editor Topic")
            );
        }
        let outcome = core.write(&req, &fx.ctx()).unwrap();
        let replay = committed(&outcome);
        assert!(replay.replayed);
        assert_eq!(replay.split_hints, receipt.split_hints);
        assert!(
            !replay
                .advisories
                .iter()
                .any(|a| a.detail.contains("topic groups"))
        );
        if concurrent {
            assert_eq!(replay.advisories, receipt.advisories);
        }
    }
}

#[test]
fn either_section_size_or_two_substantive_children_opens_a_frame() {
    let extra = "blue ".repeat(120);
    let large = format!(
        "# Large\n\nTopics.\n\n## Overview\n\nIntro.\n\n### Engine\n\n{extra}\n\n## Support\n\nIndependent.\n"
    );
    let small = format!(
        "# Small\n\nTopics.\n\n## Configuration\n\nIntro.\n\n### Engine\n\nFuel.\n\n### Pumps\n\nFlow.\n\n## Support\n\n{extra}\n"
    );
    let fx = indexed(&[(TOPIC, &large), (CALLER, &small)]);
    let db = fx.db(Db::Search);
    for (path, frame, expected) in [
        (TOPIC, "Overview", vec!["Engine", "Support"]),
        (CALLER, "Configuration", vec!["Engine", "Pumps", "Support"]),
    ] {
        let p = plan(&db, path, 500);
        assert_eq!(p.keep_in_parent, [frame]);
        assert_eq!(
            p.proposed_groups
                .iter()
                .map(|g| g.label.as_str())
                .collect::<Vec<_>>(),
            expected
        );
    }
}

#[test]
fn consolidation_takes_precedence_over_a_partially_overlapping_move() {
    let a = "Notes/tools/alpha.md";
    let b = "Notes/tools/beta.md";
    let c = "Notes/tools/gamma.md";
    let large = format!(
        "# Gamma\n\nMaintenance.\n\n{}\n",
        "Calibrate the pump. ".repeat(20)
    );
    let fx = indexed(&[
        (a, "# Alpha\n\nSee [[Notes/tools/beta]].\n"),
        (b, "# Beta\n\nSee [[Notes/tools/gamma]].\n"),
        (c, &large),
        ("Notes/tools/delta.md", "# Delta\n\nIndependent.\n"),
    ]);
    let opts = OrganizeOptions {
        fragment_max_chars: 100,
        min_folder_notes: 3,
        ..OrganizeOptions::from_soft_limit(1000)
    };
    let groups = analyze_folder_groups(&fx.db(Db::Search), "Notes/tools", opts).unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].kind, GroupKind::ConsolidateFragments);
    assert_eq!(groups[0].members, [a, b]);
}
