//! Terminal confirmation and per-proposal results for a snapshot of the pending queue.
use super::{Failure, Output, Printed, list_text};
use sb_core::proposals;
use sb_core::turn::{ApprovedVia, Core, Outcome, Refusal, RefusalCode};
use serde_json::json;
use std::fmt::Write as _;
use std::io::{BufRead, Write};

pub(super) fn approve_all(core: &Core, json: bool) -> Result<Printed, Failure> {
    let mut pending = proposals::list_proposals(core, true)?;
    proposals::mark_outdated(core, &mut pending)?;
    if !pending.is_empty() {
        let count = pending.len();
        let mut stderr = std::io::stderr().lock();
        write!(
            stderr,
            "{}Type the number of pending proposals ({count}) to approve all of them: ",
            list_text(&pending)
        )
        .and_then(|()| stderr.flush())
        .map_err(|e| Failure::new("io", e))?;
        let mut typed = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut typed)
            .map_err(|e| Failure::new("io", e))?;
        if !confirmed(&typed, count) {
            let refusal = Refusal::new(
                RefusalCode::HumanPresenceRequired,
                "the typed confirmation does not match; nothing was approved",
            );
            return Ok(Output::Refused(refusal.to_json()).into());
        }
    } else if json {
        eprintln!("No pending proposals.");
    }
    let ids = pending.iter().map(|p| p.request_id.as_str());
    approve_ids(core, ids, json)
}

fn confirmed(typed: &str, count: usize) -> bool {
    typed.trim() == count.to_string()
}

fn approve_ids<'a>(
    core: &Core,
    ids: impl Iterator<Item = &'a str>,
    json: bool,
) -> Result<Printed, Failure> {
    let mut approved = Vec::new();
    let mut refused = Vec::new();
    let mut lines = String::new();
    for id in ids {
        match proposals::approve_proposal(core, id, ApprovedVia::Tty)? {
            Outcome::Committed(receipt) => {
                writeln!(lines, "{id}  approved  {}", receipt.commit_sha).unwrap();
                approved.push(json!({"request_id":id,"commit":receipt.commit_sha}));
            }
            Outcome::Refused(r) => {
                let code = r.code.as_str();
                writeln!(
                    lines,
                    "{id}  refused  {code}  {}",
                    proposals::escape_controls(&r.detail)
                )
                .unwrap();
                refused.push(json!({"request_id":id,"code":code,"detail":r.detail}));
            }
        }
    }
    if !json {
        if lines.is_empty() {
            lines.push_str("No pending proposals.\n");
        }
        return Ok(if refused.is_empty() {
            Printed::Text(lines)
        } else {
            Printed::RefusedText(lines)
        });
    }
    let status = if refused.is_empty() {
        "ok"
    } else if approved.is_empty() {
        "refused"
    } else {
        "partial"
    };
    let report = json!({"status":status,"approved":approved,"refused":refused});
    Ok(if refused.is_empty() {
        Output::Done(report)
    } else {
        Output::Refused(report)
    }
    .into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sb_core::turn::CoreOptions;
    use sb_testkit::TempVault;

    #[test]
    fn count_confirmation_is_exact_after_trimming() {
        assert!(confirmed(" 2\n", 2));
        for input in ["", "1", "02", "+2", "2 2"] {
            assert!(!confirmed(input, 2));
        }
    }

    #[test]
    fn conflicting_waiting_deletions_return_partial() {
        let src = tempfile::tempdir().unwrap();
        let note = "Notes/example.md";
        std::fs::create_dir(src.path().join("Notes")).unwrap();
        let body = "# Example\n\nA note.\n";
        std::fs::write(src.path().join(note), body).unwrap();
        let vault = TempVault::materialize(src.path());
        let state = tempfile::tempdir().unwrap();
        let mut opts = CoreOptions::new(
            vault.path().canonicalize().unwrap(),
            state.path().to_owned(),
        );
        opts.git_env = vault
            .env()
            .vars()
            .iter()
            .map(|(k, v)| (k.into(), v.clone()))
            .collect();
        let core = Core::open(opts).unwrap();
        for id in ["first", "second"] {
            let request = serde_json::from_value(json!({"request_id":id,"reason":"Remove the example note","changes":[{"kind":"delete","path":note,"revision":sb_core::vault::revision(body.as_bytes())}]})).unwrap();
            let outcome = proposals::propose(
                &core,
                &request,
                &sb_core::session::SessionIdentity::persistent("test"),
            )
            .unwrap();
            assert!(
                matches!(outcome, proposals::ProposeOutcome::Proposed(_)),
                "{outcome:?}"
            );
        }
        let Printed::Output(Output::Refused(report)) =
            approve_ids(&core, ["first", "second"].into_iter(), true).unwrap()
        else {
            panic!("expected a partial approval")
        };
        assert_eq!(report["status"], "partial");
        assert_eq!(
            report["approved"],
            json!([{"request_id":"first","commit":vault.git(&["rev-parse","HEAD"]).trim()}])
        );
        assert_eq!(report["refused"][0]["request_id"], "second");
        assert_eq!(report["refused"][0]["code"], "stale");
        assert!(
            vault
                .git(&["log", "-1", "--format=%B"])
                .contains("Approved: tty")
        );
    }
}
