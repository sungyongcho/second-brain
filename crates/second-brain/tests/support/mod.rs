//! Shared harness for the black-box tests: an isolated `HOME`, a Vault made by the binary's
//! own `init-vault`, a pseudo-terminal for the human-presence commands, a raw loopback HTTP
//! client and the synthetic 500-note Vault.

#![allow(dead_code)]

use std::ffi::CString;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use sb_testkit::IsolatedEnv;
use serde_json::Value;
use tempfile::TempDir;

pub const BIN: &str = env!("CARGO_BIN_EXE_second-brain");

/// An isolated `HOME` plus a scratch root holding the Vault, the state and the configuration.
pub struct Sandbox {
    pub env: IsolatedEnv,
    pub root: TempDir,
    pub bin: PathBuf,
}

impl Sandbox {
    pub fn new() -> Sandbox {
        let root = tempfile::Builder::new()
            .prefix("sb-test-")
            .tempdir()
            .unwrap();
        Sandbox {
            env: IsolatedEnv::new(),
            root,
            bin: PathBuf::from(BIN),
        }
    }

    /// A sandbox whose binary is a copy outside the checkout.
    pub fn with_copied_binary() -> Sandbox {
        let mut sb = Sandbox::new();
        let dir = sb.root().join("bin");
        fs::create_dir_all(&dir).unwrap();
        let copy = dir.join("second-brain");
        fs::copy(BIN, &copy).unwrap();
        sb.bin = copy;
        sb
    }

    pub fn root(&self) -> PathBuf {
        fs::canonicalize(self.root.path()).unwrap()
    }

    pub fn vault(&self) -> PathBuf {
        self.root().join("vault")
    }

    pub fn state(&self) -> PathBuf {
        self.root().join("state")
    }

    pub fn config(&self) -> PathBuf {
        self.root().join("cfg/config.toml")
    }

    /// The binary with the isolated environment, run in the scratch root.
    pub fn raw(&self) -> Command {
        let mut cmd = Command::new(&self.bin);
        cmd.env_clear()
            .envs(self.env.vars())
            .current_dir(self.root());
        cmd
    }

    /// The binary bound to the sandbox configuration, printing compact JSON.
    pub fn cmd(&self) -> Command {
        let mut cmd = self.raw();
        cmd.arg("--config")
            .arg(self.config())
            .arg("--json")
            .arg("--session")
            .arg("test-session");
        cmd
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }

    pub fn run_in(&self, dir: &Path, args: &[&str]) -> Output {
        self.cmd().current_dir(dir).args(args).output().unwrap()
    }

    pub fn run_stdin(&self, args: &[&str], input: &str) -> Output {
        let mut child = self
            .cmd()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    /// `init-vault vault --write-config cfg/config.toml` with the sandbox state directory.
    pub fn init(&self) -> Value {
        let out = self
            .raw()
            .args(["--json", "--state"])
            .arg(self.state())
            .arg("init-vault")
            .arg("vault")
            .arg("--write-config")
            .arg("cfg/config.toml")
            .output()
            .unwrap();
        ok(&out)
    }

    /// Runs git in a directory with the isolated environment.
    pub fn git(&self, dir: &Path, args: &[&str]) -> String {
        let out = self
            .env
            .command("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    /// A fresh Git repository (with one commit) under the scratch root.
    pub fn scratch_repo(&self, name: &str) -> PathBuf {
        let dir = self.root().join(name);
        fs::create_dir_all(&dir).unwrap();
        self.git(&dir, &["init", "-q", "-b", "main"]);
        fs::write(dir.join("README.md"), "scratch\n").unwrap();
        self.git(&dir, &["add", "-A"]);
        self.git(&dir, &["commit", "-q", "--no-gpg-sign", "-m", "scratch"]);
        dir
    }

    /// Commits every working-tree change of the Vault as a human commit.
    pub fn commit_vault(&self, message: &str) {
        let vault = self.vault();
        self.git(&vault, &["add", "-A"]);
        self.git(&vault, &["commit", "-q", "--no-gpg-sign", "-m", message]);
    }

    pub fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.vault().join(rel)).unwrap()
    }
}

pub fn stdout(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not JSON ({e}): {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

pub fn ok(out: &Output) -> Value {
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    stdout(out)
}

pub fn refused(out: &Output) -> Value {
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    stdout(out)
}

pub fn text(out: &Output) -> String {
    String::from_utf8(out.stdout.clone()).unwrap()
}

/// SHA-256 revision of a file's bytes, as Core computes it.
pub fn revision_of(path: &Path) -> String {
    sb_core::vault::revision(&fs::read(path).unwrap())
}

// ---------------------------------------------------------------------------------------------
// Pseudo-terminal

/// A child process whose stdin, stdout and stderr are the slave side of a fresh pty.
pub struct PtyChild {
    pub child: Child,
    pub master: fs::File,
}

fn check(rc: libc::c_int, what: &str) {
    assert!(
        rc >= 0,
        "{what} failed: {}",
        std::io::Error::last_os_error()
    );
}

// `ptsname_r`: the `libc` crate binds it on Linux only. macOS has provided it since 10.13.4.
#[cfg(not(target_os = "macos"))]
use libc::ptsname_r;
#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn ptsname_r(fd: libc::c_int, buf: *mut libc::c_char, len: libc::size_t) -> libc::c_int;
}

/// Spawns `cmd` on a new pseudo-terminal.
pub fn spawn_pty(mut cmd: Command) -> PtyChild {
    // SAFETY: plain libc pty calls on descriptors this function owns.
    unsafe {
        let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        check(master, "posix_openpt");
        check(libc::grantpt(master), "grantpt");
        check(libc::unlockpt(master), "unlockpt");
        let mut name = [0 as libc::c_char; 128];
        check(
            ptsname_r(master, name.as_mut_ptr(), name.len()),
            "ptsname_r",
        );
        let path = std::ffi::CStr::from_ptr(name.as_ptr()).to_owned();
        let open_slave = || {
            let fd = libc::open(
                CString::new(path.as_bytes()).unwrap().as_ptr(),
                libc::O_RDWR | libc::O_NOCTTY,
            );
            check(fd, "open slave");
            OwnedFd::from_raw_fd(fd)
        };
        // Raw mode: no echo, no line discipline translation.
        let slave = open_slave();
        let mut term: libc::termios = std::mem::zeroed();
        use std::os::fd::AsRawFd;
        check(libc::tcgetattr(slave.as_raw_fd(), &mut term), "tcgetattr");
        libc::cfmakeraw(&mut term);
        check(
            libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &term),
            "tcsetattr",
        );
        cmd.stdin(Stdio::from(slave))
            .stdout(Stdio::from(open_slave()))
            .stderr(Stdio::from(open_slave()));
        let child = cmd.spawn().unwrap();
        PtyChild {
            child,
            master: fs::File::from_raw_fd(master),
        }
    }
}

impl PtyChild {
    /// Reads from the terminal until `needle` appears or `timeout` passes.
    pub fn read_until(&mut self, needle: &str, timeout: Duration) -> String {
        use std::os::fd::AsRawFd;
        let fd = self.master.as_raw_fd();
        let began = Instant::now();
        let mut seen = Vec::new();
        while began.elapsed() < timeout {
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd.
            let ready = unsafe { libc::poll(&mut pfd, 1, 100) };
            if ready > 0 {
                let mut buf = [0u8; 4096];
                match self.master.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => seen.extend_from_slice(&buf[..n]),
                }
                if String::from_utf8_lossy(&seen).contains(needle) {
                    break;
                }
            } else if let Ok(Some(_)) = self.child.try_wait() {
                // Drain what is left.
                let mut buf = [0u8; 4096];
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: one valid pollfd.
                while unsafe { libc::poll(&mut pfd, 1, 50) } > 0 {
                    match self.master.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => seen.extend_from_slice(&buf[..n]),
                    }
                }
                break;
            }
        }
        String::from_utf8_lossy(&seen).into_owned()
    }

    pub fn send(&mut self, text: &str) {
        self.master.write_all(text.as_bytes()).unwrap();
        self.master.flush().unwrap();
    }
}

// ---------------------------------------------------------------------------------------------
// Loopback HTTP

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// One HTTP/1.1 request to `127.0.0.1:<port>` with `Connection: close`.
pub fn http(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Response {
    http_at("127.0.0.1", port, method, path, headers, body)
}

/// [`http`] to a loopback address other than `127.0.0.1`.
pub fn http_at(
    host: &str,
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Response {
    let mut stream = TcpStream::connect((host, port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect();
    Response {
        status,
        headers,
        body: body.to_owned(),
    }
}

// ---------------------------------------------------------------------------------------------
// The synthetic 500-note Vault

/// Fills an initialized starter Vault up to `total` documents: one project `bench` owning
/// `repo`, with plans, slices, logs and notes, plus linked general notes; commits it.
pub fn grow_vault(sb: &Sandbox, repo: &Path, total: usize) -> usize {
    let vault = sb.vault();
    let write = |rel: &str, text: String| {
        let path = vault.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    let plans = 10;
    let slices = 3;
    let logs = 30;
    let mut order = String::new();
    for i in 0..plans {
        order.push_str(&format!(
            "  - '[[Projects/bench/plans/plan-{i:02}/plan-{i:02}]]'\n"
        ));
    }
    write(
        "Projects/bench/bench.md",
        format!(
            "---\nstatus: active\nrepositories:\n  - local: '{}'\n---\n# Bench\n\nHub of the \
             synthetic benchmark project.\n\n## Work\n\n- [[Projects/bench/TODO|Order]]\n- \
             [[Projects/bench/RULES|Rules]]\n",
            repo.display()
        ),
    );
    write(
        "Projects/bench/RULES.md",
        sb_core::scaffold::OWNER_RULES_TEMPLATE.to_owned(),
    );
    let mut todo_body = String::new();
    for i in 0..plans {
        todo_body.push_str(&format!(
            "- [[Projects/bench/plans/plan-{i:02}/plan-{i:02}|Plan {i}]]\n"
        ));
    }
    write(
        "Projects/bench/TODO.md",
        format!("---\norder:\n{order}---\n# Bench TODO\n\nBench plans in order.\n\n{todo_body}"),
    );
    let mut count = 3;
    for i in 0..plans {
        let mut list = String::new();
        for j in 0..slices {
            list.push_str(&format!(
                "- [[Projects/bench/plans/plan-{i:02}/slices/slice-{j}|Slice {j}]]\n"
            ));
            let state = if i == 0 && j == 0 {
                "in_progress"
            } else {
                "planned"
            };
            let changes = if state == "planned" {
                String::new()
            } else {
                "\n## State Changes\n\nStarted to measure the hook.\n".to_owned()
            };
            write(
                &format!("Projects/bench/plans/plan-{i:02}/slices/slice-{j}.md"),
                format!(
                    "---\nstate: {state}\n---\n# Slice {i}.{j}\n\nBenchmark slice {j} of plan \
                     {i}.\n\n## Scope\n\nWork item {i}-{j}.\n\n## Done When\n\nCheck {i}-{j} \
                     passes.\n{changes}"
                ),
            );
            count += 1;
        }
        write(
            &format!("Projects/bench/plans/plan-{i:02}/plan-{i:02}.md"),
            format!("# Plan {i}\n\nBenchmark plan number {i}.\n\n## Slices\n\n{list}"),
        );
        count += 1;
    }
    for i in 0..logs {
        write(
            &format!(
                "Projects/bench/logs/2026-01-{:02}-entry-{i:02}.md",
                i % 28 + 1
            ),
            format!(
                "# Entry {i}\n\nBenchmark log {i} of [[Projects/bench/bench|Bench]].\n\n## \
                 Outcome\n\nResult {i} recorded.\n"
            ),
        );
        count += 1;
    }
    let base = sb_testkit::list_files(&vault)
        .iter()
        .filter(|p| p.ends_with(".md") && !p.starts_with("Projects/bench/"))
        .count();
    let notes = total.saturating_sub(base + count);
    for i in 0..notes {
        let next = (i + 1) % notes;
        write(
            &format!("Notes/bench/topic-{i:03}.md"),
            format!(
                "# Topic {i}\n\nSynthetic benchmark note {i} about subject {}.\n\n## Body\n\nSee \
                 [[Notes/bench/topic-{next:03}|topic {next}]] for the following subject.\n",
                i * 7 % 101
            ),
        );
    }
    sb.commit_vault("Grow the benchmark Vault");
    sb_testkit::list_files(&vault)
        .iter()
        .filter(|p| p.ends_with(".md"))
        .count()
}

/// Whether [`evict`] can drop a file's page cache here. Linux can; macOS has no call for it that
/// an unprivileged process may use, so a cold run cannot be produced there.
pub const CAN_EVICT: bool = cfg!(target_os = "linux");

/// Drops the page cache of a file (clean pages only), so the next read comes from disk. Does
/// nothing where [`CAN_EVICT`] is false.
pub fn evict(path: &Path) {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        if let Ok(file) = fs::File::open(path) {
            let _ = file.sync_all();
            // SAFETY: a valid descriptor; advice only.
            unsafe {
                libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = path;
}

/// Waits until the writes the system still holds have reached the disk, so that a cold read is
/// not queued behind them. Does nothing where [`CAN_EVICT`] is false.
pub fn settle() {
    #[cfg(target_os = "linux")]
    // SAFETY: no arguments and no result.
    unsafe {
        libc::sync();
    }
}

/// The 95th percentile (nearest rank) of durations, in milliseconds.
pub fn p95(samples: &mut [f64]) -> f64 {
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let rank = ((samples.len() as f64) * 0.95).ceil() as usize;
    samples[rank.saturating_sub(1).min(samples.len() - 1)]
}
