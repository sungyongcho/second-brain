//! Locks the parser strategy: the YAML event parser exposes anchors, aliases, tags
//! and character-indexed source spans (needed for strict frontmatter and in-place link rewrites),
//! and the CommonMark parser exposes byte offsets for structural cross-checks.

use pulldown_cmark::{Event as MdEvent, HeadingLevel, Parser as MdParser, Tag as MdTag};
use saphyr_parser::{Event, Parser, ScalarStyle};

fn events(yaml: &str) -> Vec<(Event<'_>, saphyr_parser::Span)> {
    Parser::new_from_str(yaml)
        .collect::<Result<Vec<_>, _>>()
        .expect("YAML parses")
}

#[test]
fn yaml_events_expose_anchors_aliases_and_tags() {
    let evs = events("base: &shared 1\nother: *shared\ntagged: !custom x\n");
    let anchored = evs
        .iter()
        .any(|(e, _)| matches!(e, Event::Scalar(v, _, id, _) if v == "1" && *id > 0));
    let alias = evs
        .iter()
        .any(|(e, _)| matches!(e, Event::Alias(id) if *id > 0));
    let tagged = evs
        .iter()
        .any(|(e, _)| matches!(e, Event::Scalar(v, _, _, Some(_)) if v == "x"));
    assert!(anchored && alias && tagged);
}

#[test]
fn yaml_scalar_spans_are_character_indexed_with_style() {
    let yaml = "title: caf\u{e9}\nlink: '[[Notes/reference]]'\n";
    let evs = events(yaml);
    let (_, span) = evs
        .iter()
        .find(|(e, _)| matches!(e, Event::Scalar(v, ScalarStyle::SingleQuoted, _, _) if v == "[[Notes/reference]]"))
        .expect("quoted link scalar");
    let chars: Vec<char> = yaml.chars().collect();
    let written: String = chars[span.start.index()..span.end.index()].iter().collect();
    assert_eq!(written, "'[[Notes/reference]]'");
    assert_eq!(span.start.line(), 2);
}

#[test]
fn yaml_duplicate_keys_are_visible_as_events() {
    let evs = events("verified: 2026-01-01\nverified: 2026-01-02\n");
    let keys = evs
        .iter()
        .filter(|(e, _)| matches!(e, Event::Scalar(v, ..) if v == "verified"))
        .count();
    assert_eq!(
        keys, 2,
        "the strict loader must see both keys to refuse them"
    );
}

#[test]
fn commonmark_offsets_locate_headings() {
    let text = "# Title\n\nLead.\n\n## Scope\n\nText.\n";
    let mut found = Vec::new();
    for (event, range) in MdParser::new(text).into_offset_iter() {
        if let MdEvent::Start(MdTag::Heading { level, .. }) = event {
            found.push((level, &text[range]));
        }
    }
    assert_eq!(
        found,
        vec![
            (HeadingLevel::H1, "# Title\n"),
            (HeadingLevel::H2, "## Scope\n")
        ]
    );
}
