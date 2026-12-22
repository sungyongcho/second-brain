//! The record check: which state of a project's repositories somebody acknowledged.
//!
//! A project's hub lists the Git roots whose work it records (`repositories[].local`). Two
//! things acknowledge the state of such a repository, and nothing else does: a Core commit
//! that changes a document under the owner, and `second-brain record skip --reason`, a Core
//! commit that changes no file. Both carry one `Acknowledged` trailer for each acknowledged
//! state ([`trailer`]), so the acknowledgements live in the Vault's history;
//! `state.sqlite` caches them ([`marks`]).
//!
//! - [`trailer`]: the trailer's value and the digest of uncommitted tracked changes.
//! - [`probe`]: Git in a repository that is not the Vault, bounded in time, and the state of
//!   one checkout.
//! - [`registry`]: the repositories the hubs claim and the checkout a directory lies in.
//! - [`marks`]: the cache, its checkpoint, and the read a gate makes without a lock.
//! - [`standing`]: recorded or not.
//! - [`author`]: which session made a commit and which one acknowledged it, noted by Git hooks.
//!
//! Every Git call here goes through [`probe::git`] and ends at a deadline; reading a
//! repository never fails a write and never keeps a gate waiting.

pub mod author;
pub mod marks;
pub mod probe;
pub mod registry;
pub mod standing;
pub mod trailer;

use std::time::Duration;

pub use self::author::{Authors, Caller};
pub use self::marks::{Kind, Mark};
pub use self::probe::{CheckoutState, GitEnv, ProbeError};
pub use self::registry::{Claim, Located};
pub use self::standing::{CommitLine, Standing};
pub use self::trailer::{ACKNOWLEDGED, Acknowledgement, Digest, RECORD_SKIP};

/// How long reading one checkout's state may take: the `status` call and hashing the files
/// that differ from `HEAD`.
pub const STATE_READ: Duration = Duration::from_secs(2);

/// How long a write turn may spend reading every repository it acknowledges.
pub const TURN_BUDGET: Duration = Duration::from_secs(5);

/// How long a gate may take once it has its input.
pub const GATE_BUDGET: Duration = Duration::from_secs(5);

/// The shortest and the longest reason of `record skip`, in Unicode scalar values.
pub const REASON_CHARS: (usize, usize) = (10, 200);

/// Checks the reason of `record skip`: one line of 10 to 200 characters without control
/// characters.
pub fn check_reason(reason: &str) -> Result<(), String> {
    let chars = reason.chars().count();
    let (low, high) = REASON_CHARS;
    if reason.chars().any(char::is_control) {
        return Err("the reason must be one line without control characters".to_owned());
    }
    if reason.trim().chars().count() < low || chars > high {
        return Err(format!(
            "the reason must hold {low} to {high} characters, not {chars}"
        ));
    }
    Ok(())
}

/// A UNIX time in seconds as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn utc(at: i64) -> String {
    let (days, secs) = (at.div_euclid(86_400), at.rem_euclid(86_400));
    format!(
        "{}T{:02}:{:02}:{:02}Z",
        crate::documents::time::Date::from_days_since_epoch(days),
        secs / 3_600,
        secs % 3_600 / 60,
        secs % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_print_in_utc() {
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(1_767_225_600), "2026-01-01T00:00:00Z");
        assert_eq!(utc(1_767_225_600 + 86_399), "2026-01-01T23:59:59Z");
        assert_eq!(utc(-1), "1969-12-31T23:59:59Z");
    }

    #[test]
    fn reasons_are_one_line_of_ten_to_two_hundred_characters() {
        assert!(check_reason("Formatting only").is_ok());
        assert!(check_reason("ten chars!").is_ok());
        assert!(check_reason("too short").is_err());
        assert!(check_reason("          ").is_err());
        assert!(check_reason("   padded   ").is_err());
        assert!(check_reason(&"x".repeat(200)).is_ok());
        assert!(check_reason(&"x".repeat(201)).is_err());
        assert!(check_reason("two lines\nof reason").is_err());
        assert!(check_reason("a bell \x07 in the reason").is_err());
        assert!(check_reason("an escape \x1b[2J in it").is_err());
        // Characters, not bytes.
        assert!(check_reason(&"\u{e9}".repeat(10)).is_ok());
        assert!(check_reason(&"\u{e9}".repeat(201)).is_err());
    }
}
