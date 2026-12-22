//! The map of a long document: ahead of a full pull's text, and alone in map mode.

mod support;

use std::fs;

use sb_core::documents::{self, Code};
use sb_core::vault::{Vault, revision};
use sb_search::pull::{
    MAP_MIN_CHARS, MAX_BATCH_BYTES, MAX_MAP_BREADCRUMB_CHARS, MAX_MAP_HEADINGS,
    MAX_MAP_PREVIEW_CHARS, NoteMap, pull_notes_with, pull_with, sections,
};
use sb_search::{
    PullBatchItem, PullOutcome, PullRefusal, PullRequest, Pulled, pull_note, pull_notes,
};
use support::Fx;
use tempfile::TempDir;

const RELAY: &str = "Notes/relay-service.md";
const LEAD: &str = "The relay service forwards jobs between the queue and the workers.";
/// Hangul syllables, escaped: the repository keeps Hangul in one fixture alone.
const HANGUL: &str = "\u{d55c}\u{ae00}";

/// A plain directory read as a Vault, with no index and no Git.
struct Dir {
    dir: TempDir,
}

impl Dir {
    fn new(notes: &[(&str, &str)]) -> Dir {
        let dir = TempDir::new().unwrap();
        for (path, text) in notes {
            let file = dir.path().join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }
        Dir { dir }
    }

    fn vault(&self) -> Vault {
        Vault::open(&self.dir.path().canonicalize().unwrap()).unwrap()
    }

    fn pull(&self, req: PullRequest) -> PullOutcome {
        pull_with(&self.vault(), None, &req).unwrap()
    }
}

fn pulled(outcome: PullOutcome) -> Pulled {
    match outcome {
        PullOutcome::Pulled(p) => p,
        PullOutcome::Refused(r) => panic!("refused: {r:?}"),
    }
}

fn refused(outcome: PullOutcome) -> PullRefusal {
    match outcome {
        PullOutcome::Refused(r) => r,
        PullOutcome::Pulled(p) => panic!("pulled: {p:?}"),
    }
}

fn full(path: &str) -> PullRequest {
    PullRequest {
        path: path.to_owned(),
        ..PullRequest::default()
    }
}

fn map(path: &str) -> PullRequest {
    PullRequest {
        map: true,
        ..full(path)
    }
}

fn map_of(path: &str, lines: (usize, usize)) -> PullRequest {
    PullRequest {
        lines: Some(lines),
        ..map(path)
    }
}

fn section(path: &str, breadcrumb: &str) -> PullRequest {
    PullRequest {
        section: Some(breadcrumb.to_owned()),
        ..full(path)
    }
}

fn lines(path: &str, span: (usize, usize)) -> PullRequest {
    PullRequest {
        lines: Some(span),
        ..full(path)
    }
}

fn the_map(p: &Pulled) -> &NoteMap {
    p.map.as_ref().expect("a map")
}

fn spans(map: &NoteMap) -> Vec<(&str, usize, usize, usize)> {
    map.headings
        .iter()
        .map(|h| (h.breadcrumb.as_str(), h.level, h.start_line, h.end_line))
        .collect()
}

/// A note longer than `MAP_MIN_CHARS`: a lead, a current-state section, repeated headings and a
/// code fence whose lines look like headings. `front` goes ahead of the title.
fn relay(front: &str) -> String {
    let mut text = format!(
        "{front}# Relay Service\n\n{LEAD}\n\n## Current State\n\n\
         Version 4 runs in production with {HANGUL} queue names.\n\
         The next change is the retry budget.\n\n\
         ## Server\n\n### Setup\n\nInstall the server.\n\n\
         ```sh\n# not a heading\n## Also Not A Heading\n```\n\n\
         ## Client\n\n### Setup\n\nInstall the client.\n\n## Notes\n\n"
    );
    for i in 0..200 {
        text.push_str(&format!(
            "Line {i:03} of the filler body keeps the note long.\n"
        ));
    }
    assert!(text.chars().count() > MAP_MIN_CHARS);
    text
}

/// A titled note of exactly `chars` characters, filled with `fill`.
fn sized(chars: usize, fill: char) -> String {
    let head = "# Sized\n\nA lead.\n\n";
    let mut text = head.to_owned();
    text.extend(std::iter::repeat_n(fill, chars - head.chars().count() - 1));
    text.push('\n');
    assert_eq!(text.chars().count(), chars);
    text
}

#[test]
fn a_disputed_fence_cannot_turn_an_example_into_live_evidence() {
    // CommonMark sees the indented closer and opens a second ordinary fence.
    // A left-margin-only scanner would see the last fence as a declaration.
    let text = "# Relay\n\nExamples.\n\n```text\n  ```\n```\n```sb-evidence\n\
                {\"key\":\"relay.port\",\"value\":\"443\",\"source\":\"Spec\",\"valid_from\":\"2024-01-01\"}\n```\n";
    let reading = documents::parse(RELAY, text.as_bytes()).unwrap();
    let documents::Reading::Rejected(rejected) = reading else {
        panic!("the code boundaries disagree");
    };
    assert!(
        rejected
            .problems
            .iter()
            .any(|p| p.code == Code::StructureForm)
    );
    let dir = Dir::new(&[(RELAY, text)]);
    assert!(the_map(&pulled(dir.pull(map(RELAY)))).within_note.is_none());
    assert_eq!(pulled(dir.pull(full(RELAY))).text, text);
}

#[test]
fn maps_do_not_present_a_log_or_a_finished_slice_as_current() {
    let log = "System/logs/2024-05-13-change.md";
    let slice = "Projects/acme-api/plans/search-index/slices/tokenizer.md";
    let note = "# Relay\n\nRelay decision.\n\n```sb-evidence\n\
        {\"key\":\"relay.port\",\"value\":\"443\",\"source\":\"Spec\",\"valid_from\":\"2024-01-01\"}\n```\n";
    let completed = format!("---\nstate: completed\n---\n{note}");
    let dir = Dir::new(&[(log, note), (slice, &completed)]);
    for path in [log, slice] {
        let pulled = pulled(dir.pull(map(path)));
        let picture = the_map(&pulled).within_note.as_ref().unwrap();
        assert_eq!(
            picture.records[0].state,
            sb_core::timeline::State::Historical
        );
    }
}

#[test]
fn a_long_full_pull_carries_its_map_ahead_of_the_exact_text() {
    let text = relay("---\ntags: [synthetic]\n---\n");
    let dir = Dir::new(&[(RELAY, &text)]);
    let p = pulled(dir.pull(full(RELAY)));
    assert_eq!(p.mode, "full");
    assert_eq!(p.text, text, "the text is the document, byte for byte");
    assert_eq!(p.revision, revision(text.as_bytes()));
    assert!(!p.truncated && p.outbound_links.is_some() && p.inbound_links.is_some());
    let last = text.lines().count();
    assert_eq!((p.start_line, p.end_line), (1, last));

    let m = the_map(&p);
    assert_eq!(m.total_lines, last);
    assert_eq!(m.total_chars, text.chars().count());
    assert_eq!(
        spans(m),
        [
            ("Relay Service", 1, 4, last),
            ("Relay Service > Current State", 2, 8, 11),
            ("Relay Service > Server", 2, 13, 22),
            ("Relay Service > Server > Setup", 3, 15, 22),
            ("Relay Service > Client", 2, 24, 28),
            ("Relay Service > Client > Setup", 3, 26, 28),
            ("Relay Service > Notes", 2, 30, last),
        ]
    );
    assert_eq!(m.total_headings, 7);
    assert!(!m.truncated && m.headings.iter().all(|h| !h.shortened));
    assert_eq!(
        (m.max_level, m.next_line, &m.next_step),
        (None, None, &None)
    );

    // The previews are copied from the document and name the lines they come from.
    let [lead, current] = m.previews.as_slice() else {
        panic!("two previews: {:?}", m.previews);
    };
    assert_eq!((lead.kind, lead.text.as_str()), ("lead", LEAD));
    assert_eq!((lead.start_line, lead.end_line), (6, 6));
    assert!(lead.breadcrumb.is_none() && !lead.truncated);
    assert_eq!(current.kind, "section");
    assert_eq!(
        current.breadcrumb.as_deref(),
        Some("Relay Service > Current State")
    );
    assert_eq!(
        current.text,
        format!(
            "Version 4 runs in production with {HANGUL} queue names.\n\
             The next change is the retry budget."
        )
    );
    assert_eq!((current.start_line, current.end_line), (8, 11));
    assert!(!current.truncated && text.contains(&current.text));

    // Every listed heading pulls by its breadcrumb and by its lines, to the same text.
    for h in &m.headings {
        let by_name = pulled(dir.pull(section(RELAY, &h.breadcrumb)));
        let by_lines = pulled(dir.pull(lines(RELAY, (h.start_line, h.end_line))));
        assert_eq!(
            (by_name.start_line, by_name.end_line),
            (h.start_line, h.end_line)
        );
        assert_eq!(by_name.text, by_lines.text);
        assert!(by_name.text.starts_with(&"#".repeat(h.level)));
        assert!(by_name.map.is_none() && by_lines.map.is_none());
    }
    let server = pulled(dir.pull(section(RELAY, "Server")));
    assert!(
        server
            .text
            .contains("```sh\n# not a heading\n## Also Not A Heading\n```")
    );
    assert_eq!(pulled(dir.pull(section(RELAY, "frontmatter"))).end_line, 3);

    // The map is serialized ahead of the text.
    let json = serde_json::to_string(&p).unwrap();
    assert!(json.find("\"map\":").unwrap() < json.find("\"text\":").unwrap());
    let value = serde_json::to_value(&p).unwrap();
    assert_eq!(value["map"]["headings"][1]["start_line"], 8);
    assert!(value["map"].get("next_step").is_none());
    assert!(value["map"]["headings"][1].get("shortened").is_none());
}

#[test]
fn the_map_starts_above_eight_thousand_characters_not_bytes() {
    let at = sized(MAP_MIN_CHARS, 'x');
    let over = sized(MAP_MIN_CHARS + 1, 'x');
    let wide = sized(MAP_MIN_CHARS, '\u{d55c}');
    let wide_over = sized(MAP_MIN_CHARS + 1, '\u{d55c}');
    let dir = Dir::new(&[
        ("Notes/at.md", &at),
        ("Notes/over.md", &over),
        ("Notes/wide.md", &wide),
        ("Notes/wide-over.md", &wide_over),
    ]);
    for (path, text) in [("Notes/at.md", &at), ("Notes/wide.md", &wide)] {
        let p = pulled(dir.pull(full(path)));
        assert_eq!(&p.text, text);
        assert!(p.map.is_none(), "{path}");
        let value = serde_json::to_value(&p).unwrap();
        assert!(value.get("map").is_none(), "{path}");
        assert_eq!(value["mode"], "full");
    }
    for (path, text) in [("Notes/over.md", &over), ("Notes/wide-over.md", &wide_over)] {
        let p = pulled(dir.pull(full(path)));
        assert_eq!(&p.text, text);
        let m = the_map(&p);
        assert_eq!(m.total_chars, MAP_MIN_CHARS + 1, "{path}");
        assert_eq!(spans(m), [("Sized", 1, 1, 5)]);
        assert_eq!(m.previews[0].text, "A lead.");
    }
}

#[test]
fn a_map_pull_returns_no_text_and_checks_the_revision() {
    let small = "# Small\n\nA lead.\n\n## map\n\nA real heading named map.\n\n## Status\n\nFine.\n";
    let dir = Dir::new(&[("Notes/small.md", small), ("Notes/bare.md", "Just text.\n")]);
    let p = pulled(dir.pull(map("Notes/small.md")));
    assert_eq!((p.mode, p.text.as_str()), ("map", ""));
    assert_eq!((p.start_line, p.end_line), (1, 11));
    assert_eq!(p.revision, revision(small.as_bytes()));
    assert!(!p.truncated && !p.partial_line && p.breadcrumb.is_none());
    assert!(p.outbound_links.is_none() && p.inbound_links.is_none());
    let m = the_map(&p);
    assert_eq!((m.total_lines, m.total_chars), (11, small.chars().count()));
    assert_eq!(
        spans(m),
        [
            ("Small", 1, 1, 11),
            ("Small > map", 2, 5, 7),
            ("Small > Status", 2, 9, 11),
        ]
    );
    let kinds: Vec<(&str, &str)> = m
        .previews
        .iter()
        .map(|v| (v.kind, v.text.as_str()))
        .collect();
    assert_eq!(kinds, [("lead", "A lead."), ("section", "Fine.")]);
    let value = serde_json::to_value(&p).unwrap();
    assert_eq!(
        (&value["mode"], &value["text"]),
        (&"map".into(), &"".into())
    );

    // The selector hides no heading: a section named `map` still pulls as a section.
    let real = pulled(dir.pull(section("Notes/small.md", "map")));
    assert_eq!(
        (real.mode, real.text.as_str()),
        ("section", "## map\n\nA real heading named map.")
    );

    // The revision is checked before the map is built.
    let current = PullRequest {
        revision: Some(p.revision.clone()),
        ..map("Notes/small.md")
    };
    assert_eq!(pulled(dir.pull(current)), p);
    let stale = refused(dir.pull(PullRequest {
        revision: Some("0".repeat(64)),
        ..map("Notes/small.md")
    }));
    assert_eq!(stale.code, "stale");
    assert_eq!(stale.revision.as_deref(), Some(p.revision.as_str()));
    assert_eq!(stale.sections.len(), 3);
    assert_eq!(
        refused(dir.pull(map("Notes/absent.md"))).code,
        "source_not_found"
    );

    // A line span lists the headings that start in it, without the previews.
    let part = pulled(dir.pull(map_of("Notes/small.md", (1, 6))));
    assert_eq!((part.mode, part.start_line, part.end_line), ("map", 1, 6));
    let m = the_map(&part);
    assert_eq!(spans(m), [("Small", 1, 1, 11), ("Small > map", 2, 5, 7)]);
    assert!(m.previews.is_empty() && part.text.is_empty());
    assert_eq!((m.total_headings, m.total_lines), (2, 11));
    for (span, wanted) in [
        ((12, 14), "outside 1:11"),
        ((0, 1), "start_line"),
        ((4, 3), "end_line"),
    ] {
        let err = pull_with(&dir.vault(), None, &map_of("Notes/small.md", span)).unwrap_err();
        assert_eq!(err.code(), "invalid_request", "{span:?}");
        assert!(err.to_string().contains(wanted), "{span:?}: {err}");
    }
    // A span past the end maps the lines there are and says so.
    let past = pulled(dir.pull(map_of("Notes/small.md", (1, 12))));
    assert_eq!((past.start_line, past.end_line), (1, 11));
    assert!(past.note.unwrap().contains("ends at line 11"));
    // A real section still takes no line span.
    let both = PullRequest {
        lines: Some((1, 2)),
        ..section("Notes/small.md", "map")
    };
    assert_eq!(
        pull_with(&dir.vault(), None, &both).unwrap_err().code(),
        "invalid_request"
    );

    // A document without a title or a heading maps to its size alone.
    let bare = pulled(dir.pull(map("Notes/bare.md")));
    let m = the_map(&bare);
    assert_eq!((m.total_lines, m.total_headings), (1, 0));
    assert!(m.headings.is_empty() && m.previews.is_empty() && !m.truncated);
}

#[test]
fn an_author_can_mark_an_overview_without_claiming_anything_is_current() {
    let note = "# Relay\n\nRead the instructions.\n\n## Status\n\nEarlier report.\n\n\
                ## Route\n\n<!-- sb-overview -->\n\nRead the signed specification.\n";
    let dir = Dir::new(&[(RELAY, note)]);
    let answer = pulled(dir.pull(map(RELAY)));
    let navigation = the_map(&answer);
    assert!(navigation.within_note.is_none());
    let overview = &navigation.previews[1];
    assert_eq!(overview.kind, "section");
    assert_eq!(overview.breadcrumb.as_deref(), Some("Relay > Route"));
    assert_eq!(overview.text, "Read the signed specification.");
    assert_eq!((overview.start_line, overview.end_line), (9, 13));
}

#[test]
fn a_deep_outline_is_cut_by_level_and_a_span_map_opens_one_section() {
    let mut text = "# Deep\n\nA lead.\n".to_owned();
    for part in 1..=3 {
        text.push_str(&format!("\n## Part {part}\n\nAbout part {part}.\n"));
        for step in 1..=20 {
            text.push_str(&format!("\n### Step {step}\n\nDo step {step}.\n"));
        }
    }
    let dir = Dir::new(&[("Notes/deep.md", &text)]);
    let p = pulled(dir.pull(map("Notes/deep.md")));
    let m = the_map(&p);
    assert_eq!((m.total_headings, m.headings.len()), (64, 4));
    assert!(m.truncated);
    assert_eq!((m.max_level, m.next_line), (Some(2), None));
    assert!(m.next_step.as_deref().unwrap().contains("below level 2"));
    let names: Vec<&str> = m.headings.iter().map(|h| h.breadcrumb.as_str()).collect();
    assert_eq!(
        names,
        ["Deep", "Deep > Part 1", "Deep > Part 2", "Deep > Part 3"]
    );
    // The listed spans cover the document; the map of one of them lists what is inside it.
    assert_eq!(m.headings[0].end_line, m.total_lines);
    let second = &m.headings[2];
    let inside = pulled(dir.pull(map_of(
        "Notes/deep.md",
        (second.start_line, second.end_line),
    )));
    let im = the_map(&inside);
    assert_eq!((im.total_headings, im.headings.len()), (21, 21));
    assert!(!im.truncated && im.next_step.is_none() && im.max_level.is_none());
    assert_eq!(im.headings[0].breadcrumb, "Deep > Part 2");
    assert_eq!(im.headings[20].breadcrumb, "Deep > Part 2 > Step 20");
    // The repeated `Step` headings stay apart by their lines.
    let step = &im.headings[7];
    assert_eq!(
        pulled(dir.pull(lines("Notes/deep.md", (step.start_line, step.end_line)))).text,
        "### Step 7\n\nDo step 7."
    );
    assert_eq!(
        refused(dir.pull(section("Notes/deep.md", "Step 7"))).code,
        "ambiguous_section"
    );
}

#[test]
fn a_flat_outline_stops_at_thirty_headings_and_continues_from_next_line() {
    let mut text = "# Flat\n\nA lead.\n".to_owned();
    for part in 1..=45 {
        text.push_str(&format!("\n## Part {part}\n\nAbout part {part}.\n"));
    }
    let dir = Dir::new(&[("Notes/flat.md", &text)]);
    let all = sections(&text);
    assert_eq!(all.len(), 46);

    let first = pulled(dir.pull(map("Notes/flat.md")));
    let m = the_map(&first);
    assert_eq!((m.total_headings, m.headings.len()), (46, MAX_MAP_HEADINGS));
    assert!(m.truncated);
    // The title alone fits by level, so the list runs in document order instead.
    assert_eq!(m.max_level, None);
    let next = m.next_line.expect("a line to continue from");
    assert_eq!(next, all[30].start_line as usize);
    let step = m.next_step.as_deref().unwrap();
    assert!(step.starts_with("30 of 46 headings are listed."), "{step}");
    assert!(
        step.contains(&format!("lines {next}:{}", m.total_lines)),
        "{step}"
    );

    let rest = pulled(dir.pull(map_of("Notes/flat.md", (next, m.total_lines))));
    let rm = the_map(&rest);
    assert_eq!((rm.total_headings, rm.headings.len()), (16, 16));
    assert!(!rm.truncated && rm.next_line.is_none() && rm.next_step.is_none());

    // The two maps together are every section, each once, with its exact span.
    let listed: Vec<(String, i64, i64)> = m
        .headings
        .iter()
        .chain(&rm.headings)
        .map(|h| (h.breadcrumb.clone(), h.start_line as i64, h.end_line as i64))
        .collect();
    let wanted: Vec<(String, i64, i64)> = all
        .iter()
        .map(|s| (s.breadcrumb.clone(), s.start_line, s.end_line))
        .collect();
    assert_eq!(listed, wanted);

    // Too many headings at two levels: the shallower one is listed first, then continued.
    let mut wide = "# Wide\n\nA lead.\n".to_owned();
    for part in 1..=40 {
        wide.push_str(&format!("\n## Part {part}\n\n### Detail\n\nText.\n"));
    }
    let dir = Dir::new(&[("Notes/wide.md", &wide)]);
    let p = pulled(dir.pull(map("Notes/wide.md")));
    let m = the_map(&p);
    assert_eq!((m.total_headings, m.headings.len()), (81, MAX_MAP_HEADINGS));
    assert_eq!(m.max_level, Some(2));
    assert!(m.headings.iter().all(|h| h.level <= 2));
    let next = m.next_line.unwrap();
    let step = m.next_step.as_deref().unwrap();
    assert!(
        step.contains("30 of 81") && step.contains("below level 2"),
        "{step}"
    );
    let rest = pulled(dir.pull(map_of("Notes/wide.md", (next, m.total_lines))));
    let rm = the_map(&rest);
    assert_eq!((rm.total_headings, rm.headings.len()), (22, 22));
    assert_eq!(rm.headings[0].breadcrumb, "Wide > Part 30");
    assert_eq!(rm.headings[1].breadcrumb, "Wide > Part 30 > Detail");
}

#[test]
fn long_breadcrumbs_and_previews_are_bounded_on_character_boundaries() {
    let title = "\u{d55c}".repeat(110);
    let long_heading = "\u{ae00}".repeat(130);
    let lead = "\u{d55c}".repeat(400);
    let state_line = format!("{} state.", "\u{ae00}".repeat(50));
    let state = format!("{state_line}\r\n").repeat(10);
    let text = format!(
        "# {title}\r\n\r\n{lead}\r\n\r\n## current state\r\n\r\n{state}\r\n\
         ## Part\r\n\r\n### Step\r\n\r\nOne.\r\n\r\n## {long_heading}\r\n\r\nTwo.\r\n"
    );
    let dir = Dir::new(&[("Notes/wide.md", &text)]);
    let p = pulled(dir.pull(map("Notes/wide.md")));
    let m = the_map(&p);
    assert_eq!(m.total_lines, text.lines().count());
    for h in &m.headings {
        assert!(h.breadcrumb.chars().count() <= MAX_MAP_BREADCRUMB_CHARS);
    }
    let shown: Vec<(&str, bool)> = m
        .headings
        .iter()
        .map(|h| (h.breadcrumb.as_str(), h.shortened))
        .collect();
    let part = format!("{title} > Part");
    let cut_heading = "\u{ae00}".repeat(MAX_MAP_BREADCRUMB_CHARS);
    assert_eq!(
        shown,
        [
            (title.as_str(), false),
            ("current state", true),
            (part.as_str(), false),
            ("Part > Step", true),
            (cut_heading.as_str(), true),
        ]
    );
    // A shortened breadcrumb that kept whole parts is still a section selector, and every
    // entry's lines are those of the whole breadcrumb.
    let step = &m.headings[3];
    let by_name = pulled(dir.pull(section("Notes/wide.md", &step.breadcrumb)));
    assert_eq!(
        (by_name.start_line, by_name.end_line),
        (step.start_line, step.end_line)
    );
    assert_eq!(by_name.text, "### Step\r\n\r\nOne.\r");
    let spans: Vec<(i64, i64)> = m
        .headings
        .iter()
        .map(|h| (h.start_line as i64, h.end_line as i64))
        .collect();
    let wanted: Vec<(i64, i64)> = sections(&text)
        .iter()
        .map(|s| (s.start_line, s.end_line))
        .collect();
    assert_eq!(spans, wanted);

    let [lead_preview, current] = m.previews.as_slice() else {
        panic!("two previews: {:?}", m.previews);
    };
    // One line longer than the bound is cut inside it, on a character boundary.
    assert_eq!(lead_preview.text, "\u{d55c}".repeat(MAX_MAP_PREVIEW_CHARS));
    assert!(lead_preview.truncated);
    assert_eq!((lead_preview.start_line, lead_preview.end_line), (3, 3));
    // Several lines are cut after the last whole one that fits.
    assert_eq!(current.kind, "section");
    assert_eq!(current.breadcrumb.as_deref(), Some("current state"));
    assert!(current.truncated);
    assert!(current.text.chars().count() <= MAX_MAP_PREVIEW_CHARS);
    assert_eq!(
        current.text,
        [state_line.as_str(); 5].join("\r\n"),
        "whole lines of the section"
    );
    assert_eq!((current.start_line, current.end_line), (5, 16));
}

fn item(item: &PullBatchItem) -> Result<&Pulled, &PullRefusal> {
    match item {
        PullBatchItem::Ok(p) => Ok(p),
        PullBatchItem::Refused(r) => Err(r),
    }
}

#[test]
fn a_batch_repeats_maps_beside_text_and_keeps_the_text_budget() {
    let text = relay("");
    let small = "# Small\n\nA lead.\n\n## Body\n\nText.\n";
    // Two notes whose line breaks let the first and a whole-line cut of the second fill the
    // batch's text budget to the byte.
    let big = |name: &str| {
        format!(
            "# {name}\n\nA lead.\n\n## Body\n\n{}\n{}",
            "z".repeat(40),
            format!("{}\n", "y".repeat(99)).repeat(400)
        )
    };
    let (big_a, big_b) = (big("Big A"), big("Big B"));
    let dir = Dir::new(&[
        (RELAY, &text),
        ("Notes/small.md", small),
        ("Notes/big-a.md", &big_a),
        ("Notes/big-b.md", &big_b),
    ]);
    let rev = revision(text.as_bytes());
    let batch = pull_notes_with(
        &dir.vault(),
        None,
        &[
            map(RELAY),
            full(RELAY),
            PullRequest {
                revision: Some(rev.clone()),
                ..map(RELAY)
            },
            section(RELAY, "Client > Setup"),
            map("Notes/small.md"),
            map("Notes/absent.md"),
            PullRequest {
                revision: Some("0".repeat(64)),
                ..map(RELAY)
            },
            map_of(RELAY, (10, 19)),
            map_of(RELAY, (99_999, 100_000)),
        ],
    )
    .unwrap();
    assert!(!batch.truncated);
    let got: Vec<Result<&Pulled, &PullRefusal>> = batch.results.iter().map(item).collect();
    let alone = got[0].unwrap();
    assert_eq!((alone.mode, alone.text.as_str()), ("map", ""));
    let whole = got[1].unwrap();
    assert_eq!((whole.mode, &whole.text), ("full", &text));
    assert_eq!(whole.map, alone.map, "the same map beside the text");
    assert_eq!(got[2].unwrap(), alone, "a repeated map is the same answer");
    let setup = got[3].unwrap();
    assert_eq!((setup.mode, setup.map.as_ref()), ("section", None));
    assert_eq!(setup.text, "### Setup\n\nInstall the client.");
    assert_eq!(the_map(got[4].unwrap()).headings.len(), 2);
    assert_eq!(got[5].unwrap_err().code, "source_not_found");
    let stale = got[6].unwrap_err();
    assert_eq!(
        (stale.code, stale.revision.as_deref()),
        ("stale", Some(rev.as_str()))
    );
    assert_eq!(
        spans(the_map(got[7].unwrap())),
        [
            ("Relay Service > Server", 2, 10, 19),
            ("Relay Service > Server > Setup", 3, 12, 19),
        ]
    );
    assert_eq!(got[8].unwrap_err().code, "lines_out_of_range");

    // A map costs none of the text budget: it still answers once the budget is spent, and the
    // text items are cut and refused exactly as without it.
    let batch = pull_notes_with(
        &dir.vault(),
        None,
        &[
            full("Notes/big-a.md"),
            full("Notes/big-b.md"),
            map("Notes/big-b.md"),
            full("Notes/big-a.md"),
            map("Notes/big-a.md"),
        ],
    )
    .unwrap();
    assert!(batch.truncated);
    let got: Vec<Result<&Pulled, &PullRefusal>> = batch.results.iter().map(item).collect();
    let a = got[0].unwrap();
    assert_eq!(&a.text, &big_a);
    let b = got[1].unwrap();
    // The second text is cut after its last whole line within what the first left.
    let room = MAX_BATCH_BYTES - big_a.len();
    let cut = big_b[..room].rfind('\n').unwrap() + 1;
    assert!(b.truncated && !b.partial_line);
    assert_eq!(b.text, big_b[..cut]);
    assert_eq!(a.text.len() + b.text.len(), MAX_BATCH_BYTES);
    // The cut item's map still covers the whole document, past the text it returned.
    let bm = the_map(b);
    assert_eq!(bm.total_lines, big_b.lines().count());
    assert!(b.end_line < bm.total_lines);
    assert_eq!(bm.headings[1].end_line, bm.total_lines);
    assert_eq!(got[2].unwrap().map, b.map);
    assert_eq!(got[2].unwrap().text, "");
    assert_eq!(got[3].unwrap_err().code, "budget_exceeded");
    assert_eq!(got[4].unwrap().map, a.map);
}

/// Through the live view of an indexed Git Vault: the committed flag and the links stay, and
/// a short note's payload has no map.
#[test]
fn the_live_pull_maps_a_committed_long_note() {
    let text = relay("");
    let fx = Fx::new(&[(RELAY, text.clone())]);
    let p = pulled(pull_note(&fx.options(), &full(RELAY)).unwrap());
    assert_eq!((p.mode, &p.text), ("full", &text));
    assert!(p.committed && p.outbound_links.is_some());
    let m = the_map(&p).clone();
    assert_eq!(m.headings.len(), 7);
    assert_eq!(m.previews[0].text, LEAD);

    let alone = pulled(pull_note(&fx.options(), &map(RELAY)).unwrap());
    assert_eq!((alone.mode, alone.text.as_str()), ("map", ""));
    assert!(alone.committed && alone.outbound_links.is_none());
    assert_eq!(alone.map.as_ref(), Some(&m));
    assert_eq!(alone.revision, p.revision);

    let batch = pull_notes(&fx.options(), &[map(RELAY), full(RELAY), map(RELAY)]).unwrap();
    let got: Vec<&Pulled> = batch.results.iter().map(|i| item(i).unwrap()).collect();
    assert_eq!((got[0], got[2]), (&alone, &alone));
    assert_eq!(got[1].map.as_ref(), Some(&m));
    assert_eq!(got[1].text, text);

    // An uncommitted edit moves the revision: the old one refuses, the live map follows.
    let edited = text.replace("## Client", "## Clients");
    fx.edit(RELAY, &edited);
    let stale = refused(
        pull_note(
            &fx.options(),
            &PullRequest {
                revision: Some(p.revision.clone()),
                ..map(RELAY)
            },
        )
        .unwrap(),
    );
    assert_eq!(stale.code, "stale");
    let live = pulled(pull_note(&fx.options(), &map(RELAY)).unwrap());
    assert!(!live.committed);
    assert_eq!(
        the_map(&live).headings[4].breadcrumb,
        "Relay Service > Clients"
    );

    let short = pulled(pull_note(&fx.options(), &full("Notes/search-glossary.md")).unwrap());
    assert!(short.map.is_none());
    assert!(serde_json::to_value(&short).unwrap().get("map").is_none());
}
