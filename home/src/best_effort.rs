//! Calls whose failure cannot change an answer (a client that hung up, a socket already shut, a scratch file
//! already gone), told on stderr instead of swallowed: `let _ = <Result>` hid every one. A
//! failure writes one `vulpine-home: <what>: <error>` line; a closed pipe or a vanished peer is the other side's
//! choice and says nothing, and a file that is already gone is what a removal wants.

use std::fmt::Display;
use std::io::{ErrorKind, Write};

fn failure_line<T, E: Display>(what: &str, result: Result<T, E>) -> Option<String> {
    result
        .err()
        .map(|error| format!("vulpine-home: {what}: {error}"))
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

/// Write to a peer; a peer that left is quiet, any other failure is told.
pub fn send(sink: &mut impl Write, bytes: &[u8]) {
    if let Err(error) = sink.write_all(bytes) {
        if !is_gone(&error) {
            note("write to the peer", Err::<(), _>(error));
        }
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

/// Remove a scratch folder the same way.
pub fn remove_dir_all(path: impl AsRef<std::path::Path>) {
    if let Err(error) = std::fs::remove_dir_all(path) {
        if error.kind() != ErrorKind::NotFound {
            note("remove a scratch folder", Err::<(), _>(error));
        }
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
            Some("vulpine-home: shut the socket: already closed")
        );
        assert_eq!(failure_line("x", Ok::<u8, String>(1)), None);
    }

    #[test]
    fn send_is_quiet_for_a_peer_that_left_and_writes_otherwise() {
        send(&mut Refuses(ErrorKind::ConnectionReset), b"x");
        let mut sink = Vec::new();
        send(&mut sink, b"ok");
        assert_eq!(sink, b"ok");
    }

    #[test]
    fn removing_what_is_not_there_is_quiet() {
        let dir = std::env::temp_dir().join(format!("vh-best-effort-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch folder");
        let file = dir.join("partial");
        std::fs::write(&file, b"x").expect("write");
        remove_file(&file);
        assert!(!file.exists());
        remove_file(&file);
        remove_dir_all(&dir);
        assert!(!dir.exists());
        remove_dir_all(&dir);
    }
}
