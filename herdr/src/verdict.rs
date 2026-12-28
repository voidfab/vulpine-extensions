//! The one outcome rule for a recorded check and a screen digest, shared by `checks` and `verify`.

/// What a check record says about its exit code: the key may be absent, or
/// present as `null` (pi's bash tool gives a timeout or an abort none).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitCode {
    Absent,
    Null,
    /// An int. A value that is neither null nor an int (a bool included)
    /// falls through to the `passed` flag, as
    /// `Absent` does past the null check, so the verify port maps it to
    /// `Absent` (and `127.0` to 127: Python's `==`).
    Int(i64),
}

/// The runner's counts as the rule reads them: an int, else 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub passed: i128,
    pub failed: i128,
}

/// The fields of a check record `check_verdict` reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckRecord {
    pub exit_code: ExitCode,
    pub counts: Option<Counts>,
    /// `check.get("interrupted") is True`.
    pub interrupted: bool,
    /// `check.get("is_error") is True`.
    pub is_error: bool,
    /// `check.get("passed") is True`.
    pub passed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    Fail,
    Empty,
    Environmental,
    Interrupted,
}

/// pass | fail | empty | environmental | interrupted, from the recorded exit
/// code and the runner's counts; an older record (no exit code, no counts)
/// keeps its own `passed` flag.
pub fn check_verdict(check: &CheckRecord) -> Outcome {
    if check.exit_code == ExitCode::Int(127) {
        return Outcome::Environmental;
    }
    if check.interrupted || (check.exit_code == ExitCode::Null && !check.passed) {
        return Outcome::Interrupted;
    }
    if check.is_error {
        return Outcome::Fail;
    }
    if let Some(counts) = check.counts {
        if counts.failed != 0 {
            return Outcome::Fail;
        }
        if counts.passed <= 0 {
            return Outcome::Empty;
        }
    }
    if let ExitCode::Int(code) = check.exit_code {
        return if code == 0 {
            Outcome::Pass
        } else {
            Outcome::Fail
        };
    }
    if check.passed {
        Outcome::Pass
    } else {
        Outcome::Fail
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(exit_code: ExitCode, counts: Option<(i128, i128)>, passed: bool) -> CheckRecord {
        CheckRecord {
            exit_code,
            counts: counts.map(|(p, f)| Counts {
                passed: p,
                failed: f,
            }),
            interrupted: false,
            is_error: false,
            passed,
        }
    }

    #[test]
    fn the_rule_matches_verify_py() {
        use ExitCode::*;
        use Outcome::*;
        let cases = [
            (record(Int(127), None, true), Environmental),
            (record(Null, None, false), Interrupted),
            (record(Null, None, true), Pass),
            (record(Int(0), Some((0, 0)), true), Empty),
            (record(Int(0), Some((3, 1)), true), Fail),
            (record(Int(1), Some((3, 0)), false), Fail),
            (record(Int(0), Some((3, 0)), false), Pass),
            (record(Absent, None, true), Pass),
            (record(Absent, None, false), Fail),
            (record(Absent, Some((2, 0)), true), Pass),
            (record(Int(0), Some((3, -1)), true), Fail),
            (record(Int(0), Some((-2, 0)), true), Empty),
            (record(Int(1), Some((0, 0)), false), Empty),
        ];
        for (check, want) in cases {
            assert_eq!(check_verdict(&check), want, "{check:?}");
        }
        let mut errored = record(Int(0), Some((1, 0)), true);
        errored.is_error = true;
        assert_eq!(check_verdict(&errored), Fail);
        let mut cut = record(Int(0), None, true);
        cut.interrupted = true;
        assert_eq!(check_verdict(&cut), Interrupted);
    }
}
