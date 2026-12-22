//! The `/status` dashboard.
//!
//! From top to bottom the page answers what waits for a decision, whether the Vault is healthy
//! and in sync, who calls Second Brain and how, which notes are read most or never, and what
//! changed in the last day. Its markup carries no inline style, so it renders under the viewer's
//! `style-src 'self'`: bar lengths are SVG attributes, tints are classes, the usage window and
//! the tool view are radio buttons, longer lists open with a checkbox or `<details>`, and
//! `app.js` adds the tooltips and shows the UTC times in the reader's time zone. Every dynamic
//! string passes through [`escape`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use sb_core::health::Finding;
use sb_core::metrics::{OutcomeRow, UsageRow};

use crate::html::{count, escape, proposal_url};
use crate::status::{DocLimits, StatusReport, by_area};

/// Tool rows a ranking shows before its toggle.
const TOOLS_SHOWN: usize = 8;
/// Journal entries shown before the toggle.
const JOURNAL_SHOWN: usize = 5;
/// Clients with a colour of their own; any others share the neutral swatch and one column.
const CLIENT_SLOTS: usize = 6;
/// The call count where each heat-map tint starts, darkest first.
const HEAT: [(i64, u8); 6] = [(1_000, 6), (500, 5), (150, 4), (50, 3), (10, 2), (1, 1)];
/// The error rate from which a client row carries a warning mark.
const CLIENT_ERROR_WARN: f64 = 0.03;
/// The error rate from which a tool row carries a warning mark.
const TOOL_ERROR_WARN: f64 = 0.05;
/// How far back the journal's strip reaches, in seconds.
const STRIP_SECS: i64 = 24 * 3_600;
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

pub(crate) const IC_OK: &str = r#"<svg class="ic" viewBox="0 0 16 16" aria-hidden="true"><path d="M3.5 8.4l2.9 2.9 6.1-6.6" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/></svg>"#;
pub(crate) const IC_WARN: &str = r#"<svg class="ic" viewBox="0 0 16 16" aria-hidden="true"><path d="M8 2.2l6.3 11.3H1.7z" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linejoin="round"/><path d="M8 6.4v3.3" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/><circle cx="8" cy="11.7" r=".9" fill="currentColor"/></svg>"#;
pub(crate) const IC_OFF: &str = r#"<svg class="ic" viewBox="0 0 16 16" aria-hidden="true"><circle cx="8" cy="8" r="5.2" fill="none" stroke="currentColor" stroke-width="1.5"/><path d="M5.6 8h4.8" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/></svg>"#;
const IC_COMMIT: &str = r#"<svg class="ic" viewBox="0 0 16 16" aria-hidden="true"><rect x="7" y="1.5" width="2.2" height="13" rx="1.1" fill="currentColor"/></svg>"#;
const IC_SKIP: &str = r#"<svg class="ic" viewBox="0 0 16 16" aria-hidden="true"><rect x="7" y="7.5" width="2.2" height="7" rx="1.1" fill="currentColor"/></svg>"#;
pub(crate) const IC_DOT: &str = r#"<svg class="ic" viewBox="0 0 16 16" aria-hidden="true"><circle cx="8" cy="8" r="3.6" fill="currentColor"/></svg>"#;
pub(crate) const IC_CARET: &str = r#"<svg class="ic caret" viewBox="0 0 16 16" aria-hidden="true"><path d="M6 4l4 4-4 4" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/></svg>"#;

/// The Health tile's way to every finding.
const HEALTH_LINK: &str = r#"<a class="cta" href="/health">View findings &rarr;</a>"#;

/// The dashboard, without the page frame.
pub(crate) fn render(r: &StatusReport, now: f64) -> String {
    let mut out = String::from(
        "<div class=\"sb\">\
         <input type=\"radio\" name=\"sb-window\" id=\"sb-w7\" class=\"sr\" checked>\
         <input type=\"radio\" name=\"sb-window\" id=\"sb-w30\" class=\"sr\">",
    );
    out.push_str(&header(r));
    out.push_str(&tiles(r, now));
    out.push_str(&usage(r));
    out.push_str("<div class=\"two\">");
    out.push_str(&governance(r, now));
    out.push_str(&health(r));
    out.push_str("</div>");
    out.push_str(&notes(r));
    out.push_str(&journal(r, now));
    out.push_str(
        "<p class=\"foot\">Times show in <span data-tz>UTC</span>; the Vault's records keep \
         UTC.</p></div>",
    );
    out
}

// ------------------------------------------------------------------ formatting

/// A count with thousands separators.
pub(crate) fn num(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if n < 0 {
        out.push('-');
    }
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `part` as a share of `whole`, with one decimal.
fn share(part: i64, whole: i64) -> String {
    if whole <= 0 {
        return "0.0%".to_owned();
    }
    format!("{:.1}%", part as f64 * 100.0 / whole as f64)
}

/// A waiting time in minutes, hours or days.
pub(crate) fn waited(secs: f64) -> String {
    let secs = secs.max(0.0);
    if secs < 3_600.0 {
        format!("{} min", (secs / 60.0).round() as i64)
    } else if secs < 2.0 * 86_400.0 {
        format!("{} h", (secs / 3_600.0).round() as i64)
    } else {
        format!("{} d", (secs / 86_400.0).round() as i64)
    }
}

/// `YYYY-MM-DDTHH:MM:SSZ` as UNIX seconds.
pub(crate) fn parse_utc(text: &str) -> Option<i64> {
    let days = sb_core::view::day_of(text)?;
    let mut parts = text.get(11..19)?.split(':');
    let mut next = || parts.next().and_then(|p| p.parse::<i64>().ok());
    let (h, m, s) = (next()?, next()?, next()?);
    Some(days * 86_400 + h * 3_600 + m * 60 + s)
}

/// The UTC day and clock time of a UNIX time, such as `("3 Dec", "15:35")`.
fn utc_parts(at: i64) -> (String, String) {
    let iso = sb_core::record::utc(at);
    let (date, time) = iso.split_once('T').unwrap_or((iso.as_str(), ""));
    let mut fields = date.rsplitn(3, '-');
    let day: u32 = fields.next().and_then(|d| d.parse().ok()).unwrap_or(1);
    let month: usize = fields.next().and_then(|m| m.parse().ok()).unwrap_or(1);
    (
        format!("{day} {}", MONTHS[month.clamp(1, 12) - 1]),
        time.get(..5).unwrap_or_default().to_owned(),
    )
}

/// A `<time>` that `app.js` rewrites in the reader's time zone. `fmt` is `hm` (clock time),
/// `d` (day) or `dhm` (both).
pub(crate) fn time_tag(at: i64, fmt: &str) -> String {
    let (day, hm) = utc_parts(at);
    let text = match fmt {
        "hm" => hm,
        "d" => day,
        _ => format!("{day} {hm}"),
    };
    format!(
        r#"<time datetime="{}" data-fmt="{fmt}">{text}</time>"#,
        sb_core::record::utc(at)
    )
}

/// The attributes `app.js` reads for a tooltip: the value first, then what it belongs to.
fn tip(value: &str, label: &str) -> String {
    format!(r#" data-v="{}" data-l="{}""#, escape(value), escape(label))
}

pub(crate) fn badge(kind: &str, text: &str) -> String {
    let icon = match kind {
        "ok" => IC_OK,
        "warn" | "bad" => IC_WARN,
        "acc" => IC_DOT,
        _ => IC_OFF,
    };
    format!(
        r#"<span class="badge b-{kind}">{icon}{}</span>"#,
        escape(text)
    )
}

/// The file name and folder of a Vault path.
pub(crate) fn split_path(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some((folder, name)) => (name, folder),
        None => (path, ""),
    }
}

/// A ranked bar: square at the baseline, a rounded data end and no track.
fn bar(frac: f64, class: &str, height: u32, label: Option<(&str, &str)>) -> String {
    let width = if frac.is_finite() {
        frac.clamp(0.0, 1.0) * 100.0
    } else {
        0.0
    };
    let radius = f64::from(height) / 2.0;
    let mut marks = String::new();
    if width > 0.0 {
        let _ = write!(
            marks,
            r#"<rect class="{class}" width="{width:.2}%" height="{height}" rx="{radius}"/>"#
        );
        if width >= 4.0 {
            let _ = write!(
                marks,
                r#"<rect class="{class}" width="{radius}" height="{height}"/>"#
            );
        }
    }
    let label = label.map(|(v, l)| tip(v, l)).unwrap_or_default();
    format!(
        r#"<svg class="bar" width="100%" height="{height}" aria-hidden="true"{label}>{marks}</svg>"#
    )
}

/// A share of the whole on a full-width track. The fill is the exact share: nothing at zero,
/// the whole track at one. The caption beside it says the figure in words.
fn share_meter(frac: f64, class: &str) -> String {
    let width = if frac.is_finite() {
        frac.clamp(0.0, 1.0) * 100.0
    } else {
        0.0
    };
    let fill = if width > 0.0 {
        format!(r#"<rect class="{class}" width="{width:.2}%" height="6" rx="3"/>"#)
    } else {
        String::new()
    };
    format!(
        r#"<svg class="mtr" width="100%" height="6" aria-hidden="true"><rect class="trk" width="100%" height="6" rx="3"/>{fill}</svg>"#
    )
}

fn ratio(part: i64, whole: i64) -> f64 {
    if whole > 0 {
        part as f64 / whole as f64
    } else {
        0.0
    }
}

fn mean(total: i64, calls: i64) -> f64 {
    if calls > 0 {
        total as f64 / calls as f64
    } else {
        0.0
    }
}

// ------------------------------------------------------------------ usage windows

#[derive(Default)]
struct ClientUse {
    calls: i64,
    errors: i64,
    ms: i64,
    transports: BTreeSet<String>,
}

#[derive(Default)]
struct ToolUse {
    calls: i64,
    errors: i64,
    ms: i64,
    by_client: BTreeMap<String, i64>,
}

/// One usage window summed by client, tool and transport.
#[derive(Default)]
struct Window {
    calls: i64,
    ok: i64,
    refused: i64,
    errors: i64,
    ms: i64,
    clients: BTreeMap<String, ClientUse>,
    tools: BTreeMap<String, ToolUse>,
    transports: BTreeMap<String, i64>,
}

impl Window {
    fn new(rows: &[UsageRow]) -> Self {
        let mut w = Self::default();
        for row in rows {
            let calls = row.calls();
            w.calls += calls;
            w.ok += row.ok;
            w.refused += row.refused;
            w.errors += row.errors;
            w.ms += row.total_ms;
            let client = w.clients.entry(row.client.clone()).or_default();
            client.calls += calls;
            client.errors += row.errors;
            client.ms += row.total_ms;
            client.transports.insert(row.transport.clone());
            let tool = w.tools.entry(row.tool.clone()).or_default();
            tool.calls += calls;
            tool.errors += row.errors;
            tool.ms += row.total_ms;
            *tool.by_client.entry(row.client.clone()).or_default() += calls;
            *w.transports.entry(row.transport.clone()).or_default() += calls;
        }
        w
    }

    /// Clients by calls, most first.
    fn ranked_clients(&self) -> Vec<&str> {
        let mut clients: Vec<(&str, i64)> = self
            .clients
            .iter()
            .map(|(name, c)| (name.as_str(), c.calls))
            .collect();
        clients.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        clients.into_iter().map(|(name, _)| name).collect()
    }

    /// Tools by calls, most first.
    fn ranked_tools(&self) -> Vec<(&str, &ToolUse)> {
        let mut tools: Vec<(&str, &ToolUse)> = self
            .tools
            .iter()
            .map(|(name, t)| (name.as_str(), t))
            .collect();
        tools.sort_by(|a, b| b.1.calls.cmp(&a.1.calls).then(a.0.cmp(b.0)));
        tools
    }
}

/// Which colour each client wears. Colour follows the client, never its rank in the window on
/// screen: the order comes from the 7-day ranking, then any client only the 30-day window has.
struct Palette {
    slots: Vec<String>,
    /// More clients than slots: the rest share one neutral swatch and one column.
    overflow: bool,
}

impl Palette {
    fn new(windows: [&Window; 2]) -> Self {
        let mut order: Vec<String> = Vec::new();
        for window in windows {
            for client in window.ranked_clients() {
                if !order.iter().any(|known| known == client) {
                    order.push(client.to_owned());
                }
            }
        }
        let overflow = order.len() > CLIENT_SLOTS;
        order.truncate(CLIENT_SLOTS);
        Self {
            slots: order,
            overflow,
        }
    }

    /// The swatch class: `c1` to `c6`, or `co` for a client folded into "other".
    fn class(&self, client: &str) -> String {
        match self.slots.iter().position(|c| c == client) {
            Some(i) => format!("c{}", i + 1),
            None => "co".to_owned(),
        }
    }

    fn other_calls<'a>(&self, by_client: impl Iterator<Item = (&'a String, i64)>) -> i64 {
        by_client
            .filter(|(client, _)| !self.slots.contains(client))
            .map(|(_, calls)| calls)
            .sum()
    }
}

/// A heat-map column label short enough for its cell.
fn abbreviated(client: &str) -> String {
    match client {
        "claude-code" => "claude".to_owned(),
        "antigravity" => "antigr.".to_owned(),
        _ if client.chars().count() > 7 => {
            format!("{}.", client.chars().take(6).collect::<String>())
        }
        _ => client.to_owned(),
    }
}

// ------------------------------------------------------------------ sections

fn header(r: &StatusReport) -> String {
    let pill = if r.attention.is_empty() {
        r#"<span class="pill p-ok"><span class="dot"></span>Operational</span>"#
    } else {
        r#"<span class="pill p-warn"><span class="dot"></span>Needs attention</span>"#
    };
    let branch = r
        .vault
        .branch
        .strip_prefix("refs/heads/")
        .unwrap_or(&r.vault.branch);
    let head: String = r.vault.head.chars().take(12).collect();
    let when = r
        .recent_commits
        .first()
        .map(|c| {
            format!(
                r#"<span class="when">HEAD {}</span>"#,
                time_tag(c.time, "dhm")
            )
        })
        .unwrap_or_default();
    let reasons = if r.attention.is_empty() {
        String::new()
    } else {
        format!(
            r#"<p class="notice" role="status">{}</p>"#,
            escape(&r.attention.join(" "))
        )
    };
    format!(
        "<header class=\"hd\"><h1>Status</h1>{pill}<span class=\"path\">{}</span>{when}\
         <div class=\"chips\"><span class=\"chip\">Release r{}</span>\
         <span class=\"chip\">{} @ {}</span><span class=\"chip\">SQLite {}</span>\
         <span class=\"chip\">Git {}</span></div></header>{reasons}",
        escape(&r.vault.path),
        escape(&r.versions.release),
        escape(branch),
        escape(&head),
        escape(&r.versions.sqlite),
        escape(&r.versions.git),
    )
}

fn tiles(r: &StatusReport, now: f64) -> String {
    let pending = &r.pending_proposals;
    let decide = if pending.is_empty() {
        format!(
            "<div class=\"card kpi\"><div class=\"kh\"><span class=\"lbl\">{IC_OK}Needs a decision</span></div>\
             <span class=\"val\">0<small>proposals</small></span>\
             <span class=\"sub\">nothing waits for approval</span><span class=\"sub\">{}</span></div>",
            count(
                usize::try_from(r.open_followups).unwrap_or(0),
                "open follow-up",
                "open follow-ups"
            ),
        )
    } else {
        let files: usize = pending.iter().map(|p| p.paths.len()).sum();
        let oldest = pending
            .iter()
            .map(|p| p.created_at)
            .fold(f64::INFINITY, f64::min);
        format!(
            "<div class=\"card kpi attn\"><div class=\"kh\"><span class=\"lbl\">{IC_WARN}Needs a decision</span></div>\
             <span class=\"val\">{}<small>{}</small></span><span class=\"sub\">{} to review</span>\
             <span class=\"sub\">oldest waiting {}</span></div>",
            pending.len(),
            if pending.len() == 1 {
                "proposal"
            } else {
                "proposals"
            },
            count(files, "file", "files"),
            waited(now - oldest),
        )
    };

    let h = &r.health;
    let health = if !h.available {
        format!(
            "<div class=\"card kpi\"><div class=\"kh\"><span class=\"lbl\">Health</span>{}</div>\
             <span class=\"val\">&ndash;</span><span class=\"sub\">health is unavailable</span>\
             <span class=\"sub\"></span>{HEALTH_LINK}</div>",
            badge("warn", "Unknown"),
        )
    } else {
        format!(
            "<div class=\"card kpi\"><div class=\"kh\"><span class=\"lbl\">Health</span>{}</div>\
             <span class=\"val\">{}<small>{}</small></span><span class=\"sub\">{} &middot; {} info</span>\
             <span class=\"sub\">{}</span>{HEALTH_LINK}</div>",
            if h.errors == 0 {
                badge("ok", "OK")
            } else {
                badge("bad", "Errors")
            },
            h.errors,
            match h.errors {
                0 => "structural errors",
                1 => "error",
                _ => "errors",
            },
            count(h.advisories, "advisory", "advisories"),
            h.information,
            count(
                h.never_checked.values().sum(),
                "document never checked",
                "documents never checked"
            ),
        )
    };

    let graph = match &r.graph {
        Some(g) => format!(
            "<div class=\"card kpi\"><div class=\"kh\"><span class=\"lbl\">Graph</span>{}</div>\
             <span class=\"val\">{}<small>notes</small></span>\
             <span class=\"sub\">{} links &middot; {:.2} per note</span>\
             <span class=\"sub\">{} &middot; {}</span></div>",
            if g.orphan_notes == 0 && g.broken_links == 0 {
                badge("ok", "Clean")
            } else {
                badge("warn", "Check")
            },
            num(g.nodes as i64),
            num(g.edges as i64),
            ratio(g.edges as i64, g.nodes as i64),
            count(g.orphan_notes, "orphan", "orphans"),
            count(g.broken_links, "broken link", "broken links"),
        ),
        None => format!(
            "<div class=\"card kpi\"><div class=\"kh\"><span class=\"lbl\">Graph</span>{}</div>\
             <span class=\"val\">&ndash;</span><span class=\"sub\">the index has not been built</span></div>",
            badge("warn", "Not built"),
        ),
    };

    let (state, value) = if !r.index.index_ready {
        (badge("warn", "No index"), "No index")
    } else if r.vault.interrupted {
        (badge("warn", "Unsettled"), "Unsettled")
    } else if r.index.index_stale {
        (badge("warn", "Behind"), "Index behind")
    } else {
        (badge("ok", "Current"), "At HEAD")
    };
    let vectors = if r.vectors.present {
        format!("vectors {:.0}% covered", r.vectors.coverage * 100.0)
    } else if r.versions.vectors_in_build {
        "no vectors yet".to_owned()
    } else {
        "vectors not in this build".to_owned()
    };
    let sync = format!(
        "<div class=\"card kpi\"><div class=\"kh\"><span class=\"lbl\">Sync</span>{state}</div>\
         <span class=\"val\">{value}</span>\
         <span class=\"sub\">{} &middot; index gen {}</span><span class=\"sub\">{vectors}</span></div>",
        if r.vault.interrupted {
            "an interrupted write waits for recovery"
        } else {
            "settled"
        },
        r.index.index_generation,
    );
    format!("<div class=\"kpis\">{decide}{health}{graph}{sync}</div>")
}

fn usage(r: &StatusReport) -> String {
    if !r.usage.available {
        return "<div class=\"usage\"><div class=\"sec\"><h2>Usage</h2></div><section class=\"card\">\
                <p class=\"empty\">Usage metrics are unavailable: <code>metrics.sqlite</code> is \
                missing or unreadable.</p></section></div>"
            .to_owned();
    }
    let w7 = Window::new(&r.usage.last_7d);
    let w30 = Window::new(&r.usage.last_30d);
    let palette = Palette::new([&w7, &w30]);
    let note = if r.usage.last_7d == r.usage.last_30d {
        "<span class=\"muted\">The 30-day window currently matches the 7-day one.</span>"
    } else {
        ""
    };
    let dropped = r.usage.dropped_events;
    format!(
        "<div class=\"usage\"><div class=\"sec\"><h2>Usage</h2><div class=\"segctl\">\
         <label for=\"sb-w7\">7 days</label><label for=\"sb-w30\">30 days</label></div>{note}</div>\
         <section class=\"card traffic\"><div class=\"ch\"><h2>Traffic</h2>\
         <span class=\"muted\">who calls Second Brain, and how</span></div>{}{}</section>\
         <section class=\"card tools\">\
         <input type=\"radio\" name=\"sb-tools\" id=\"sb-tv\" class=\"sr\" checked>\
         <input type=\"radio\" name=\"sb-tools\" id=\"sb-tl\" class=\"sr\">\
         <div class=\"ch\"><h2>Tools</h2><span class=\"muted\"><span class=\"w7\">{} in use</span>\
         <span class=\"w30\">{} in use</span></span><span class=\"tabs\"><label for=\"sb-tv\">By volume</label>\
         <label for=\"sb-tl\">By latency</label></span></div>\
         <div class=\"p-vol\">{}{}</div><div class=\"p-lat\">{}{}</div></section></div>",
        traffic(&w7, "w7", &palette, dropped, &r.usage.outcomes_7d),
        traffic(&w30, "w30", &palette, dropped, &[]),
        w7.tools.len(),
        w30.tools.len(),
        tools_volume(&w7, "w7", &palette),
        tools_volume(&w30, "w30", &palette),
        tools_latency(&w7, "w7"),
        tools_latency(&w30, "w30"),
    )
}

/// The first empty answers, refusals and errors of a window, by tool and code.
fn unanswered(outcomes: &[OutcomeRow]) -> String {
    const SHOWN: usize = 6;
    if outcomes.is_empty() {
        return String::new();
    }
    let shown: Vec<String> = outcomes
        .iter()
        .take(SHOWN)
        .map(|o| {
            let what = match (o.outcome.as_str(), o.code.as_str()) {
                ("empty", _) => "found nothing".to_owned(),
                (outcome, "") => outcome.to_owned(),
                (outcome, code) => format!("{outcome} {code}"),
            };
            format!(
                "{} {} <b>{}</b>",
                escape(&o.tool),
                escape(&what),
                num(o.calls)
            )
        })
        .collect();
    let more = if outcomes.len() > SHOWN {
        " &middot; &hellip;"
    } else {
        ""
    };
    format!(
        r#"<p class="cap">Without a result: {}{more}</p>"#,
        shown.join(" &middot; ")
    )
}

fn traffic(
    w: &Window,
    key: &str,
    palette: &Palette,
    dropped: i64,
    outcomes: &[OutcomeRow],
) -> String {
    if w.calls == 0 {
        return format!(
            r#"<div class="{key}"><p class="empty">No calls in this window.</p></div>"#
        );
    }
    let failing = w.tools.values().filter(|t| t.errors > 0).count();
    // Each figure is a label, a value and a caption in words; the two shares also draw a meter
    // on a row of their own, so the four columns keep one rhythm.
    let mut out = format!(
        "<div class=\"{key}\"><div class=\"figs\">\
         <div class=\"fig fg-calls\"><span class=\"lbl\">Calls</span><span class=\"num\">{}</span>\
         <span class=\"sub\">{}</span></div>\
         <div class=\"fig fg-ok\"><span class=\"lbl\">Succeeded</span><span class=\"num\">{}</span>\
         <span class=\"sub\">{} of calls</span>{}</div>\
         <div class=\"fig fg-bad\"><span class=\"lbl\">Failed</span><span class=\"num\">{}</span>\
         <span class=\"sub\">{}</span>{}</div>\
         <div class=\"fig fg-lat\"><span class=\"lbl\">Mean latency</span>\
         <span class=\"num\">{:.1}<small>ms</small></span><span class=\"sub\">per call</span></div></div>\
         <p class=\"cap by\">Share of calls by client</p>",
        num(w.calls),
        format_args!(
            "{} refused &middot; {}",
            num(w.refused),
            count(
                usize::try_from(dropped).unwrap_or(0),
                "dropped event",
                "dropped events"
            )
        ),
        num(w.ok),
        share(w.ok, w.calls),
        share_meter(ratio(w.ok, w.calls), "f-ok"),
        num(w.errors),
        if failing == 0 {
            format!("{} of calls", share(w.errors, w.calls))
        } else {
            format!(
                "{} &middot; {}",
                share(w.errors, w.calls),
                count(failing, "tool", "tools")
            )
        },
        share_meter(ratio(w.errors, w.calls), "f-bad"),
        mean(w.ms, w.calls),
    );

    // A thin segmented bar: the table below names every client and gives every figure, so the
    // bar prints no text. Segments keep the palette order, whose neighbours are checked apart.
    let mut segments: Vec<(&str, i64, String)> = palette
        .slots
        .iter()
        .filter_map(|c| {
            w.clients
                .get(c)
                .filter(|u| u.calls > 0)
                .map(|u| (c.as_str(), u.calls, palette.class(c)))
        })
        .collect();
    let other = palette.other_calls(w.clients.iter().map(|(c, u)| (c, u.calls)));
    if other > 0 {
        segments.push(("other clients", other, "co".to_owned()));
    }
    let (mut marks, mut gaps, mut aria) = (String::new(), String::new(), Vec::new());
    let mut x = 0.0;
    for (i, (name, calls, class)) in segments.iter().enumerate() {
        let width = *calls as f64 * 100.0 / w.calls as f64;
        let _ = write!(
            marks,
            r#"<g class="s"{}><rect class="vis {class}" x="{x:.3}%" y="6" width="{width:.3}%" height="8" clip-path="url(#sb-clip-{key})"/><rect class="hit" x="{x:.3}%" y="0" width="{width:.3}%" height="20"/></g>"#,
            tip(
                &format!("{} calls · {}", num(*calls), share(*calls, w.calls)),
                name
            ),
        );
        if i > 0 {
            let _ = write!(
                gaps,
                r#"<line class="gap" x1="{x:.3}%" x2="{x:.3}%" y1="5" y2="15"/>"#
            );
        }
        aria.push(format!("{name} {}", share(*calls, w.calls)));
        x += width;
    }
    let _ = write!(
        out,
        r#"<div class="segbar"><svg width="100%" height="20" role="img" aria-label="Share of calls: {}"><defs><clipPath id="sb-clip-{key}"><rect x="0" y="6" width="100%" height="8" rx="4"/></clipPath></defs>{marks}{gaps}</svg></div>"#,
        escape(&aria.join(", ")),
    );

    out.push_str(
        "<div class=\"clients\"><table class=\"ct\"><thead><tr><th scope=\"col\">Client</th><th scope=\"col\">Calls</th>\
         <th scope=\"col\">Share</th><th scope=\"col\">Errors</th><th scope=\"col\">Avg</th>\
         <th scope=\"col\" class=\"trs\">Transports</th></tr></thead><tbody>",
    );
    for name in w.ranked_clients() {
        let u = &w.clients[name];
        let warn = if ratio(u.errors, u.calls) >= CLIENT_ERROR_WARN {
            IC_WARN
        } else {
            ""
        };
        let transports: String = u
            .transports
            .iter()
            .map(|t| format!(r#"<span class="tchip">{}</span>"#, escape(t)))
            .collect();
        let _ = write!(
            out,
            "<tr><th scope=\"row\"><span class=\"sw {}\"></span>{}</th><td>{}</td><td>{}</td>\
             <td class=\"er\">{warn}{}</td><td>{:.0}<small> ms</small></td><td class=\"trs\">{transports}</td></tr>",
            palette.class(name),
            escape(name),
            num(u.calls),
            share(u.calls, w.calls),
            share(u.errors, u.calls),
            mean(u.ms, u.calls),
        );
    }
    out.push_str("</tbody></table></div>");

    let mut transports: Vec<(&String, &i64)> = w.transports.iter().collect();
    transports.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    let line: Vec<String> = transports
        .iter()
        .map(|(t, calls)| format!("{} <b>{}</b>", escape(t), share(**calls, w.calls)))
        .collect();
    let _ = write!(
        out,
        r#"<p class="cap">By transport: {}</p>{}</div>"#,
        line.join(" &middot; "),
        unanswered(outcomes)
    );
    out
}

fn heat_cell(out: &mut String, calls: i64, tool: &str, client: &str) {
    if calls > 0 {
        let step = HEAT
            .iter()
            .find(|(floor, _)| calls >= *floor)
            .map_or(1, |(_, step)| *step);
        let _ = write!(
            out,
            r#"<td class="c h{step}"{}>{}</td>"#,
            tip(
                &format!("{} calls", num(calls)),
                &format!("{tool} · {client}")
            ),
            num(calls),
        );
    } else {
        out.push_str(r#"<td class="c z">&middot;</td>"#);
    }
}

fn tool_row(name: &str, t: &ToolUse, palette: &Palette, top: i64) -> String {
    let mut cells = String::new();
    for client in &palette.slots {
        heat_cell(
            &mut cells,
            t.by_client.get(client).copied().unwrap_or(0),
            name,
            client,
        );
    }
    if palette.overflow {
        let other = palette.other_calls(t.by_client.iter().map(|(c, n)| (c, *n)));
        heat_cell(&mut cells, other, name, "other clients");
    }
    let warn = if ratio(t.errors, t.calls) >= TOOL_ERROR_WARN {
        IC_WARN
    } else {
        ""
    };
    format!(
        "<tr><th scope=\"row\" class=\"tn\">{}</th><td class=\"vb\"><span class=\"vbw\">{}</span>\
         <span class=\"num\">{}</span></td>{cells}<td class=\"er\">{warn}{}</td>\
         <td class=\"av\">{:.0}<small> ms</small></td></tr>",
        escape(name),
        bar(
            ratio(t.calls, top),
            "f-mag",
            8,
            Some((&format!("{} calls", num(t.calls)), name))
        ),
        num(t.calls),
        share(t.errors, t.calls),
        mean(t.ms, t.calls),
    )
}

fn tools_volume(w: &Window, key: &str, palette: &Palette) -> String {
    let tools = w.ranked_tools();
    if tools.is_empty() {
        return format!(
            r#"<div class="{key}"><p class="empty">No calls in this window.</p></div>"#
        );
    }
    let top = tools[0].1.calls;
    let mut head = String::from(
        r#"<thead><tr><th scope="col" class="tn">Tool</th><th scope="col" class="vb">Calls</th>"#,
    );
    for (i, client) in palette.slots.iter().enumerate() {
        let _ = write!(
            head,
            r#"<th scope="col" class="cl k{}" title="{}">{}</th>"#,
            i + 1,
            escape(client),
            escape(&abbreviated(client)),
        );
    }
    if palette.overflow {
        head.push_str(r#"<th scope="col" class="cl ko" title="Every other client">other</th>"#);
    }
    head.push_str(
        r#"<th scope="col" class="er">Err</th><th scope="col" class="av">Avg</th></tr></thead>"#,
    );
    let (shown, rest) = tools.split_at(tools.len().min(TOOLS_SHOWN));
    let rows = |list: &[(&str, &ToolUse)]| -> String {
        list.iter()
            .map(|(name, t)| tool_row(name, t, palette, top))
            .collect()
    };
    let mut out = format!(r#"<div class="{key}">"#);
    if !rest.is_empty() {
        let calls: i64 = rest.iter().map(|(_, t)| t.calls).sum();
        let names: Vec<&str> = rest.iter().take(4).map(|(name, _)| *name).collect();
        let _ = write!(
            out,
            r#"<input type="checkbox" id="sb-more-{key}" class="sr toggle"><label for="sb-more-{key}" class="more">{IC_CARET}{} &middot; {} calls <span class="muted">({}{})</span></label>"#,
            count(rest.len(), "more tool", "more tools"),
            num(calls),
            escape(&names.join(", ")),
            if rest.len() > 4 { ", …" } else { "" },
        );
    }
    let _ = write!(
        out,
        r#"<table class="hm">{head}<tbody>{}</tbody><tbody class="extra">{}</tbody></table>"#,
        rows(shown),
        rows(rest),
    );
    out.push_str(r#"<div class="scale"><span class="muted">Calls per tool and client</span>"#);
    for (floor, step) in HEAT.iter().rev() {
        let label = if *floor >= 1_000 {
            format!("{}k+", floor / 1_000)
        } else {
            floor.to_string()
        };
        let _ = write!(
            out,
            r#"<span class="step"><i class="h{step}"></i>{label}</span>"#
        );
    }
    out.push_str("</div></div>");
    out
}

fn tools_latency(w: &Window, key: &str) -> String {
    let mut tools: Vec<(&str, &ToolUse, f64)> = w
        .tools
        .iter()
        .filter(|(_, t)| t.calls > 0)
        .map(|(name, t)| (name.as_str(), t, mean(t.ms, t.calls)))
        .collect();
    if tools.is_empty() {
        return format!(
            r#"<div class="{key}"><p class="empty">No calls in this window.</p></div>"#
        );
    }
    tools.sort_by(|a, b| b.2.total_cmp(&a.2).then(a.0.cmp(b.0)));
    let slowest = tools[0].2;
    let row = |(name, t, ms): &(&str, &ToolUse, f64)| -> String {
        format!(
            "<div class=\"lr\"><span class=\"tn\">{}</span>{}<span class=\"num\">{ms:.1}<small> ms</small></span>\
             <span class=\"muted\">{} calls</span></div>",
            escape(name),
            bar(
                if slowest > 0.0 { ms / slowest } else { 0.0 },
                "f-lat",
                8,
                Some((
                    &format!("{ms:.1} ms mean"),
                    &format!("{name} · {} calls", num(t.calls))
                ))
            ),
            num(t.calls),
        )
    };
    let (shown, rest) = tools.split_at(tools.len().min(TOOLS_SHOWN));
    let mut out = format!(r#"<div class="{key}">"#);
    if !rest.is_empty() {
        let _ = write!(
            out,
            r#"<input type="checkbox" id="sb-lmore-{key}" class="sr toggle"><label for="sb-lmore-{key}" class="more">{IC_CARET}{}</label>"#,
            count(rest.len(), "more tool", "more tools"),
        );
    }
    let _ = write!(
        out,
        r#"<div class="lat">{}<div class="extra">{}</div></div><p class="cap">Mean wall time per call, slowest first.</p></div>"#,
        shown.iter().map(row).collect::<String>(),
        rest.iter().map(row).collect::<String>(),
    );
    out
}

fn governance(r: &StatusReport, now: f64) -> String {
    let mut out = format!(
        "<section class=\"card gov\"><div class=\"ch\"><h2>Governance</h2>\
         <span class=\"muted\">{} pending</span><a class=\"cta\" href=\"/proposals\">Open Proposals {IC_CARET}</a></div>",
        r.pending_proposals.len(),
    );
    if !r.approval_anomalies.is_empty() {
        let commits: Vec<String> = r
            .approval_anomalies
            .iter()
            .map(|c| c.chars().take(12).collect())
            .collect();
        let _ = write!(
            out,
            r#"<p class="error" role="alert">Approval anomalies: {}</p>"#,
            escape(&commits.join(", "))
        );
    }
    if r.pending_proposals.is_empty() {
        out.push_str("<p class=\"empty\">Nothing waits for approval.</p>");
    }
    for p in &r.pending_proposals {
        let mut areas: BTreeMap<&str, usize> = BTreeMap::new();
        for path in &p.paths {
            *areas
                .entry(path.split('/').next().unwrap_or(path.as_str()))
                .or_default() += 1;
        }
        let mut areas: Vec<(&str, usize)> = areas.into_iter().collect();
        areas.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        let kinds: BTreeSet<String> = p
            .approvals
            .values()
            .flatten()
            .map(|kind| kind.replace('_', " "))
            .collect();
        let kinds = if kinds.is_empty() {
            "review".to_owned()
        } else {
            kinds.into_iter().collect::<Vec<_>>().join(", ")
        };
        let mut paths = p.paths.clone();
        paths.sort();
        let _ = write!(
            out,
            "<div class=\"prop\"><div class=\"ph\"><a class=\"chip\" href=\"{}\">{}</a>{}\
             <span class=\"when\">waiting {}</span></div><p class=\"reason\">{}</p>\
             <div class=\"areas\">{}</div><details class=\"files\"><summary>{IC_CARET}{} &middot; {}</summary>\
             <ul>{}</ul></details></div>",
            escape(&proposal_url(p)),
            escape(&p.request_id),
            badge("warn", &p.state),
            waited(now - p.created_at),
            escape(&p.request_reason),
            areas
                .iter()
                .map(|(area, n)| format!(
                    r#"<span class="area">{} <b>{n}</b></span>"#,
                    escape(area)
                ))
                .collect::<String>(),
            count(p.paths.len(), "file", "files"),
            escape(&kinds),
            paths
                .iter()
                .map(|path| format!("<li>{}</li>", escape(path)))
                .collect::<String>(),
        );
    }
    let via = r
        .recent_commits
        .iter()
        .filter(|c| c.proposal_id.is_some())
        .count();
    let _ = write!(
        out,
        "<p class=\"cap\">{} &middot; {} &middot; {via} of {} recent vault commits came through a proposal</p></section>",
        count(
            usize::try_from(r.open_followups).unwrap_or(0),
            "open follow-up",
            "open follow-ups"
        ),
        count(
            r.approval_anomalies.len(),
            "approval anomaly",
            "approval anomalies"
        ),
        r.recent_commits.len(),
    );
    out
}

/// The character count a `doc_soft_limit` detail opens with ("The document has N characters").
pub(crate) fn doc_chars(detail: &str) -> Option<usize> {
    detail
        .strip_prefix("The document has ")?
        .split(' ')
        .next()?
        .parse()
        .ok()
}

/// A document's size on a track that runs to the most an existing document may hold, with
/// ticks at the soft limit and the new-document cap. The part over the soft limit is the
/// strong step of the warning ramp.
fn size_meter(name: &str, chars: usize, limits: DocLimits) -> String {
    let ceiling = limits.existing_max.max(limits.max).max(chars).max(1) as f64;
    let at = |n: usize| n as f64 * 100.0 / ceiling;
    let (w, soft, cap) = (at(chars), at(limits.soft), at(limits.max));
    let base = w.min(soft);
    let mut parts = format!(
        "<line class=\"tick\" x1=\"{soft:.2}%\" x2=\"{soft:.2}%\" y1=\"0\" y2=\"14\"/>\
         <line class=\"tick\" x1=\"{cap:.2}%\" x2=\"{cap:.2}%\" y1=\"0\" y2=\"14\"/>\
         <rect class=\"m-trk\" y=\"3\" width=\"100%\" height=\"8\" rx=\"4\"/>\
         <rect class=\"m-base\" y=\"3\" width=\"{base:.2}%\" height=\"8\" rx=\"4\"/>\
         <rect class=\"m-base\" x=\"{:.2}%\" y=\"3\" width=\"{:.2}%\" height=\"8\"/>",
        base / 2.0,
        base / 2.0,
    );
    let over = w - soft;
    if over > 0.0 {
        let _ = write!(
            parts,
            r#"<rect class="m-over" x="{soft:.2}%" y="3" width="{over:.2}%" height="8" rx="4"/>"#
        );
        if over > 1.5 {
            let _ = write!(
                parts,
                r#"<rect class="m-over" x="{soft:.2}%" y="3" width="{:.2}%" height="8"/>"#,
                over / 2.0
            );
        }
        let _ = write!(
            parts,
            r#"<line class="gap" x1="{soft:.2}%" x2="{soft:.2}%" y1="2" y2="12"/>"#
        );
    }
    let over_soft = chars.saturating_sub(limits.soft);
    format!(
        r#"<svg class="meter" width="100%" height="14"{}>{parts}</svg>"#,
        tip(
            &format!("{} characters", num(chars as i64)),
            &format!("{name} · {} over the soft limit", num(over_soft as i64)),
        )
    )
}

fn finding_row(f: &Finding, class: &str) -> String {
    let (name, folder) = f.paths.first().map_or(("", ""), |p| split_path(p));
    let more = if f.paths.len() > 1 {
        format!(" +{}", f.paths.len() - 1)
    } else {
        String::new()
    };
    format!(
        "<details class=\"ar {class}\"><summary><span class=\"nm\">{IC_CARET}<span class=\"kind\">{}</span>\
         <span class=\"fn\">{}</span><span class=\"dir\">{}{more}</span></span>\
         <span class=\"det\">{}</span></summary><p>{}</p></details>",
        escape(&f.kind),
        escape(name),
        escape(folder),
        escape(&f.detail),
        escape(&f.next_step),
    )
}

fn health(r: &StatusReport) -> String {
    let h = &r.health;
    let mut out = String::from(
        "<section class=\"card health\"><div class=\"ch\"><h2>Health</h2><span class=\"muted\">vault lint</span>\
         <a class=\"cta\" href=\"/health\">All findings &rarr;</a></div>",
    );
    if !h.available {
        let _ = write!(
            out,
            r#"<p class="error" role="alert">Health is unavailable: {}</p></section>"#,
            escape(h.unavailable_reason.as_deref().unwrap_or("unknown reason"))
        );
        return out;
    }
    let _ = write!(
        out,
        "<div class=\"hc\"><div class=\"{}\"><span class=\"n\">{}</span><span class=\"t\">{}{}</span></div>\
         <div class=\"{}\"><span class=\"n\">{}</span><span class=\"t\">{}{}</span></div>\
         <div><span class=\"n\">{}</span><span class=\"t\">information</span></div></div>",
        if h.errors == 0 { "ok" } else { "bad" },
        h.errors,
        if h.errors == 0 { IC_OK } else { IC_WARN },
        if h.errors == 1 { "error" } else { "errors" },
        if h.advisories == 0 { "" } else { "warn" },
        h.advisories,
        if h.advisories == 0 { "" } else { IC_WARN },
        if h.advisories == 1 {
            "advisory"
        } else {
            "advisories"
        },
        h.information,
    );
    let unchecked = if h.never_checked.is_empty() {
        String::new()
    } else {
        format!(
            "<p class=\"cap\">Never checked: {}. Health reads structure and dates; it does not say \
             whether a statement is true.</p>",
            escape(&by_area(&h.never_checked))
        )
    };
    if h.top_errors.is_empty() && h.top_advisories.is_empty() {
        let _ = write!(
            out,
            "<p class=\"empty\">No structural errors and no advisories.</p>{unchecked}</section>"
        );
        return out;
    }
    let limits = r.doc_limits;
    let mut rows = String::new();
    let mut meters = 0;
    for f in &h.top_errors {
        rows.push_str(&finding_row(f, "err"));
    }
    for f in &h.top_advisories {
        match (f.kind.as_str(), doc_chars(&f.detail), f.paths.first()) {
            ("doc_soft_limit", Some(chars), Some(path)) => {
                meters += 1;
                let (name, folder) = split_path(path);
                let _ = write!(
                    rows,
                    "<details class=\"ar\"><summary><span class=\"nm\">{IC_CARET}<span class=\"fn\">{}</span>\
                     <span class=\"dir\">{}</span><span class=\"fig\">+{}</span></span>{}</summary>\
                     <p>{} {}</p></details>",
                    escape(name),
                    escape(folder),
                    num(chars.saturating_sub(limits.soft) as i64),
                    size_meter(name, chars, limits),
                    escape(&f.detail),
                    escape(&f.next_step),
                );
            }
            _ => rows.push_str(&finding_row(f, "")),
        }
    }
    let _ = write!(out, r#"<div class="adv">{rows}"#);
    if meters > 0 {
        let ceiling = limits.existing_max.max(limits.max).max(1) as f64;
        let _ = write!(
            out,
            "<svg class=\"axis\" width=\"100%\" height=\"12\" aria-hidden=\"true\">\
             <text x=\"{:.2}%\" y=\"10\" text-anchor=\"middle\">{} soft limit</text>\
             <text x=\"{:.2}%\" y=\"10\" text-anchor=\"middle\">{} new cap</text>\
             <text x=\"100%\" y=\"10\" text-anchor=\"end\">{}</text></svg>",
            limits.soft as f64 * 100.0 / ceiling,
            compact(limits.soft),
            limits.max as f64 * 100.0 / ceiling,
            compact(limits.max),
            compact(limits.existing_max),
        );
    }
    out.push_str("</div>");
    let shown = h.top_errors.len() + h.top_advisories.len();
    let total = h.errors + h.advisories;
    let mut caption = String::new();
    if meters > 0 {
        let _ = write!(
            caption,
            "Bars run to {} characters, the most an existing document may hold. Open a row for the suggested split.",
            num(limits.existing_max as i64)
        );
    }
    if total > shown {
        let _ = write!(
            caption,
            "{}Showing {shown} of {total}; <a href=\"/health\">Health</a> lists every finding.",
            if caption.is_empty() { "" } else { " " }
        );
    }
    if !caption.is_empty() {
        let _ = write!(out, r#"<p class="cap">{caption}</p>"#);
    }
    out.push_str(&unchecked);
    out.push_str("</section>");
    out
}

/// `8000` as `8k`, `16500` as `16.5k`.
fn compact(chars: usize) -> String {
    if chars >= 1_000 && chars.is_multiple_of(100) {
        let k = chars as f64 / 1_000.0;
        if chars.is_multiple_of(1_000) {
            format!("{}k", chars / 1_000)
        } else {
            format!("{k:.1}k")
        }
    } else {
        num(chars as i64)
    }
}

fn notes(r: &StatusReport) -> String {
    let advisory_paths: BTreeSet<&str> = r
        .health
        .top_advisories
        .iter()
        .flat_map(|f| f.paths.iter().map(String::as_str))
        .collect();
    let most = r
        .usage
        .top_read
        .iter()
        .map(|n| n.reads)
        .max()
        .unwrap_or(1)
        .max(1);
    let mut hot = String::new();
    for note in &r.usage.top_read {
        let (name, folder) = split_path(&note.path);
        let mut tags = String::new();
        if advisory_paths.contains(note.path.as_str()) {
            tags.push_str(r#"<span class="tag t-warn">advisory</span>"#);
        }
        for p in &r.pending_proposals {
            if p.paths.contains(&note.path) {
                let _ = write!(tags, r#"<span class="tag">{}</span>"#, escape(&p.short_id));
            }
        }
        let _ = write!(
            hot,
            "<li><div class=\"l1\"><span class=\"fn\">{}</span><span class=\"dir\">{}</span>{tags}\
             <span class=\"w\">{}</span></div><div class=\"l2\">{}<span class=\"num\">{}</span></div></li>",
            escape(name),
            escape(folder),
            count(usize::try_from(note.writes).unwrap_or(0), "write", "writes"),
            bar(
                ratio(note.reads, most),
                "f-mag",
                8,
                Some((
                    &format!("{} reads · {} writes", num(note.reads), num(note.writes)),
                    &note.path
                ))
            ),
            num(note.reads),
        );
    }
    if hot.is_empty() {
        hot.push_str(r#"<li class="empty">No reads recorded yet.</li>"#);
    }
    let head_time = r.recent_commits.first().map(|c| c.time as f64);
    let mut cold = String::new();
    for note in &r.coldest_notes {
        let (name, folder) = split_path(&note.path);
        let (when, age) = match (note.committed_at, head_time) {
            (Some(at), Some(head)) => (
                time_tag(at as i64, "d"),
                format!("{} d", ((head - at) / 86_400.0).max(0.0).round() as i64),
            ),
            (Some(at), None) => (time_tag(at as i64, "d"), String::new()),
            _ => ("&ndash;".to_owned(), String::new()),
        };
        let _ = write!(
            cold,
            "<li><span class=\"fn\">{}</span><span class=\"dir\">{}</span><span class=\"d\">{when}</span>\
             <span class=\"num\">{age}</span></li>",
            escape(name),
            escape(folder),
        );
    }
    if cold.is_empty() {
        cold.push_str(r#"<li class="empty">Every note has been read.</li>"#);
    }
    format!(
        "<section class=\"card notes\"><div class=\"ch\"><h2>Notes</h2>\
         <span class=\"muted\">reads counted since metrics began</span></div><div class=\"cols\">\
         <div><h3>Most read <span class=\"muted\">reads</span></h3><ol class=\"hot\">{hot}</ol></div>\
         <div><h3>Never read <span class=\"muted\">last commit &middot; age at HEAD</span></h3>\
         <ol class=\"cold\">{cold}</ol></div></div></section>"
    )
}

/// One journal entry: a vault commit, or a record skip and the vault commit that holds it.
struct Entry<'a> {
    at: i64,
    skip: bool,
    reference: String,
    text: &'a str,
}

fn journal(r: &StatusReport, now: f64) -> String {
    let mut entries: Vec<Entry<'_>> = r
        .recent_commits
        .iter()
        .map(|c| Entry {
            at: c.time,
            skip: false,
            reference: c.short.chars().take(7).collect(),
            text: &c.subject,
        })
        .collect();
    for reason in &r.recent_reasons {
        let repository = reason
            .repository
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(&reason.repository);
        let reference = format!(
            "{repository} · {}",
            reason.commit.chars().take(7).collect::<String>()
        );
        // A skip that wrote its own vault commit appears once, as the skip.
        match r
            .recent_commits
            .iter()
            .position(|c| c.commit == reason.vault_commit)
        {
            Some(i) => {
                let entry = &mut entries[i];
                entry.skip = true;
                entry.reference = reference;
                entry.text = &reason.reason;
            }
            None => entries.push(Entry {
                at: parse_utc(&reason.when).unwrap_or(0),
                skip: true,
                reference,
                text: &reason.reason,
            }),
        }
    }
    entries.sort_by_key(|e| std::cmp::Reverse(e.at));
    let mut out = format!(
        "<section class=\"card journal\"><div class=\"ch\"><h2>Change journal</h2>\
         <span class=\"muted\" data-tz>UTC</span><span class=\"legend\">\
         <span class=\"t-commit\">{IC_COMMIT}Vault commit</span><span class=\"t-skip\">{IC_SKIP}Record skip</span></span></div>"
    );
    if entries.is_empty() {
        out.push_str("<p class=\"empty\">No vault commits or record skips yet.</p></section>");
        return out;
    }

    // The strip: one tick per entry on a baseline, commits tall and skips short. The ticks
    // below it fall on UTC hours; app.js redraws them on the reader's own.
    let t1 = now as i64 + 300;
    let t0 = t1 - STRIP_SECS - 900;
    let span = (t1 - t0) as f64;
    let x = |at: i64| (at - t0) as f64 * 100.0 / span;
    let height = 34;
    let mut ticks = String::new();
    let mut tick = (t0.div_euclid(4 * 3_600) + 1) * 4 * 3_600;
    while tick <= t1 {
        let (day, hm) = utc_parts(tick);
        let label = if tick.rem_euclid(86_400) == 0 {
            format!("00:00 · {day}")
        } else {
            hm
        };
        let _ = write!(
            ticks,
            r#"<line class="grid" x1="{0:.2}%" x2="{0:.2}%" y1="0" y2="20"/><text x="{0:.2}%" y="{1}" text-anchor="middle">{2}</text>"#,
            x(tick),
            height - 2,
            escape(&label),
        );
        tick += 4 * 3_600;
    }
    let mut marks = String::new();
    let mut in_strip = 0;
    for entry in entries.iter().rev().filter(|e| e.at >= t0 && e.at <= t1) {
        in_strip += 1;
        let kind = if entry.skip {
            "Record skip"
        } else {
            "Vault commit"
        };
        let (y, h) = if entry.skip { (10, 10) } else { (2, 18) };
        let (_, hm) = utc_parts(entry.at);
        let _ = write!(
            marks,
            r#"<g class="m" data-t="{}" data-k="{kind}"{}><rect class="hit" x="{2:.2}%" y="0" width="8" height="22" transform="translate(-4 0)"/><rect class="rug {3}" x="{2:.2}%" y="{y}" width="2" height="{h}" rx="1" transform="translate(-1 0)"/></g>"#,
            entry.at,
            tip(&format!("{hm} UTC · {kind}"), entry.text),
            x(entry.at),
            if entry.skip { "skip" } else { "commit" },
        );
    }
    let _ = write!(
        out,
        "<svg class=\"strip\" width=\"100%\" height=\"{height}\" data-t0=\"{t0}\" data-t1=\"{t1}\" role=\"img\" \
         aria-label=\"{}\"><line class=\"base\" x1=\"0\" x2=\"100%\" y1=\"20\" y2=\"20\"/>\
         <g class=\"ticks\">{ticks}</g>{marks}</svg>",
        escape(&format!(
            "{} in the last 24 hours",
            count(in_strip, "vault change", "vault changes")
        )),
    );

    let item = |entry: &Entry<'_>| -> String {
        let (kind, class, icon) = if entry.skip {
            ("Record skip", "skip", IC_SKIP)
        } else {
            ("Vault commit", "commit", IC_COMMIT)
        };
        let (wip, text) = match entry.text.strip_prefix("WIP:") {
            Some(rest) => (r#"<span class="tag">WIP</span>"#, rest.trim_start()),
            None => ("", entry.text),
        };
        format!(
            "<li class=\"je\">{}<span class=\"ty t-{class}\">{icon}{kind}</span>\
             <span class=\"ref\">{}</span><span class=\"tx\">{wip}{}</span></li>",
            time_tag(entry.at, "hm"),
            escape(&entry.reference),
            escape(text),
        )
    };
    // Day headers fall on UTC days here; app.js regroups them on the reader's.
    let grouped = |list: &[Entry<'_>], mut last: Option<String>| -> String {
        let mut html = String::new();
        for entry in list {
            let (day, _) = utc_parts(entry.at);
            if last.as_deref() != Some(day.as_str()) {
                let _ = write!(html, r#"<li class="day">{day}</li>"#);
                last = Some(day);
            }
            html.push_str(&item(entry));
        }
        html
    };
    let (shown, rest) = entries.split_at(entries.len().min(JOURNAL_SHOWN));
    let _ = write!(out, r#"<ol class="jr">{}</ol>"#, grouped(shown, None));
    if let (Some(first), Some(last)) = (rest.first(), shown.last()) {
        let oldest = rest.last().map_or(first.at, |e| e.at);
        let _ = write!(
            out,
            r#"<input type="checkbox" id="sb-jmore" class="sr toggle"><label for="sb-jmore" class="more">{IC_CARET}{} &middot; back to {}</label><ol class="jr extra">{}</ol>"#,
            count(rest.len(), "earlier entry", "earlier entries"),
            time_tag(oldest, "d"),
            grouped(rest, Some(utc_parts(last.at).0)),
        );
    }
    let commits = entries.iter().filter(|e| !e.skip).count();
    let _ = write!(
        out,
        "<p class=\"cap\">{}: {} and {}; a skip that wrote its own vault commit appears once.</p></section>",
        count(entries.len(), "entry", "entries"),
        count(commits, "vault commit", "vault commits"),
        count(entries.len() - commits, "record skip", "record skips"),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_times_format_for_the_page() {
        assert_eq!(num(0), "0");
        assert_eq!(num(999), "999");
        assert_eq!(num(7_287), "7,287");
        assert_eq!(num(1_234_567), "1,234,567");
        assert_eq!(num(-4_210), "-4,210");
        assert_eq!(share(1, 3), "33.3%");
        assert_eq!(share(5, 0), "0.0%");
        assert_eq!(waited(59.0 * 60.0), "59 min");
        assert_eq!(waited(16.6 * 3_600.0), "17 h");
        assert_eq!(waited(3.0 * 86_400.0), "3 d");
        assert_eq!(parse_utc("2026-12-03T15:35:09Z"), Some(1_796_312_109));
        assert_eq!(parse_utc("not a time"), None);
        assert_eq!(
            utc_parts(1_796_312_109),
            ("3 Dec".to_owned(), "15:35".to_owned())
        );
        assert_eq!(
            time_tag(1_796_312_109, "dhm"),
            r#"<time datetime="2026-12-03T15:35:09Z" data-fmt="dhm">3 Dec 15:35</time>"#
        );
        assert_eq!(compact(8_000), "8k");
        assert_eq!(compact(16_500), "16.5k");
        assert_eq!(compact(950), "950");
        assert_eq!(
            doc_chars("The document has 9366 characters, over the soft limit of 8000."),
            Some(9_366)
        );
        assert_eq!(doc_chars("Something else."), None);
    }

    #[test]
    fn bars_square_the_baseline_and_stay_in_range() {
        let full = bar(1.5, "f-mag", 8, None);
        assert!(full.contains(r#"width="100.00%""#), "{full}");
        assert!(
            full.contains(r#"<rect class="f-mag" width="4" height="8"/>"#),
            "{full}"
        );
        assert_eq!(bar(f64::NAN, "f-mag", 8, None).matches("<rect").count(), 0);
        // A sliver keeps its rounded end only: a square overlay would poke past it.
        assert_eq!(bar(0.02, "f-mag", 8, None).matches("<rect").count(), 1);
    }

    #[test]
    fn share_meters_draw_the_exact_share_on_a_track() {
        let none = share_meter(0.0, "f-bad");
        assert!(none.contains(r#"class="trk""#), "{none}");
        assert_eq!(none.matches("<rect").count(), 1, "{none}");
        let all = share_meter(1.0, "f-ok");
        assert!(
            all.contains(r#"<rect class="f-ok" width="100.00%""#),
            "{all}"
        );
        let some = share_meter(14.0 / 959.0, "f-bad");
        assert!(
            some.contains(r#"<rect class="f-bad" width="1.46%""#),
            "{some}"
        );
    }

    #[test]
    fn colours_follow_the_client_and_fold_the_tail() {
        let row = |client: &str, ok: i64| UsageRow {
            client: client.into(),
            tool: "pull".into(),
            transport: "cli".into(),
            ok,
            ..UsageRow::default()
        };
        let w7 = Window::new(&[row("b", 5), row("a", 9)]);
        let w30 = Window::new(&[
            row("a", 9),
            row("b", 50),
            row("c", 1),
            row("d", 1),
            row("e", 1),
            row("f", 1),
            row("g", 1),
        ]);
        let palette = Palette::new([&w7, &w30]);
        // The 7-day ranking decides, so "a" keeps slot 1 where the 30-day window ranks "b" first.
        assert_eq!(palette.class("a"), "c1");
        assert_eq!(palette.class("b"), "c2");
        assert!(palette.overflow);
        assert_eq!(palette.class("g"), "co");
        let html = tools_volume(&w30, "w30", &palette);
        assert!(
            html.contains(r#"title="Every other client">other</th>"#),
            "{html}"
        );
    }
}
