# UTF-8 Neutrality Fixture

Compact cases proving the core stays UTF-8-neutral: non-English prose round-trips byte for byte, while disallowed invisible spaces and NFD paths are refused.

## Body Round-Trip

오늘은 sqlite에서 검색엔진 색인을 다시 만들었다. Καλημέρα κόσμε. こんにちは世界. Grüße aus München 🙂.

## Quoted Text

> "기억은 영어로, 대화는 한국어로." A quoted line kept verbatim inside English memory.

## Cases

```json
{
  "schema": 1,
  "round_trip_sections": ["Body Round-Trip", "Quoted Text"],
  "nfc_path": "Life/일기.md",
  "nfd_path_escaped": "Life/\u110b\u1175\u11af\u1100\u1175.md",
  "prefix_search": [
    {"query": "검색*", "expect_hit": true, "why": "non-ASCII prefix of at least 2 scalar values"},
    {"query": "sqlite*", "expect_hit": true, "why": "ASCII prefix reaches a mixed-script token"},
    {"query": "검색", "expect_hit": false, "why": "without the prefix lane the whole token must match"}
  ],
  "rejected_characters": [
    {"codepoint": "U+00A0", "sample": "machine\u00a0syntax"},
    {"codepoint": "U+3000", "sample": "machine\u3000syntax"}
  ]
}
```
