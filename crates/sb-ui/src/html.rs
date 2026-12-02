//! HTML rendering: every dynamic string passes through [`escape`].

use std::collections::BTreeMap;

use sb_core::audit::{
    AuditRun, AuditSettings, AuditStatus, AuditWatermark, DetectedProvider, PublicAuditSettings,
};
use sb_core::organize::{GroupKind, OrganizeReport, SplitStrategy};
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
         <header class=\"bar\"><span class=\"name\">Second Brain</span><nav>{}{}{}</nav>\
         <span class=\"spacer\"></span>\
         <button type=\"button\" id=\"theme-toggle\" aria-label=\"Toggle light or dark theme\">Theme</button>\
         </header>\n<main>\n{notice}{body}\n</main>\n</body>\n</html>\n",
        link("/proposals", "Proposals"),
        link("/status", "Status"),
        link("/audit", "Audit"),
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

/// Everything `/audit` needs for one rendering. Settings and run history are data loaded from
/// `<state_path>/audit/`; command and extra arguments are deliberately absent.
pub struct AuditView<'a> {
    pub csrf: &'a str,
    pub notice: Option<&'a Notice>,
    pub detected: &'a [DetectedProvider],
    pub overrides: &'a AuditSettings,
    pub effective: &'a PublicAuditSettings,
    pub configured_model: Option<&'a str>,
    pub configured_organize: bool,
    pub watermark: &'a AuditWatermark,
    pub runs: &'a [AuditRun],
    pub unreadable_runs: &'a [String],
    pub last_error: Option<String>,
    pub proposal_states: &'a BTreeMap<String, String>,
    pub organize_report: Option<OrganizeReport>,
    pub running: bool,
    pub countdown: Countdown,
}

fn option_tag(value: &str, label: &str, current: &str) -> String {
    let selected = if value == current { " selected" } else { "" };
    format!(
        r#"<option value="{}"{}>{}</option>"#,
        escape(value),
        selected,
        escape(label)
    )
}

fn truncate_chars(text: &str, max: usize) -> String {
    let mut chars = text.chars();
    let mut out: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

fn split_strategy_name(strategy: SplitStrategy) -> &'static str {
    match strategy {
        SplitStrategy::ExtractTopics => "extract_topics",
        SplitStrategy::RuleParts => "rule_parts",
        SplitStrategy::DelegateDetail => "delegate_detail",
        SplitStrategy::ReviewWhole => "review_whole",
    }
}

fn group_kind_name(kind: GroupKind) -> &'static str {
    match kind {
        GroupKind::ConsolidateFragments => "consolidate_fragments",
        GroupKind::SubfolderCluster => "subfolder_cluster",
    }
}

fn joined_preview(items: impl Iterator<Item = String>, limit: usize) -> String {
    let mut items = items.peekable();
    if items.peek().is_none() {
        return "—".to_owned();
    }
    let mut out = Vec::new();
    let mut omitted = 0;
    for item in items {
        if out.len() < limit {
            out.push(item);
        } else {
            omitted += 1;
        }
    }
    if omitted > 0 {
        out.push(format!("+{omitted} more"));
    }
    out.join("; ")
}

fn organize_section(report: Option<&OrganizeReport>) -> String {
    let mut out = String::from(
        "<section class=\"card candidates\"><h2>Structural organization candidates</h2>",
    );
    let Some(report) = report else {
        out.push_str("<p class=\"meta\">Structural candidates are unavailable until the index is built.</p></section>");
        return out;
    };
    if report.split_plans.is_empty() && report.group_suggestions.is_empty() {
        out.push_str("<p class=\"meta\">No split or grouping candidates found.</p></section>");
        return out;
    }
    if !report.split_plans.is_empty() {
        out.push_str("<h3>Split candidates</h3>");
        out.push_str(&table(
            &[
                "Document",
                "Size",
                "Strategy",
                "Suggested groups",
                "Anchor callers",
            ],
            report
                .split_plans
                .iter()
                .map(|plan| {
                    vec![
                        plan.path.clone(),
                        format!("{} chars", plan.chars),
                        split_strategy_name(plan.strategy).to_owned(),
                        joined_preview(
                            plan.proposed_groups.iter().map(|group| {
                                format!(
                                    "{} -> {} ({} chars; headings: {})",
                                    group.label,
                                    group.suggested_path,
                                    group.chars,
                                    group.headings.join(", ")
                                )
                            }),
                            4,
                        ),
                        joined_preview(
                            plan.proposed_groups.iter().flat_map(|group| {
                                group.inbound_anchor_callers.iter().map(|caller| {
                                    format!("{}:{} #{}", caller.source, caller.line, caller.anchor)
                                })
                            }),
                            6,
                        ),
                    ]
                })
                .collect(),
        ));
    }
    if !report.group_suggestions.is_empty() {
        out.push_str("<h3>Grouping candidates</h3>");
        out.push_str(&table(
            &["Folder", "Kind", "Target", "Members", "Rationale"],
            report
                .group_suggestions
                .iter()
                .map(|group| {
                    vec![
                        group.folder.clone(),
                        group_kind_name(group.kind).to_owned(),
                        group
                            .suggested_folder
                            .clone()
                            .or_else(|| group.successor.clone())
                            .unwrap_or_else(|| "—".to_owned()),
                        group.members.join("; "),
                        group.rationale.clone(),
                    ]
                })
                .collect(),
        ));
    }
    out.push_str("</section>");
    out
}

/// `/audit`: provider discovery, safe audit settings, a manual run trigger and run history.
pub fn audit_page(view: AuditView<'_>) -> String {
    let mut body = format!("<h1>Audit</h1>{}", render_notice(view.notice));
    let effective = view.effective;
    let model = effective.model.as_deref().unwrap_or("provider default");
    let effort = effective.effort.as_deref().unwrap_or("provider default");
    body.push_str(&format!(
        "<section class=\"card\"><h2>Status summary</h2>\
         <dl class=\"facts\">\
         <dt>Provider</dt><dd>{}</dd>\
         <dt>Model</dt><dd>{}</dd>\
         <dt>Effort</dt><dd>{}</dd>\
         <dt>Scope</dt><dd>{}</dd>\
         <dt>Organize</dt><dd>{}</dd>\
         <dt>Timeout</dt><dd>{} seconds</dd>\
         <dt>Custom command</dt><dd>{}</dd>\
         </dl>",
        escape(&effective.provider),
        escape(model),
        escape(effort),
        escape(&effective.scope),
        if effective.organize {
            "enabled"
        } else {
            "disabled"
        },
        effective.timeout_secs,
        if effective.custom_command_configured {
            "configured in config.toml"
        } else {
            "not configured"
        }
    ));
    if let Some(error) = &view.last_error {
        body.push_str(&format!(
            r#"<p class="error" role="alert">The last manual audit could not start: {}</p>"#,
            escape(error)
        ));
    }
    if view.running {
        body.push_str(
            r#"<p class="notice" role="status">An audit is currently running in the background. Refresh to see the result.</p>"#,
        );
    }
    match (
        &view.watermark.last_completed_at,
        &view.watermark.last_vault_head,
    ) {
        (Some(at), Some(head)) => {
            let short: String = head.chars().take(12).collect();
            body.push_str(&format!(
                "<p class=\"meta\">Last completed audit: {} &middot; Vault HEAD <span class=\"mono\">{}</span></p>",
                escape(at),
                escape(&short)
            ));
        }
        (Some(at), None) => body.push_str(&format!(
            "<p class=\"meta\">Last completed audit: {}</p>",
            escape(at)
        )),
        _ => body.push_str("<p class=\"meta\">No completed audit baseline.</p>"),
    }
    body.push_str("</section>");

    let disabled = if view.running { " disabled" } else { "" };
    let full_scope = effective.scope == "full";
    let run_help = if full_scope {
        "Full audits always invoke the selected provider to inspect the Vault and registered repositories."
    } else {
        "Incremental audits skip provider invocation (zero quota) when neither the Vault, registered repositories, nor health findings changed since the last audit. Any proposed fixes appear in Proposals for your review."
    };
    let run_buttons = if full_scope {
        format!(
            r#"<button type="submit" name="force" value="true"{}>Run full audit</button>"#,
            disabled
        )
    } else {
        format!(
            r#"<button type="submit" name="force" value=""{}>Run incremental audit</button><button type="submit" name="force" value="true"{}>Force run</button>"#,
            disabled, disabled
        )
    };
    body.push_str(&format!(
        "<section class=\"card\"><h2>Run audit</h2>\
         <p class=\"meta\">{}</p>\
         <form method=\"post\" action=\"/audit/run\" class=\"button-row\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{}\">\
         {}\
         </form></section>",
        run_help,
        escape(view.csrf),
        run_buttons
    ));

    let provider_value = view
        .overrides
        .provider
        .as_deref()
        .unwrap_or(&effective.provider);
    let mut provider_options = String::new();
    provider_options.push_str(&option_tag(
        "auto",
        "Auto (first available configured provider)",
        provider_value,
    ));
    for provider in view
        .detected
        .iter()
        .filter(|p| p.selectable && (p.id != "custom" || effective.custom_command_configured))
    {
        let label = if provider.available {
            format!("{} ({})", provider.label, provider.id)
        } else {
            format!("{} ({}) — unavailable", provider.label, provider.id)
        };
        provider_options.push_str(&option_tag(&provider.id, &label, provider_value));
    }

    let effort_value = view.overrides.effort.as_deref().unwrap_or("");
    let mut effort_options = String::new();
    for (value, label) in [
        ("", "Provider default"),
        ("low", "low"),
        ("medium", "medium"),
        ("high", "high"),
        ("xhigh", "xhigh"),
        ("max", "max"),
    ] {
        effort_options.push_str(&option_tag(value, label, effort_value));
    }

    let scope_value = view.overrides.scope.as_deref().unwrap_or(&effective.scope);
    let mut scope_options = String::new();
    for value in ["incremental", "full"] {
        scope_options.push_str(&option_tag(value, value, scope_value));
    }

    let organize_value = match view.overrides.organize {
        Some(true) => "true",
        Some(false) => "false",
        None => "",
    };
    let default_label = if view.configured_organize {
        "Use config default (enabled)"
    } else {
        "Use config default (disabled)"
    };
    let mut organize_options = String::new();
    for (value, label) in [
        ("", default_label),
        ("true", "Enabled (include split and grouping proposals)"),
        ("false", "Disabled (factual drift only)"),
    ] {
        organize_options.push_str(&option_tag(value, label, organize_value));
    }

    let model_value = view.overrides.model.as_deref().unwrap_or("");
    let displayed = AuditSettings {
        provider: Some(provider_value.to_owned()),
        scope: Some(scope_value.to_owned()),
        ..view.overrides.clone()
    };
    let model_help = match (view.overrides.model.as_ref(), view.configured_model) {
        (Some(_), Some(default)) => format!(
            "The configuration default is <span class=\"mono\">{}</span>; clearing this field restores it.",
            escape(default)
        ),
        _ => "Leave empty to use the configured or provider default.".to_owned(),
    };
    body.push_str(&format!(
        "<section class=\"card\"><h2>Audit settings</h2>\
         <form method=\"post\" action=\"/audit/settings\" class=\"form-grid\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{}\">\
         <input type=\"hidden\" name=\"displayed\" value=\"{}\">\
         <label>Provider <select name=\"provider\">{}</select></label>\
         <label>Model <input type=\"text\" name=\"model\" value=\"{}\" placeholder=\"Provider default\" maxlength=\"128\"></label>\
         <p class=\"meta field-help\">{}</p>\
         <label>Effort <select name=\"effort\">{}</select></label>\
         <label>Scope <select name=\"scope\">{}</select></label>\
         <label>Organize (split &amp; grouping) <select name=\"organize\">{}</select></label>\
         <div class=\"button-row\"><button type=\"submit\">Save settings</button></div>\
         </form>\
         <p class=\"meta\">Custom commands (<span class=\"mono\">[audit] command</span>), extra arguments \
         (<span class=\"mono\">extra_args</span>), and timeouts are configured in \
         <span class=\"mono\">config.toml</span> only.</p></section>",
        escape(view.csrf),
        escape(&serde_json::to_string(&displayed).expect("audit settings serialize")),
        provider_options,
        escape(model_value),
        model_help,
        effort_options,
        scope_options,
        organize_options
    ));

    body.push_str("<section class=\"card\"><h2>Detected providers</h2>");
    body.push_str(&table(
        &["Provider", "Binary", "CLI Found", "Client Config", "Status"],
        view.detected
            .iter()
            .map(|p| {
                vec![
                    format!("{} ({})", p.label, p.id),
                    p.binary.clone(),
                    yes_no(p.binary_found).to_owned(),
                    yes_no(p.config_found).to_owned(),
                    format!(
                        "{}: {}",
                        if p.available {
                            "available"
                        } else {
                            "unavailable"
                        },
                        p.note
                    ),
                ]
            })
            .collect(),
    ));
    body.push_str("</section>");

    body.push_str(&organize_section(view.organize_report.as_ref()));

    body.push_str("<section class=\"card\"><h2>Recent audit runs</h2>");
    if !view.unreadable_runs.is_empty() {
        body.push_str(&format!(
            "<p class=\"error\" role=\"alert\">Unreadable run files skipped: {}</p>",
            escape(&view.unreadable_runs.join(", "))
        ));
    }
    if view.runs.is_empty() {
        body.push_str("<p class=\"meta\">No audit runs recorded.</p>");
    } else {
        body.push_str("<table><thead><tr><th>Started (UTC)</th><th>Status</th><th>Provider</th><th>Scope</th><th>Changes</th><th>Proposals</th><th>Summary</th></tr></thead><tbody>");
        for run in view.runs {
            let proposals = if run.proposals_created.is_empty() {
                "—".to_owned()
            } else {
                run.proposals_created
                    .iter()
                    .map(|id| {
                        let short: String = id.chars().take(12).collect();
                        match view.proposal_states.get(id).map(String::as_str) {
                            Some("pending") => format!(
                                r#"<a href="/proposals/{}">{}</a>"#,
                                encode_segment(id),
                                escape(&short)
                            ),
                            Some(state)
                                if matches!(state, "committed" | "withdrawn" | "refused") =>
                            {
                                format!(
                                    r#"<span class="meta mono">{} ({})</span>"#,
                                    escape(&short),
                                    escape(state)
                                )
                            }
                            _ => format!(r#"<span class="meta mono">{}</span>"#, escape(&short)),
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            let detail = if run.status == AuditStatus::Failed {
                run.error.as_deref().unwrap_or(&run.summary)
            } else {
                &run.summary
            };
            let detail = truncate_chars(detail, 160);
            body.push_str(&format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                escape(&run.started_at),
                escape(run.status.as_str()),
                escape(&run.provider),
                escape(&run.scope),
                escape(&{
                    let mut changes = format!(
                        "{} · {}",
                        count(run.changed_vault_files, "file", "files"),
                        count(run.changed_repos, "repository", "repositories")
                    );
                    if run.split_candidates > 0 {
                        changes.push_str(&format!(" · {}", count(run.split_candidates, "split", "splits")));
                    }
                    if run.group_candidates > 0 {
                        changes.push_str(&format!(" · {}", count(run.group_candidates, "group", "groups")));
                    }
                    changes
                }),
                proposals,
                escape(&detail)
            ));
        }
        body.push_str("</tbody></table>");
    }
    body.push_str("</section>");

    page("Audit", "/audit", &body, view.countdown)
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

    fn detected_provider(id: &str, selectable: bool, available: bool) -> DetectedProvider {
        DetectedProvider {
            id: id.to_owned(),
            label: format!("Provider {id}"),
            binary: "provider-bin".to_owned(),
            available,
            binary_found: selectable,
            config_found: available,
            selectable,
            note: "detection note".to_owned(),
        }
    }

    fn effective_audit() -> PublicAuditSettings {
        PublicAuditSettings {
            provider: "auto".to_owned(),
            model: None,
            effort: None,
            scope: "incremental".to_owned(),
            organize: true,
            timeout_secs: 900,
            max_history: 30,
            custom_command_configured: false,
        }
    }

    fn audit_run(id: &str) -> AuditRun {
        AuditRun {
            id: id.to_owned(),
            started_at: "2026-01-01T00:00:00Z".to_owned(),
            started_at_nanos: 0,
            finished_at: Some("2026-01-01T00:01:00Z".to_owned()),
            trigger: "ui".to_owned(),
            scope: "incremental".to_owned(),
            forced: false,
            organize: true,
            split_candidates: 0,
            group_candidates: 0,
            provider: "custom".to_owned(),
            model: None,
            effort: None,
            status: AuditStatus::Proposed,
            vault_head: Some("0123456789abcdef".to_owned()),
            fingerprint: None,
            changed_vault_files: 2,
            changed_repos: 1,
            health_errors: 0,
            health_advisories: 0,
            proposals_created: vec!["proposal-1".to_owned()],
            summary: "One verified fix was proposed.".to_owned(),
            error: None,
        }
    }

    struct AuditRenderExtras<'a> {
        unreadable_runs: &'a [String],
        proposal_states: &'a BTreeMap<String, String>,
        last_error: Option<String>,
        running: bool,
    }

    fn render_audit_with(
        detected: &[DetectedProvider],
        overrides: &AuditSettings,
        effective: &PublicAuditSettings,
        watermark: &AuditWatermark,
        runs: &[AuditRun],
        extras: AuditRenderExtras<'_>,
    ) -> String {
        audit_page(AuditView {
            csrf: "csrf-token",
            notice: None,
            detected,
            overrides,
            effective,
            configured_model: None,
            configured_organize: true,
            watermark,
            runs,
            unreadable_runs: extras.unreadable_runs,
            last_error: extras.last_error,
            proposal_states: extras.proposal_states,
            organize_report: None,
            running: extras.running,
            countdown: Countdown::Disabled,
        })
    }

    fn render_audit(
        detected: &[DetectedProvider],
        overrides: &AuditSettings,
        effective: &PublicAuditSettings,
        watermark: &AuditWatermark,
        runs: &[AuditRun],
        unreadable_runs: &[String],
        running: bool,
    ) -> String {
        let proposal_states = runs
            .iter()
            .flat_map(|run| run.proposals_created.iter())
            .map(|id| (id.clone(), "pending".to_owned()))
            .collect();
        render_audit_with(
            detected,
            overrides,
            effective,
            watermark,
            runs,
            AuditRenderExtras {
                unreadable_runs,
                proposal_states: &proposal_states,
                last_error: None,
                running,
            },
        )
    }

    #[test]
    fn audit_page_escapes_every_dynamic_value_and_encodes_proposal_links() {
        let xss = "<script>alert('x')</script>";
        let detected = vec![detected_provider("custom", true, true)];
        let overrides = AuditSettings::default();
        let mut effective = effective_audit();
        effective.model = Some(xss.to_owned());
        let mut run = audit_run("run-1");
        run.status = AuditStatus::Failed;
        run.summary = xss.to_owned();
        run.error = Some(xss.to_owned());
        run.proposals_created = vec![format!("bad/{xss}")];
        let runs = vec![run];
        let watermark = AuditWatermark {
            last_completed_at: Some("2026-01-01T00:01:00Z".to_owned()),
            last_vault_head: Some("0123456789abcdef".to_owned()),
            ..Default::default()
        };
        let page = render_audit(
            &detected,
            &overrides,
            &effective,
            &watermark,
            &runs,
            &[],
            false,
        );
        assert!(!page.contains(xss), "{page}");
        assert!(page.contains("&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt;"));
        assert!(
            page.contains("href=\"/proposals/bad%2F%3Cscript%3E"),
            "{page}"
        );
        assert!(page.contains("0123456789ab") && !page.contains("0123456789abc"));
        assert!(!page.contains("style="), "{page}");
    }

    #[test]
    fn audit_page_run_controls_follow_the_effective_scope() {
        let detected = vec![];
        let overrides = AuditSettings::default();
        let watermark = AuditWatermark::default();
        let incremental = render_audit(
            &detected,
            &overrides,
            &effective_audit(),
            &watermark,
            &[],
            &[],
            false,
        );
        assert!(
            incremental.contains("Run incremental audit"),
            "{incremental}"
        );
        assert!(incremental.contains("Force run"), "{incremental}");
        assert!(!incremental.contains("Run full audit"), "{incremental}");

        let mut full = effective_audit();
        full.scope = "full".to_owned();
        let page = render_audit(&detected, &overrides, &full, &watermark, &[], &[], false);
        assert!(
            page.contains("Full audits always invoke the selected provider to inspect the Vault and registered repositories."),
            "{page}"
        );
        assert!(
            page.contains(
                r#"<button type="submit" name="force" value="true">Run full audit</button>"#
            ),
            "{page}"
        );
        assert!(!page.contains("Force run"), "{page}");
        assert!(!page.contains("Run incremental audit"), "{page}");
    }

    #[test]
    fn audit_page_links_only_pending_proposals_and_labels_settled_states() {
        let mut run = audit_run("run-1");
        run.proposals_created = vec![
            "pending-1".to_owned(),
            "committed-1".to_owned(),
            "withdrawn-1".to_owned(),
            "refused-1".to_owned(),
            "missing-1".to_owned(),
        ];
        let runs = vec![run];
        let states = BTreeMap::from([
            ("pending-1".to_owned(), "pending".to_owned()),
            ("committed-1".to_owned(), "committed".to_owned()),
            ("withdrawn-1".to_owned(), "withdrawn".to_owned()),
            ("refused-1".to_owned(), "refused".to_owned()),
        ]);
        let page = render_audit_with(
            &[],
            &AuditSettings::default(),
            &effective_audit(),
            &AuditWatermark::default(),
            &runs,
            AuditRenderExtras {
                unreadable_runs: &[],
                proposal_states: &states,
                last_error: None,
                running: false,
            },
        );
        assert!(
            page.contains(r#"<a href="/proposals/pending-1">pending-1</a>"#),
            "{page}"
        );
        for (id, state) in [
            ("committed-1", "committed"),
            ("withdrawn-1", "withdrawn"),
            ("refused-1", "refused"),
        ] {
            assert!(
                page.contains(&format!(r#"<span class="meta mono">{id} ({state})</span>"#)),
                "{page}"
            );
            assert!(
                !page.contains(&format!(r#"href="/proposals/{id}""#)),
                "{page}"
            );
        }
        assert!(
            page.contains(r#"<span class="meta mono">missing-1</span>"#),
            "{page}"
        );
    }

    #[test]
    fn audit_page_surfaces_unreadable_runs_and_last_error_safely() {
        let xss = "<script>alert('x')</script>";
        let unreadable = vec![format!("corrupt-{xss}.json")];
        let empty_states = BTreeMap::new();
        let page = render_audit_with(
            &[],
            &AuditSettings::default(),
            &effective_audit(),
            &AuditWatermark::default(),
            &[],
            AuditRenderExtras {
                unreadable_runs: &unreadable,
                proposal_states: &empty_states,
                last_error: Some(format!("provider setup failed at {xss}")),
                running: false,
            },
        );
        assert!(!page.contains(xss), "{page}");
        assert!(page.contains("Unreadable run files skipped:"), "{page}");
        assert!(
            page.contains("corrupt-&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt;.json"),
            "{page}"
        );
        assert!(
            page.contains(
                "The last manual audit could not start: provider setup failed at &lt;script&gt;"
            ),
            "{page}"
        );
    }

    #[test]
    fn audit_page_marks_its_navigation_and_shows_empty_and_populated_states() {
        let detected = vec![
            detected_provider("codex", true, false),
            detected_provider("missing", false, false),
        ];
        let overrides = AuditSettings::default();
        let effective = effective_audit();
        let watermark = AuditWatermark::default();
        let empty = render_audit(
            &detected,
            &overrides,
            &effective,
            &watermark,
            &[],
            &[],
            false,
        );
        assert!(
            empty.contains(r#"<a href="/audit" aria-current="page">Audit</a>"#),
            "{empty}"
        );
        assert!(empty.contains("No audit runs recorded."), "{empty}");
        assert!(empty.contains("No completed audit baseline."), "{empty}");
        assert!(
            empty.contains("Provider codex (codex) — unavailable"),
            "{empty}"
        );
        assert!(!empty.contains("value=\"missing\""), "{empty}");

        let runs = vec![audit_run("run-1")];
        let populated = render_audit(
            &detected,
            &overrides,
            &effective,
            &watermark,
            &runs,
            &[],
            true,
        );
        assert!(
            !populated.contains("No audit runs recorded."),
            "{populated}"
        );
        assert!(
            populated.contains(r#"<a href="/proposals/proposal-1">proposal-1</a>"#),
            "{populated}"
        );
        assert!(populated.contains("2 files · 1 repository"), "{populated}");
        assert!(populated.contains("An audit is currently running in the background."));
        assert_eq!(populated.matches(" disabled>Run").count(), 1);
        assert_eq!(populated.matches(" disabled>Force").count(), 1);
    }

    #[test]
    fn audit_page_renders_and_escapes_structural_candidates_and_counts() {
        let xss = "<script>alert('x')</script>";
        let report = OrganizeReport {
            owner: None,
            split_plans: vec![sb_core::organize::SplitPlan {
                path: format!("Notes/oversized-{xss}.md"),
                chars: 1200,
                strategy: SplitStrategy::ExtractTopics,
                preamble_chars: 30,
                sections: Vec::new(),
                keep_in_parent: vec![],
                proposed_groups: vec![sb_core::organize::SplitGroup {
                    label: xss.to_owned(),
                    suggested_path: format!("Notes/topic-{xss}.md"),
                    headings: vec![xss.to_owned()],
                    chars: 700,
                    outbound_links: vec![],
                    inbound_anchor_callers: vec![sb_core::organize::AnchorCaller {
                        source: format!("Notes/caller-{xss}.md"),
                        line: 4,
                        ordinal: 0,
                        anchor: xss.to_owned(),
                        place: None,
                    }],
                    binding_reasons: vec![],
                }],
                remaining_parent_chars: 500,
                summary_hint: "summary".to_owned(),
            }],
            group_suggestions: vec![sb_core::organize::GroupSuggestion {
                kind: GroupKind::ConsolidateFragments,
                folder: format!("Notes/folder-{xss}"),
                suggested_label: "fragments".to_owned(),
                suggested_folder: None,
                successor: Some(format!("Notes/successor-{xss}.md")),
                members: vec![format!("Notes/member-{xss}.md")],
                connecting_edges: vec![],
                total_chars: 100,
                rationale: format!("Merge into Notes/successor-{xss}.md"),
            }],
        };
        let mut run = audit_run("run-organized");
        run.split_candidates = 1;
        run.group_candidates = 1;
        let runs = vec![run];
        let states = BTreeMap::new();
        let page = audit_page(AuditView {
            csrf: "csrf-token",
            notice: None,
            detected: &[],
            overrides: &AuditSettings::default(),
            effective: &effective_audit(),
            configured_model: None,
            configured_organize: true,
            watermark: &AuditWatermark::default(),
            runs: &runs,
            unreadable_runs: &[],
            last_error: None,
            proposal_states: &states,
            organize_report: Some(report),
            running: false,
            countdown: Countdown::Disabled,
        });
        assert!(
            page.contains("Structural organization candidates"),
            "{page}"
        );
        assert!(page.contains("Split candidates"), "{page}");
        assert!(page.contains("Grouping candidates"), "{page}");
        assert!(page.contains(r#"<select name="organize">"#), "{page}");
        assert!(
            page.contains("Enabled (include split and grouping proposals)"),
            "{page}"
        );
        assert!(page.contains("<dt>Organize</dt><dd>enabled</dd>"), "{page}");
        assert!(
            page.contains("2 files · 1 repository · 1 split · 1 group"),
            "{page}"
        );
        assert!(!page.contains(xss), "{page}");
        assert!(
            page.contains("&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt;"),
            "{page}"
        );
        assert!(!page.contains("style="), "{page}");
    }
}
