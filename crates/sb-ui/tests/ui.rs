//! The loopback viewer's security contract and pages, driven through its router.

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, Response, StatusCode, header};
use sb_core::config::{Config, Environment};
use sb_core::proposals::{ProposeOutcome, propose, propose_with_audit};
use sb_core::session::SessionIdentity;
use sb_core::turn::{Change, Core, CoreOptions, WriteRequest};
use sb_core::vault::revision;
use sb_testkit::{TempVault, corpus_dir};
use sb_ui::{CSP, SESSION_COOKIE, Ui, UiError, bind, launch_host, router};
use tempfile::TempDir;
use tower::ServiceExt;

const PORT: u16 = 47_123;
const HOST: &str = "127.0.0.1:47123";
const ORIGIN: &str = "http://127.0.0.1:47123";
const XSS: &str = "Notes/xss.md";
const XSS_TEXT: &str =
    "# Markup Sample\n\nA note quoting <script>alert('x')</script> & \"quotes\" verbatim.\n";

struct Fixture {
    vault: TempVault,
    state: TempDir,
}

fn copy_tree(from: &Path, to: &Path) {
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            fs::create_dir_all(&dest).unwrap();
            copy_tree(&entry.path(), &dest);
        } else {
            fs::copy(entry.path(), &dest).unwrap();
        }
    }
}

impl Fixture {
    fn new() -> Fixture {
        let src = tempfile::tempdir().unwrap();
        copy_tree(&corpus_dir(), src.path());
        fs::remove_file(src.path().join("manifest.json")).unwrap();
        fs::write(src.path().join(XSS), XSS_TEXT).unwrap();
        let fx = Fixture {
            vault: TempVault::materialize(src.path()),
            state: tempfile::tempdir().unwrap(),
        };
        fx.core().index(false).unwrap().unwrap();
        fx
    }

    fn root(&self) -> PathBuf {
        fs::canonicalize(self.vault.path()).unwrap()
    }

    fn git_env(&self) -> Vec<(OsString, OsString)> {
        self.vault
            .env()
            .vars()
            .iter()
            .map(|(k, v)| (k.into(), v.clone()))
            .collect()
    }

    fn config(&self) -> Config {
        Config::from_paths(
            &self.root(),
            Some(&self.state.path().join("state")),
            &Environment::default(),
        )
        .unwrap()
    }

    fn state_path(&self) -> PathBuf {
        self.state.path().join("state")
    }

    fn ui_with_config(&self, config: Config) -> (Arc<Ui>, String) {
        Ui::with_git_env(config, PORT, self.git_env()).unwrap()
    }

    fn core(&self) -> Core {
        let mut opts = CoreOptions::from_config(&self.config()).unwrap();
        opts.git_env = self.git_env();
        Core::open(opts).unwrap()
    }

    fn propose_delete(&self, id: &str, path: &str) {
        let req = WriteRequest {
            request_id: id.into(),
            reason: format!("Remove {path}"),
            observed: None,
            sources: vec![],
            changes: vec![Change::Delete {
                path: path.into(),
                revision: revision(&fs::read(self.root().join(path)).unwrap()),
                successor: None,
            }],
        };
        let out = propose(&self.core(), &req, &SessionIdentity::persistent("ui-test")).unwrap();
        assert!(
            matches!(out, ProposeOutcome::Proposed(_)),
            "{:?}",
            out.to_json()
        );
    }

    fn ui(&self) -> (Arc<Ui>, String) {
        self.ui_with_config(self.config())
    }

    fn state_of(&self, id: &str) -> String {
        sb_core::proposals::get_proposal(&self.core(), id)
            .unwrap()
            .unwrap()
            .state
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn get(path: &str, host: &str, cookie: Option<&str>) -> Request<Body> {
    let mut b = Request::builder().uri(path).header(header::HOST, host);
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, c);
    }
    b.body(Body::empty()).unwrap()
}

fn post(path: &str, cookie: Option<&str>, origin: Option<&str>, form: &str) -> Request<Body> {
    let mut b = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::HOST, HOST)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, c);
    }
    if let Some(o) = origin {
        b = b.header(header::ORIGIN, o);
    }
    b.body(Body::from(form.to_owned())).unwrap()
}

async fn send(ui: &Arc<Ui>, request: Request<Body>) -> Response<Body> {
    router(ui.clone()).oneshot(request).await.unwrap()
}

async fn text(response: Response<Body>) -> String {
    String::from_utf8(
        to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

/// The declarations of the rule of a stylesheet whose selector is exactly `selector`.
fn rule<'a>(css: &'a str, selector: &str) -> Option<&'a str> {
    css.split('}').find_map(|block| {
        let (head, body) = block.split_once('{')?;
        (head.trim() == selector).then(|| body.trim())
    })
}

fn assert_hardened(response: &Response<Body>) {
    let h = response.headers();
    assert_eq!(h[header::CACHE_CONTROL], "no-store");
    assert_eq!(h[header::REFERRER_POLICY], "same-origin");
    assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(h[header::X_FRAME_OPTIONS], "DENY");
    assert_eq!(h[header::CONTENT_SECURITY_POLICY], CSP);
    assert!(CSP.contains("frame-ancestors 'none'"));
}

/// The `Origin` a browser sends with a same-origin form `POST` from a page under the referrer
/// policy `policy` (Fetch, "append a request `Origin` header"): `null` under `no-referrer`, the
/// page's origin under every other policy.
fn browser_origin<'a>(policy: &str, origin: &'a str) -> &'a str {
    if policy == "no-referrer" {
        "null"
    } else {
        origin
    }
}

async fn redirected(
    ui: &Arc<Ui>,
    response: axum::response::Response,
    cookie: &str,
    path: &str,
) -> String {
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_hardened(&response);
    let url = response.headers()[header::LOCATION].to_str().unwrap();
    assert_eq!(url.split('?').next().unwrap(), path);
    let page = send(ui, get(url, HOST, Some(cookie))).await;
    assert_eq!(page.status(), StatusCode::OK);
    assert_hardened(&page);
    text(page).await
}

async fn session_cookie(ui: &Arc<Ui>, token: &str) -> String {
    let response = send(ui, get(&format!("/auth?bootstrap={token}"), HOST, None)).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/proposals");
    assert_hardened(&response);
    let set = response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(set.starts_with(&format!("{SESSION_COOKIE}=")), "{set}");
    for attr in ["HttpOnly", "SameSite=Strict", "Path=/"] {
        assert!(set.contains(attr), "{set}");
    }
    let cookie = set.split(';').next().unwrap().to_owned();
    assert_eq!(
        cookie.len(),
        SESSION_COOKIE.len() + 1 + 64,
        "256-bit session token"
    );
    cookie
}

async fn login(ui: &Arc<Ui>, token: &str) -> (String, String) {
    let cookie = session_cookie(ui, token).await;
    let overview = text(send(ui, get("/proposals", HOST, Some(&cookie))).await).await;
    let page = if let Some((url, _)) = overview
        .split(r#"<p><a href=""#)
        .nth(1)
        .and_then(|s| s.split_once('"'))
    {
        text(send(ui, get(url, HOST, Some(&cookie))).await).await
    } else {
        String::new()
    };
    let csrf = page
        .split("name=\"csrf\" value=\"")
        .nth(1)
        .map(|rest| rest.split('"').next().unwrap().to_owned())
        .unwrap_or_default();
    (cookie, csrf)
}

fn csrf_of(page: &str) -> String {
    page.split("name=\"csrf\" value=\"")
        .nth(1)
        .map(|rest| rest.split('"').next().unwrap().to_owned())
        .expect("the audit page carries a CSRF token")
}

async fn audit_login(ui: &Arc<Ui>, token: &str) -> (String, String) {
    let cookie = session_cookie(ui, token).await;
    let response = send(ui, get("/audit", HOST, Some(&cookie))).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_hardened(&response);
    let page = text(response).await;
    let csrf = csrf_of(&page);
    assert_eq!(csrf.len(), 64);
    (cookie, csrf)
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn path_quote(path: &Path) -> String {
    shell_quote(&path.display().to_string())
}

fn proposing_audit_stub(fx: &Fixture) -> PathBuf {
    let stub = fx.state.path().join("audit-provider.sh");
    let log = fx.state.path().join("audit-provider-helper.log");
    let exe = std::env::current_exe().unwrap();
    let script = format!(
        r##"#!/bin/sh
set -u
cat > /dev/null
if SB_UI_TEST_AUDIT_HELPER=1 SB_UI_TEST_AUDIT_VAULT={vault} SB_UI_TEST_AUDIT_STATE={state} {exe} audit_provider_child_helper --exact --nocapture > {log} 2>&1; then
  printf '%s\n' "SECOND_BRAIN_AUDIT_RESULT: {{\"outcome\":\"proposed\",\"proposals\":[\"ui-audit-proposal\"],\"summary\":\"audit complete <script>alert('ui-xss')</script> & \u0022quoted\u0022\"}}"
  exit 0
fi
cat {log} >&2
exit 42
"##,
        vault = path_quote(&fx.root()),
        state = path_quote(&fx.state_path()),
        exe = path_quote(&exe),
        log = path_quote(&log),
    );
    fs::write(&stub, script).unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    stub
}

fn custom_audit_config(fx: &Fixture, command: &Path) -> Config {
    let mut config = fx.config();
    config.audit.provider = "custom".to_owned();
    config.audit.command = vec![command.display().to_string()];
    config
}

fn write_audit_run(fx: &Fixture, id: &str, proposals: &[&str], summary: &str) {
    let run = sb_core::audit::AuditRun {
        id: id.to_owned(),
        started_at: "2026-01-01T00:00:00Z".to_owned(),
        started_at_nanos: 1,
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
        status: sb_core::audit::AuditStatus::Proposed,
        vault_head: Some("0123456789abcdef".to_owned()),
        fingerprint: None,
        changed_vault_files: 1,
        changed_repos: 0,
        health_errors: 0,
        health_advisories: 0,
        proposals_created: proposals.iter().map(|id| (*id).to_owned()).collect(),
        summary: summary.to_owned(),
        error: None,
    };
    let runs = fx.state_path().join("audit/runs");
    fs::create_dir_all(&runs).unwrap();
    fs::create_dir_all(fx.state_path().join("audit/tmp")).unwrap();
    fs::write(
        runs.join(format!("{id}.json")),
        serde_json::to_vec_pretty(&run).unwrap(),
    )
    .unwrap();
}

#[test]
fn audit_provider_child_helper() {
    if std::env::var("SB_UI_TEST_AUDIT_HELPER").ok().as_deref() != Some("1") {
        return;
    }
    let vault =
        PathBuf::from(std::env::var_os("SB_UI_TEST_AUDIT_VAULT").expect("helper Vault path"));
    let state =
        PathBuf::from(std::env::var_os("SB_UI_TEST_AUDIT_STATE").expect("helper state path"));
    let config = Config::from_paths(&vault, Some(&state), &Environment::default()).unwrap();
    let core = Core::open(CoreOptions::from_config(&config).unwrap()).unwrap();
    let text = "# Audit UI Helper\n\nA short lead for Audit UI Helper.\n\n[[System/System]]\n\n## Details\n\nVerified by the audit UI test.\n";
    let request = WriteRequest {
        request_id: "ui-audit-proposal".to_owned(),
        reason: "Fix drift found by the audit UI test".to_owned(),
        observed: None,
        sources: vec![],
        changes: vec![Change::Put {
            path: "Notes/audit-ui-helper.md".to_owned(),
            revision: None,
            text: text.to_owned(),
        }],
    };
    let audit_run_id = std::env::var("SECOND_BRAIN_AUDIT_RUN_ID").ok();
    let outcome = propose_with_audit(
        &core,
        &request,
        &SessionIdentity::persistent("ui-audit-helper"),
        true,
        audit_run_id.as_deref(),
    )
    .unwrap();
    assert!(
        matches!(outcome, ProposeOutcome::Proposed(_)),
        "{:?}",
        outcome.to_json()
    );
}

#[test]
fn bind_refuses_every_host_but_loopback() {
    for host in [
        "0.0.0.0",
        "::",
        "::1",
        "192.0.2.1",
        "localhost",
        "127.0.0.0",
        "127.255.255.255",
        "128.0.0.1",
    ] {
        assert!(
            matches!(bind(host, 0), Err(UiError::NotLoopback(_))),
            "{host}"
        );
    }
    let listener = bind("127.0.0.1", 0).unwrap();
    let addr = listener.local_addr().unwrap();
    assert!(addr.ip().is_loopback());
    assert_ne!(addr.port(), 0);
}

#[test]
fn unauthenticated_requests_are_forbidden_and_the_bootstrap_works_once() {
    let fx = Fixture::new();
    let (ui, token) = fx.ui();
    assert_eq!(token.len(), 64, "256-bit bootstrap token");
    assert_eq!(
        ui.bootstrap_url(&token),
        format!("http://127.0.0.1:{PORT}/auth?bootstrap={token}")
    );
    runtime().block_on(async {
        for path in ["/", "/proposals", "/proposals/test", "/status", "/audit"] {
            let response = send(&ui, get(path, HOST, None)).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
            assert_hardened(&response);
        }
        // A cookie this process never issued (say, another port's) is unknown.
        let foreign = format!("{SESSION_COOKIE}={}", "ab".repeat(32));
        let response = send(&ui, get("/proposals", HOST, Some(&foreign))).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = send(
            &ui,
            post("/proposals/x/approve", None, Some(ORIGIN), "csrf=x"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        // A wrong token leaves the real one usable; the real one works once.
        let response = send(&ui, get("/auth?bootstrap=00", HOST, None)).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = send(&ui, get("/auth", HOST, None)).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let (cookie, csrf) = login(&ui, &token).await;
        assert_eq!(csrf.len(), 0, "no proposal, no form");
        let replay = send(&ui, get(&format!("/auth?bootstrap={token}"), HOST, None)).await;
        assert_eq!(replay.status(), StatusCode::FORBIDDEN);
        assert!(replay.headers().get(header::SET_COOKIE).is_none());
        // The session opens every private page.
        let response = send(&ui, get("/", HOST, Some(&cookie))).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let response = send(&ui, get("/status", HOST, Some(&cookie))).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_hardened(&response);
        let page = text(response).await;
        for needle in [
            "Recent commits",
            "Activity",
            "Graph",
            "Orphan notes",
            "Broken links",
            "Health",
        ] {
            assert!(page.contains(needle), "{needle}");
        }
    });
}

#[test]
fn the_viewer_links_and_serves_the_readme_mark() {
    let fx = Fixture::new();
    let (ui, token) = fx.ui();
    runtime().block_on(async {
        let path = "/static/logo.svg";
        let icon = send(&ui, get(path, HOST, None)).await;
        assert_eq!(icon.status(), StatusCode::OK);
        assert_eq!(icon.headers()[header::CONTENT_TYPE], "image/svg+xml");
        assert_hardened(&icon);
        assert_eq!(text(icon).await, include_str!("../../../assets/logo.svg"));

        for method in ["HEAD", "POST"] {
            let mut request = get(path, HOST, None);
            *request.method_mut() = method.parse().unwrap();
            assert_eq!(
                send(&ui, request).await.status(),
                StatusCode::METHOD_NOT_ALLOWED
            );
        }
        let denied = send(&ui, get(path, "example.invalid", None)).await;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        let (cookie, _) = login(&ui, &token).await;
        let page = send(&ui, get("/status", HOST, Some(&cookie))).await;
        let csp = page.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap();
        assert!(csp.split(';').any(|rule| rule.trim() == "img-src 'self'"));
        assert!(text(page).await.contains(&format!(
            "<link rel=\"icon\" type=\"image/svg+xml\" href=\"{path}\">"
        )));
    });
}

#[test]
fn the_host_is_checked_on_every_route() {
    let fx = Fixture::new();
    let (ui, token) = fx.ui();
    runtime().block_on(async {
        for host in [
            "127.0.0.1:1",
            "evil.example:47123",
            "127.0.0.1",
            "[::1]:47123",
        ] {
            let response = send(&ui, get(&format!("/auth?bootstrap={token}"), host, None)).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{host}");
            assert_hardened(&response);
            let response = send(&ui, get("/static/app.css", host, None)).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{host}");
        }
        // The token survived the refused attempts; localhost:<port> is accepted too.
        let response = send(
            &ui,
            get(&format!("/auth?bootstrap={token}"), "localhost:47123", None),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let font = send(&ui, get("/static/courier-prime-400.woff2", HOST, None)).await;
        assert_eq!(font.status(), StatusCode::OK);
        assert_eq!(font.headers()[header::CONTENT_TYPE], "font/woff2");
        assert_hardened(&font);
    });
}

#[test]
fn the_proposals_page_escapes_the_diff_and_posts_need_origin_and_csrf() {
    let fx = Fixture::new();
    let _metrics = fx
        .core()
        .storage()
        .unwrap()
        .open(sb_core::storage::Db::Metrics)
        .unwrap();
    fx.propose_delete("ui-approve", XSS);
    fx.propose_delete("ui-reject", "Notes/foo-bar-identifier.md");
    let (ui, token) = fx.ui();
    runtime().block_on(async {
        let (cookie, csrf) = login(&ui, &token).await;
        assert_eq!(csrf.len(), 64);
        let response = send(&ui, get("/proposals", HOST, Some(&cookie))).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_hardened(&response);
        let page = text(response).await;
        assert!(!page.contains("<pre") && !page.contains("<form"));
        assert!(page.contains("Review oldest proposal"));
        assert!(page.find("ui-approve").unwrap() < page.find("ui-reject").unwrap());
        for id in ["unknown","ui-app"] {
            let response = send(&ui,get(&format!("/proposals/{id}"),HOST,Some(&cookie))).await;
            assert!(redirected(&ui,response,&cookie,"/proposals").await.contains("no longer pending"));
        }
        let second = text(send(&ui,get("/proposals/ui-reject",HOST,Some(&cookie))).await).await;
        assert!(second.contains("Proposal 2 of 2") && second.contains(r#"href="/proposals/ui-approve">Previous"#));
        let response = send(&ui,get("/proposals/ui-approve",HOST,Some(&cookie))).await;
        assert_hardened(&response);
        let page = text(response).await;
        assert!(page.contains("Proposal 1 of 2") && page.contains(r#"href="/proposals/ui-reject">Next"#));
        let toggle = r#"<button type="button" id="diff-toggle" aria-describedby="diff-mode" hidden>Scroll long lines</button><span id="diff-mode" hidden>Long lines wrap.</span>"#;
        assert_eq!(page.matches(toggle).count(), 1);
        assert!(!page.contains("viewer-countdown"));
        assert_eq!(page.matches(r#"<pre class="diff diff-wrap">"#).count(), 1);
        assert!(!page.contains("/ui-reject/reject"));
        assert!(page.contains("-A note quoting &lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt; &amp; &quot;quotes&quot; verbatim."));
        assert!(!page.contains("<script>alert"));
        assert!(!page.contains("<footer"));
        assert!(
            !page.replace("@@", "").contains('@'),
            "no address of anyone outside diff hunk headers"
        );
        assert!(page.contains("<span class=\"name\">Second Brain</span>"));

        let form = format!("csrf={csrf}");
        // Wrong or missing Origin, missing or wrong CSRF, no session: all refused. `null` is
        // what a browser sends when a policy hides the origin.
        for (cookie_h, origin, body) in [
            (Some(cookie.as_str()), None, form.clone()),
            (Some(cookie.as_str()), Some("null"), form.clone()),
            (Some(cookie.as_str()), Some("http://evil.example"), form.clone()),
            (Some(cookie.as_str()), Some("http://127.0.0.1:1"), form.clone()),
            (Some(cookie.as_str()), Some(ORIGIN), String::new()),
            (Some(cookie.as_str()), Some(ORIGIN), format!("csrf={}", "0".repeat(64))),
            (None, Some(ORIGIN), form.clone()),
        ] {
            let response = send(
                &ui,
                post("/proposals/ui-approve/approve", cookie_h, origin, &body),
            )
            .await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{origin:?} {body}");
            assert_hardened(&response);
        }
        let response = send(
            &ui,
            Request::builder()
                .method("POST")
                .uri("/proposals/ui-approve/approve")
                .header(header::HOST, "evil.example:47123")
                .header(header::ORIGIN, ORIGIN)
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form.clone()))
                .unwrap(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(fx.state_of("ui-approve"), "pending");

        // A browser derives the `Origin` of a form post from the referrer policy of the page:
        // the header, then the page's own `<meta name="referrer">`, which overrides it. Both
        // must let the browser name its origin, or every Approve and Reject is refused.
        let response = send(&ui, get("/proposals/ui-approve", HOST, Some(&cookie))).await;
        let header_policy = response.headers()[header::REFERRER_POLICY]
            .to_str()
            .unwrap()
            .to_owned();
        let page = text(response).await;
        let meta_policy = page
            .split("<meta name=\"referrer\" content=\"")
            .nth(1)
            .map(|rest| rest.split('"').next().unwrap().to_owned())
            .expect("the page names its referrer policy");
        for policy in [&header_policy, &meta_policy] {
            assert_eq!(
                browser_origin(policy, ORIGIN),
                ORIGIN,
                "under {policy} a browser posts the forms with Origin: null"
            );
        }

        // A valid approval commits atomically with `Approved: ui`.
        let response = send(
            &ui,
            post(
                "/proposals/ui-approve/approve",
                Some(&cookie),
                Some(browser_origin(&meta_policy, ORIGIN)),
                &form,
            ),
        )
        .await;
        let page = redirected(&ui,response,&cookie,"/proposals/ui-reject").await;
        assert!(page.contains("Proposal 1 of 1"));
        assert!(page.contains("committed as"), "{page}");
        // The page links back, and the stylesheet gives a link the colour of the theme: the
        // browser's own blue does not read on the dark background.
        assert!(
            page.contains("<a href=\"/proposals\">Back to proposals</a>"),
            "{page}"
        );
        let css = text(send(&ui, get("/static/app.css", HOST, None)).await).await;
        assert_eq!(rule(&css, "a"), Some("color: var(--accent);"), "{css}");
        assert_eq!(css.matches("--accent:").count(), 2, "one for each theme");
        assert_eq!(fx.state_of("ui-approve"), "committed");
        let message = fx.vault.git(&["log", "-1", "--format=%B"]);
        assert!(message.contains("Approved: ui"), "{message}");
        assert!(message.contains("Proposal-Id: ui-approve"));
        assert!(!fx.root().join(XSS).exists());

        // A rejection needs a reason, then settles the proposal as the owner's.
        let response = send(
            &ui,
            post("/proposals/ui-reject/reject", Some(&cookie), Some("http://localhost:47123"), &form),
        )
        .await;
        assert!(redirected(&ui,response,&cookie,"/proposals/ui-reject").await.contains("Could not reject"));
        assert_eq!(fx.state_of("ui-reject"), "pending");
        let response = send(
            &ui,
            post(
                "/proposals/ui-reject/reject",
                Some(&cookie),
                Some(ORIGIN),
                &format!("{form}&reason=Keep+it"),
            ),
        )
        .await;
        assert!(redirected(&ui,response,&cookie,"/proposals").await.contains("Rejected proposal ui-reject"));
        let response = send(&ui,get("/proposals/ui-reject",HOST,Some(&cookie))).await;
        assert!(redirected(&ui,response,&cookie,"/proposals").await.contains("no longer pending"));
        let rejected = sb_core::proposals::get_proposal(&fx.core(), "ui-reject")
            .unwrap()
            .unwrap();
        assert_eq!(rejected.state, "withdrawn");
        assert_eq!(rejected.withdrawn_by.as_deref(), Some("owner"));
        assert_eq!(rejected.reason.as_deref(), Some("Keep it"));
    });
    // The viewer's calls are counted under the ui transport.
    let metrics =
        sb_core::metrics::Metrics::for_vault(&fx.state.path().join("state"), &fx.root()).unwrap();
    let conn = metrics.open_read_only().unwrap();
    let ui_calls: i64 = conn
        .query_row(
            "SELECT sum(ok_count + err_count) FROM usage_stats WHERE transport = 'ui' AND client = 'ui'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(ui_calls >= 3, "{ui_calls}");
}

#[test]
fn deciding_the_middle_advances_to_its_successor_then_wraps() {
    let fx = Fixture::new();
    fx.propose_delete("z-oldest", XSS);
    fx.propose_delete("a-middle", "Notes/foo-bar-identifier.md");
    fx.propose_delete("b-newest", "Notes/configuration-files.md");
    let (ui, token) = fx.ui();
    runtime().block_on(async {
        let (cookie, csrf) = login(&ui, &token).await;
        let page = text(send(&ui, get("/proposals/a-middle", HOST, Some(&cookie))).await).await;
        assert!(page.contains("Proposal 2 of 3"));
        assert!(page.contains(r#"href="/proposals/z-oldest">Previous"#));
        assert!(page.contains(r#"href="/proposals/b-newest">Next"#));
        for (id, successor) in [
            ("a-middle", "/proposals/b-newest"),
            ("b-newest", "/proposals/z-oldest"),
        ] {
            let response = send(
                &ui,
                post(
                    &format!("/proposals/{id}/reject"),
                    Some(&cookie),
                    Some(ORIGIN),
                    &format!("csrf={csrf}&reason=Keep"),
                ),
            )
            .await;
            let url = response.headers()[header::LOCATION]
                .to_str()
                .unwrap()
                .to_owned();
            let page = redirected(&ui, response, &cookie, successor).await;
            assert!(page.contains(&format!("Rejected proposal {id}.")));
            let reload = text(send(&ui, get(&url, HOST, Some(&cookie))).await).await;
            assert!(reload.contains(&format!("Rejected proposal {id}.")));
            assert_eq!(fx.state_of(id), "withdrawn");
        }
    });
}

#[test]
fn refused_approval_shows_core_reason_on_next_review() {
    let fx = Fixture::new();
    fx.propose_delete("first", XSS);
    fx.propose_delete("next", "Notes/foo-bar-identifier.md");
    fs::write(fx.root().join(XSS), "Changed since review.").unwrap();
    let (ui, token) = fx.ui();
    runtime().block_on(async {
        let (cookie, csrf) = login(&ui, &token).await;
        let response = send(
            &ui,
            post(
                "/proposals/first/approve",
                Some(&cookie),
                Some(ORIGIN),
                &format!("csrf={csrf}"),
            ),
        )
        .await;
        let page = redirected(&ui, response, &cookie, "/proposals/next").await;
        assert!(
            page.contains("Could not approve proposal first.") && page.contains("manual_edit"),
            "{page}"
        );
    });
}

#[test]
fn each_launch_gets_its_own_loopback_address_on_linux() {
    let host = launch_host();
    let ip: std::net::Ipv4Addr = host.parse().unwrap();
    assert!(ip.is_loopback(), "{host}");
    if cfg!(target_os = "linux") {
        // A cookie set for this address is never sent to 127.0.0.1 or another launch.
        assert_ne!(host, "127.0.0.1");
        assert_ne!(ip.octets()[1], 0);
        let listener = bind(&host, 0).unwrap();
        assert_eq!(listener.local_addr().unwrap().ip().to_string(), host);
        let others: std::collections::BTreeSet<String> = (0..16).map(|_| launch_host()).collect();
        assert!(others.len() > 1, "addresses are random per launch");
    } else {
        assert_eq!(host, "127.0.0.1");
    }
}

#[test]
fn a_per_launch_viewer_answers_only_its_own_host() {
    let fx = Fixture::new();
    let (ui, token) = Ui::on_host(fx.config(), "127.42.7.9", PORT).unwrap();
    assert_eq!(
        ui.bootstrap_url(&token),
        format!("http://127.42.7.9:{PORT}/auth?bootstrap={token}")
    );
    runtime().block_on(async {
        // Neither 127.0.0.1 nor localhost: a page or cookie of those origins never applies.
        for host in [HOST, &format!("localhost:{PORT}")] {
            let response = send(&ui, get(&format!("/auth?bootstrap={token}"), host, None)).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{host}");
        }
        let own = format!("127.42.7.9:{PORT}");
        let response = send(&ui, get(&format!("/auth?bootstrap={token}"), &own, None)).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
    });
}

#[test]
fn until_empty_tracks_external_proposals_and_closes_after_the_last_decision() {
    use std::time::Duration;
    let fx = Fixture::new();
    let (mut ui, token) = fx.ui();
    Arc::get_mut(&mut ui)
        .unwrap()
        .until_empty(Duration::from_secs(2));
    runtime().block_on(async {
        let server = tokio::spawn(sb_ui::serve(
            bind("127.0.0.1", 0).unwrap(),
            ui.clone(),
            std::future::pending(),
        ));
        let (cookie, _) = login(&ui, &token).await;
        let list = || async { text(send(&ui, get("/proposals", HOST, Some(&cookie))).await).await };
        let closing = "Nothing waits for approval. The viewer closes in 2 seconds.";
        tokio::time::timeout(Duration::from_secs(3), async {
            while !list().await.contains(closing) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        fx.propose_delete("last", XSS);
        tokio::time::sleep(Duration::from_millis(2100)).await;
        assert!(!server.is_finished());
        let page = list().await;
        assert!(!page.contains("Nothing waits for approval."));
        let page = text(send(&ui, get("/proposals/last", HOST, Some(&cookie))).await).await;
        let csrf = page
            .split("name=\"csrf\" value=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        let response = send(
            &ui,
            post(
                "/proposals/last/reject",
                Some(&cookie),
                Some(ORIGIN),
                &format!("csrf={csrf}&reason=Keep"),
            ),
        )
        .await;
        let page = redirected(&ui, response, &cookie, "/proposals").await;
        assert!(page.contains("Rejected") && page.contains(closing));
        assert!(page.contains(r#"role="status" aria-live="polite""#));
        let mut request = get("/countdown.js", HOST, Some(&cookie));
        request
            .headers_mut()
            .insert("sec-fetch-site", "same-origin".parse().unwrap());
        let response = send(&ui, request).await;
        assert_hardened(&response);
        let script = text(response).await;
        let millis: u64 = script
            .strip_prefix("window.updateViewerCountdown(")
            .unwrap()
            .strip_suffix(");")
            .unwrap()
            .parse()
            .unwrap();
        assert!((1..=2000).contains(&millis));
        assert_eq!(
            send(&ui, get("/countdown.js", HOST, None)).await.status(),
            StatusCode::FORBIDDEN
        );
        assert!(list().await.contains(closing));
        tokio::time::timeout(Duration::from_secs(4), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    });
}

#[test]
fn an_initially_empty_viewer_exits_after_its_grace_period() {
    use std::time::{Duration, Instant};
    let fx = Fixture::new();
    let (mut ui, _) = fx.ui();
    let grace = Duration::from_millis(150);
    Arc::get_mut(&mut ui).unwrap().until_empty(grace);
    runtime().block_on(async {
        let start = Instant::now();
        let server = sb_ui::serve(bind("127.0.0.1", 0).unwrap(), ui, std::future::pending());
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
        assert!(start.elapsed() >= grace);
    });
}

async fn assert_post_forbidden(
    ui: &Arc<Ui>,
    path: &str,
    cookie: Option<&str>,
    origin: Option<&str>,
    body: &str,
) {
    let response = send(ui, post(path, cookie, origin, body)).await;
    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "{path} {origin:?}"
    );
    assert_hardened(&response);
}

fn settings_form(csrf: &str, provider: &str, model: &str, effort: &str, scope: &str) -> String {
    format!("csrf={csrf}&provider={provider}&model={model}&effort={effort}&scope={scope}")
}

#[test]
fn the_audit_page_requires_a_session_and_renders_detection_and_settings() {
    let fx = Fixture::new();
    let (ui, token) = fx.ui();
    runtime().block_on(async {
        for (host, cookie) in [(HOST, None), ("evil.example:47123", None)] {
            let response = send(&ui, get("/audit", host, cookie)).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{host}");
            assert_hardened(&response);
        }
        let foreign = format!("{SESSION_COOKIE}={}", "cd".repeat(32));
        let response = send(&ui, get("/audit", HOST, Some(&foreign))).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let (cookie, _) = audit_login(&ui, &token).await;
        let response = send(&ui, get("/audit", HOST, Some(&cookie))).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_hardened(&response);
        let csp = response.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap();
        assert!(csp.split(';').any(|rule| rule.trim() == "style-src 'self'"));
        assert!(
            csp.split(';')
                .any(|rule| rule.trim() == "script-src 'self'")
        );
        let page = text(response).await;
        for needle in [
            r#"<a href="/audit" aria-current="page">Audit</a>"#,
            "Status summary",
            "Run audit",
            "Run incremental audit",
            "Force run",
            "Audit settings",
            "Detected providers",
            "Recent audit runs",
            "Auto (first available configured provider)",
            "provider default",
            "incremental",
            "900 seconds",
            "not configured",
            "No completed audit baseline.",
            "No audit runs recorded.",
            "codex",
            "claude-code",
            "devin",
            "antigravity",
            "opencode",
        ] {
            assert!(page.contains(needle), "{needle}\n{page}");
        }
        assert!(!page.contains("value=\"custom\""), "{page}");
        assert!(!page.contains("style="), "{page}");
    });
}

#[test]
fn audit_settings_posts_require_session_origin_and_csrf() {
    let fx = Fixture::new();
    let (ui, token) = fx.ui();
    runtime().block_on(async {
        let (cookie, csrf) = audit_login(&ui, &token).await;
        let valid = settings_form(&csrf, "auto", "", "", "incremental");
        for (cookie_h, origin, body) in [
            (Some(cookie.as_str()), None, valid.clone()),
            (Some(cookie.as_str()), Some("null"), valid.clone()),
            (
                Some(cookie.as_str()),
                Some("http://evil.example"),
                valid.clone(),
            ),
            (
                Some(cookie.as_str()),
                Some("http://127.0.0.1:1"),
                valid.clone(),
            ),
            (Some(cookie.as_str()), Some(ORIGIN), String::new()),
            (
                Some(cookie.as_str()),
                Some(ORIGIN),
                settings_form(&"0".repeat(64), "auto", "", "", "incremental"),
            ),
            (None, Some(ORIGIN), valid.clone()),
        ] {
            assert_post_forbidden(&ui, "/audit/settings", cookie_h, origin, &body).await;
        }
        let response = send(
            &ui,
            Request::builder()
                .method("POST")
                .uri("/audit/settings")
                .header(header::HOST, "evil.example:47123")
                .header(header::ORIGIN, ORIGIN)
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(valid))
                .unwrap(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(!fx.state_path().join("audit/settings.json").exists());
    });
}

#[test]
fn audit_settings_save_valid_values_and_reject_invalid_values() {
    let fx = Fixture::new();
    let (ui, token) = fx.ui();
    runtime().block_on(async {
        let (cookie, csrf) = audit_login(&ui, &token).await;
        let valid = settings_form(&csrf, "auto", "model-1", "high", "full");
        let response = send(
            &ui,
            post("/audit/settings", Some(&cookie), Some(ORIGIN), &valid),
        )
        .await;
        let page = redirected(&ui, response, &cookie, "/audit").await;
        assert!(page.contains("Audit settings saved."), "{page}");
        let settings_path = fx.state_path().join("audit/settings.json");
        assert_eq!(
            fs::metadata(&settings_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
        assert_eq!(saved["provider"], "auto");
        assert_eq!(saved["model"], "model-1");
        assert_eq!(saved["effort"], "high");
        assert_eq!(saved["scope"], "full");
        for needle in [
            r#"value="model-1""#,
            r#"<option value="high" selected>high</option>"#,
            r#"<option value="full" selected>full</option>"#,
            "<dt>Model</dt><dd>model-1</dd>",
            "<dt>Effort</dt><dd>high</dd>",
            "<dt>Scope</dt><dd>full</dd>",
            "Run full audit",
            "Full audits always invoke the selected provider to inspect the Vault and registered repositories.",
        ] {
            assert!(page.contains(needle), "{needle}\n{page}");
        }
        let valid_bytes = fs::read(&settings_path).unwrap();
        for (provider, model, effort, scope) in [
            ("unknown", "model-1", "high", "full"),
            ("custom", "model-1", "high", "full"),
            ("auto", "-bad", "high", "full"),
            ("auto", "model-1", "extreme", "full"),
            ("auto", "model-1", "high", "everything"),
        ] {
            let invalid = settings_form(&csrf, provider, model, effort, scope);
            let response = send(
                &ui,
                post("/audit/settings", Some(&cookie), Some(ORIGIN), &invalid),
            )
            .await;
            let page = redirected(&ui, response, &cookie, "/audit").await;
            assert!(
                page.contains("Could not save audit settings."),
                "{provider} {model} {effort} {scope}\n{page}"
            );
            assert_eq!(fs::read(&settings_path).unwrap(), valid_bytes);
        }
        let mut with_command = valid.clone();
        with_command.push_str("&command=%2Fbin%2Fsh&extra_args=--unsafe&timeout_secs=30");
        let response = send(
            &ui,
            post(
                "/audit/settings",
                Some(&cookie),
                Some(ORIGIN),
                &with_command,
            ),
        )
        .await;
        assert_ne!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(fs::read(&settings_path).unwrap(), valid_bytes);
    });
}

#[test]
fn audit_run_posts_require_session_origin_and_csrf() {
    let fx = Fixture::new();
    let (ui, token) = fx.ui();
    runtime().block_on(async {
        let (cookie, csrf) = audit_login(&ui, &token).await;
        let valid = format!("csrf={csrf}&force=true");
        for (cookie_h, origin, body) in [
            (Some(cookie.as_str()), None, valid.clone()),
            (Some(cookie.as_str()), Some("null"), valid.clone()),
            (
                Some(cookie.as_str()),
                Some("http://evil.example"),
                valid.clone(),
            ),
            (
                Some(cookie.as_str()),
                Some("http://127.0.0.1:1"),
                valid.clone(),
            ),
            (Some(cookie.as_str()), Some(ORIGIN), String::new()),
            (
                Some(cookie.as_str()),
                Some(ORIGIN),
                format!("csrf={}&force=true", "0".repeat(64)),
            ),
            (None, Some(ORIGIN), valid.clone()),
        ] {
            assert_post_forbidden(&ui, "/audit/run", cookie_h, origin, &body).await;
        }
        let response = send(
            &ui,
            Request::builder()
                .method("POST")
                .uri("/audit/run")
                .header(header::HOST, "evil.example:47123")
                .header(header::ORIGIN, ORIGIN)
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(valid))
                .unwrap(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(!sb_core::audit::is_running(&fx.state_path()));
    });
}

#[test]
fn audit_run_executes_a_custom_provider_records_history_links_proposals_and_escapes_output() {
    let fx = Fixture::new();
    let stub = proposing_audit_stub(&fx);
    let config = custom_audit_config(&fx, &stub);
    let (ui, token) = fx.ui_with_config(config);
    runtime().block_on(async {
        let (cookie, csrf) = audit_login(&ui, &token).await;
        let response = send(
            &ui,
            post(
                "/audit/run",
                Some(&cookie),
                Some(ORIGIN),
                &format!("csrf={csrf}&force=true"),
            ),
        )
        .await;
        let page = redirected(&ui, response, &cookie, "/audit").await;
        assert!(
            page.contains("Audit started in the background."),
            "{page}"
        );
        let page = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                let response = send(&ui, get("/audit", HOST, Some(&cookie))).await;
                assert_eq!(response.status(), StatusCode::OK);
                let page = text(response).await;
                if page.contains("proposed") && page.contains("/proposals/ui-audit-proposal") {
                    break page;
                }
                if page.contains("failed") {
                    panic!("the audit run failed: {page}");
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        let escaped = "audit complete &lt;script&gt;alert(&#39;ui-xss&#39;)&lt;/script&gt; &amp; &quot;quoted&quot;";
        assert!(page.contains(escaped), "{page}");
        assert!(!page.contains("<script>alert('ui-xss')</script>"), "{page}");
        assert!(
            page.contains(r#"href="/proposals/ui-audit-proposal""#),
            "{page}"
        );
        assert!(page.contains(">ui-audit-pro</a>"), "{page}");
    });

    let runs = sb_core::audit::load_runs(&fx.state_path(), 20).unwrap();
    assert_eq!(runs.len(), 1, "{runs:?}");
    let run = &runs[0];
    assert_eq!(run.status, sb_core::audit::AuditStatus::Proposed);
    assert_eq!(run.trigger, "ui");
    assert!(run.forced);
    assert_eq!(run.proposals_created, ["ui-audit-proposal"]);
    let record = fx
        .state_path()
        .join("audit/runs")
        .join(format!("{}.json", run.id));
    assert_eq!(
        fs::metadata(&record).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let proposal = sb_core::proposals::get_proposal(&fx.core(), "ui-audit-proposal")
        .unwrap()
        .unwrap();
    assert_eq!(proposal.state, "pending");
    assert!(
        proposal.manifest.as_ref().is_some_and(|m| m.manual_review),
        "{proposal:?}"
    );
}

#[test]
fn audit_history_links_pending_proposals_and_labels_settled_or_missing_ones() {
    let fx = Fixture::new();
    fx.propose_delete("pending-proposal", XSS);
    fx.propose_delete("settled-proposal", "Notes/foo-and-bar.md");
    let withdrawn = sb_core::proposals::withdraw_proposal(
        &fx.core(),
        "settled-proposal",
        "withdrawn for the audit history test",
        "ui-test",
    )
    .unwrap();
    assert!(withdrawn.is_ok(), "{withdrawn:?}");
    write_audit_run(
        &fx,
        "history-links",
        &["pending-proposal", "settled-proposal", "missing-proposal"],
        "proposal states are rendered",
    );
    let (ui, token) = fx.ui();
    runtime().block_on(async {
        let (cookie, _) = audit_login(&ui, &token).await;
        let response = send(&ui, get("/audit", HOST, Some(&cookie))).await;
        assert_eq!(response.status(), StatusCode::OK);
        let page = text(response).await;
        assert!(
            page.contains(r#"<a href="/proposals/pending-proposal">pending-prop</a>"#),
            "{page}"
        );
        assert!(
            page.contains(r#"<span class="meta mono">settled-prop (withdrawn)</span>"#),
            "{page}"
        );
        assert!(
            !page.contains(r#"href="/proposals/settled-proposal""#),
            "{page}"
        );
        assert!(
            page.contains(r#"<span class="meta mono">missing-prop</span>"#),
            "{page}"
        );
    });
}

#[test]
fn a_corrupt_run_file_does_not_break_the_audit_page() {
    let fx = Fixture::new();
    write_audit_run(&fx, "readable-run", &[], "the readable run survives");
    let corrupt = "corrupt-<img>.json";
    fs::write(
        fx.state_path().join("audit/runs").join(corrupt),
        b"{not valid json",
    )
    .unwrap();
    let (ui, token) = fx.ui();
    runtime().block_on(async {
        let (cookie, _) = audit_login(&ui, &token).await;
        let response = send(&ui, get("/audit", HOST, Some(&cookie))).await;
        assert_eq!(response.status(), StatusCode::OK);
        let page = text(response).await;
        assert!(page.contains("Unreadable run files skipped:"), "{page}");
        assert!(page.contains("corrupt-&lt;img&gt;.json"), "{page}");
        assert!(!page.contains("corrupt-<img>.json"), "{page}");
        assert!(page.contains("the readable run survives"), "{page}");
    });
}

#[test]
fn a_manual_run_error_before_the_run_record_surfaces_on_the_audit_page() {
    let fx = Fixture::new();
    let missing = fx.state.path().join("missing-audit-provider");
    let config = custom_audit_config(&fx, &missing);
    let (ui, token) = fx.ui_with_config(config);
    runtime().block_on(async {
        let (cookie, csrf) = audit_login(&ui, &token).await;
        let response = send(
            &ui,
            post(
                "/audit/run",
                Some(&cookie),
                Some(ORIGIN),
                &format!("csrf={csrf}&force=true"),
            ),
        )
        .await;
        let page = redirected(&ui, response, &cookie, "/audit").await;
        assert!(page.contains("Audit started in the background."), "{page}");
        let page = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let response = send(&ui, get("/audit", HOST, Some(&cookie))).await;
                assert_eq!(response.status(), StatusCode::OK);
                let page = text(response).await;
                if page.contains("The last manual audit could not start:") {
                    break page;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            page.contains("audit provider custom is not usable"),
            "{page}"
        );
    });
    assert!(
        sb_core::audit::load_runs(&fx.state_path(), 20)
            .unwrap()
            .is_empty()
    );
}

fn sleeping_audit_stub(fx: &Fixture, release: &Path) -> PathBuf {
    let stub = fx.state.path().join("sleeping-audit-provider.sh");
    let script = format!(
        r##"#!/bin/sh
set -u
cat > /dev/null &
reader=$!
while [ ! -f {release} ]; do
  sleep 0.05
done
wait "$reader" 2>/dev/null || true
echo "audit finished"
"##,
        release = path_quote(release)
    );
    fs::write(&stub, script).unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    stub
}

#[test]
fn audit_run_refuses_external_and_in_flight_runs_without_starting_a_second() {
    let fx = Fixture::new();
    let release = fx.state.path().join("release-audit");
    let stub = sleeping_audit_stub(&fx, &release);
    let _release_on_drop = TouchOnDrop(release.clone());
    let config = custom_audit_config(&fx, &stub);
    let (ui, token) = fx.ui_with_config(config);
    runtime().block_on(async {
        let (cookie, csrf) = audit_login(&ui, &token).await;
        let body = format!("csrf={csrf}&force=true");
        let external = sb_core::audit::try_lock(&fx.state_path()).unwrap().unwrap();
        let response = send(&ui, post("/audit/run", Some(&cookie), Some(ORIGIN), &body)).await;
        let page = redirected(&ui, response, &cookie, "/audit").await;
        assert!(page.contains("An audit is already running."), "{page}");
        assert!(
            sb_core::audit::load_runs(&fx.state_path(), 20)
                .unwrap()
                .is_empty()
        );
        drop(external);

        let response = send(&ui, post("/audit/run", Some(&cookie), Some(ORIGIN), &body)).await;
        let page = redirected(&ui, response, &cookie, "/audit").await;
        assert!(page.contains("Audit started in the background."), "{page}");
        let response = send(&ui, post("/audit/run", Some(&cookie), Some(ORIGIN), &body)).await;
        let page = redirected(&ui, response, &cookie, "/audit").await;
        assert!(page.contains("An audit is already running."), "{page}");
        fs::write(&release, "release\n").unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if !sb_core::audit::is_running(&fx.state_path())
                    && !sb_core::audit::load_runs(&fx.state_path(), 20)
                        .unwrap()
                        .is_empty()
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        let runs = sb_core::audit::load_runs(&fx.state_path(), 20).unwrap();
        assert_eq!(runs.len(), 1, "{runs:?}");
    });
}

struct TouchOnDrop(PathBuf);

impl Drop for TouchOnDrop {
    fn drop(&mut self) {
        let _ = fs::write(&self.0, "release\n");
    }
}

#[test]
fn an_active_audit_blocks_the_until_empty_countdown() {
    use std::time::Duration;
    let fx = Fixture::new();
    let release = fx.state.path().join("release-audit");
    let stub = sleeping_audit_stub(&fx, &release);
    let _release_on_drop = TouchOnDrop(release.clone());
    let config = custom_audit_config(&fx, &stub);
    let (mut ui, token) = fx.ui_with_config(config);
    Arc::get_mut(&mut ui)
        .unwrap()
        .until_empty(Duration::from_secs(2));
    runtime().block_on(async {
        let server = tokio::spawn(sb_ui::serve(
            bind("127.0.0.1", 0).unwrap(),
            ui.clone(),
            std::future::pending(),
        ));
        let (cookie, csrf) = audit_login(&ui, &token).await;
        let response = send(
            &ui,
            post(
                "/audit/run",
                Some(&cookie),
                Some(ORIGIN),
                &format!("csrf={csrf}&force=true"),
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        tokio::time::sleep(Duration::from_millis(2300)).await;
        assert!(
            !server.is_finished(),
            "the viewer closed while the audit ran"
        );
        let page = text(send(&ui, get("/proposals", HOST, Some(&cookie))).await).await;
        assert!(
            !page.contains("Nothing waits for approval. The viewer closes"),
            "{page}"
        );
        fs::write(&release, "release\n").unwrap();
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    });
}

#[test]
fn serve_waits_for_the_tracked_audit_worker_before_shutdown_returns() {
    use std::time::Duration;
    let fx = Fixture::new();
    let release = fx.state.path().join("release-audit");
    let stub = sleeping_audit_stub(&fx, &release);
    let _release_on_drop = TouchOnDrop(release.clone());
    let config = custom_audit_config(&fx, &stub);
    let (ui, token) = fx.ui_with_config(config);
    runtime().block_on(async {
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(sb_ui::serve(
            bind("127.0.0.1", 0).unwrap(),
            ui.clone(),
            async move {
                let _ = stopped.await;
            },
        ));
        let (cookie, csrf) = audit_login(&ui, &token).await;
        let response = send(
            &ui,
            post(
                "/audit/run",
                Some(&cookie),
                Some(ORIGIN),
                &format!("csrf={csrf}&force=true"),
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        stop.send(()).unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            !server.is_finished(),
            "the viewer shut down while its audit worker held the lock"
        );
        fs::write(&release, "release\n").unwrap();
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!sb_core::audit::is_running(&fx.state_path()));
        assert_eq!(
            sb_core::audit::load_runs(&fx.state_path(), 20)
                .unwrap()
                .len(),
            1
        );
    });
}

fn write_vault_doc(fx: &Fixture, rel: &str, text: &str) {
    let path = fx.root().join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn seed_live_organize_candidates(fx: &Fixture) {
    let xss_heading = "<script>alert('x')</script>";
    write_vault_doc(
        fx,
        "Notes/oversized-<img>.md",
        &format!(
            "# Oversized\n\nA structural test note.\n\n## {xss_heading}\n\n{}\n\n## Beta\n\n{}\n",
            "Alpha topic text. ".repeat(55),
            "Beta topic text. ".repeat(55)
        ),
    );
    write_vault_doc(
        fx,
        "Notes/xss/alpha.md",
        "# Alpha\n\nUse [[Notes/xss/beta-<img>]].\n",
    );
    write_vault_doc(
        fx,
        "Notes/xss/beta-<img>.md",
        "# Beta\n\nUse [[Notes/xss/alpha]].\n",
    );
    write_vault_doc(
        fx,
        "Notes/reader.md",
        "# Reader\n\nUse [[Notes/xss/beta-<img>]].\n",
    );
    fx.vault.git(&["add", "-A"]);
    fx.vault.git(&[
        "commit",
        "-q",
        "--no-gpg-sign",
        "-m",
        "structural candidates",
    ]);
    fx.core().index(false).unwrap().unwrap();
}

#[test]
fn audit_page_renders_live_structural_candidates_with_escaping() {
    let fx = Fixture::new();
    seed_live_organize_candidates(&fx);
    let mut config = fx.config();
    config.soft_doc_chars = 1000;
    let (ui, token) = fx.ui_with_config(config);
    runtime().block_on(async {
        let (cookie, _) = audit_login(&ui, &token).await;
        let response = send(&ui, get("/audit", HOST, Some(&cookie))).await;
        assert_eq!(response.status(), StatusCode::OK);
        let page = text(response).await;
        for needle in [
            "Structural organization candidates",
            "Split candidates",
            "Grouping candidates",
            "Notes/oversized-&lt;img&gt;.md",
            "&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt;",
            "Notes/xss/beta-&lt;img&gt;.md",
            "consolidate_fragments",
        ] {
            assert!(page.contains(needle), "{needle}\n{page}");
        }
        assert!(!page.contains("<script>alert('x')</script>"), "{page}");
        assert!(!page.contains("style="), "{page}");
    });
}

#[test]
fn audit_settings_toggle_persists_organize_and_rejects_invalid_values() {
    let fx = Fixture::new();
    let (ui, token) = fx.ui();
    runtime().block_on(async {
        let (cookie, csrf) = audit_login(&ui, &token).await;
        let settings_path = fx.state_path().join("audit/settings.json");
        let base = settings_form(&csrf, "auto", "", "", "incremental");

        let off = format!("{base}&organize=false");
        let response = send(
            &ui,
            post("/audit/settings", Some(&cookie), Some(ORIGIN), &off),
        )
        .await;
        let page = redirected(&ui, response, &cookie, "/audit").await;
        assert!(page.contains("Audit settings saved."), "{page}");
        assert!(
            page.contains("<dt>Organize</dt><dd>disabled</dd>"),
            "{page}"
        );
        assert!(
            page.contains(
                r#"<option value="false" selected>Disabled (factual drift only)</option>"#
            ),
            "{page}"
        );
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
        assert_eq!(saved["organize"], false);
        assert_eq!(
            fs::metadata(&settings_path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let inherit = format!("{base}&organize=");
        let response = send(
            &ui,
            post("/audit/settings", Some(&cookie), Some(ORIGIN), &inherit),
        )
        .await;
        let page = redirected(&ui, response, &cookie, "/audit").await;
        assert!(page.contains("<dt>Organize</dt><dd>enabled</dd>"), "{page}");
        assert!(
            page.contains(r#"<option value="" selected>Use config default (enabled)</option>"#)
        );
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
        assert!(saved.get("organize").is_none(), "{saved}");

        let off = format!("{base}&organize=false");
        let response = send(
            &ui,
            post("/audit/settings", Some(&cookie), Some(ORIGIN), &off),
        )
        .await;
        redirected(&ui, response, &cookie, "/audit").await;

        let on = format!("{base}&organize=true");
        let response = send(
            &ui,
            post("/audit/settings", Some(&cookie), Some(ORIGIN), &on),
        )
        .await;
        let page = redirected(&ui, response, &cookie, "/audit").await;
        assert!(page.contains("<dt>Organize</dt><dd>enabled</dd>"), "{page}");
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
        assert_eq!(saved["organize"], true);
        let valid_bytes = fs::read(&settings_path).unwrap();

        let invalid = format!("{base}&organize=maybe");
        let response = send(
            &ui,
            post("/audit/settings", Some(&cookie), Some(ORIGIN), &invalid),
        )
        .await;
        let page = redirected(&ui, response, &cookie, "/audit").await;
        assert!(page.contains("Could not save audit settings."), "{page}");
        assert!(
            page.contains("organize must be true, on, false, off, or empty"),
            "{page}"
        );
        assert_eq!(fs::read(&settings_path).unwrap(), valid_bytes);
    });
}

#[test]
fn audit_get_leaves_a_fresh_vault_and_missing_state_and_metrics_untouched() {
    let fx = Fixture {
        vault: TempVault::materialize(&corpus_dir()),
        state: tempfile::tempdir().unwrap(),
    };
    let core = fx.core();
    let (ui, token) = fx.ui();
    runtime().block_on(async {
        let cookie = session_cookie(&ui, &token).await;
        for has_id in [false, true] {
            if has_id {
                core.storage().unwrap();
            }
            let response = send(&ui, get("/audit", HOST, Some(&cookie))).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                sb_core::view::stored_vault_id(core.repo().common_dir()).is_some(),
                has_id
            );
            for name in ["state.sqlite", "metrics.sqlite", "search.sqlite"] {
                assert!(
                    !fx.state_path().join(name).exists(),
                    "GET /audit created {name}"
                );
            }
        }
    });
}

#[test]
fn audit_settings_merge_submitted_fields_after_the_other_writer_releases_the_lock() {
    use std::sync::mpsc::channel;
    use std::time::Duration;
    let fx = Fixture::new();
    let mut config = fx.config();
    config.audit.organize = false;
    let (ui, token) = fx.ui_with_config(config.clone());
    runtime().block_on(async {
        let (cookie, csrf) = audit_login(&ui, &token).await;
        let page = text(send(&ui, get("/audit", HOST, Some(&cookie))).await).await;
        assert!(
            page.contains(r#"<option value="" selected>Use config default (disabled)</option>"#)
        );
        let (locked, acquired) = channel();
        let (release, wait) = channel();
        let writer = std::thread::spawn(move || {
            sb_core::audit::update_settings(&config.state_path, &config, |s| {
                s.organize = Some(true);
                s.scope = Some("full".into());
                locked.send(()).unwrap();
                wait.recv().unwrap();
            })
            .unwrap()
        });
        acquired.recv().unwrap();
        let displayed = page
            .split_once(r#"name="displayed" value=""#)
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap()
            .replace("&quot;", "\"");
        let body = format!(
            "{}&organize=&displayed={}",
            settings_form(&csrf, "auto", "from-ui", "", "incremental"),
            sb_ui::html::encode_segment(&displayed)
        );
        let save = send(
            &ui,
            post("/audit/settings", Some(&cookie), Some(ORIGIN), &body),
        );
        tokio::pin!(save);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut save)
                .await
                .is_err()
        );
        release.send(()).unwrap();
        writer.join().unwrap();
        let page = redirected(&ui, save.await, &cookie, "/audit").await;
        assert!(page.contains("Audit settings saved."));
        assert!(page.contains(r#"<option value="">Use config default (disabled)</option>"#));
        let settings = sb_core::audit::load_settings(&fx.state_path()).unwrap();
        assert_eq!(settings.organize, Some(true));
        assert_eq!(settings.scope.as_deref(), Some("full"));
        assert_eq!(settings.model.as_deref(), Some("from-ui"));
    });
}
