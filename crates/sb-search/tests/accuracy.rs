//! Known-answer accuracy over the synthetic corpus: natural questions, each with the one note that
//! answers it. The ranking tests check one mechanism at a time; this one checks the outcome a
//! caller sees, with the default build (BM25 lanes and the link graph, no vectors).
//!
//! The questions are phrased the way a person or an agent asks, not as keyword lists, and several
//! avoid the words of the note's title. [`KNOWN_ANSWERS`] must rank their note first.
//! [`PARAPHRASED`] holds the questions the lexical lanes are known to rank lower, with the rank
//! they reach today: they stay in the file as the measure of that limit. Add a question when a
//! real one misses; never reword or drop one to make the numbers better.

mod support;

use support::*;

/// A question and the note that answers it.
const KNOWN_ANSWERS: &[(&str, &str)] = &[
    (
        "where is the signed organ donor card kept",
        "Life/organ-donor-card.md",
    ),
    (
        "how is the engineering team structured",
        "Notes/organization-chart.md",
    ),
    (
        "why did the index rebuild fail",
        "Projects/acme-api/logs/2026-01-15-tokenizer-outage.md",
    ),
    (
        "which small multilingual embedding model should we use",
        "Notes/embedding-models.md",
    ),
    (
        "how do we keep secrets out of config",
        "Notes/configuration-files.md",
    ),
    (
        "what does the feature flag foo-bar do",
        "Notes/foo-bar-identifier.md",
    ),
    (
        "why do examples use foo and bar as separate words",
        "Notes/foo-and-bar.md",
    ),
    (
        "where is the acme api deployed in production",
        "Deployments/acme-api-production.md",
    ),
    (
        "what changed on the workstation recently",
        "Devices/workstation/workstation-change-history.md",
    ),
    (
        "what is the plan for replacing substring search",
        "Projects/acme-api/plans/search-index/search-index.md",
    ),
    (
        "which slice ranks the search hits",
        "Projects/acme-api/plans/search-index/slices/ranking.md",
    ),
    (
        "status of the tokenizer slice",
        "Projects/acme-api/plans/search-index/slices/tokenizer.md",
    ),
    (
        "what work is unfinished for the acme api",
        "Projects/acme-api/TODO.md",
    ),
    (
        "overview of the acme api service",
        "Projects/acme-api/acme-api.md",
    ),
    (
        "rules for the acme api project",
        "Projects/acme-api/RULES.md",
    ),
    (
        "how are vectors produced from indexed passages",
        "Projects/acme-api/embedding-pipeline.md",
    ),
    ("books to read in the evening", "Life/reading-list.md"),
    ("definitions of search terms", "Notes/search-glossary.md"),
    (
        "note with repeated subsection headings",
        "Notes/repeated-headings.md",
    ),
    (
        "which account signs in to gitlab through github",
        "Accounts/developer/gitlab/example-dev/account.md",
    ),
    (
        "which github account hosts the source",
        "Accounts/developer/github/example-dev/account.md",
    ),
    (
        "what are the operating principles of the vault owner",
        "PRINCIPAL.md",
    ),
    (
        "when does the nightly batch scheduler run",
        "Notes/job-scheduling.md",
    ),
    ("memory caps for batch jobs", "Notes/runtime-limits.md"),
    ("old carved runes", "Notes/rune-alphabet.md"),
    (
        "how is the source repository organized into crates",
        "Notes/repository-layout.md",
    ),
    ("how does sign-in work", "Notes/authentication-flow.md"),
    (
        "what is installed on the travel laptop",
        "Devices/laptop/laptop.md",
    ),
    (
        "what changed on the laptop",
        "Devices/laptop/laptop-change-history.md",
    ),
    (
        "rules for publishing the acme website",
        "Projects/acme/RULES.md",
    ),
];

/// Questions that paraphrase their note with almost no shared word, the note that answers them
/// and the worst rank accepted. Lexical ranking cannot tell "dev machine" from "developer
/// account" here; the optional vector lane exists for this kind of question.
const PARAPHRASED: &[(&str, &str, usize)] = &[(
    "current hardware setup of my dev machine",
    "Devices/workstation/workstation.md",
    4,
)];

/// Questions no note answers. A correct search returns nothing for them.
const NO_ANSWER: &[&str] = &[
    "kubernetes ingress certificate renewal",
    "how to bake sourdough bread",
];

#[test]
fn every_known_answer_ranks_first() {
    let fx = Fx::search_fixture();
    let mut misses = Vec::new();
    for (question, expected) in KNOWN_ANSWERS {
        let found = paths(&fx.search(&req(question, 5)));
        let rank = found.iter().position(|p| p == expected).map(|i| i + 1);
        if rank != Some(1) {
            misses.push(format!(
                "{question:?}: expected {expected} first, rank {rank:?}, got {found:?}"
            ));
        }
    }
    println!(
        "known answers ranked first: {} of {}",
        KNOWN_ANSWERS.len() - misses.len(),
        KNOWN_ANSWERS.len()
    );
    assert!(misses.is_empty(), "{}", misses.join("\n"));
}

#[test]
fn paraphrased_questions_stay_within_their_recorded_rank() {
    let fx = Fx::search_fixture();
    for (question, expected, worst) in PARAPHRASED {
        let found = paths(&fx.search(&req(question, 5)));
        let rank = found.iter().position(|p| p == expected).map(|i| i + 1);
        println!("paraphrased {question:?}: rank {rank:?} (accepted up to {worst})");
        assert!(
            rank.is_some_and(|r| r <= *worst),
            "{question:?}: expected {expected} within rank {worst}, got {found:?}"
        );
    }
}

#[test]
fn questions_without_an_answer_return_nothing() {
    let fx = Fx::search_fixture();
    for question in NO_ANSWER {
        let found = paths(&fx.search(&req(question, 5)));
        assert!(found.is_empty(), "{question:?} returned {found:?}");
    }
}
