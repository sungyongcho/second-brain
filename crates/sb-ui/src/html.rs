//! HTML rendering: every dynamic string passes through [`escape`].

use std::collections::{BTreeMap, BTreeSet};

use sb_core::audit::{
    AuditRun, AuditSettings, AuditStatus, AuditWatermark, DetectedProvider, EFFORT_LEVELS,
    ProviderCatalog, ProviderSettings, PublicAuditSettings,
};
use sb_core::config::AuditProviderConfig;
use sb_core::organize::{GroupKind, OrganizeReport, SplitStrategy};
use sb_core::proposals::diff::MAX_ROWS;
use sb_core::proposals::{MAX_DECISION_REASON_CHARS, Proposal, Tag};

use crate::dashboard::{badge, parse_utc, time_tag};
use crate::health::HealthPage;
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
         <header class=\"bar\"><span class=\"brand\"><img src=\"/static/logo.svg\" width=\"34\" height=\"34\" alt=\"\">\
         <span class=\"name\">Second Brain</span></span><nav aria-label=\"Main\">{}{}{}{}</nav>\
         <div class=\"view-controls\">\
         <div id=\"viewer-zoom\" role=\"group\" aria-label=\"Content zoom\" hidden>\
         <button type=\"button\" id=\"zoom-out\" aria-label=\"Zoom out\" title=\"Zoom out\">&minus;</button>\
         <button type=\"button\" id=\"zoom-reset\" aria-label=\"Reset zoom to 100%\" title=\"Reset zoom\">100%</button>\
         <button type=\"button\" id=\"zoom-in\" aria-label=\"Zoom in\" title=\"Zoom in\">+</button></div>\
         <button type=\"button\" id=\"theme-toggle\" aria-label=\"Toggle light or dark theme\">Theme</button></div>\
         </header>\n<main>\n{notice}{body}\n</main>\n</body>\n</html>\n",
        link("/proposals", "Proposals"),
        link("/status", "Status"),
        link("/health", "Health"),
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
    for (n, file) in manifest.files().iter().enumerate() {
        let kinds: String = file
            .kinds
            .iter()
            .map(|k| format!("<span>{}</span>", escape(k)))
            .collect();
        out.push_str(&format!(
            "<h3 class=\"mono\" id=\"file-{n}\">{}</h3><div class=\"kinds\">{kinds}</div><pre class=\"diff diff-wrap\">",
            shown(&file.title)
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

/// The at-a-glance block above the diff: what changes, then why it waits for review. Each row
/// links to its file in the diff below.
fn summary_block(proposal: &Proposal) -> String {
    let Some(manifest) = &proposal.manifest else {
        return String::new();
    };
    let summary = manifest.summary();
    let mut out = format!(
        "<div class=\"summary\"><h3>What changes</h3><p class=\"summary-head\">{}</p>",
        escape(&summary.headline)
    );
    for note in &summary.notes {
        out.push_str(&format!("<p class=\"meta\">{}</p>", escape(note)));
    }
    out.push_str("<ul>");
    for (n, item) in summary.items.iter().take(MAX_ROWS).enumerate() {
        out.push_str(&format!(
            "<li><span class=\"act act-{}\">{}</span>\
             <a class=\"mono\" href=\"#file-{n}\">{}</a>\
             <span class=\"meta\">{}</span></li>",
            item.action.to_ascii_lowercase(),
            item.action,
            escape(&item.subject()),
            escape(&item.detail())
        ));
    }
    if summary.items.len() > MAX_ROWS {
        out.push_str(&format!(
            "<li class=\"meta\">and {} more in the diff below</li>",
            summary.items.len() - MAX_ROWS
        ));
    }
    out.push_str("</ul>");
    if !summary.reasons.is_empty() {
        out.push_str("<h3>Why review is needed</h3><p class=\"meta\">This change set</p><ul>");
        for reason in &summary.reasons {
            let scope = reason.scope();
            let scope = if scope.is_empty() {
                String::new()
            } else {
                format!("<span class=\"meta mono\">{}</span>", escape(&scope))
            };
            out.push_str(&format!(
                "<li><span class=\"reason\">{}</span>\
                 <span class=\"kinds\"><span>{}</span></span>{scope}</li>",
                reason.why,
                escape(&reason.kind)
            ));
        }
        out.push_str("</ul>");
    }
    out.push_str("</div>");
    out
}

/// A stored text as the owner reviews it: every character that would not show is escaped
/// visibly, then the HTML is.
fn shown(text: &str) -> String {
    escape(&sb_core::proposals::escape_controls(text))
}

/// The observation date and the sources the commit will record.
fn provenance_block(p: &Proposal) -> String {
    let Some(manifest) = &p.manifest else {
        return String::new();
    };
    let mut out = String::new();
    if let Some(observed) = &manifest.observed {
        out.push_str(&format!(
            "<p class=\"meta\">Observed {}</p>",
            shown(observed)
        ));
    }
    if !manifest.sources.is_empty() {
        let sources: String = manifest
            .sources
            .iter()
            .map(|s| format!("<li>{}</li>", shown(s)))
            .collect();
        out.push_str(&format!(
            "<details class=\"meta\" open><summary>{}</summary><ul>{sources}</ul></details>",
            count(manifest.sources.len(), "source", "sources")
        ));
    }
    out
}

/// The notice that a proposal can no longer be applied, right before the decision.
fn outdated_block(p: &Proposal) -> String {
    p.outdated.as_ref().map_or_else(String::new, |o| {
        format!(
            "<p class=\"error\" role=\"alert\">{}</p>",
            escape(&o.notice())
        )
    })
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
        r#"<p id="flash-notice" class="{class}" role="status">{}</p>"#,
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
            body.push_str(&format!(r#"<li><a href="{}">{}</a> &middot; {} &middot; {} &middot; {}<div class="kinds">{}</div>{}</li>"#,
                proposal_url(p), escape(&p.request_id), shown(&p.request_reason), count(p.paths.len(), "path", "paths"), age(now,p.created_at), kinds(p), outdated_block(p)));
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
    // The summary names every approval kind with its reason; the bare list is the fallback
    // for a proposal stored without a manifest.
    let summary = summary_block(p);
    let kinds = if summary.is_empty() {
        format!("<div class=\"kinds\">{}</div>", kinds(p))
    } else {
        summary
    };
    let id = escape(&p.request_id);
    let action = encode_segment(&p.request_id);
    body.push_str(&format!(
        "<section class=\"card\"><h2 class=\"mono\">{id}</h2>\
             <p>{}</p>\
             <p class=\"meta\">Session <span class=\"mono\">{}</span> &middot; proposed {} \
             &middot; {} &middot; {}</p>{provenance}\
             {kinds}{control}{diff}{outdated}\
             <div class=\"actions\">\
             <form method=\"post\" action=\"/proposals/{action}/approve\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
             <button type=\"submit\" class=\"approve\">Approve</button></form>\
             <details class=\"rejection\">\
             <summary><span>Reject&hellip;</span><span>Cancel</span></summary>\
             <form method=\"post\" action=\"/proposals/{action}/reject\" autocomplete=\"off\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
             <label for=\"reject-reason\">Why reject this proposal?</label>\
             <div class=\"reason-options\" role=\"group\" aria-label=\"Suggested reasons\" hidden>\
             <button type=\"button\">Already covered</button>\
             <button type=\"button\">Incorrect facts</button>\
             <button type=\"button\">Needs evidence</button>\
             <button type=\"button\">Out of scope</button></div>\
             <div class=\"button-row\">\
             <input type=\"text\" id=\"reject-reason\" name=\"reason\" required pattern=\".*\\S.*\" \
             maxlength=\"{MAX_DECISION_REASON_CHARS}\" aria-describedby=\"reason-help\" \
             placeholder=\"Enter a reason\">\
             <button type=\"submit\" class=\"reject\">Confirm rejection</button></div>\
             <span class=\"meta\" id=\"reason-help\">One line, up to {MAX_DECISION_REASON_CHARS} characters.</span>\
             </form></details></div></section>",
        shown(&p.request_reason),
        shown(&p.session),
        age(now, p.created_at),
        count(p.paths.len(), "path", "paths"),
        count(p.rewrites, "inbound link rewrite", "inbound link rewrites"),
        csrf = escape(csrf),
        provenance = provenance_block(p),
        outdated = outdated_block(p),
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

/// `/status`: the dashboard for this [`StatusReport`], rendered at `now` (UNIX seconds).
pub fn status_page(r: &StatusReport, now: f64, countdown: Countdown) -> String {
    page(
        "Status",
        "/status",
        &crate::dashboard::render(r, now),
        countdown,
    )
}

/// `/health`: the findings of [`crate::health`].
pub fn health_page(view: &HealthPage, countdown: Countdown) -> String {
    page("Health", "/health", &crate::health::render(view), countdown)
}

/// `/health` when the findings could not be read.
pub fn health_unavailable_page(detail: &str, countdown: Countdown) -> String {
    page(
        "Health unavailable",
        "/health",
        &format!(
            "<h1>Health unavailable</h1><p class=\"error\" role=\"alert\">{}</p>\
             <p><a href=\"/status\">Back to Status</a></p>",
            escape(detail)
        ),
        countdown,
    )
}

/// Everything `/audit` needs for one rendering. Settings and run history are data loaded from
/// `<state_path>/audit/`; command and extra arguments are deliberately absent.
pub struct AuditView<'a> {
    pub csrf: &'a str,
    pub notice: Option<&'a Notice>,
    pub detected: &'a [DetectedProvider],
    pub overrides: &'a AuditSettings,
    pub effective: &'a PublicAuditSettings,
    pub active_providers: &'a [String],
    pub catalogs: &'a BTreeMap<String, ProviderCatalog>,
    pub show_all_models: bool,
    pub models_refreshed_at: Option<&'a str>,
    pub auto_target: Option<&'a str>,
    pub configured_model: Option<&'a str>,
    pub configured_effort: Option<&'a str>,
    pub configured_fast: Option<bool>,
    pub configured_ultracode: Option<bool>,
    pub configured_providers: &'a BTreeMap<String, AuditProviderConfig>,
    pub configured_enabled_providers: bool,
    pub configured_organize: bool,
    pub watermark: &'a AuditWatermark,
    pub runs: RunPage<'a>,
    pub unreadable_runs: &'a [String],
    pub last_error: Option<String>,
    pub proposal_states: &'a BTreeMap<String, String>,
    pub organize_report: Option<OrganizeReport>,
    pub running: bool,
    pub countdown: Countdown,
}

/// The status card always describes the newest run, even when browsing older pages.
pub struct RunPage<'a> {
    pub rows: &'a [AuditRun],
    latest: Option<&'a AuditRun>,
    total: usize,
    number: usize,
    pages: usize,
}

impl<'a> RunPage<'a> {
    pub fn new(runs: &'a [AuditRun], requested: usize) -> Self {
        const SIZE: usize = 5;
        let pages = runs.len().div_ceil(SIZE).max(1);
        let number = requested.clamp(1, pages);
        let start = (number - 1) * SIZE;
        Self {
            rows: &runs[start..(start + SIZE).min(runs.len())],
            latest: runs.first(),
            total: runs.len(),
            number,
            pages,
        }
    }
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
        SplitStrategy::ExtractTopics => "Extract topics",
        SplitStrategy::RuleParts => "Split rule",
        SplitStrategy::DelegateDetail => "Move details",
        SplitStrategy::ReviewWhole => "Review as a whole",
    }
}

fn group_kind_name(kind: GroupKind) -> &'static str {
    match kind {
        GroupKind::ConsolidateFragments => "Merge fragments",
        GroupKind::SubfolderCluster => "Group in subfolder",
    }
}

fn organize_section(report: Option<&OrganizeReport>) -> String {
    let mut out = String::from(
        "<section id=\"audit-organize\" class=\"card candidates\"><div class=\"ch\">\
         <h2>Structural organization candidates</h2>\
         <span class=\"muted\">Live preview only. Expand a candidate to inspect the change.</span></div>",
    );
    let Some(report) = report else {
        out.push_str("<p class=\"empty\">Structural candidates are unavailable until the index is built.</p></section>");
        return out;
    };
    if report.split_plans.is_empty() && report.group_suggestions.is_empty() {
        out.push_str("<p class=\"empty\">No split or grouping candidates found.</p></section>");
        return out;
    }
    if !report.split_plans.is_empty() {
        out.push_str(&format!(
            "<details class=\"candidate-set\"><summary>Split candidates <span class=\"chip\">{}</span></summary>\
             <ol class=\"cands\">",
            report.split_plans.len()
        ));
        for plan in &report.split_plans {
            let mut groups = String::new();
            for group in &plan.proposed_groups {
                groups.push_str(&format!(
                    "<li><b>{}</b> <span class=\"muted\">{} chars</span>\
                     <div class=\"mono\">&rarr; {}</div>",
                    escape(&group.label),
                    group.chars,
                    escape(&group.suggested_path),
                ));
                if !group.headings.is_empty() && group.headings != [group.label.as_str()] {
                    groups.push_str(&format!(
                        "<p class=\"muted\">Headings: {}</p>",
                        escape(&group.headings.join(", "))
                    ));
                }
                if !group.inbound_anchor_callers.is_empty() {
                    groups.push_str(&format!(
                        "<details class=\"callers\"><summary>{}</summary><ul class=\"mono\">",
                        count(
                            group.inbound_anchor_callers.len(),
                            "incoming link",
                            "incoming links"
                        ),
                    ));
                    for caller in &group.inbound_anchor_callers {
                        groups.push_str(&format!(
                            "<li>{}:{} #{}</li>",
                            escape(&caller.source),
                            caller.line,
                            escape(&caller.anchor),
                        ));
                    }
                    groups.push_str("</ul></details>");
                }
                groups.push_str("</li>");
            }
            let detail = if groups.is_empty() {
                format!("<p class=\"reason\">{}</p>", escape(&plan.summary_hint))
            } else {
                format!("<ul class=\"groups\">{groups}</ul>")
            };
            out.push_str(&format!(
                "<li><details><summary><span class=\"fn\">{}</span> <span class=\"tag\">{}</span> \
                 <span class=\"muted\">{} chars &middot; {}</span></summary>{detail}</details></li>",
                escape(&plan.path),
                split_strategy_name(plan.strategy),
                plan.chars,
                count(plan.proposed_groups.len(), "topic", "topics"),
            ));
        }
        out.push_str("</ol></details>");
    }
    if !report.group_suggestions.is_empty() {
        out.push_str(&format!(
            "<details class=\"candidate-set\"><summary>Grouping candidates <span class=\"chip\">{}</span></summary>\
             <ol class=\"cands\">",
            report.group_suggestions.len()
        ));
        for group in &report.group_suggestions {
            let target = group
                .suggested_folder
                .as_deref()
                .or(group.successor.as_deref())
                .unwrap_or(&group.suggested_label);
            out.push_str(&format!(
                "<li><details><summary><span class=\"fn\">{}</span> <span class=\"tag\">{}</span> \
                 <span class=\"muted\">{}</span></summary><p class=\"reason\">{}</p>\
                 <ul class=\"groups mono\">",
                escape(target),
                group_kind_name(group.kind),
                count(group.members.len(), "file", "files"),
                escape(&group.rationale),
            ));
            for member in &group.members {
                out.push_str(&format!("<li>{}</li>", escape(member)));
            }
            out.push_str("</ul></details></li>");
        }
        out.push_str("</ol></details>");
    }
    out.push_str("</section>");
    out
}

fn detected_by_id<'a>(detected: &'a [DetectedProvider], id: &str) -> Option<&'a DetectedProvider> {
    detected.iter().find(|provider| provider.id == id)
}

fn provider_display_name(detected: &[DetectedProvider], id: &str) -> String {
    detected_by_id(detected, id).map_or_else(
        || id.to_owned(),
        |provider| format!("{} ({})", provider.label, provider.id),
    )
}

fn selected_provider_value<'a>(view: &'a AuditView<'a>) -> &'a str {
    view.overrides
        .provider
        .as_deref()
        .unwrap_or(&view.effective.provider)
}

fn enrich_legacy_provider_settings(
    overrides: &AuditSettings,
    provider_value: &str,
    saved: &mut ProviderSettings,
) {
    if provider_value == "auto" {
        return;
    }
    if saved.model.is_none() {
        saved.model = overrides.model.clone();
    }
    if saved.effort.is_none() {
        saved.effort = overrides.effort.clone();
    }
    if saved.fast.is_none() {
        saved.fast = overrides.fast;
    }
    if saved.ultracode.is_none() {
        saved.ultracode = overrides.ultracode;
    }
}

#[derive(Clone, Copy, Default)]
struct SavedOptionValues<'a> {
    model: Option<&'a str>,
    effort: Option<&'a str>,
    fast: Option<bool>,
    ultracode: Option<bool>,
}

fn saved_option_values<'a>(
    overrides: &'a AuditSettings,
    provider_value: &str,
) -> SavedOptionValues<'a> {
    if provider_value == "auto" {
        return SavedOptionValues {
            model: overrides.model.as_deref(),
            effort: overrides.effort.as_deref(),
            fast: overrides.fast,
            ultracode: overrides.ultracode,
        };
    }
    let specific = overrides.provider_settings.get(provider_value);
    SavedOptionValues {
        model: specific
            .and_then(|saved| saved.model.as_deref())
            .or(overrides.model.as_deref()),
        effort: specific
            .and_then(|saved| saved.effort.as_deref())
            .or(overrides.effort.as_deref()),
        fast: specific.and_then(|saved| saved.fast).or(overrides.fast),
        ultracode: specific
            .and_then(|saved| saved.ultracode)
            .or(overrides.ultracode),
    }
}

#[derive(Clone, Copy, Default)]
struct AuditConfigDefaults<'a> {
    model: Option<&'a str>,
    effort: Option<&'a str>,
    fast: Option<bool>,
    ultracode: Option<bool>,
}

fn configured_defaults_for<'a>(
    view: &AuditView<'a>,
    provider_value: &str,
    target: Option<&str>,
) -> AuditConfigDefaults<'a> {
    let global = AuditConfigDefaults {
        model: view.configured_model,
        effort: view.configured_effort,
        fast: view.configured_fast,
        ultracode: view.configured_ultracode,
    };
    let specific = target
        .and_then(|id| view.configured_providers.get(id))
        .map_or(AuditConfigDefaults::default(), |config| {
            AuditConfigDefaults {
                model: config.model.as_deref(),
                effort: config.effort.as_deref(),
                fast: config.fast,
                ultracode: config.ultracode,
            }
        });
    if provider_value == "auto" {
        AuditConfigDefaults {
            model: global.model.or(specific.model),
            effort: global.effort.or(specific.effort),
            fast: global.fast.or(specific.fast),
            ultracode: global.ultracode.or(specific.ultracode),
        }
    } else {
        AuditConfigDefaults {
            model: specific.model.or(global.model),
            effort: specific.effort.or(global.effort),
            fast: specific.fast.or(global.fast),
            ultracode: specific.ultracode.or(global.ultracode),
        }
    }
}

// The catalogs put configured pins and primary models first, ahead of overflow versions.
fn featured_models(catalog: &ProviderCatalog) -> Vec<&str> {
    let mut families = BTreeSet::new();
    catalog
        .models
        .iter()
        .filter_map(|model| {
            let id = model.id.as_str();
            let mut key = id;
            if catalog.provider_id == "claude-code" {
                if model.label.starts_with(&format!("{id} -> ")) {
                    return None;
                }
                if let Some((family, version)) = id
                    .strip_prefix("claude-")
                    .and_then(|name| name.split_once('-'))
                    && version.starts_with(|c: char| c.is_ascii_digit())
                {
                    key = family;
                }
            }
            families.insert(key).then_some(id)
        })
        .take(5)
        .collect()
}

fn ui_catalog_json(view: &AuditView<'_>) -> String {
    let mut providers = BTreeMap::new();
    for (id, catalog) in view.catalogs {
        let detected = detected_by_id(view.detected, id);
        let config_default = view.configured_providers.get(id);
        let mut saved = view
            .overrides
            .provider_settings
            .get(id)
            .cloned()
            .unwrap_or_default();
        if id == selected_provider_value(view) {
            enrich_legacy_provider_settings(view.overrides, id, &mut saved);
        }
        providers.insert(
            id.clone(),
            serde_json::json!({
                "id": id,
                "label": detected.map_or(id.as_str(), |provider| provider.label.as_str()),
                "available": detected.is_some_and(|provider| provider.available),
                "selectable": detected.is_some_and(|provider| provider.selectable),
                "capabilities": &catalog.capabilities,
                "models": &catalog.models,
                "featured": featured_models(catalog),
                "saved": saved,
                "config_default": {
                    "model": config_default.and_then(|config| config.model.as_deref()),
                    "effort": config_default.and_then(|config| config.effort.as_deref()),
                    "fast": config_default.and_then(|config| config.fast),
                    "ultracode": config_default.and_then(|config| config.ultracode),
                },
                "source": &catalog.source,
                "note": &catalog.note,
            }),
        );
    }
    let document = serde_json::json!({
        "auto_target": view.auto_target,
        "auto_saved": {
            "model": view.overrides.model,
            "effort": view.overrides.effort,
            "fast": view.overrides.fast,
            "ultracode": view.overrides.ultracode,
        },
        "auto_config_defaults": {
            "model": view.configured_model,
            "effort": view.configured_effort,
            "fast": view.configured_fast,
            "ultracode": view.configured_ultracode,
        },
        "effort_levels": EFFORT_LEVELS,
        "providers": providers,
    });
    serde_json::to_string(&document).expect("audit UI catalog serializes")
}

fn provider_select_options(view: &AuditView<'_>, provider_value: &str) -> String {
    let auto_label = view.auto_target.map_or_else(
        || "Auto (first available configured provider)".to_owned(),
        |target| {
            format!(
                "Auto (first available configured provider) — currently {}",
                provider_display_name(view.detected, target)
            )
        },
    );
    let mut out = option_tag("auto", &auto_label, provider_value);
    for id in view.active_providers {
        if id == "custom" && !view.effective.custom_command_configured {
            continue;
        }
        let mut label = provider_display_name(view.detected, id);
        if detected_by_id(view.detected, id).is_some_and(|provider| !provider.available) {
            label.push_str(" — unavailable");
        }
        out.push_str(&option_tag(id, &label, provider_value));
    }
    if provider_value != "auto"
        && !view
            .active_providers
            .iter()
            .any(|provider| provider == provider_value)
    {
        let mut label = provider_display_name(view.detected, provider_value);
        let marker = match detected_by_id(view.detected, provider_value) {
            Some(provider) if provider.available => " — inactive",
            _ => " — unavailable",
        };
        label.push_str(marker);
        out.push_str(&option_tag(provider_value, &label, provider_value));
    }
    out
}

fn discovered_model_label(model: &sb_core::audit::DiscoveredModel) -> String {
    if model.label.contains(&model.id) {
        model.label.clone()
    } else if model.label != model.id {
        format!("{} ({})", model.label, model.id)
    } else {
        model.id.clone()
    }
}

fn model_select_options(
    catalog: Option<&ProviderCatalog>,
    config_default: Option<&str>,
    saved_model: Option<&str>,
    show_all: bool,
) -> (String, bool) {
    let current = saved_model.unwrap_or("");
    let default_label = config_default.map_or_else(
        || "Provider default".to_owned(),
        |model| format!("Config default ({model})"),
    );
    let mut out = option_tag("", &default_label, current);
    let mut saved_is_discovered = false;
    let mut has_more = false;
    if let Some(catalog) = catalog {
        let featured = featured_models(catalog);
        for model in &catalog.models {
            if Some(model.id.as_str()) == saved_model {
                saved_is_discovered = true;
            } else if !featured.contains(&model.id.as_str()) {
                has_more = true;
                if !show_all {
                    continue;
                }
            }
            out.push_str(&option_tag(
                &model.id,
                &discovered_model_label(model),
                current,
            ));
        }
    }
    if let Some(model) = saved_model.filter(|_| !saved_is_discovered) {
        out.push_str(&option_tag(model, &format!("{model} (saved)"), current));
    }
    out.push_str(&option_tag("__custom__", "Custom model ID…", current));
    (out, has_more)
}

fn effort_select_options(levels: &[&str], saved_effort: Option<&str>) -> String {
    let current = saved_effort.unwrap_or("");
    let mut out = option_tag("", "Provider default", current);
    for level in levels {
        out.push_str(&option_tag(level, level, current));
    }
    if let Some(saved) = saved_effort.filter(|saved| !saved.is_empty())
        && !levels.contains(&saved)
    {
        let label = if levels.is_empty() {
            format!("{saved} (unsupported — select Provider default to clear)")
        } else {
            format!("{saved} (saved — unsupported by model)")
        };
        out.push_str(&option_tag(saved, &label, current));
    }
    out
}

fn tristate_value(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "true",
        Some(false) => "false",
        None => "",
    }
}

fn tristate_select_options(
    current: Option<bool>,
    enabled_label: &str,
    disabled_label: &str,
    unsupported_saved: bool,
) -> String {
    let suffix = " (unsupported — select Provider default to clear)";
    let enabled = if unsupported_saved && current == Some(true) {
        format!("{enabled_label}{suffix}")
    } else {
        enabled_label.to_owned()
    };
    let disabled = if unsupported_saved && current == Some(false) {
        format!("{disabled_label}{suffix}")
    } else {
        disabled_label.to_owned()
    };
    let current = tristate_value(current);
    let mut out = option_tag("", "Provider default", current);
    out.push_str(&option_tag("true", &enabled, current));
    out.push_str(&option_tag("false", &disabled, current));
    out
}

fn provider_options_help(
    view: &AuditView<'_>,
    provider_value: &str,
    target: Option<&str>,
    catalog: Option<&ProviderCatalog>,
    saved: SavedOptionValues<'_>,
) -> String {
    let mut parts = Vec::new();
    if provider_value == "auto" {
        if let Some(target) = target {
            parts.push(format!(
                "Automatic selection currently uses {}.",
                provider_display_name(view.detected, target)
            ));
        } else {
            parts.push("Automatic selection has no active provider target.".to_owned());
        }
    } else {
        parts.push(format!(
            "Options are saved for {}.",
            provider_display_name(view.detected, provider_value)
        ));
    }
    if let Some(catalog) = catalog {
        if catalog.capabilities.effort_requires_model {
            parts.push("Effort overrides require a model without an effort variant.".to_owned());
        }
        if let Some(note) = &catalog.capabilities.options_note {
            parts.push(format!("{}.", note.trim_end_matches('.')));
        }
        if catalog.capabilities.effort_levels.is_empty() && saved.effort.is_some() {
            parts.push(
                "The saved effort override is unsupported — select Provider default to clear it."
                    .to_owned(),
            );
        }
        if !catalog.capabilities.supports_fast && saved.fast.is_some() {
            parts.push("The saved fast mode override is unsupported — select Provider default to clear it.".to_owned());
        }
        if !catalog.capabilities.supports_ultracode && saved.ultracode.is_some() {
            parts.push("The saved ultracode override is unsupported — select Provider default to clear it.".to_owned());
        }
        if let Some(note) = &catalog.note {
            parts.push(format!("Model refresh note: {note}"));
        }
    }
    parts.join(" ")
}

fn audit_settings_section(view: &AuditView<'_>) -> String {
    let provider_value = view
        .overrides
        .provider
        .as_deref()
        .unwrap_or(&view.effective.provider)
        .to_owned();
    let initial_target = if provider_value == "auto" {
        view.auto_target
    } else {
        Some(provider_value.as_str())
    };
    let catalog = initial_target.and_then(|id| view.catalogs.get(id));
    let saved = saved_option_values(view.overrides, &provider_value);
    let config_defaults = configured_defaults_for(view, &provider_value, initial_target);
    let provider_options = provider_select_options(view, &provider_value);
    let (model_options, has_more) = model_select_options(
        catalog,
        config_defaults.model,
        saved.model,
        view.show_all_models,
    );
    let (toggle_text, toggle_href) = if view.show_all_models {
        ("Show fewer", "/audit#audit-settings-form")
    } else {
        ("Show all models", "/audit?models=all#audit-settings")
    };
    let toggle_hidden = if has_more { "" } else { " hidden" };
    let expanded = view.show_all_models;

    let all_levels: Vec<&str> = EFFORT_LEVELS.to_vec();
    let provider_levels: Vec<&str> = catalog.map_or_else(Vec::new, |catalog| {
        catalog
            .capabilities
            .effort_levels
            .iter()
            .map(String::as_str)
            .collect()
    });
    let levels = if catalog.is_some() {
        &provider_levels
    } else {
        &all_levels
    };
    let effort_options = effort_select_options(levels, saved.effort);
    let effort_unsupported = catalog.is_some_and(|catalog| {
        initial_target.is_some()
            && catalog.capabilities.effort_levels.is_empty()
            && saved.effort.is_none()
    });
    let effort_hidden = if effort_unsupported { " hidden" } else { "" };
    let effort_disabled = if effort_unsupported { " disabled" } else { "" };

    let fast_supported = catalog.is_some_and(|catalog| catalog.capabilities.supports_fast);
    let fast_visible = fast_supported || saved.fast.is_some();
    let fast_hidden = if fast_visible { "" } else { " hidden" };
    let fast_disabled = if fast_visible { "" } else { " disabled" };
    let fast_enabled_label = catalog
        .and_then(|catalog| catalog.capabilities.fast_label.as_deref())
        .unwrap_or("Enabled");
    let fast_options = tristate_select_options(
        saved.fast,
        fast_enabled_label,
        "Disabled (standard)",
        saved.fast.is_some() && !fast_supported,
    );

    let ultracode_supported =
        catalog.is_some_and(|catalog| catalog.capabilities.supports_ultracode);
    let ultracode_visible = ultracode_supported || saved.ultracode.is_some();
    let ultracode_hidden = if ultracode_visible { "" } else { " hidden" };
    let ultracode_disabled = if ultracode_visible { "" } else { " disabled" };
    let ultracode_options = tristate_select_options(
        saved.ultracode,
        "Enabled (ultracode)",
        "Disabled",
        saved.ultracode.is_some() && !ultracode_supported,
    );

    let scope_value = view
        .overrides
        .scope
        .as_deref()
        .unwrap_or(&view.effective.scope);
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
        ("true", "Enabled (include split and grouping candidates)"),
        ("false", "Disabled (factual drift only)"),
    ] {
        organize_options.push_str(&option_tag(value, label, organize_value));
    }

    let mut displayed_overrides = view.overrides.clone();
    if provider_value != "auto" {
        let mut provider_displayed = displayed_overrides
            .provider_settings
            .get(&provider_value)
            .cloned()
            .unwrap_or_default();
        enrich_legacy_provider_settings(view.overrides, &provider_value, &mut provider_displayed);
        if !provider_displayed.is_empty() {
            displayed_overrides
                .provider_settings
                .insert(provider_value.clone(), provider_displayed);
        }
    }
    let displayed = AuditSettings {
        provider: Some(provider_value.clone()),
        scope: Some(scope_value.to_owned()),
        ..displayed_overrides
    };
    let help = provider_options_help(view, &provider_value, initial_target, catalog, saved);
    let open = if view.show_all_models || view.notice.is_some() {
        " open"
    } else {
        ""
    };
    format!(
        "<section id=\"audit-settings\" class=\"card\"><details class=\"audit-panel\"{open}>\
         <summary><h2>Audit settings <span class=\"muted\">Provider, model and coverage</span></h2></summary>\
         <form id=\"audit-settings-form\" method=\"post\" action=\"/audit/settings\" class=\"settings\" data-catalog=\"{}\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{}\">\
         <input type=\"hidden\" name=\"displayed\" value=\"{}\">\
         <fieldset class=\"fs\"><legend>Provider and model</legend>\
         <label>Provider <select name=\"provider\" id=\"audit-provider\">{}</select></label>\
         <div class=\"model-field\"><div><label for=\"audit-model\">Model</label>\
         <a href=\"{toggle_href}\" id=\"model-list-toggle\" aria-controls=\"audit-model\" aria-expanded=\"{expanded}\"{toggle_hidden}>{toggle_text}</a></div>\
         <select name=\"model\" id=\"audit-model\">{}</select></div>\
         <label id=\"audit-custom-model-row\" hidden>Custom model ID <input type=\"text\" name=\"custom_model\" id=\"audit-custom-model\" value=\"\" placeholder=\"Enter model ID\" maxlength=\"128\" disabled></label>\
         <label id=\"audit-effort-row\"{}>Effort <select name=\"effort\" id=\"audit-effort\"{}>{}</select></label>\
         <label id=\"audit-fast-row\"{}><span id=\"audit-fast-label\">Fast mode</span> <select name=\"fast\" id=\"audit-fast\"{}>{}</select></label>\
         <label id=\"audit-ultracode-row\"{}>Ultracode <select name=\"ultracode\" id=\"audit-ultracode\"{}>{}</select></label>\
         <p id=\"audit-options-help\" class=\"meta field-help\">{}</p></fieldset>\
         <fieldset class=\"fs\"><legend>Coverage</legend>\
         <label>Scope <select name=\"scope\">{}</select></label>\
         <label>Organize (split &amp; grouping) <select name=\"organize\">{}</select></label></fieldset>\
         <div class=\"button-row\"><button type=\"submit\" class=\"primary\">Save settings</button></div>\
         </form>\
         <p class=\"cap\">Custom commands (<span class=\"mono\">[audit] command</span>), extra arguments \
         (<span class=\"mono\">extra_args</span>), and timeouts are configured in \
         <span class=\"mono\">config.toml</span> only.</p></details></section>",
        escape(&ui_catalog_json(view)),
        escape(view.csrf),
        escape(&serde_json::to_string(&displayed).expect("audit settings serialize")),
        provider_options,
        model_options,
        effort_hidden,
        effort_disabled,
        effort_options,
        fast_hidden,
        fast_disabled,
        fast_options,
        ultracode_hidden,
        ultracode_disabled,
        ultracode_options,
        escape(&help),
        scope_options,
        organize_options
    )
}

fn provider_status(provider: Option<&DetectedProvider>) -> (&'static str, &'static str) {
    match provider {
        Some(provider) if provider.available => ("ready", "badge-ok"),
        Some(provider) if provider.binary_found && !provider.config_found => {
            ("CLI only", "badge-warn")
        }
        _ => ("missing", "badge-muted"),
    }
}

fn provider_options_summary(options: Option<&ProviderSettings>) -> String {
    let Some(options) = options.filter(|options| !options.is_empty()) else {
        return "defaults".to_owned();
    };
    let mut parts = Vec::new();
    if let Some(model) = &options.model {
        parts.push(model.clone());
    }
    if let Some(effort) = &options.effort {
        parts.push(effort.clone());
    }
    if let Some(fast) = options.fast {
        parts.push(if fast { "fast on" } else { "fast off" }.to_owned());
    }
    if let Some(ultracode) = options.ultracode {
        parts.push(
            if ultracode {
                "ultracode on"
            } else {
                "ultracode off"
            }
            .to_owned(),
        );
    }
    if parts.is_empty() {
        "defaults".to_owned()
    } else {
        parts.join(" · ")
    }
}

fn audit_providers_section(view: &AuditView<'_>) -> String {
    let csrf = escape(view.csrf);
    let pool_mode = if view.overrides.enabled_providers.is_some() {
        "Active pool: customized"
    } else if view.configured_enabled_providers {
        "Active pool: configured in config.toml"
    } else {
        "Active pool: automatic (detected locally)"
    };
    let cache_status = view.models_refreshed_at.map_or_else(
        || "Using local provider caches".to_owned(),
        |refreshed| format!("Models refreshed: {refreshed}"),
    );
    let reset_form = if view.overrides.enabled_providers.is_some() {
        let label = if view.configured_enabled_providers {
            "Reset to config default"
        } else {
            "Reset to detected"
        };
        format!(
            "<form method=\"post\" action=\"/audit/providers/reset\" class=\"inline-form\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
             <button type=\"submit\">{label}</button></form>"
        )
    } else {
        String::new()
    };
    let active = view.active_providers.len();
    let open = if active == 0 || view.notice.is_some() {
        " open"
    } else {
        ""
    };
    let mut out = format!(
        "<section id=\"audit-providers\" class=\"card\"><details class=\"audit-panel\"{open}>\
         <summary><h2>Audit providers <span class=\"muted\">{active} active &middot; tried in priority order</span></h2></summary>\
         <div class=\"provider-toolbar\">\
         <span class=\"meta\">{}</span><span class=\"meta\">{}</span>\
         <form method=\"post\" action=\"/audit/providers/refresh\" class=\"inline-form\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <button type=\"submit\">Refresh models</button></form>{}\
         </div>",
        escape(pool_mode),
        escape(&cache_status),
        reset_form
    );

    if view.active_providers.is_empty() {
        out.push_str(
            "<p class=\"notice\">No active providers. Add a provider below to run audits.</p>",
        );
    } else {
        out.push_str("<table class=\"pt\"><thead><tr><th>Priority</th><th>Provider</th><th>Status</th><th>Models</th><th>Saved options</th><th>Actions</th></tr></thead><tbody>");
        for (index, id) in view.active_providers.iter().enumerate() {
            let detected = detected_by_id(view.detected, id);
            let (status, badge) = provider_status(detected);
            let model_count = view
                .catalogs
                .get(id)
                .map_or(0, |catalog| catalog.models.len());
            let up_disabled = if index == 0 { " disabled" } else { "" };
            let down_disabled = if index + 1 == view.active_providers.len() {
                " disabled"
            } else {
                ""
            };
            let escaped_id = escape(id);
            let actions = format!(
                "<div class=\"provider-actions\">\
                 <form method=\"post\" action=\"/audit/providers/move\" class=\"inline-form\">\
                 <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
                 <input type=\"hidden\" name=\"provider\" value=\"{escaped_id}\">\
                 <input type=\"hidden\" name=\"direction\" value=\"up\">\
                 <button type=\"submit\"{up_disabled}>Up</button></form>\
                 <form method=\"post\" action=\"/audit/providers/move\" class=\"inline-form\">\
                 <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
                 <input type=\"hidden\" name=\"provider\" value=\"{escaped_id}\">\
                 <input type=\"hidden\" name=\"direction\" value=\"down\">\
                 <button type=\"submit\"{down_disabled}>Down</button></form>\
                 <form method=\"post\" action=\"/audit/providers/remove\" class=\"inline-form\">\
                 <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
                 <input type=\"hidden\" name=\"provider\" value=\"{escaped_id}\">\
                 <button type=\"submit\" class=\"reject\">Remove</button></form></div>"
            );
            out.push_str(&format!(
                "<tr><td><span class=\"prio\">#{}</span></td><td class=\"pn\">{}</td><td><span class=\"badge {}\">{}</span></td><td>{}</td><td class=\"po\">{}</td><td>{}</td></tr>",
                index + 1,
                escape(&provider_display_name(view.detected, id)),
                badge,
                status,
                escape(&count(model_count, "model", "models")),
                escape(&provider_options_summary(
                    view.effective.provider_settings.get(id)
                )),
                actions
            ));
        }
        out.push_str("</tbody></table>");
    }

    let addable: Vec<_> = view
        .detected
        .iter()
        .filter(|provider| {
            !view.active_providers.contains(&provider.id)
                && (provider.id != "custom" || view.effective.custom_command_configured)
        })
        .collect();
    if addable.is_empty() {
        out.push_str("<p class=\"cap\">All known providers are currently active.</p>");
    } else {
        let mut options = String::new();
        for provider in &addable {
            let mut label = format!("{} ({})", provider.label, provider.id);
            if !provider.available {
                label.push_str(" — unavailable");
            }
            options.push_str(&format!(
                r#"<option value="{}">{}</option>"#,
                escape(&provider.id),
                escape(&label)
            ));
        }
        out.push_str(&format!(
            "<form method=\"post\" action=\"/audit/providers/add\" class=\"inline-form add-provider\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
             <label>Add provider <select name=\"provider\">{options}</select></label>\
             <button type=\"submit\" class=\"approve\">Add provider</button></form>"
        ));
    }

    out.push_str("<details class=\"provider-details\"><summary>Detected providers</summary><table class=\"dt\"><thead><tr><th>Provider</th><th>Binary</th><th>CLI Found</th><th>Client Config</th><th>Status</th><th>Models</th></tr></thead><tbody>");
    for provider in view.detected {
        let (status, badge) = provider_status(Some(provider));
        let models = view.catalogs.get(&provider.id).map_or_else(
            || "0 models".to_owned(),
            |catalog| {
                let mut text = format!(
                    "{} · {}",
                    count(catalog.models.len(), "model", "models"),
                    catalog.source
                );
                if let Some(note) = &catalog.note {
                    text.push_str(&format!(" · {note}"));
                }
                text
            },
        );
        out.push_str(&format!(
            "<tr><td>{}</td><td data-label=\"Binary\">{}</td>\
             <td data-label=\"CLI found\">{}</td><td data-label=\"Client config\">{}</td>\
             <td><span class=\"badge {}\">{}</span> <span class=\"meta\">{}</span></td>\
             <td data-label=\"Models\">{}</td></tr>",
            escape(&format!("{} ({})", provider.label, provider.id)),
            escape(&provider.binary),
            yes_no(provider.binary_found),
            yes_no(provider.config_found),
            badge,
            status,
            escape(&provider.note),
            escape(&models)
        ));
    }
    out.push_str("</tbody></table></details></details></section>");
    out
}

/// A UTC timestamp as a `<time>` the viewer shows in the reader's time zone, or the text itself
/// when it does not parse.
fn utc_time(text: &str, fmt: &str) -> String {
    parse_utc(text).map_or_else(|| escape(text), |at| time_tag(at, fmt))
}

fn run_badge(run: &AuditRun) -> String {
    let (kind, text) = match run.status {
        AuditStatus::Running => ("warn", "running"),
        AuditStatus::SkippedUnchanged => ("off", "skipped: unchanged"),
        AuditStatus::Clean
            if run
                .maintenance
                .as_ref()
                .and_then(|m| m.after)
                .is_some_and(|after| after.errors > 0 || after.conflicts > 0) =>
        {
            ("warn", "no fixes")
        }
        AuditStatus::Clean => ("ok", "clean"),
        AuditStatus::Applied => ("ok", "applied"),
        AuditStatus::Proposed => ("acc", "proposed"),
        AuditStatus::Refused => ("warn", "nothing fixed"),
        AuditStatus::Failed => ("bad", "failed"),
    };
    let mut out = badge(kind, text);
    if !run.refused.is_empty() {
        out.push_str(&badge(
            "warn",
            &count(run.refused.len(), "fix refused", "fixes refused"),
        ));
    }
    out
}

/// The verified findings a run could not fix: the notes, what was wrong and the rule.
fn run_refused(run: &AuditRun) -> String {
    if run.refused.is_empty() {
        return String::new();
    }
    let rows: String = run
        .refused
        .iter()
        .map(|fix| {
            format!(
                "<li><code>{}</code>: {} <span class=\"muted\">Refused ({}): {}</span></li>",
                shown(&fix.note_paths().join(", ")),
                shown(&truncate_chars(&fix.finding, 240)),
                shown(&fix.rule),
                shown(&truncate_chars(&fix.reason, 240)),
            )
        })
        .collect();
    format!("<ul class=\"reason\">{rows}</ul>")
}

fn run_duration(run: &AuditRun) -> Option<String> {
    let secs = parse_utc(run.finished_at.as_deref()?)? - parse_utc(&run.started_at)?;
    Some(match secs {
        ..0 => return None,
        0..60 => format!("{secs} s"),
        60..3_600 => format!("{} min {} s", secs / 60, secs % 60),
        _ => format!("{} h {} min", secs / 3_600, secs % 3_600 / 60),
    })
}

fn run_proposals(view: &AuditView<'_>, run: &AuditRun) -> String {
    if run.proposals_created.is_empty() {
        return String::new();
    }
    let links: Vec<String> = run
        .proposals_created
        .iter()
        // The whole id: audit ids are descriptive, and their 12-character short ids collide
        // (`audit-2026-12-05-…` twice in one run).
        .map(
            |id| match view.proposal_states.get(id).map(String::as_str) {
                Some("pending") => format!(
                    r#"<a href="/proposals/{}">{}</a>"#,
                    encode_segment(id),
                    escape(id)
                ),
                Some(state) if matches!(state, "committed" | "withdrawn" | "refused") => format!(
                    r#"<span class="meta mono">{} ({})</span>"#,
                    escape(id),
                    escape(state)
                ),
                _ => format!(r#"<span class="meta mono">{}</span>"#, escape(id)),
            },
        )
        .collect();
    format!(
        r#"<span class="props">{}: {}</span>"#,
        if links.len() == 1 {
            "Proposal"
        } else {
            "Proposals"
        },
        links.join(" &middot; ")
    )
}

fn runs_section(view: &AuditView<'_>) -> String {
    let runs = &view.runs;
    let mut out = format!(
        "<section id=\"audit-runs\" class=\"card\"><div class=\"ch\"><h2>Recent audit runs</h2>\
         <span class=\"muted\">{} &middot; times in <span data-tz>UTC</span></span>",
        count(runs.total, "run", "runs")
    );
    if runs.pages > 1 {
        let link = |label: &str, page: usize| {
            if (1..=runs.pages).contains(&page) {
                format!(r#"<a href="/audit?page={page}#audit-runs">{label}</a>"#)
            } else {
                format!(r#"<span aria-disabled="true">{label}</span>"#)
            }
        };
        out.push_str(&format!(
            r#"<nav class="run-pages" aria-label="Audit history">{}<span>Page {} of {}</span>{}</nav>"#,
            link("Newer", runs.number - 1),
            runs.number,
            runs.pages,
            link("Older", runs.number + 1),
        ));
    }
    out.push_str("</div>");
    if !view.unreadable_runs.is_empty() {
        out.push_str(&format!(
            "<p class=\"error\" role=\"alert\">Unreadable run files skipped: {}</p>",
            escape(&view.unreadable_runs.join(", "))
        ));
    }
    if runs.rows.is_empty() {
        out.push_str("<p class=\"empty\">No audit runs recorded.</p></section>");
        return out;
    }
    out.push_str("<ol class=\"runs\">");
    for run in runs.rows {
        let detail = if run.status == AuditStatus::Failed {
            run.error.as_deref().unwrap_or(&run.summary)
        } else {
            &run.summary
        };
        let mut changes = format!(
            "{} · {}",
            count(run.changed_vault_files, "file", "files"),
            count(run.changed_repos, "repository", "repositories")
        );
        if run.split_candidates > 0 {
            changes.push_str(&format!(
                " · {}",
                count(run.split_candidates, "split", "splits")
            ));
        }
        if run.group_candidates > 0 {
            changes.push_str(&format!(
                " · {}",
                count(run.group_candidates, "group", "groups")
            ));
        }
        let engine: Vec<&str> = [
            Some(run.provider.as_str()),
            run.model.as_deref(),
            run.effort.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect();
        let duration = run_duration(run)
            .map(|d| format!(" &middot; {d}"))
            .unwrap_or_default();
        let mut receipts = String::new();
        if let Some(measured) = run.maintenance.as_ref().and_then(|m| m.summary()) {
            receipts.push_str(&format!("<a href=\"/health\">{}</a>", escape(&measured)));
        }
        for (id, sha) in &run.applied {
            receipts.push_str(&format!(
                "<span>Applied <code>{}</code> at <code title=\"{}\">{}</code></span>",
                escape(id),
                escape(sha),
                escape(&sha.chars().take(12).collect::<String>()),
            ));
        }
        out.push_str(&format!(
            "<li class=\"run\"><div class=\"r1\">{}{}<span class=\"muted\">{}{}{} &middot; {} scope</span>\
             <span class=\"engine\">{}</span></div><div class=\"r2\"><span class=\"muted\">{}</span>{receipts}{}</div>\
             <p class=\"reason\">{}</p>{}</li>",
            run_badge(run),
            utc_time(&run.started_at, "dhm"),
            escape(&run.trigger),
            if run.forced { " (forced)" } else { "" },
            duration,
            escape(&run.scope),
            escape(&engine.join(" · ")),
            escape(&changes),
            run_proposals(view, run),
            escape(&truncate_chars(detail, 240)),
            run_refused(run),
        ));
    }
    out.push_str("</ol></section>");
    out
}

/// `/audit`: provider discovery, safe audit settings, a manual run trigger and run history.
pub fn audit_page(view: AuditView<'_>) -> String {
    let effective = view.effective;
    let provider = if effective.provider == "auto"
        && let Some(target) = view.auto_target
    {
        format!("auto -> {target}")
    } else {
        effective.provider.clone()
    };
    let model = effective.model.as_deref().unwrap_or("provider default");
    let effort = effective.effort.as_deref().unwrap_or("provider default");
    let tristate = |value: Option<bool>| match value {
        Some(true) => "enabled",
        Some(false) => "disabled",
        None => "provider default",
    };
    let last_run = view.runs.latest;
    let usable = if effective.provider == "auto" {
        view.auto_target.is_some()
    } else {
        view.detected
            .iter()
            .any(|p| p.id == effective.provider && p.selectable)
    };
    let pill = if view.running {
        r#"<span class="pill p-warn"><span class="dot"></span>Audit running</span>"#
    } else if !usable {
        r#"<span class="pill p-warn"><span class="dot"></span>No provider</span>"#
    } else if last_run.is_some_and(|run| run.status == AuditStatus::Failed) {
        r#"<span class="pill p-warn"><span class="dot"></span>Last run failed</span>"#
    } else {
        r#"<span class="pill p-ok"><span class="dot"></span>Ready</span>"#
    };
    let completed = view.watermark.last_completed_at.as_deref();
    let when = completed
        .map(|at| {
            format!(
                r#"<span class="when">Last completed {}</span>"#,
                utc_time(at, "dhm")
            )
        })
        .unwrap_or_default();
    let mut body = format!(
        "<div class=\"sb audit\"><header class=\"hd\"><h1>Audit</h1>{pill}{when}</header>{}",
        render_notice(view.notice)
    );
    if let Some(error) = &view.last_error {
        body.push_str(&format!(
            r#"<p class="error" role="alert">The last manual audit could not start: {}</p>"#,
            escape(error)
        ));
    }
    if !usable {
        body.push_str(
            r#"<p class="error" role="alert">No provider can run an audit now, so the next scheduled audit will fail. Install one or enable it under Providers.</p>"#,
        );
    }
    if view.running {
        body.push_str(
            r#"<p class="notice" role="status">An audit is currently running in the background. Refresh to see the result.</p>"#,
        );
    }

    let facts: String = [
        ("Provider", escape(&provider)),
        ("Model", escape(model)),
        ("Effort", escape(effort)),
        ("Fast mode", tristate(effective.fast).to_owned()),
        ("Ultracode", tristate(effective.ultracode).to_owned()),
        ("Scope", escape(&effective.scope)),
        (
            "Organize",
            if effective.organize {
                "enabled"
            } else {
                "disabled"
            }
            .to_owned(),
        ),
        ("Timeout", format!("{} seconds", effective.timeout_secs)),
        (
            "Custom command",
            if effective.custom_command_configured {
                "configured in config.toml"
            } else {
                "not configured"
            }
            .to_owned(),
        ),
    ]
    .iter()
    .map(|(term, value)| format!("<div><dt>{term}</dt><dd>{value}</dd></div>"))
    .collect();
    let baseline = match (completed, &view.watermark.last_vault_head) {
        (Some(at), Some(head)) => format!(
            "Last completed audit: {} &middot; Vault HEAD <span class=\"mono\">{}</span>",
            utc_time(at, "dhm"),
            escape(&head.chars().take(12).collect::<String>())
        ),
        (Some(at), None) => format!("Last completed audit: {}", utc_time(at, "dhm")),
        _ => "No completed audit baseline.".to_owned(),
    };
    body.push_str(&format!(
        "<div class=\"two\"><section id=\"audit-summary\" class=\"card\"><div class=\"ch\"><h2>Status summary</h2>\
         <span class=\"muted\">what the next run uses</span></div><dl class=\"facts spec\">{facts}</dl>\
         <p class=\"cap\">{baseline}</p></section>"
    ));

    let disabled = if view.running { " disabled" } else { "" };
    let full_scope = effective.scope == "full";
    let run_help = if full_scope {
        "Full audits always invoke the selected provider to inspect the Vault and registered repositories. Manual runs send all fixes to Proposals for review."
    } else {
        "Incremental audits skip the provider when all inputs are covered and unchanged. Scheduled runs can revisit outstanding repairs on a new day. Manual runs send all fixes to Proposals for review."
    };
    let run_buttons = if full_scope {
        format!(
            r#"<button type="submit" name="force" value="true" class="primary"{disabled}>Run full audit</button>"#
        )
    } else {
        format!(
            r#"<button type="submit" name="force" value="" class="primary"{disabled}>Run incremental audit</button><button type="submit" name="force" value="true"{disabled}>Force run</button>"#
        )
    };
    let last = last_run
        .map(|run| {
            format!(
                "<div class=\"lastrun\"><span class=\"lbl\">Last run</span>{}{}<span class=\"muted\">{} &middot; {} applied &middot; {}</span></div>",
                run_badge(run),
                utc_time(&run.started_at, "dhm"),
                escape(&run.trigger),
                run.applied.len(),
                count(run.proposals_created.len(), "proposal", "proposals"),
            )
        })
        .unwrap_or_default();
    body.push_str(&format!(
        "<section id=\"audit-run\" class=\"card\"><div class=\"ch\"><h2>Run audit</h2>\
         <span class=\"muted\">{} scope</span></div>\
         <form method=\"post\" action=\"/audit/run\" class=\"button-row\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{}\">{run_buttons}</form>\
         <p class=\"cap\">{run_help}</p>{last}</section></div>",
        escape(&effective.scope),
        escape(view.csrf),
    ));

    body.push_str(&audit_settings_section(&view));
    body.push_str(&audit_providers_section(&view));
    body.push_str(&organize_section(view.organize_report.as_ref()));
    body.push_str(&runs_section(&view));
    body.push_str("</div>");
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
            outdated: None,
            manifest: None,
        }
    }

    /// The owner sees everything the approval would commit, and before the button that it can no
    /// longer be applied.
    #[test]
    fn a_review_shows_hidden_text_provenance_and_an_overtaken_proposal() {
        let mut p = proposal(1, 0);
        p.request_reason = "Tidy\u{200b}up\u{e0041}".into();
        p.manifest = Some(sb_core::proposals::DiffManifest {
            version: 1,
            request_id: "req-1".into(),
            input_digest: String::new(),
            reason: p.request_reason.clone(),
            observed: Some("2026-03-04".into()),
            sources: vec!["The owner, in \u{202e}chat".into()],
            changes: Vec::new(),
            rewrites: Vec::new(),
            paths: vec!["Notes/n0.md".into()],
            approvals: Default::default(),
            purge: None,
            manual_review: false,
            audit_run_id: None,
        });
        p.outdated = Some(sb_core::proposals::Outdated {
            code: "stale".into(),
            detail: "these paths do not hold the revision read".into(),
            paths: vec!["Notes/n0.md".into()],
        });
        let queue = [p];
        let page = proposal_page(&queue, 0, "t", 0.0, None, Countdown::Disabled);
        let list = proposals_page(&queue, 0.0, None, false, Countdown::Disabled);
        for html in [&page, &list] {
            assert!(html.contains("Tidy\\u{200b}up\\u{e0041}"), "{html}");
            assert!(html.contains("can no longer be applied"), "{html}");
        }
        assert!(page.contains("Observed 2026-03-04") && page.contains("\\u{202e}chat"));
        let notice = page.find("Moved: Notes/n0.md").expect("the moved path");
        assert!(notice < page.find(">Approve</button>").unwrap());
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
    fn proposal_page_summarizes_the_change_before_the_diff() {
        use sb_core::proposals::{DiffManifest, ExplicitChange};
        let path = "Notes/<b>x</b>.md";
        let mut p = proposal(1, 0);
        p.approvals = [(path.to_owned(), vec!["rule_change".to_owned()])].into();
        p.manifest = Some(DiffManifest {
            version: 1,
            request_id: "req-1".into(),
            input_digest: String::new(),
            reason: "Reason".into(),
            observed: None,
            sources: Vec::new(),
            changes: vec![ExplicitChange {
                kind: "put".into(),
                path: path.into(),
                to: None,
                successor: None,
                before_revision: Some("r1".into()),
                before_text: Some("# <i>Top</i>\nold\n".into()),
                after_revision: Some("r2".into()),
                after_text: Some("# <i>Top</i>\nnew\x1b[2J\n".into()),
                blanked: false,
            }],
            rewrites: Vec::new(),
            paths: vec![path.into()],
            approvals: p.approvals.clone(),
            purge: None,
            manual_review: false,
            audit_run_id: None,
        });
        let queue = [p];
        let html = proposal_page(&queue, 0, "t", 0.0, None, Countdown::Disabled);
        let (summary, diff) = html.split_once("<pre class=\"diff").expect("a diff");
        assert!(
            summary
                .contains("<h3>What changes</h3><p class=\"summary-head\">1 document updated</p>")
                && summary.contains(
                    "<span class=\"act act-update\">Update</span>\
                     <a class=\"mono\" href=\"#file-0\">Notes/&lt;b&gt;x&lt;/b&gt;.md</a>\
                     <span class=\"meta\">+1 -1 lines, in &lt;i&gt;Top&lt;/i&gt;</span>"
                )
                && summary.contains(
                    "<h3>Why review is needed</h3><p class=\"meta\">This change set</p><ul>\
                     <li><span class=\"reason\">changes a rule document</span>\
                     <span class=\"kinds\"><span>rule_change</span></span>\
                     <span class=\"meta mono\">Notes/&lt;b&gt;x&lt;/b&gt;.md</span></li>"
                )
                && summary.contains("id=\"file-0\""),
            "{summary}"
        );
        // The exact diff and the decision forms follow, untouched and escaped.
        assert!(
            diff.contains("<span class=\"add\">+new\\x1b[2J</span>")
                && diff.contains("action=\"/proposals/req-1/approve\"")
                && diff.contains("action=\"/proposals/req-1/reject\""),
            "{diff}"
        );
        assert!(!html.contains("<b>") && !html.contains("<i>") && !html.contains('\x1b'));
    }

    /// 2026-12-03T15:41:24Z.
    const NOW: f64 = 1_796_312_484.0;

    fn status_report() -> StatusReport {
        StatusReport {
            status: "ok",
            attention: Vec::new(),
            versions: crate::status::Versions {
                release: env!("CARGO_PKG_VERSION_MAJOR").into(),
                sqlite: "3.54.1".into(),
                git: "2.48.0".into(),
                vectors_in_build: false,
            },
            vault: crate::status::VaultState {
                path: "/vault".into(),
                state_path: "/state".into(),
                branch: "refs/heads/main".into(),
                head: "abcdef1234567890".into(),
                settled: Some("abcdef1234567890".into()),
                settled_at_head: true,
                interrupted: false,
            },
            index: sb_core::view::IndexStatus {
                index_ready: true,
                ..Default::default()
            },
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
            audits: Default::default(),
            audits_unread: None,
            doc_limits: crate::status::DocLimits {
                soft: 8_000,
                max: 16_000,
                existing_max: 20_000,
            },
        }
    }

    #[test]
    fn status_page_escapes_the_journal_and_flags_anomalies_only_when_present() {
        let mut report = status_report();
        let rendered = status_page(&report, NOW, Countdown::Disabled);
        assert!(
            rendered.contains("No vault commits or record skips yet."),
            "{rendered}"
        );
        assert!(
            rendered.contains("Usage metrics are unavailable"),
            "{rendered}"
        );
        report.recent_reasons = vec![crate::status::ReasonLine {
            when: "2026-12-03T09:00:00Z".into(),
            repository: "/srv/my projects/app".into(),
            reason: "Formatting <only>".into(),
            commit: "0123456789abcdef0123".into(),
            vault_commit: "f".repeat(40),
        }];
        let rendered = status_page(&report, NOW, Countdown::Disabled);
        assert!(rendered.contains("Formatting &lt;only&gt;"), "{rendered}");
        assert!(!rendered.contains("Formatting <only>"), "{rendered}");
        assert!(rendered.contains("app · 0123456<") && !rendered.contains("01234567"));
        assert!(
            rendered.contains("1 entry: 0 vault commits and 1 record skip"),
            "{rendered}"
        );
        report.recent_reasons.clear();
        assert!(!status_page(&report, NOW, Countdown::Disabled).contains("Approval anomalies"));
        report.approval_anomalies = vec!["deadbeef<1>".into()];
        let rendered = status_page(&report, NOW, Countdown::Disabled);
        assert!(
            rendered.contains("Approval anomalies: deadbeef&lt;1&gt;"),
            "{rendered}"
        );
        assert!(rendered.contains("1 approval anomaly"), "{rendered}");
    }

    /// The page is "Operational" only while nothing it knows of speaks against it, and says what
    /// does.
    #[test]
    fn status_page_says_what_keeps_it_from_being_operational() {
        use sb_core::audit::{AuditStatus, Schedule};

        let good = || {
            let mut report = status_report();
            report.health.available = true;
            report
        };
        let shown = |mut report: StatusReport| {
            report.attention = crate::status::attention(&report, NOW);
            let page = status_page(&report, NOW, Countdown::Disabled);
            assert_eq!(
                page.contains("Operational"),
                report.attention.is_empty(),
                "{page}"
            );
            for reason in &report.attention {
                assert!(page.contains(&escape(reason)), "{reason}\n{page}");
            }
            report.attention.join(" ")
        };
        assert_eq!(shown(good()), "");
        // A commit of the owner's own, not settled yet, is ordinary.
        let mut report = good();
        report.vault.settled_at_head = false;
        assert_eq!(shown(report), "");

        let mut report = good();
        report.vault.interrupted = true;
        report.index.index_stale = true;
        assert!(shown(report).contains("second-brain recover"));
        let mut report = good();
        report.index.index_stale = true;
        assert!(shown(report).contains("The index lags the Vault"));
        let mut report = good();
        report.index.index_ready = false;
        assert!(shown(report).contains("The index has not been built"));
        let mut report = good();
        report.health.errors = 2;
        assert!(shown(report).contains("Health has 2 errors."));
        let mut report = good();
        report.health.available = false;
        assert!(shown(report).contains("Health could not be read."));
        let mut report = good();
        report.approval_anomalies = vec!["a".repeat(40)];
        assert!(shown(report).contains("1 commit does not say how the owner approved it."));
        let mut report = good();
        report.audits = Schedule {
            last_started: Some("2026-12-03T02:00:00Z".into()),
            last_status: Some(AuditStatus::Failed),
            last_finished: Some("2026-11-29T02:10:00Z".into()),
        };
        assert!(shown(report).contains("No scheduled audit has finished since 2026-11-29."));
    }

    #[test]
    fn status_page_renders_every_section_without_inline_style() {
        use sb_core::health::Finding;
        use sb_core::metrics::{NoteCount, OutcomeRow, UsageRow, UsageSummary};

        let mut report = status_report();
        let row = |client: &str, tool: &str, ok: i64, errors: i64| UsageRow {
            client: client.into(),
            tool: tool.into(),
            transport: "cli".into(),
            ok,
            empty: 0,
            refused: 0,
            errors,
            total_ms: (ok + errors) * 30,
        };
        let rows = vec![
            row("cli", "pull", 2_610, 56),
            row("codex", "pull_note", 909, 0),
            row("<b>x</b>", "search", 10, 3),
        ];
        report.usage = UsageSummary {
            available: true,
            calls_7d: 3_588,
            calls_30d: 3_588,
            last_7d: rows.clone(),
            outcomes_7d: vec![OutcomeRow {
                tool: "search".into(),
                outcome: "empty".into(),
                code: String::new(),
                calls: 7,
            }],
            last_30d: rows,
            dropped_events: 0,
            top_read: vec![NoteCount {
                path: "Notes/services.md".into(),
                reads: 52,
                writes: 17,
            }],
        };
        report.graph = Some(sb_search::GraphSummary {
            nodes: 5_676,
            edges: 8_573,
            orphan_notes: 0,
            broken_links: 0,
        });
        let mut pending = proposal(3, 0);
        pending.request_reason = "Group <services>".into();
        pending.created_at = NOW - 17.0 * 3_600.0;
        report.pending_proposals = vec![pending];
        report.health = crate::status::HealthCounts {
            available: true,
            verdict: "1 error".into(),
            errors: 1,
            advisories: 1,
            information: 15,
            uncommitted_documents: 0,
            never_checked: BTreeMap::from([("Notes".into(), 3), ("Projects".into(), 117)]),
            top_errors: vec![Finding {
                kind: "broken_anchor".into(),
                paths: vec!["Notes/a.md".into()],
                detail: "The link points at #gone.".into(),
                next_step: "Fix the anchor.".into(),
                code: None,
            }],
            top_advisories: vec![Finding {
                kind: "doc_soft_limit".into(),
                paths: vec!["Notes/services.md".into()],
                detail: "The document has 8809 characters, over the soft limit of 8000.".into(),
                next_step: "Review whether this document holds more than one responsibility."
                    .into(),
                code: None,
            }],
            unavailable_reason: None,
        };
        report.recent_commits = vec![crate::status::CommitLine {
            commit: "c".repeat(40),
            short: "cccccccccccc".into(),
            time: 1_796_312_109,
            author: "core".into(),
            subject: "WIP: Record <release>".into(),
            approved: None,
            proposal_id: None,
        }];
        report.coldest_notes = vec![crate::status::ColdNote {
            path: "Archive/old-note.md".into(),
            committed_at: Some(1_794_999_394.0),
        }];
        let page = status_page(&report, NOW, Countdown::Disabled);
        for needle in [
            "Needs a decision",
            "oldest waiting 17 h",
            "Traffic",
            "Tools",
            "Governance",
            "Health",
            "Notes",
            "Change journal",
            "0 orphans &middot; 0 broken links",
            "+809",
            r#"class="meter""#,
            r#"class="ar err""#,
            r#"<a class="chip" href="/proposals/req-1">req-1</a>"#,
            "The 30-day window currently matches the 7-day one.",
            r#"<span class="tag">WIP</span>Record &lt;release&gt;"#,
            r#"<time datetime="2026-12-03T15:35:09Z" data-fmt="hm">15:35</time>"#,
            "15 d",
            "Never checked: Projects 117, Notes 3.",
            "120 documents never checked",
            "Without a result: search found nothing <b>7</b>",
        ] {
            assert!(page.contains(needle), "{needle}\n{page}");
        }
        // Dynamic strings are escaped wherever they land: tables, tooltips and labels.
        assert!(
            !page.contains("<b>x</b>") && page.contains("&lt;b&gt;x&lt;/b&gt;"),
            "{page}"
        );
        assert!(page.contains("Group &lt;services&gt;"), "{page}");
        // The viewer's CSP has style-src 'self' and script-src 'self': nothing inline.
        assert!(!page.contains(" style="), "{page}");
        assert!(!page.contains("<style"), "{page}");
        assert_eq!(page.matches("<script").count(), 1, "only app.js");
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
            fast: None,
            ultracode: None,
            enabled_providers: None,
            provider_settings: BTreeMap::new(),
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
            fast: None,
            ultracode: None,
            status: AuditStatus::Proposed,
            vault_head: Some("0123456789abcdef".to_owned()),
            fingerprint: None,
            changed_vault_files: 2,
            changed_repos: 1,
            health_errors: 0,
            health_advisories: 0,
            maintenance: None,
            proposals_created: vec!["proposal-1".to_owned()],
            applied: BTreeMap::new(),
            refused: Vec::new(),
            summary: "One verified fix was proposed.".to_owned(),
            error: None,
        }
    }

    fn test_catalogs(detected: &[DetectedProvider]) -> BTreeMap<String, ProviderCatalog> {
        detected
            .iter()
            .filter_map(|provider| {
                sb_core::audit::provider_capabilities(&provider.id).map(|capabilities| {
                    (
                        provider.id.clone(),
                        ProviderCatalog {
                            provider_id: provider.id.clone(),
                            capabilities,
                            models: Vec::new(),
                            source: "test".to_owned(),
                            note: None,
                        },
                    )
                })
            })
            .collect()
    }

    fn catalog_with_models(
        id: &str,
        models: Vec<sb_core::audit::DiscoveredModel>,
    ) -> ProviderCatalog {
        ProviderCatalog {
            provider_id: id.to_owned(),
            capabilities: sb_core::audit::provider_capabilities(id).unwrap(),
            models,
            source: "test".to_owned(),
            note: None,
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
        let catalogs = test_catalogs(detected);
        let active_providers: Vec<String> = detected
            .iter()
            .filter(|provider| provider.selectable)
            .map(|provider| provider.id.clone())
            .collect();
        let configured_providers = BTreeMap::new();
        audit_page(AuditView {
            csrf: "csrf-token",
            notice: None,
            detected,
            overrides,
            effective,
            active_providers: &active_providers,
            catalogs: &catalogs,
            show_all_models: false,
            models_refreshed_at: None,
            auto_target: None,
            configured_model: None,
            configured_effort: None,
            configured_fast: None,
            configured_ultracode: None,
            configured_providers: &configured_providers,
            configured_enabled_providers: false,
            configured_organize: true,
            watermark,
            runs: RunPage::new(runs, 1),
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
        run.applied
            .insert(format!("fix-{xss}"), format!("abcdef987654\"{xss}"));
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
        assert!(page.contains("Applied <code>fix-&lt;script&gt;"));
        assert!(page.contains("abcdef987654&quot;&lt;script&gt;"));
        assert!(page.contains("1 applied") && !page.contains("/proposals/fix-"));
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
                r#"<button type="submit" name="force" value="true" class="primary">Run full audit</button>"#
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
        let provider_select = empty
            .split_once(r#"id="audit-provider""#)
            .unwrap()
            .1
            .split_once("</select>")
            .unwrap()
            .0;
        assert!(!provider_select.contains("value=\"missing\""), "{empty}");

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
    fn no_submissions_does_not_mean_the_remaining_conflict_was_resolved() {
        let mut run = audit_run("timer");
        run.trigger = "timer".into();
        run.status = AuditStatus::Clean;
        run.proposals_created.clear();
        let counts = sb_core::audit::HealthCounts {
            conflicts: 1,
            ..Default::default()
        };
        run.maintenance = Some(sb_core::audit::Maintenance {
            page: 2,
            repairs_only: true,
            before: counts,
            after: Some(counts),
        });
        let page = render_audit(
            &[],
            &AuditSettings::default(),
            &effective_audit(),
            &AuditWatermark::default(),
            &[run],
            &[],
            false,
        );
        assert!(page.contains("no fixes"));
        assert!(page.contains(r#"<a href="/health">Health check: conflicts: 1 to 1</a>"#));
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
        let catalogs = BTreeMap::new();
        let active_providers = Vec::new();
        let configured_providers = BTreeMap::new();
        let page = audit_page(AuditView {
            csrf: "csrf-token",
            notice: None,
            detected: &[],
            overrides: &AuditSettings::default(),
            effective: &effective_audit(),
            active_providers: &active_providers,
            catalogs: &catalogs,
            show_all_models: false,
            models_refreshed_at: None,
            auto_target: None,
            configured_model: None,
            configured_effort: None,
            configured_fast: None,
            configured_ultracode: None,
            configured_providers: &configured_providers,
            configured_enabled_providers: false,
            configured_organize: true,
            watermark: &AuditWatermark::default(),
            runs: RunPage::new(&runs, 1),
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
            page.contains("Enabled (include split and grouping candidates)"),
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

    #[test]
    fn compact_models_keep_pins_and_the_saved_version_without_hiding_the_full_catalog() {
        let models = [
            ("pinned", "Pinned"),
            ("claude-example-5-1", "Example 5.1"),
            ("claude-example-5", "Example 5"),
            ("claude-example-4", "Example 4"),
            ("example", "example -> claude-example-5-1"),
            ("claude-small-4", "Small 4"),
        ]
        .into_iter()
        .map(|(id, label)| sb_core::audit::DiscoveredModel {
            id: id.to_owned(),
            label: label.to_owned(),
            effort_levels: vec![],
            supports_fast: None,
            supports_ultracode: None,
        })
        .collect();
        let catalog = catalog_with_models("claude-code", models);
        let options = |saved, all| model_select_options(Some(&catalog), None, Some(saved), all);
        let (short, more) = options("claude-example-4", false);
        assert!(more);
        assert!(short.contains("Pinned") && short.contains("Small 4"));
        assert!(short.contains("Example 5.1") && !short.contains(r#"value="claude-example-5""#));
        assert!(!short.contains(r#"value="example""#));
        assert!(short.contains(r#"value="claude-example-4" selected"#));
        let (expanded, _) = options("claude-example-4", true);
        assert!(expanded.contains(r#"value="example""#));
        assert!(expanded.contains(r#"value="claude-example-5""#));
        assert!(expanded.contains(r#"value="claude-example-4" selected"#));
        for all in [false, true] {
            let (custom, _) = options("private/custom", all);
            assert!(custom.contains(r#"value="private/custom" selected"#));
            assert!(custom.contains(r#"value="__custom__""#));
        }
    }

    #[test]
    fn audit_page_renders_the_auto_target_catalog_and_capability_controls() {
        let detected = vec![
            detected_provider("codex", true, true),
            detected_provider("claude-code", true, true),
        ];
        let active_providers = vec!["codex".to_owned(), "claude-code".to_owned()];
        let catalogs = BTreeMap::from([(
            "codex".to_owned(),
            catalog_with_models(
                "codex",
                vec![sb_core::audit::DiscoveredModel {
                    id: "model-one".to_owned(),
                    label: "Model One".to_owned(),
                    effort_levels: vec!["high".to_owned()],
                    supports_fast: Some(false),
                    supports_ultracode: None,
                }],
            ),
        )]);
        let configured_providers = BTreeMap::new();
        let overrides = AuditSettings::default();
        let effective = effective_audit();
        let states = BTreeMap::new();
        let page = audit_page(AuditView {
            csrf: "csrf-token",
            notice: None,
            detected: &detected,
            overrides: &overrides,
            effective: &effective,
            active_providers: &active_providers,
            catalogs: &catalogs,
            show_all_models: false,
            models_refreshed_at: Some("2026-01-01T00:00:00Z"),
            auto_target: Some("codex"),
            configured_model: None,
            configured_effort: None,
            configured_fast: None,
            configured_ultracode: None,
            configured_providers: &configured_providers,
            configured_enabled_providers: false,
            configured_organize: true,
            watermark: &AuditWatermark::default(),
            runs: RunPage::new(&[], 1),
            unreadable_runs: &[],
            last_error: None,
            proposal_states: &states,
            organize_report: None,
            running: false,
            countdown: Countdown::Disabled,
        });
        for needle in [
            "<dt>Provider</dt><dd>auto -&gt; codex</dd>",
            r#"<details class="audit-panel"><summary><h2>Audit settings "#,
            r#"<details class="audit-panel"><summary><h2>Audit providers "#,
            "Auto (first available configured provider) — currently Provider codex (codex)",
            r#"<option value="model-one">Model One (model-one)</option>"#,
            r#"<label id="audit-fast-row">"#,
            "priority service tier",
            r#"<label id="audit-ultracode-row" hidden>"#,
            "Models refreshed: 2026-01-01T00:00:00Z",
            "Active pool: automatic (detected locally)",
            "<summary>Detected providers</summary>",
        ] {
            assert!(page.contains(needle), "{needle}\n{page}");
        }
        assert!(page.contains(r#"data-catalog="{&quot;"#), "{page}");
        assert!(!page.contains("style="), "{page}");
    }

    #[test]
    fn audit_page_preselects_concrete_provider_settings() {
        let detected = vec![detected_provider("claude-code", true, true)];
        let active_providers = vec!["claude-code".to_owned()];
        let catalogs = BTreeMap::from([(
            "claude-code".to_owned(),
            catalog_with_models("claude-code", Vec::new()),
        )]);
        let configured_providers = BTreeMap::new();
        let overrides = AuditSettings {
            provider: Some("claude-code".to_owned()),
            provider_settings: BTreeMap::from([(
                "claude-code".to_owned(),
                ProviderSettings {
                    model: Some("custom-model".to_owned()),
                    effort: Some("high".to_owned()),
                    fast: Some(false),
                    ultracode: Some(true),
                },
            )]),
            ..Default::default()
        };
        let mut effective = effective_audit();
        effective.provider = "claude-code".to_owned();
        effective.provider_settings = overrides.provider_settings.clone();
        let states = BTreeMap::new();
        let page = audit_page(AuditView {
            csrf: "csrf-token",
            notice: None,
            detected: &detected,
            overrides: &overrides,
            effective: &effective,
            active_providers: &active_providers,
            catalogs: &catalogs,
            show_all_models: false,
            models_refreshed_at: None,
            auto_target: None,
            configured_model: None,
            configured_effort: None,
            configured_fast: None,
            configured_ultracode: None,
            configured_providers: &configured_providers,
            configured_enabled_providers: false,
            configured_organize: true,
            watermark: &AuditWatermark::default(),
            runs: RunPage::new(&[], 1),
            unreadable_runs: &[],
            last_error: None,
            proposal_states: &states,
            organize_report: None,
            running: false,
            countdown: Countdown::Disabled,
        });
        for needle in [
            r#"<option value="custom-model" selected>custom-model (saved)</option>"#,
            r#"<option value="high" selected>high</option>"#,
            r#"<option value="false" selected>Disabled (standard)</option>"#,
            r#"<option value="true" selected>Enabled (ultracode)</option>"#,
            "custom-model · high · fast off · ultracode on",
            "&quot;provider_settings&quot;",
        ] {
            assert!(page.contains(needle), "{needle}\n{page}");
        }
    }

    #[test]
    fn audit_page_hides_effort_for_providers_without_effort_support() {
        let detected = vec![detected_provider("devin", true, true)];
        let active_providers = vec!["devin".to_owned()];
        let catalogs =
            BTreeMap::from([("devin".to_owned(), catalog_with_models("devin", Vec::new()))]);
        let configured_providers = BTreeMap::new();
        let overrides = AuditSettings {
            provider: Some("devin".to_owned()),
            ..Default::default()
        };
        let mut effective = effective_audit();
        effective.provider = "devin".to_owned();
        let states = BTreeMap::new();
        let page = audit_page(AuditView {
            csrf: "csrf-token",
            notice: None,
            detected: &detected,
            overrides: &overrides,
            effective: &effective,
            active_providers: &active_providers,
            catalogs: &catalogs,
            show_all_models: false,
            models_refreshed_at: None,
            auto_target: None,
            configured_model: None,
            configured_effort: None,
            configured_fast: None,
            configured_ultracode: None,
            configured_providers: &configured_providers,
            configured_enabled_providers: false,
            configured_organize: true,
            watermark: &AuditWatermark::default(),
            runs: RunPage::new(&[], 1),
            unreadable_runs: &[],
            last_error: None,
            proposal_states: &states,
            organize_report: None,
            running: false,
            countdown: Countdown::Disabled,
        });
        assert!(
            page.contains(r#"<label id="audit-effort-row" hidden>"#),
            "{page}"
        );
        assert!(
            page.contains(r#"<select name="effort" id="audit-effort" disabled>"#),
            "{page}"
        );
        assert!(
            page.contains(r#"<label id="audit-fast-row" hidden>"#),
            "{page}"
        );
    }

    #[test]
    fn audit_providers_card_handles_an_empty_customized_pool() {
        let overrides = AuditSettings {
            enabled_providers: Some(Vec::new()),
            ..Default::default()
        };
        let mut effective = effective_audit();
        effective.enabled_providers = Some(Vec::new());
        let detected = vec![detected_provider("codex", true, true)];
        let catalogs = test_catalogs(&detected);
        let active_providers = Vec::new();
        let configured_providers = BTreeMap::new();
        let states = BTreeMap::new();
        let page = audit_page(AuditView {
            csrf: "csrf-token",
            notice: None,
            detected: &detected,
            overrides: &overrides,
            effective: &effective,
            active_providers: &active_providers,
            catalogs: &catalogs,
            show_all_models: false,
            models_refreshed_at: None,
            auto_target: None,
            configured_model: None,
            configured_effort: None,
            configured_fast: None,
            configured_ultracode: None,
            configured_providers: &configured_providers,
            configured_enabled_providers: false,
            configured_organize: true,
            watermark: &AuditWatermark::default(),
            runs: RunPage::new(&[], 1),
            unreadable_runs: &[],
            last_error: None,
            proposal_states: &states,
            organize_report: None,
            running: false,
            countdown: Countdown::Disabled,
        });
        for needle in [
            "Active pool: customized",
            "No active providers. Add a provider below to run audits.",
            "Reset to detected",
            "Add provider",
        ] {
            assert!(page.contains(needle), "{needle}\n{page}");
        }
    }
}
