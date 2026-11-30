//! HTML rendering: every dynamic string passes through [`escape`].

use sb_core::proposals::{Proposal, Tag};

use crate::status::StatusReport;

/// Escapes text for HTML element content and quoted attribute values.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// Percent-encodes a path segment.
pub fn encode_segment(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The shutdown notice rendered above the page content.
#[derive(Clone, Copy)]
pub enum Countdown {
    Disabled,
    Waiting,
    Closing(u64),
}

impl Countdown {
    fn notice(self) -> String {
        let (hidden, message, millis) = match self {
            Self::Disabled => return String::new(),
            Self::Waiting => (" hidden", String::new(), String::new()),
            Self::Closing(ms) => {
                let seconds = ms.div_ceil(1000);
                let message = match seconds {
                    0 => "The viewer has closed. You can close this page.".to_owned(),
                    1 => "Nothing waits for approval. The viewer closes in 1 second.".to_owned(),
                    _ => format!(
                        "Nothing waits for approval. The viewer closes in {seconds} seconds."
                    ),
                };
                ("", message, ms.to_string())
            }
        };
        format!(
            r#"<p id="viewer-countdown" class="notice" role="status" aria-live="polite" data-millis="{millis}"{hidden}>{message}</p>"#
        )
    }
}

fn page(title: &str, current: &str, body: &str, countdown: Countdown) -> String {
    let link = |href: &str, label: &str| {
        let here = if href == current {
            " aria-current=\"page\""
        } else {
            ""
        };
        format!("<a href=\"{href}\"{here}>{label}</a>")
    };
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"referrer\" content=\"same-origin\">\n<title>{title} - Second Brain</title>\n\
         <link rel=\"icon\" type=\"image/svg+xml\" href=\"/static/logo.svg\">\n\
         <link rel=\"stylesheet\" href=\"/static/app.css\">\n\
         <script src=\"/static/app.js\"></script>\n</head>\n<body>\n\
         <header class=\"bar\"><span class=\"name\">Second Brain</span><nav>{}{}</nav>\
         <span class=\"spacer\"></span>\
         <button type=\"button\" id=\"theme-toggle\" aria-label=\"Toggle light or dark theme\">Theme</button>\
         </header>\n<main>\n{notice}{body}\n</main>\n</body>\n</html>\n",
        link("/proposals", "Proposals"),
        link("/status", "Status"),
        title = escape(title),
        notice = countdown.notice(),
    )
}

fn age(now: f64, at: f64) -> String {
    let secs = (now - at).max(0.0) as u64;
    match secs {
        0..60 => format!("{secs}s ago"),
        60..3_600 => format!("{}m ago", secs / 60),
        3_600..86_400 => format!("{}h ago", secs / 3_600),
        _ => format!("{}d ago", secs / 86_400),
    }
}

fn diff_block(proposal: &Proposal) -> String {
    let Some(manifest) = &proposal.manifest else {
        return String::new();
    };
    let mut out = String::new();
    for file in manifest.files() {
        let kinds: String = file
            .kinds
            .iter()
            .map(|k| format!("<span>{}</span>", escape(k)))
            .collect();
        out.push_str(&format!(
            "<h3 class=\"mono\">{}</h3><div class=\"kinds\">{kinds}</div><pre class=\"diff diff-wrap\">",
            escape(&file.title)
        ));
        for line in &file.lines {
            let class = match line.tag {
                Tag::Header => "head",
                Tag::Hunk => "hunk",
                Tag::Added => "add",
                Tag::Removed => "del",
                Tag::Context => "ctx",
                Tag::NoNewline => "hunk",
            };
            out.push_str(&format!(
                "<span class=\"{class}\">{}</span>",
                escape(&line.unified())
            ));
        }
        out.push_str("</pre>");
    }
    out
}

pub fn proposal_url(p: &Proposal) -> String {
    format!("/proposals/{}", encode_segment(&p.request_id))
}

fn kinds(p: &Proposal) -> String {
    p.approvals
        .values()
        .flatten()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .map(|k| format!("<span>{}</span>", escape(k)))
        .collect()
}

pub struct Notice {
    pub ok: bool,
    pub message: String,
}

fn render_notice(notice: Option<&Notice>) -> String {
    let Some(n) = notice else {
        return String::new();
    };
    let class = if n.ok { "notice" } else { "error" };
    format!(
        r#"<p class="{class}" role="status">{}</p>"#,
        escape(&n.message)
    )
}

pub fn proposals_page(
    proposals: &[Proposal],
    now: f64,
    notice: Option<&Notice>,
    missing: bool,
    countdown: Countdown,
) -> String {
    let notice = render_notice(notice);
    let mut body = format!("<h1>Pending proposals</h1>{notice}");
    if missing {
        body.push_str(
            r#"<p class="error">That proposal is no longer pending or does not exist.</p>"#,
        );
    }
    if let Some(first) = proposals.first() {
        body.push_str(&format!(
            r#"<p><a href="{}">Review oldest proposal</a></p><ol>"#,
            proposal_url(first)
        ));
        for p in proposals {
            body.push_str(&format!(r#"<li><a href="{}">{}</a> &middot; {} &middot; {} &middot; {}<div class="kinds">{}</div></li>"#,
                proposal_url(p), escape(&p.request_id), escape(&p.request_reason), count(p.paths.len(), "path", "paths"), age(now,p.created_at), kinds(p)));
        }
        body.push_str("</ol>");
    } else {
        body.push_str(r#"<p class="notice">No proposal is waiting for review.</p>"#);
    }
    page("Proposals", "/proposals", &body, countdown)
}

pub fn proposal_page(
    queue: &[Proposal],
    index: usize,
    csrf: &str,
    now: f64,
    notice: Option<&Notice>,
    countdown: Countdown,
) -> String {
    let p = &queue[index];
    let notice = render_notice(notice);
    let mut body = format!(
        r#"<h1>Proposal {} of {}</h1>{notice}<nav><a href="/proposals">Back to proposals</a>"#,
        index + 1,
        queue.len()
    );
    for (neighbor, label) in [
        (index.checked_sub(1).and_then(|i| queue.get(i)), "Previous"),
        (queue.get(index + 1), "Next"),
    ] {
        if let Some(other) = neighbor {
            body.push_str(&format!(
                r#" &middot; <a href="{}">{label}</a>"#,
                proposal_url(other)
            ));
        }
    }
    body.push_str("</nav>");
    let diff = diff_block(p);
    let control = if !diff.is_empty() {
        r#"<button type="button" id="diff-toggle" aria-describedby="diff-mode" hidden>Scroll long lines</button><span id="diff-mode" hidden>Long lines wrap.</span>"#
    } else {
        ""
    };
    let kinds = kinds(p);
    let id = escape(&p.request_id);
    let action = encode_segment(&p.request_id);
    body.push_str(&format!(
        "<section class=\"card\"><h2 class=\"mono\">{id}</h2>\
             <p>{}</p>\
             <p class=\"meta\">Session <span class=\"mono\">{}</span> &middot; proposed {} \
             &middot; {} &middot; {}</p>\
             <div class=\"kinds\">{kinds}</div>{control}{diff}\
             <div class=\"actions\">\
             <form method=\"post\" action=\"/proposals/{action}/approve\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
             <button type=\"submit\" class=\"approve\">Approve</button></form>\
             <form method=\"post\" action=\"/proposals/{action}/reject\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
             <input type=\"text\" name=\"reason\" required maxlength=\"500\" \
             placeholder=\"Reason for rejecting\" aria-label=\"Reason for rejecting\">\
             <button type=\"submit\" class=\"reject\">Reject</button></form>\
             </div></section>",
        escape(&p.request_reason),
        escape(&p.session),
        age(now, p.created_at),
        count(p.paths.len(), "path", "paths"),
        count(p.rewrites, "inbound link rewrite", "inbound link rewrites"),
        csrf = escape(csrf),
    ));
    page("Proposals", "/proposals", &body, countdown)
}

/// A private page that could not be served.
pub fn result_page(title: &str, ok: bool, detail: &str, countdown: Countdown) -> String {
    let class = if ok { "notice" } else { "error" };
    page(
        title,
        "/proposals",
        &format!(
            "<h1>{}</h1><p class=\"{class}\">{}</p><p><a href=\"/proposals\">Back to proposals</a></p>",
            escape(title),
            escape(detail)
        ),
        countdown,
    )
}

fn table(head: &[&str], rows: Vec<Vec<String>>) -> String {
    let mut out = String::from("<table><thead><tr>");
    for h in head {
        out.push_str(&format!("<th>{}</th>", escape(h)));
    }
    out.push_str("</tr></thead><tbody>");
    for row in rows {
        out.push_str("<tr>");
        for cell in row {
            out.push_str(&format!("<td>{}</td>", escape(&cell)));
        }
        out.push_str("</tr>");
    }
    out.push_str("</tbody></table>");
    out
}

/// `/status`.
pub fn status_page(r: &StatusReport, countdown: Countdown) -> String {
    let mut body = String::from("<h1>Status</h1>");
    body.push_str(&format!(
        "<section class=\"card\"><p class=\"mono\">{}</p><p class=\"meta\">Branch {} at {} \
         &middot; index generation {}{} &middot; SQLite {} &middot; Git {}</p></section>",
        escape(&r.vault.path),
        escape(&r.vault.branch),
        escape(&r.vault.head.chars().take(12).collect::<String>()),
        r.index.index_generation,
        if r.index.index_stale { " (stale)" } else { "" },
        escape(&r.versions.sqlite),
        escape(&r.versions.git),
    ));
    body.push_str("<h2>Recent commits</h2>");
    body.push_str(&table(
        &["Commit", "Author", "Subject", "Approved"],
        r.recent_commits
            .iter()
            .map(|c| {
                vec![
                    c.short.clone(),
                    c.author.clone(),
                    c.subject.clone(),
                    c.approved.clone().unwrap_or_default(),
                ]
            })
            .collect(),
    ));
    if !r.approval_anomalies.is_empty() {
        body.push_str(&format!(
            "<p class=\"error\">Approval anomalies: {}</p>",
            escape(&r.approval_anomalies.join(", "))
        ));
    }
    if !r.recent_reasons.is_empty() {
        body.push_str(&format!(
            "<h2>Reasons given instead of a record ({} days)</h2>",
            crate::status::REASON_DAYS
        ));
        body.push_str(&table(
            &["When", "Repository", "Reason", "Commit"],
            r.recent_reasons
                .iter()
                .map(|reason| {
                    vec![
                        reason.when.clone(),
                        reason.repository.clone(),
                        reason.reason.clone(),
                        reason.commit.chars().take(12).collect(),
                    ]
                })
                .collect(),
        ));
    }
    body.push_str(&format!(
        "<h2>Activity</h2><p class=\"meta\">{} calls in the last 7 days, {} in the last 30 days{}</p>",
        r.usage.calls_7d,
        r.usage.calls_30d,
        if r.usage.dropped_events > 0 {
            format!(", {} dropped events", r.usage.dropped_events)
        } else {
            String::new()
        }
    ));
    for (label, rows) in [
        ("Last 7 days", &r.usage.last_7d),
        ("Last 30 days", &r.usage.last_30d),
    ] {
        body.push_str(&format!("<h3>{label}</h3>"));
        body.push_str(&table(
            &["Client", "Transport", "Tool", "OK", "Errors"],
            rows.iter()
                .map(|u| {
                    vec![
                        u.client.clone(),
                        u.transport.clone(),
                        u.tool.clone(),
                        u.ok.to_string(),
                        u.errors.to_string(),
                    ]
                })
                .collect(),
        ));
    }
    body.push_str("<h2>Notes</h2><h3>Top read</h3>");
    body.push_str(&table(
        &["Path", "Reads"],
        r.usage
            .top_read
            .iter()
            .map(|n| vec![n.path.clone(), n.reads.to_string()])
            .collect(),
    ));
    body.push_str("<h3>Never read</h3>");
    body.push_str(&table(
        &["Path"],
        r.coldest_notes
            .iter()
            .map(|n| vec![n.path.clone()])
            .collect(),
    ));
    body.push_str("<h2>Graph</h2>");
    match &r.graph {
        Some(g) => body.push_str(&table(
            &["Nodes", "Edges", "Orphan notes", "Broken links"],
            vec![vec![
                g.nodes.to_string(),
                g.edges.to_string(),
                g.orphan_notes.to_string(),
                g.broken_links.to_string(),
            ]],
        )),
        None => body.push_str("<p class=\"meta\">The index has not been built.</p>"),
    }
    body.push_str("<h2>Health</h2>");
    if r.health.available {
        body.push_str(&format!(
            "<p class=\"meta\">{} errors, {} advisories, {} informational</p>",
            r.health.errors, r.health.advisories, r.health.information
        ));
        for (label, findings) in [
            ("Errors", &r.health.top_errors),
            ("Advisories", &r.health.top_advisories),
        ] {
            body.push_str(&format!("<h3>{label}</h3>"));
            body.push_str(&table(
                &["Kind", "Paths", "Detail"],
                findings
                    .iter()
                    .map(|f| vec![f.kind.clone(), f.paths.join(", "), f.detail.clone()])
                    .collect(),
            ));
        }
    } else {
        body.push_str(&format!(
            "<p class=\"error\">{}</p>",
            escape(
                r.health
                    .unavailable_reason
                    .as_deref()
                    .unwrap_or("unavailable")
            )
        ));
    }
    body.push_str(&format!(
        "<h2>Governance</h2><p class=\"meta\">{} pending proposals, {} open followups</p>",
        r.pending_proposals.len(),
        r.open_followups
    ));
    page("Status", "/status", &body, countdown)
}

/// `n` with the singular or plural noun: `1 path`, `0 paths`, `2 paths`.
pub fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaping_covers_markup_and_quotes() {
        assert_eq!(
            escape("<script>alert('x')</script> & \"q\""),
            "&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt; &amp; &quot;q&quot;"
        );
        assert_eq!(encode_segment("req-1/a b"), "req-1%2Fa%20b");
    }

    fn proposal(paths: usize, rewrites: usize) -> Proposal {
        Proposal {
            request_id: "req-1".into(),
            short_id: "abc123".into(),
            input_digest: String::new(),
            session: "s".into(),
            state: "pending".into(),
            request_reason: "Reason".into(),
            approvals: Default::default(),
            paths: (0..paths).map(|i| format!("Notes/n{i}.md")).collect(),
            rewrites,
            created_at: 0.0,
            decided_at: None,
            commit_sha: None,
            approved_via: None,
            withdrawn_by: None,
            reason: None,
            refusal: None,
            manifest: None,
        }
    }

    #[test]
    fn counts_agree_with_their_nouns() {
        assert_eq!(count(0, "path", "paths"), "0 paths");
        assert_eq!(count(1, "path", "paths"), "1 path");
        assert_eq!(count(2, "path", "paths"), "2 paths");
        let one = proposal_page(&[proposal(1, 1)], 0, "t", 0.0, None, Countdown::Disabled);
        assert!(
            one.contains("&middot; 1 path &middot; 1 inbound link rewrite</p>"),
            "{one}"
        );
        let many = proposal_page(&[proposal(2, 0)], 0, "t", 0.0, None, Countdown::Disabled);
        assert!(
            many.contains("&middot; 2 paths &middot; 0 inbound link rewrites</p>"),
            "{many}"
        );
    }

    #[test]
    fn status_page_shows_approval_anomalies_only_when_present() {
        let mut report = StatusReport {
            status: "ok",
            versions: crate::status::Versions {
                release: env!("CARGO_PKG_VERSION_MAJOR").into(),
                sqlite: "3.54.1".into(),
                git: "2.48.0".into(),
                vectors_in_build: false,
            },
            vault: crate::status::VaultState {
                path: "/vault".into(),
                state_path: "/state".into(),
                branch: "main".into(),
                head: "abcdef123456".into(),
                settled: Some("abcdef123456".into()),
                settled_at_head: true,
            },
            index: sb_core::view::IndexStatus::default(),
            graph: None,
            vectors: Default::default(),
            pending_proposals: Vec::new(),
            open_followups: 0,
            usage: Default::default(),
            coldest_notes: Vec::new(),
            recent_commits: Vec::new(),
            approval_anomalies: Vec::new(),
            recent_reasons: Vec::new(),
            health: Default::default(),
        };
        assert!(
            !status_page(&report, Countdown::Disabled)
                .contains("Reasons given instead of a record")
        );
        report.recent_reasons = vec![crate::status::ReasonLine {
            when: "2026-01-01T00:00:00Z".into(),
            repository: "/srv/my projects/app".into(),
            reason: "Formatting <only>".into(),
            commit: "0123456789abcdef0123".into(),
            vault_commit: "f".repeat(40),
        }];
        let rendered = status_page(&report, Countdown::Disabled);
        assert!(
            rendered.contains("<h2>Reasons given instead of a record (7 days)</h2>"),
            "{rendered}"
        );
        assert!(rendered.contains("Formatting &lt;only&gt;"), "{rendered}");
        assert!(rendered.contains("0123456789ab") && !rendered.contains("0123456789abc"));
        report.recent_reasons.clear();
        assert!(!status_page(&report, Countdown::Disabled).contains("Approval anomalies"));
        report.approval_anomalies = vec!["deadbeef<1>".into()];
        let rendered = status_page(&report, Countdown::Disabled);
        assert!(
            rendered.contains("Approval anomalies: deadbeef&lt;1&gt;"),
            "{rendered}"
        );
    }
}
