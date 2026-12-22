#![cfg(feature = "ui")]

mod support;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::process::{Child, Output, Stdio};
use std::time::{Duration, Instant};

use support::{Sandbox, refused};

fn configure(sb: &Sandbox, opener: &str, window: bool) {
    sb.init();
    let mut config = OpenOptions::new().append(true).open(sb.config()).unwrap();
    writeln!(
        config,
        "\n[ui]\nwithout_terminal = true\nopen = {opener}\nwindow = {window}"
    )
    .unwrap();
}

fn spawn(sb: &Sandbox, args: &[&str]) -> Child {
    sb.cmd()
        .arg("ui")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn wait_until(mut ready: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(10);
    while !ready() {
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

fn finish(mut viewer: Child) -> Output {
    if !wait_until(|| viewer.try_wait().unwrap().is_some()) {
        viewer.kill().unwrap();
        viewer.wait().unwrap();
        panic!("viewer did not stop");
    }
    let output = viewer.wait_with_output().unwrap();
    for stream in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains("bootstrap="));
    }
    output
}

#[test]
fn closing_the_window_stops_the_viewer() {
    let sb = Sandbox::new();
    configure(
        &sb,
        r#"["sh", "-c", 'echo "$1" > received; echo "$1" >&2', "opener", "--app={url}"]"#,
        true,
    );
    let output = finish(spawn(&sb, &[]));
    assert!(output.status.success());
    let banner = String::from_utf8(output.stdout).unwrap();
    assert_eq!(banner.lines().count(), 1);
    let link = fs::read_to_string(sb.root().join("received")).unwrap();
    let (address, token) = link
        .trim()
        .strip_prefix("--app=")
        .unwrap()
        .split_once("/auth?bootstrap=")
        .unwrap();
    assert!(banner.contains(address) && banner.contains("opener"));
    assert_eq!(token.len(), 64);
}

#[test]
fn sigterm_reaps_even_a_window_that_ignores_term() {
    let sb = Sandbox::new();
    configure(
        &sb,
        r#"["sh", "-c", "trap '' TERM; echo $$ > pid; exec sleep 60", "opener", "{url}"]"#,
        true,
    );
    let mut viewer = spawn(&sb, &[]);
    let mut pid = None;
    assert!(wait_until(|| {
        pid = fs::read_to_string(sb.root().join("pid"))
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok());
        pid.is_some() || viewer.try_wait().unwrap().is_some()
    }));
    let pid = pid.expect("window wrote its PID");
    // SAFETY: signal the spawned viewer, then check whether its window PID still exists.
    assert_eq!(unsafe { libc::kill(viewer.id() as i32, libc::SIGTERM) }, 0);
    assert!(finish(viewer).status.success());
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

#[test]
fn detached_opener_exit_leaves_the_viewer_running() {
    let sb = Sandbox::new();
    configure(
        &sb,
        r#"["sh", "-c", "echo $$ > pid", "opener", "{url}"]"#,
        false,
    );
    let mut viewer = spawn(&sb, &["--until-empty"]);
    assert!(wait_until(|| {
        let pid = fs::read_to_string(sb.root().join("pid"))
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok());
        // SAFETY: signal zero tests whether the launched process has been reaped.
        pid.is_some_and(|id| unsafe { libc::kill(id, 0) } == -1)
    }));
    assert!(viewer.try_wait().unwrap().is_none());
    assert!(finish(viewer).status.success());
}

#[test]
fn missing_opener_reports_an_error_without_a_link() {
    let sb = Sandbox::new();
    configure(&sb, r#"["./absent-opener", "{url}"]"#, false);
    let out = finish(spawn(&sb, &[]));
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let error: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(error["status"], "error");
    assert_eq!(error["code"], "ui");
}

#[test]
fn terminal_opt_out_applies_only_to_an_unmarked_viewer() {
    let sb = Sandbox::new();
    configure(&sb, r#"["./absent-opener", "{url}"]"#, false);
    let out = sb
        .cmd()
        .env("CODEX_THREAD_ID", "1")
        .arg("ui")
        .output()
        .unwrap();
    assert_eq!(refused(&out)["code"], "human_presence_required");
    for args in [
        vec!["approve", "id"],
        vec!["reject", "id", "--reason", "Example"],
    ] {
        assert_eq!(refused(&sb.run(&args))["code"], "human_presence_required");
    }
}
