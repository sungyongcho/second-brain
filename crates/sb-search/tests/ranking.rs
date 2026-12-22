//! Adversarial ranking over the synthetic corpus: lanes, eligibility, graph routes, diversity.

mod support;

use std::fs;
use std::time::{Duration, Instant};

use sb_core::documents::time::Date;
use sb_core::timeline::State;
use sb_search::eligible::{self, Filters};
use sb_search::fuse::Lane;
use sb_search::graph::{self, Graph, GraphCache};
use sb_search::lexical;
use sb_search::query;
use support::*;

fn top(fx: &Fx, query: &str) -> String {
    let resp = fx.search(&req(query, 5));
    assert!(!resp.results.is_empty(), "{query:?} found nothing");
    resp.results[0].path.clone()
}

fn lane_paths(hits: &[lexical::LaneHit]) -> Vec<String> {
    hits.iter().map(|h| h.path.clone()).collect()
}

fn lanes_of(fx: &Fx, q: &str) -> lexical::Lanes {
    let conn = fx.search_db();
    let ids = eligible::eligible(&conn, &Filters::default())
        .unwrap()
        .notes;
    lexical::lanes(&conn, &query::normalize(q), &ids, 5).unwrap()
}

#[test]
fn every_fixture_document_is_indexed() {
    let fx = Fx::search_fixture();
    let all = extras();
    assert_indexed(&fx, &all.iter().map(|(p, _)| *p).collect::<Vec<_>>());
}

#[test]
fn a_very_long_query_still_answers() {
    let fx = Fx::search_fixture();
    // Thousands of distinct terms: the query keeps a bounded number, so the FTS5 expressions and
    // the exact lane's scan stay small.
    let mut text = String::from("tokenizer stemming ");
    for i in 0..3000 {
        text.push_str(&format!("filler{i} "));
    }
    let found = paths(&fx.search(&req(&text, 5)));
    assert!(!found.is_empty());
}

#[test]
fn natural_questions_fall_back_to_or() {
    let fx = Fx::search_fixture();
    // No document holds every term, so AND alone would find nothing.
    let resp = fx.search(&req(
        "how does the reverse proxy recover the tokenizer outage",
        5,
    ));
    let found = paths(&resp);
    assert!(found.contains(&DEPLOYMENT.to_owned()), "{found:?}");
    assert!(found.contains(&OUTAGE_LOG.to_owned()), "{found:?}");
    assert_eq!(
        top(&fx, "where is the organ donor card kept"),
        "Life/organ-donor-card.md"
    );
    // Documents holding every term rank first (AND hits precede OR hits).
    let lanes = lanes_of(&fx, "tokenizer stemming");
    assert_eq!(
        lane_paths(&lanes.chunks)[0],
        "Projects/acme-api/plans/search-index/slices/tokenizer.md"
    );
}

#[test]
fn punctuation_only_queries_return_nothing_cleanly() {
    let fx = Fx::search_fixture();
    for q in ["?!", "\"\"", "-- * //", "AND OR NOT ( ) ^ :", "\u{2014}"] {
        let resp = fx.search(&req(q, 5));
        if q.starts_with("AND") {
            // Operators are plain words here, quoted; they may match nothing but never error.
            continue;
        }
        assert!(resp.results.is_empty(), "{q:?}");
    }
    // FTS5 syntax characters inside words never break a query.
    let resp = fx.search(&req("organ\" OR \"x* NEAR(", 5));
    assert_eq!(resp.results[0].path, "Life/organ-donor-card.md");
}

#[test]
fn porter_exact_lane_keeps_run_apart_from_runtime() {
    let fx = Fx::search_fixture();
    let lanes = lanes_of(&fx, "running");
    let exact: Vec<String> = [lane_paths(&lanes.notes), lane_paths(&lanes.chunks)].concat();
    assert!(
        exact.contains(&"Notes/job-scheduling.md".to_owned()),
        "{exact:?}"
    );
    assert!(
        !exact
            .iter()
            .any(|p| p == "Notes/runtime-limits.md" || p == "Notes/rune-alphabet.md")
    );
    // Only the lower-weight prefix lane reaches them, so the stemmed match ranks first.
    let resp = fx.search(&req("running", 5));
    assert_eq!(resp.results[0].path, "Notes/job-scheduling.md");
    for h in &resp.results {
        if h.path == "Notes/runtime-limits.md" {
            assert!(!h.lanes.contains_key(&Lane::Notes) && !h.lanes.contains_key(&Lane::Chunks));
        }
    }
}

#[test]
fn ascii_prefixes_recall_abbreviations() {
    let fx = Fx::search_fixture();
    for (q, expected) in [
        (
            "embed",
            vec![
                "Notes/embedding-models.md",
                "Projects/acme-api/embedding-pipeline.md",
            ],
        ),
        ("config", vec!["Notes/configuration-files.md"]),
        ("repo", vec!["Notes/repository-layout.md"]),
        ("auth", vec!["Notes/authentication-flow.md"]),
    ] {
        let lanes = lanes_of(&fx, q);
        let prefix = lane_paths(&lanes.prefix);
        let found = paths(&fx.search(&req(q, 5)));
        for path in expected {
            assert!(
                prefix.contains(&path.to_owned()),
                "{q}: prefix lane {prefix:?}"
            );
            assert!(found.contains(&path.to_owned()), "{q}: results {found:?}");
        }
    }
    assert_eq!(top(&fx, "config"), "Notes/configuration-files.md");
    assert_eq!(top(&fx, "repo"), "Notes/repository-layout.md");
    // Two-letter ASCII tokens get no prefix.
    assert!(lanes_of(&fx, "em").prefix.is_empty());
}

#[test]
fn exact_identifier_lane_splits_porter_conflations() {
    let fx = Fx::search_fixture();
    // Porter maps both words to one stem, so lane 1A cannot tell them apart.
    let lanes = lanes_of(&fx, "organ");
    let stemmed = lane_paths(&lanes.notes);
    assert!(stemmed.contains(&"Notes/organization-chart.md".to_owned()));
    assert_eq!(lane_paths(&lanes.exact), ["Life/organ-donor-card.md"]);
    assert_eq!(top(&fx, "organ"), "Life/organ-donor-card.md");
    assert_eq!(top(&fx, "organization"), "Notes/organization-chart.md");
    // A hyphenated identifier is no phrase of its parts.
    assert_eq!(
        lane_paths(&lanes_of(&fx, "foo-bar").exact),
        ["Notes/foo-bar-identifier.md"]
    );
    assert_eq!(top(&fx, "foo-bar"), "Notes/foo-bar-identifier.md");
    assert_eq!(top(&fx, "foo bar"), "Notes/foo-and-bar.md");
}

#[test]
fn non_ascii_prefixes_reach_mixed_script_tokens() {
    let fx = Fx::search_fixture();
    // A two-syllable word that is only part of a token: no exact hit, a prefix hit.
    let lanes = lanes_of(&fx, HANGUL_SEARCH);
    assert!(!lane_paths(&lanes.chunks).contains(&UTF8_NOTE.to_owned()));
    assert!(lane_paths(&lanes.prefix).contains(&UTF8_NOTE.to_owned()));
    assert_eq!(top(&fx, HANGUL_SEARCH), UTF8_NOTE);
    // An ASCII prefix reaches a mixed-script token (`sqlite` plus a Korean particle).
    let lanes = lanes_of(&fx, "sqlite");
    assert!(!lane_paths(&lanes.chunks).contains(&UTF8_NOTE.to_owned()));
    assert!(lane_paths(&lanes.prefix).contains(&UTF8_NOTE.to_owned()));
    // A one-character non-ASCII token gets no prefix; a whole token matches exactly.
    assert!(lanes_of(&fx, HANGUL_ONE).prefix.is_empty());
    assert_eq!(top(&fx, HANGUL_SEARCH_ENGINE), UTF8_NOTE);
    // Diacritics fold.
    assert_eq!(top(&fx, "καλημερα munchen"), UTF8_NOTE);
}

#[test]
fn dated_hints_compare_all_eligible_sources_before_the_cut_and_never_rank_history_as_current() {
    let note = |price: &str, end: &str| {
        format!(
            "# Quartz\n\nQuartz pricing.\n\n[[Notes/search-glossary]]\n\n```sb-evidence\n\
         {{\"key\":\"quartz.price\",\"value\":\"{price}\",\"source\":\"Card {price}\",\
         \"valid_from\":\"2021-01-01\"{end}}}\n```\n"
        )
    };
    let fx = Fx::new(&[
        ("Notes/quartz-a.md", note("30", "")),
        ("Notes/quartz-b.md", note("35", "")),
        (
            "Notes/quartz-c.md",
            note("45", ",\"valid_to\":\"2022-01-01\""),
        ),
        ("System/logs/2024-01-01-quartz.md", note("40", "")),
    ]);
    let query = |q, limit| fx.search(&req(q, limit));
    let only = query("quartz.price", 1);
    let hit = &only.results[0];
    assert_eq!(
        hit.evidence.as_ref().unwrap().records[0].state,
        sb_core::timeline::State::Conflict
    );
    let found = query("quartz.price", 5);
    assert_eq!(
        found
            .results
            .iter()
            .filter(|h| h.lanes.contains_key(&Lane::Current))
            .count(),
        2
    );
    let past = found
        .results
        .iter()
        .find(|h| h.path == "Notes/quartz-c.md")
        .unwrap();
    assert!(!past.lanes.contains_key(&Lane::Current));
    for (date, state, eligible) in [
        ((2020, 12, 31), State::Future, false),
        ((2021, 1, 1), State::Conflict, true),
        ((2022, 1, 1), State::Historical, false),
    ] {
        for phrase in [
            "quartz.price",
            "What was the quartz price?",
            "quartz price now",
            "2021 prior quartz price",
        ] {
            let mut request = req(phrase, 12);
            request.as_of = Date::new(date.0, date.1, date.2);
            let response = fx.search(&request);
            let hit = response
                .results
                .iter()
                .find(|h| h.path == "Notes/quartz-c.md")
                .unwrap();
            let hint = hit.evidence.as_ref().unwrap();
            assert_eq!(hint.as_of, request.as_of.unwrap().to_string());
            assert_eq!(hint.records[0].state, state, "{phrase}");
            assert_eq!(hit.lanes.contains_key(&Lane::Current), eligible, "{phrase}");
        }
    }
    let scoped = fx.search(&req_with(
        "quartz.price",
        3,
        Filters {
            scope: Some("Notes/quartz-a.md".into()),
            ..Filters::default()
        },
    ));
    assert_eq!(
        scoped.results[0].evidence.as_ref().unwrap().records[0].state,
        sb_core::timeline::State::Current
    );
    let logged = fx.search(&req_with(
        "quartz.price",
        3,
        Filters {
            area: Some("System".into()),
            ..Filters::default()
        },
    ));
    assert_eq!(
        logged.results[0].evidence.as_ref().unwrap().records[0].state,
        sb_core::timeline::State::Historical
    );
}

#[test]
fn every_answer_names_the_one_day_it_ranked_by() {
    let fx = Fx::new(&[(
        "Notes/quartz.md",
        "# Quartz\n\nQuartz pricing.\n\n[[Notes/search-glossary]]\n\n```sb-evidence\n\
         {\"key\":\"quartz.price\",\"value\":\"30\",\"source\":\"Card\",\
         \"valid_from\":\"2021-01-01\"}\n```\n"
            .into(),
    )]);
    // Dated hints, hits without evidence, no hit and no token: each answer carries the day.
    for (phrase, hits, hints) in [
        ("quartz.price", true, true),
        ("search glossary", true, false),
        ("zzzqqqxxx", false, false),
        ("!!!", false, false),
    ] {
        let mut request = req(phrase, 5);
        request.as_of = Date::new(2020, 6, 1);
        let dated = fx.search(&request);
        assert_eq!(dated.as_of, "2020-06-01", "{phrase}");
        assert_eq!(!dated.results.is_empty(), hits, "{phrase}");
        let found: Vec<_> = dated
            .results
            .iter()
            .filter_map(|h| h.evidence.as_ref())
            .collect();
        assert_eq!(!found.is_empty(), hints, "{phrase}");
        assert!(found.iter().all(|e| e.as_of == dated.as_of), "{phrase}");
        assert!(
            found.iter().all(|e| e.records[0].state == State::Future),
            "{phrase}"
        );
        assert_eq!(
            serde_json::to_value(&dated).unwrap()["as_of"],
            "2020-06-01",
            "{phrase}"
        );

        // Without a request day the answer names the UTC day it used.
        let today = || Date::utc(sb_core::session::now()).to_string();
        let earliest = today();
        let undated = fx.search(&req(phrase, 5));
        assert!(
            undated.as_of == earliest || undated.as_of == today(),
            "{phrase}: {}",
            undated.as_of
        );
        assert!(
            undated
                .results
                .iter()
                .filter_map(|h| h.evidence.as_ref())
                .all(|e| e.as_of == undated.as_of),
            "{phrase}"
        );
    }
}

#[test]
fn text_and_links_alone_never_assign_an_effective_period() {
    let fx = Fx::new(&[
        (
            "Notes/atlas-source.md",
            "# Atlas\n\nAtlas is not current.\n\n[[Notes/atlas-target]]\n".into(),
        ),
        (
            "Notes/atlas-target.md",
            "# Atlas Target\n\nAtlas is current.\n\n[[Notes/atlas-source]]\n".into(),
        ),
    ]);
    let found = fx.search(&req("current atlas", 12));
    assert!(
        found
            .results
            .iter()
            .any(|h| h.path == "Notes/atlas-target.md")
    );
    assert!(
        found
            .results
            .iter()
            .all(|h| h.evidence.is_none() && !h.lanes.contains_key(&Lane::Current))
    );
}

#[test]
fn scope_matches_whole_segments_only() {
    let fx = Fx::search_fixture();
    let scoped = |scope: &str| {
        paths(&fx.search(&req_with(
            "acme project rules",
            12,
            Filters {
                scope: Some(scope.to_owned()),
                ..Filters::default()
            },
        )))
    };
    let acme = scoped("Projects/acme");
    assert!(!acme.is_empty());
    assert!(
        acme.iter().all(|p| p.starts_with("Projects/acme/")),
        "{acme:?}"
    );
    let api = scoped("Projects/acme-api/");
    assert!(!api.is_empty());
    assert!(
        api.iter().all(|p| p.starts_with("Projects/acme-api/")),
        "{api:?}"
    );
    // Wildcards and case never widen a scope.
    assert!(scoped("Projects/acme_api").is_empty());
    assert!(scoped("Projects/acme%").is_empty());
    assert!(scoped("projects/acme").is_empty());
    // Outbound links and routes stay inside the eligible set.
    let resp = fx.search(&req_with(
        "acme",
        12,
        Filters {
            scope: Some("Projects/acme".into()),
            ..Filters::default()
        },
    ));
    for h in &resp.results {
        assert!(
            h.outbound_links
                .iter()
                .all(|p| p.starts_with("Projects/acme/"))
        );
        assert!(h.route.iter().all(|s| s.path.starts_with("Projects/acme/")));
    }
}

#[test]
fn filters_apply_before_ranking() {
    let fx = Fx::search_fixture();
    let only =
        |filters: Filters| paths(&fx.search(&req_with("tokenizer search index", 12, filters)));
    let slices = only(Filters {
        role: Some("slice".into()),
        ..Filters::default()
    });
    assert!(
        !slices.is_empty() && slices.iter().all(|p| p.contains("/slices/")),
        "{slices:?}"
    );
    let deployments = only(Filters {
        area: Some("Deployments".into()),
        ..Filters::default()
    });
    assert_eq!(deployments, [DEPLOYMENT]);
}

#[test]
fn system_is_counted_not_searched_by_default() {
    let fx = Fx::search_fixture();
    let resp = fx.search(&req("rule", 12));
    assert!(
        resp.results.iter().all(|h| h.area != "System"),
        "{:?}",
        paths(&resp)
    );
    // System/RULES.md, System/System.md and System/rules/shared.md mention rules.
    assert_eq!(resp.unsearched.get("System"), Some(&3));
    let named = fx.search(&req_with(
        "rule",
        12,
        Filters {
            scope: Some("System".into()),
            ..Filters::default()
        },
    ));
    assert!(named.unsearched.is_empty());
    let found = paths(&named);
    for path in [
        "System/RULES.md",
        "System/System.md",
        "System/rules/shared.md",
    ] {
        assert!(found.contains(&path.to_owned()), "{found:?}");
    }
    let by_area = fx.search(&req_with(
        "rule",
        12,
        Filters {
            area: Some("System".into()),
            ..Filters::default()
        },
    ));
    // The three lexical hits lead; graph expansion stays inside System.
    let in_area = paths(&by_area);
    assert!(
        by_area.results.iter().all(|h| h.area == "System"),
        "{in_area:?}"
    );
    for path in &in_area[..3] {
        assert!(found.contains(path), "{in_area:?}");
    }
    // Nothing in System matches: the count is zero, and still reported.
    assert_eq!(
        fx.search(&req("lighthouses", 5)).unsearched.get("System"),
        Some(&0)
    );
}

#[test]
fn ppr_discovers_two_hop_documents_with_routes() {
    let fx = Fx::search_fixture();
    let resp = fx.search(&req("reverse proxy", 12));
    assert_eq!(resp.results[0].path, DEPLOYMENT);
    assert_eq!(resp.stats.seeds, [DEPLOYMENT]);
    let log = resp
        .results
        .iter()
        .find(|h| h.path == OUTAGE_LOG)
        .expect("the log is reached through the hub");
    // Deployment -> Hub <- Note: both documents link to the hub.
    let route: Vec<(&str, i64)> = log
        .route
        .iter()
        .map(|s| (s.path.as_str(), s.line))
        .collect();
    assert_eq!(route, [(DEPLOYMENT, 3), (HUB, 1), (OUTAGE_LOG, 3)]);
    let conn = fx.search_db();
    for step in &log.route {
        let rev: String = conn
            .query_row(
                "SELECT revision FROM notes WHERE path = ?1",
                [&step.path],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(step.revision, rev);
    }
    // A graph-only hit points at its lead chunk.
    assert_eq!(log.lanes.keys().copied().collect::<Vec<_>>(), [Lane::Ppr]);
    let lead = log.best_section.as_ref().unwrap();
    assert_eq!(
        (lead.breadcrumb.as_str(), lead.start_line),
        ("Tokenizer Outage Troubleshooting", 1)
    );
    // The hub is one hop away.
    let hub = resp.results.iter().find(|h| h.path == HUB).unwrap();
    assert_eq!(hub.route.len(), 2);
    assert!(hub.route.len() <= graph::MAX_HOPS + 1);
    assert!(
        resp.results
            .iter()
            .all(|h| h.route.len() <= graph::MAX_HOPS + 1)
    );
    // Seeds carry no route.
    assert!(resp.results[0].route.is_empty());
}

#[test]
fn change_histories_take_at_most_one_slot() {
    let fx = Fx::search_fixture();
    let resp = fx.search(&req("upgraded git change history", 12));
    let found = paths(&resp);
    let histories = found
        .iter()
        .filter(|p| p.contains("-change-history"))
        .count();
    assert_eq!(histories, 1, "{found:?}");
    assert!(
        found.contains(&"Devices/laptop/laptop.md".to_owned()),
        "{found:?}"
    );
}

#[test]
fn previews_are_compact_and_complete() {
    let fx = Fx::search_fixture();
    let resp = fx.search(&req("search glossary", 3));
    let hit = &resp.results[0];
    assert_eq!(hit.path, "Notes/search-glossary.md");
    assert_eq!(hit.revision.len(), 64);
    assert_eq!(
        hit.outbound_links,
        ["Notes/embedding-models.md", "Notes/repeated-headings.md"]
    );
    let json = serde_json::to_value(&resp).unwrap();
    let item = &json["results"][0];
    for key in [
        "path",
        "revision",
        "title",
        "role",
        "area",
        "scope",
        "standing",
        "verified_at",
        "summary",
        "best_section",
        "score",
        "route",
        "outbound_links",
    ] {
        assert!(item.get(key).is_some(), "{key}");
    }
    assert!(item.get("text").is_none() && item.get("lanes").is_none());
    for key in ["unsearched", "vectors_used", "index_stale"] {
        assert!(json.get(key).is_some(), "{key}");
    }
    assert_eq!(json["vectors_used"], false);
    // Scores and ties are deterministic.
    let again = fx.search(&req("search glossary", 3));
    assert_eq!(paths(&again), paths(&resp));
    assert!(resp.results.windows(2).all(|w| w[0].score > w[1].score
        || (w[0].score == w[1].score && w[0].path < w[1].path)));
}

#[test]
fn limits_are_bounded() {
    let fx = Fx::search_fixture();
    for limit in [0, 13] {
        let err = sb_search::search_vault(
            &fx.config(),
            &fx.options(),
            &req("organ", limit),
            &sb_search::Services::new(),
        )
        .unwrap_err();
        assert_eq!(err.code(), "invalid_request");
    }
    assert_eq!(fx.search(&req("acme", 12)).results.len(), 12);
}

/// An answer says when it is weak: the words no document holds, or that no single one holds them
/// all, wherever in it they stand.
#[test]
fn a_search_says_when_no_document_holds_every_word() {
    let fx = Fx::new(&[(
        "Notes/tides.md",
        "# Tides\n\nWhen the harbour is deep enough.\n\n## Morning\n\nHigh water at the quay.\n\n\
         ## Evening\n\nThe lantern is lit at dusk.\n"
            .to_owned(),
    )]);
    let partial = |query: &str| fx.search(&req(query, 5)).partial;
    assert_eq!(partial("harbour"), None);
    // One word in the lead, one in each section, and an inflected form.
    assert_eq!(partial("harbour quay lanterns"), None);
    let weak = partial("harbour submarine periscope").unwrap();
    assert_eq!(weak.absent, ["submarine", "periscope"]);
    // Every word is somewhere, and nowhere together.
    let apart = partial("harbour tokenizer").unwrap();
    assert!(apart.absent.is_empty(), "{apart:?}");
    assert!(
        apart
            .detail
            .contains("No searched document holds every word")
    );
    // The words are looked for where the search looked.
    let mut narrow = req("harbour", 5);
    narrow.filters.area = Some("Life".to_owned());
    let nothing = fx.search(&narrow);
    assert!(nothing.results.is_empty());
    assert_eq!(nothing.partial.unwrap().absent, ["harbour"]);
    // A strong answer carries no sign at all.
    let json = serde_json::to_value(fx.search(&req("harbour", 5))).unwrap();
    assert!(json.get("partial").is_none() && json.get("unindexed").is_none());
}

/// A note that left the index because a hand edit broke it is named by the searches that would
/// have looked at it.
#[test]
fn a_search_names_the_notes_the_index_cannot_hold() {
    let fx = Fx::search_fixture();
    let path = "Notes/job-scheduling.md";
    let good = fs::read_to_string(fx.root().join(path)).unwrap();
    assert!(paths(&fx.search(&req("nightly batch scheduler", 5))).contains(&path.to_owned()));
    fx.edit(path, &format!("---\nverified: [\n---\n{good}"));
    let found = fx.search(&req("nightly batch scheduler", 5));
    assert!(!paths(&found).contains(&path.to_owned()));
    assert_eq!(found.unindexed, [path]);
    let elsewhere = |scope: Option<&str>, area: Option<&str>, role: Option<&str>| {
        let mut request = req("nightly batch scheduler", 5);
        request.filters.scope = scope.map(str::to_owned);
        request.filters.area = area.map(str::to_owned);
        request.filters.role = role.map(str::to_owned);
        fx.search(&request).unindexed
    };
    assert_eq!(elsewhere(Some("Notes"), None, Some("note")), [path]);
    assert!(elsewhere(None, Some("Projects"), None).is_empty());
    assert!(elsewhere(Some("Projects/acme-api"), None, None).is_empty());
    assert!(elsewhere(None, None, Some("log")).is_empty());
    fx.edit(path, &good);
    assert!(
        fx.search(&req("nightly batch scheduler", 5))
            .unindexed
            .is_empty()
    );
}

/// A request for records gets them as they rank: by role, by a `logs` folder, or by a dated scope.
#[test]
fn a_request_for_records_is_not_held_to_two() {
    let logs: Vec<(String, String)> = (1..=6)
        .map(|n| {
            (
                format!("Projects/acme-api/logs/2026-03-0{n}-pelican.md"),
                format!("# Pelican {n}\n\nThe pelican came back.\n\n## Outcome\n\nIt stayed.\n"),
            )
        })
        .chain((1..=4).map(|n| {
            (
                format!("Notes/bird-{n}.md"),
                format!("# Bird {n}\n\nA long note on birds.\n\n## Kinds\n\nOne is a pelican.\n"),
            )
        }))
        .collect();
    let docs: Vec<(&str, String)> = logs.iter().map(|(p, t)| (p.as_str(), t.clone())).collect();
    let fx = Fx::new(&docs);
    let dated = |scope: Option<&str>, role: Option<&str>, limit: usize| {
        let mut request = req("pelican", limit);
        request.filters.scope = scope.map(str::to_owned);
        request.filters.role = role.map(str::to_owned);
        let found = fx.search(&request);
        found
            .results
            .iter()
            .take(5)
            .filter(|h| {
                h.dated
                    .as_deref()
                    .is_some_and(|d| d.starts_with("2026-03-0"))
            })
            .count()
    };
    assert_eq!(dated(None, None, 5), 2);
    assert_eq!(dated(None, None, 12), 2);
    assert_eq!(dated(Some("Projects/acme-api"), None, 5), 2);
    assert_eq!(dated(None, Some("log"), 5), 5);
    assert_eq!(dated(Some("Projects/acme-api/logs"), None, 5), 5);
    assert_eq!(
        dated(
            Some("Projects/acme-api/logs/2026-03-04-pelican.md"),
            None,
            5
        ),
        1
    );
}

#[test]
fn edits_on_disk_refresh_the_index_before_ranking() {
    let fx = Fx::search_fixture();
    assert!(fx.search(&req("zeppelin", 5)).results.is_empty());
    fx.edit(
        "Notes/airships.md",
        "# Airships\n\nNotes on the zeppelin era.\n\n## Era\n\nThe zeppelin flew before jets.\n",
    );
    let resp = fx.search(&req("zeppelin", 5));
    assert_eq!(paths(&resp), ["Notes/airships.md"]);
    assert!(!resp.index_stale);
}

#[test]
fn graph_summary_counts() {
    let fx = Fx::search_fixture();
    let conn = fx.search_db();
    let summary = graph::summary(&conn).unwrap();
    let notes: i64 = conn
        .query_row("SELECT count(*) FROM notes", [], |r| r.get(0))
        .unwrap();
    let chunks: i64 = conn
        .query_row("SELECT count(*) FROM chunks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(summary.nodes as i64, notes + chunks);
    assert!(summary.edges as i64 >= chunks);
    assert_eq!(summary.broken_links, 0);
    // The same orphans health reports.
    let report = sb_core::health::health_with(
        &fx.options(),
        &sb_core::view::Settings::default(),
        None,
        1_767_225_600.0,
    )
    .unwrap();
    let orphans = report
        .advisories
        .iter()
        .filter(|f| f.kind == "orphan_note")
        .count();
    assert_eq!(summary.orphan_notes, orphans);
    let g = Graph::load(&conn).unwrap();
    let kinds = g.edge_counts();
    assert_eq!(kinds[&graph::EdgeKind::Contains] as i64, chunks);
    assert!(kinds[&graph::EdgeKind::References] > 0 && kinds[&graph::EdgeKind::OwnedBy] > 0);
}

#[test]
fn ppr_mass_stays_in_the_eligible_subgraph() {
    let fx = Fx::search_fixture();
    let conn = fx.search_db();
    let g = Graph::load(&conn).unwrap();
    let scoped = eligible::eligible(
        &conn,
        &Filters {
            scope: Some("Projects/acme-api".into()),
            ..Filters::default()
        },
    )
    .unwrap();
    let mask = g.mask(&scoped.notes);
    let hub = g.notes.iter().position(|n| n.path == HUB).unwrap();
    let ranked = g.rank(&graph::seed_weights(&[hub]), &mask);
    assert!(!ranked.is_empty());
    assert!(ranked.iter().all(|(n, s)| mask[*n] && *s > 0.0));
    let total: f64 = ranked.iter().map(|(_, s)| s).sum();
    assert!(total <= 1.0 + 1e-9);
    // An ineligible seed contributes nothing.
    let outside = g.notes.iter().position(|n| n.path == DEPLOYMENT).unwrap();
    assert!(g.rank(&graph::seed_weights(&[outside]), &mask).is_empty());
}

#[test]
fn cold_graph_load_and_warm_rank_are_measured_apart() {
    let fx = Fx::search_fixture();
    let conn = fx.search_db();
    let started = Instant::now();
    let g = Graph::load(&conn).unwrap();
    let cold = started.elapsed();
    let all = eligible::eligible(&conn, &Filters::default()).unwrap();
    let mask = g.mask(&all.notes);
    let seeds = graph::seed_weights(&(0..g.notes.len().min(20)).collect::<Vec<_>>());
    let mut warm: Vec<Duration> = (0..7)
        .map(|_| {
            let t = Instant::now();
            let ranked = g.rank(&seeds, &mask);
            let elapsed = t.elapsed();
            assert!(!ranked.is_empty());
            elapsed
        })
        .collect();
    warm.sort();
    let median = warm[warm.len() / 2];
    eprintln!(
        "graph: {} nodes, {} edges; cold load {cold:?}, warm rank median {median:?}",
        g.node_count(),
        g.edge_count()
    );
    // Budgets, not a race between the two: both are reported above.
    assert!(cold < Duration::from_secs(5), "cold load {cold:?}");
    assert!(median < Duration::from_millis(250), "warm rank {median:?}");
    // The cache serves the same index state warm, and reloads when the index moves.
    let cache = GraphCache::new();
    let first = fx.rank(&req("reverse proxy", 5), &cache);
    let second = fx.rank(&req("reverse proxy", 5), &cache);
    assert!(!first.stats.graph_cached && second.stats.graph_cached);
    assert_eq!(paths(&first), paths(&second));
    fx.edit(
        "Notes/new-note.md",
        "# New Note\n\nA new note about proxies.\n",
    );
    fx.search(&req("proxies", 5)); // refreshes the index
    let third = fx.rank(&req("reverse proxy", 5), &cache);
    assert!(!third.stats.graph_cached);
}

#[test]
fn graph_only_hits_need_a_route_of_at_most_two_hops() {
    // A chain a -> b -> c -> d: only `a` matches the query, `d` is three hops away.
    let link = |title: &str, next: Option<&str>| {
        let tail = next
            .map(|n| format!(" See [[Notes/{n}]]."))
            .unwrap_or_default();
        format!("# {title}\n\nA link in the chain.{tail}\n\n## Body\n\nPlain text.\n")
    };
    let fx = Fx::new(&[
        (
            "Notes/chain-a.md",
            "# Chain A\n\nThe zephyrquartz ledger starts here. See [[Notes/chain-b]].\n".to_owned(),
        ),
        ("Notes/chain-b.md", link("Chain B", Some("chain-c"))),
        ("Notes/chain-c.md", link("Chain C", Some("chain-d"))),
        ("Notes/chain-d.md", link("Chain D", None)),
    ]);
    let conn = fx.search_db();
    let graph = Graph::load(&conn).unwrap();
    let id = |path: &str| -> i64 {
        conn.query_row("SELECT id FROM notes WHERE path = ?1", [path], |r| r.get(0))
            .unwrap()
    };
    let note = |path: &str| graph.note_of(id(path)).unwrap();
    let mask = vec![true; graph.notes.len()];
    // PageRank alone reaches the far end of the chain...
    let ranked = graph.rank(&graph::seed_weights(&[note("Notes/chain-a.md")]), &mask);
    assert!(ranked.iter().any(|(n, _)| *n == note("Notes/chain-d.md")));
    // ...but search admits a graph-only hit only with a bounded route.
    let resp = fx.search(&req("zephyrquartz", 12));
    let found = paths(&resp);
    assert_eq!(found[0], "Notes/chain-a.md");
    assert!(found.contains(&"Notes/chain-c.md".to_owned()), "{found:?}");
    assert!(!found.contains(&"Notes/chain-d.md".to_owned()), "{found:?}");
    for hit in &resp.results {
        if hit.lanes.keys().all(|l| *l == Lane::Ppr) {
            assert!(!hit.route.is_empty(), "{} has no route", hit.path);
            assert!(hit.route.len() <= graph::MAX_HOPS + 1);
        }
    }
}

#[test]
fn top_hits_carry_bounded_excerpts_and_later_hits_omit_them() {
    let extras: Vec<(String, String)> = (0..7)
        .map(|i| {
            (
                format!("Notes/excerpt-batch-{i}.md"),
                format!(
                    "# Excerpt Batch {i}\n\nA lead.\n\n## Body\n\nexcerpttarget context paragraph {i}.\n"
                ),
            )
        })
        .collect();
    let owned: Vec<(&str, String)> = extras
        .iter()
        .map(|(p, t)| (p.as_str(), t.clone()))
        .collect();
    let fx = Fx::new(&owned);
    let resp = fx.search(&req("excerpttarget", 12));
    assert!(resp.results.len() >= 7, "{:?}", paths(&resp));
    for (rank, hit) in resp.results.iter().enumerate() {
        if hit.path.starts_with("Notes/excerpt-batch-") {
            if rank < sb_search::search::EXCERPT_HITS {
                let excerpt = hit
                    .excerpt
                    .as_ref()
                    .unwrap_or_else(|| panic!("{} at rank {rank} has no excerpt", hit.path));
                assert!(excerpt.contains("excerpttarget"), "{excerpt:?}");
                assert!(
                    excerpt.chars().count() <= sb_search::search::MAX_EXCERPT_CHARS + 1,
                    "{} chars",
                    excerpt.chars().count()
                );
            } else {
                assert_eq!(hit.excerpt, None, "{} at rank {rank}", hit.path);
            }
        }
    }
    let batch_hits: Vec<&sb_search::Hit> = resp
        .results
        .iter()
        .filter(|h| h.path.starts_with("Notes/excerpt-batch-"))
        .collect();
    assert!(batch_hits.len() >= 7);
    assert!(batch_hits.iter().skip(5).any(|h| h.excerpt.is_none()));

    let json = serde_json::to_value(&resp).unwrap();
    for (rank, hit) in json["results"].as_array().unwrap().iter().enumerate() {
        if rank >= sb_search::search::EXCERPT_HITS {
            assert!(hit.get("excerpt").is_none(), "rank {rank}: {hit}");
        }
    }
}

#[test]
fn an_excerpt_truncates_on_a_valid_unicode_boundary() {
    let body = format!(
        "excerptverbose {} {}\n",
        "alpha ".repeat(55),
        "\u{10348}".repeat(120)
    );
    let fx = Fx::new(&[(
        "Notes/excerpt-long.md",
        format!("# Excerpt Long\n\nA lead.\n\n## Body\n\n{body}"),
    )]);
    let resp = fx.search(&req("excerptverbose", 5));
    assert_eq!(resp.results[0].path, "Notes/excerpt-long.md");
    let excerpt = resp.results[0].excerpt.as_ref().unwrap();
    assert!(excerpt.ends_with('…'), "{excerpt:?}");
    assert!(excerpt.chars().count() <= sb_search::search::MAX_EXCERPT_CHARS + 1);
    assert!(std::str::from_utf8(excerpt.as_bytes()).is_ok());
    assert!(!excerpt.contains('\u{fffd}'));
}
