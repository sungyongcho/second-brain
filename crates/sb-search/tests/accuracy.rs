//! Known-answer accuracy over the synthetic corpus: natural questions, each with the one note that
//! answers it. The ranking tests check one mechanism at a time; this one checks the outcome a
//! caller sees, with the default build (BM25 lanes and the link graph, no vectors).
//!
//! The questions are phrased the way a person or an agent asks, not as keyword lists, and several
//! avoid the words of the note's title. [`KNOWN_ANSWERS`] must rank their note first.
//! [`PARAPHRASED`] holds the questions the lexical lanes are known to rank lower, with the rank
//! they reach today: they stay in the file as the measure of that limit. Add a question when a
//! real one misses; never reword or drop one to make the numbers better.
//!
//! [`TOPICS`] has the shape a Vault takes with use: one note owns how a thing stands now, and a log
//! for every change of it repeats the same words. A question about the present must still find the
//! owner, and one about an event its log.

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

/// A thing that changed often: the note that owns its present state, with a title of its own and
/// one sentence on it, the words its logs keep repeating, and a question about the present.
struct Topic {
    slug: &'static str,
    owner: &'static str,
    title: &'static str,
    state: &'static str,
    words: &'static str,
    question: &'static str,
}

const TOPICS: &[Topic] = &[
    Topic {
        slug: "backup-window",
        owner: "Projects/acme-api/operations.md",
        title: "Operations",
        state: "The backup window opens at 02:30 and closes at 04:00.",
        words: "backup window",
        question: "when does the backup window open",
    },
    Topic {
        slug: "queue-timeout",
        owner: "Projects/acme-api/queues.md",
        title: "Queues",
        state: "The queue timeout is 45 seconds for every worker.",
        words: "queue timeout",
        question: "what is the queue timeout",
    },
    Topic {
        slug: "invoice-export",
        owner: "Projects/acme-api/billing.md",
        title: "Billing",
        state: "The invoice export writes one file per customer and month.",
        words: "invoice export format",
        question: "current invoice export format",
    },
    Topic {
        slug: "cache-size",
        owner: "Projects/acme-api/caching.md",
        title: "Caching",
        state: "The cache size limit is 512 MB on each node.",
        words: "cache size limit",
        question: "how large is the cache size limit",
    },
    Topic {
        slug: "release-branch",
        owner: "Projects/acme-api/releases.md",
        title: "Releases",
        state: "The release branch is cut from main every second Tuesday.",
        words: "release branch",
        question: "from where is the release branch cut",
    },
    Topic {
        slug: "alert-channel",
        owner: "Projects/acme-api/monitoring.md",
        title: "Monitoring",
        state: "The alert channel is the operations mailbox.",
        words: "alert channel",
        question: "which alert channel do we use",
    },
    Topic {
        slug: "retry-policy",
        owner: "Projects/acme-api/clients.md",
        title: "Clients",
        state: "The retry policy allows three attempts with a growing pause.",
        words: "retry policy",
        question: "what does the retry policy allow",
    },
    Topic {
        slug: "import-schedule",
        owner: "Projects/acme-api/imports.md",
        title: "Imports",
        state: "The import schedule runs each hour except at night.",
        words: "import schedule",
        question: "how often does the import schedule run",
    },
];

/// How many of [`TOPICS`] find their owner among the first five today. The one that misses asks in
/// words its note does not hold ("which", "we", "use"), which other notes do. Raise this when a
/// change finds more; a change that finds fewer fails.
const PRESENT_FOUND: usize = TOPICS.len() - 1;

/// How many logs changed each topic.
const CHANGES: usize = 6;

fn change_log(topic: &Topic, change: usize) -> String {
    format!(
        "Projects/acme-api/logs/2026-02-{:02}-{}-{change}.md",
        change + 10,
        topic.slug
    )
}

fn worn_vault() -> Fx {
    const EVENTS: [&str; CHANGES] = [
        "proposed",
        "tried",
        "raised",
        "lowered",
        "questioned",
        "confirmed",
    ];
    let mut docs: Vec<(String, String)> = Vec::new();
    for topic in TOPICS {
        docs.push((
            topic.owner.to_owned(),
            format!(
                "# {}\n\nHow this part of the service is set up.\n\n## Settings\n\n{}\n",
                topic.title, topic.state
            ),
        ));
        for (i, event) in EVENTS.iter().enumerate() {
            let words = topic.words;
            docs.push((
                change_log(topic, i),
                format!(
                    "# {words} {event}\n\nThe {words} was {event}: what the {words} is, when and \
                     how it opens, runs and is cut.\n\n## What Changed\n\nThe {words} was \
                     {event} after a discussion of the {words}.\n\n## Outcome\n\nThe {words} \
                     stays {event} until the next change.\n"
                ),
            ));
        }
    }
    let docs: Vec<(&str, String)> = docs.iter().map(|(p, t)| (p.as_str(), t.clone())).collect();
    Fx::new(&docs)
}

/// Six logs that say a thing's name more often than its owner does leave the owner among the first
/// five, and a question about one of the events still finds its log.
#[test]
fn the_document_that_owns_the_present_state_is_among_the_first_five() {
    let fx = worn_vault();
    let mut misses = Vec::new();
    for topic in TOPICS {
        let found = fx.search(&req(topic.question, 5));
        if !paths(&found).iter().any(|p| p == topic.owner) {
            misses.push(format!("{:?}: {:?}", topic.question, paths(&found)));
        }
        let dated = found.results.iter().filter(|h| h.dated.is_some()).count();
        assert!(dated <= 2, "{:?}: {:?}", topic.question, paths(&found));
        // Whoever asks for the logs gets them.
        let mut logs = req(topic.question, 5);
        logs.filters.role = Some("log".to_owned());
        assert_eq!(fx.search(&logs).results.len(), 5, "{:?}", topic.question);
    }
    println!(
        "present state found: {} of {}",
        TOPICS.len() - misses.len(),
        TOPICS.len()
    );
    assert_eq!(
        TOPICS.len() - misses.len(),
        PRESENT_FOUND,
        "{}",
        misses.join("\n")
    );
}

#[test]
fn a_question_about_an_event_finds_its_log() {
    let fx = worn_vault();
    for topic in TOPICS {
        for (change, event) in [(2, "raised"), (4, "questioned")] {
            let question = format!("why was the {} {event}", topic.words);
            let found = paths(&fx.search(&req(&question, 5)));
            assert_eq!(found[0], change_log(topic, change), "{question}: {found:?}");
        }
    }
}
