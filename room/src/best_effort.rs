//! Calls whose failure cannot change roomctl's answer (a client that hung up, a socket already shut, a scratch file
//! already gone), told on stderr instead of swallowed: `let _ = <Result>` hid every one. A
//! failure writes one `roomctl: <what>: <error>` line; a closed pipe or a vanished client is the other side's
//! choice and says nothing, and a file that is already gone is what a removal wants.

use std::fmt::Display;
use std::io::{ErrorKind, Write};

fn failure_line<T, E: Display>(what: &str, result: Result<T, E>) -> Option<String> {
    result
        .err()
        .map(|error| format!("roomctl: {what}: {error}"))
}

/// Tell a failed best-effort call on stderr.
pub fn note<T, E: Display>(what: &str, result: Result<T, E>) {
    if let Some(line) = failure_line(what, result) {
        eprintln!("{line}");
    }
}

fn is_gone(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
    )
}

/// `result.told("what")`: a failed best-effort call is told on stderr, a success says nothing.
pub trait Told {
    fn told(self, what: &str);
}

impl<T, E: Display> Told for Result<T, E> {
    fn told(self, what: &str) {
        note(what, self);
    }
}

/// `stream.send_all(bytes)`: write to a peer; a peer that left is quiet, any other failure is told.
pub trait SendAll {
    fn send_all(&mut self, bytes: &[u8]);
}

impl<W: Write> SendAll for W {
    fn send_all(&mut self, bytes: &[u8]) {
        if let Err(error) = self.write_all(bytes) {
            if !is_gone(&error) {
                note("write to the peer", Err::<(), _>(error));
            }
        }
    }
}

/// Shut a socket down; one the peer already closed is the goal, and whether it left first is a race.
pub fn shut(what: &str, result: std::io::Result<()>) {
    if let Some(line) = shut_line(what, result) {
        eprintln!("{line}");
    }
}

fn shut_line(what: &str, result: std::io::Result<()>) -> Option<String> {
    let error = result.err()?;
    if error.kind() == ErrorKind::NotConnected || is_gone(&error) {
        return None;
    }
    failure_line(what, Err::<(), _>(error))
}

/// Join a helper thread; a panic in it is told.
pub fn joined<T>(thread: std::thread::JoinHandle<T>) {
    if thread.join().is_err() {
        note("join a helper thread", Err::<(), _>("it panicked"));
    }
}

/// Remove a scratch file; one that is not there is the goal.
pub fn remove_file(path: impl AsRef<std::path::Path>) {
    if let Err(error) = std::fs::remove_file(path) {
        if error.kind() != ErrorKind::NotFound {
            note("remove a scratch file", Err::<(), _>(error));
        }
    }
}

/// Print roomctl's answer and return its exit code: its own, unless it asked for success and a stream could not take
/// it (74, `EX_IOERR`). A closed pipe counts as delivered.
pub fn report(stdout: &[u8], stderr: &[u8], code: i32) -> i32 {
    report_to(
        &mut std::io::stdout(),
        &mut std::io::stderr(),
        stdout,
        stderr,
        code,
    )
}

fn delivered(sink: &mut impl Write, bytes: &[u8]) -> bool {
    match sink.write_all(bytes).and_then(|()| sink.flush()) {
        Ok(()) => true,
        Err(error) => is_gone(&error),
    }
}

fn report_to(
    out: &mut impl Write,
    err: &mut impl Write,
    stdout: &[u8],
    stderr: &[u8],
    code: i32,
) -> i32 {
    let printed = delivered(out, stdout);
    let told = delivered(err, stderr);
    if code == 0 && !(printed && told) {
        74
    } else {
        code
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error, Result};

    struct Refuses(ErrorKind);

    impl Write for Refuses {
        fn write(&mut self, _buf: &[u8]) -> Result<usize> {
            Err(Error::new(self.0, "refused"))
        }
        fn flush(&mut self) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_failed_call_is_told_with_what_and_why() {
        let line = failure_line("shut the socket", Err::<(), _>("already closed"));
        assert_eq!(
            line.as_deref(),
            Some("roomctl: shut the socket: already closed")
        );
        assert_eq!(failure_line("x", Ok::<u8, String>(1)), None);
    }

    #[test]
    fn shutting_a_socket_the_peer_already_closed_says_nothing() {
        for kind in [ErrorKind::NotConnected, ErrorKind::ConnectionReset] {
            assert_eq!(
                shut_line("close the socket", Err(Error::new(kind, "x"))),
                None
            );
        }
        assert_eq!(shut_line("close the socket", Ok(())), None);
        let other = Err(Error::new(ErrorKind::PermissionDenied, "refused"));
        assert_eq!(
            shut_line("close the socket", other).as_deref(),
            Some("roomctl: close the socket: refused")
        );
    }

    #[test]
    fn a_report_nobody_received_is_not_a_pass_and_a_closed_pipe_is() {
        let mut sink = Vec::new();
        let code = report_to(&mut sink, &mut Refuses(ErrorKind::Other), b"out", b"err", 0);
        assert_eq!((code, sink.as_slice()), (74, b"out".as_slice()));
        assert_eq!(
            report_to(
                &mut Vec::new(),
                &mut Refuses(ErrorKind::Other),
                b"",
                b"e",
                3
            ),
            3
        );
        assert_eq!(
            report_to(
                &mut Refuses(ErrorKind::BrokenPipe),
                &mut Vec::new(),
                b"o",
                b"",
                0
            ),
            0
        );
        assert_eq!(
            report_to(&mut Vec::new(), &mut Vec::new(), b"o", b"e", 0),
            0
        );
    }

    #[test]
    fn send_all_is_quiet_for_a_peer_that_left() {
        Refuses(ErrorKind::ConnectionReset).send_all(b"x");
        let mut sink = Vec::new();
        sink.send_all(b"ok");
        assert_eq!(sink, b"ok");
        Ok::<(), String>(()).told("nothing to tell");
    }
}
