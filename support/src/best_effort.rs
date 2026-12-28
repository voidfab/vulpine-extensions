//! Calls whose failure cannot change a helper's answer (a socket already shut, a scratch file already gone, a line to
//! a closed terminal), told instead of dropped: `let _ = <Result>` hid every one.
//!
//! A failure writes one stderr line, `vulpine: <what>: <ErrorKind>`; the caller goes on as it did. The error's text is
//! never written, because it can carry a path, a host or a token. What the other side chose (a closed pipe, a peer
//! that hung up) and a file that is already gone say nothing. A process tells at most [`MOST_LINES`] failures, so a
//! server that fails on every connection cannot fill its launchd log.

use std::any::Any;
use std::io::{Error, ErrorKind, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The most failures one process tells.
pub const MOST_LINES: usize = 20;

static TOLD: AtomicUsize = AtomicUsize::new(0);

/// The line for a failure after `told` earlier ones, or `None` once the process has told its share.
fn line_after(told: usize, what: &str, error: &dyn Any) -> Option<String> {
    if told >= MOST_LINES {
        return None;
    }
    let kind = error
        .downcast_ref::<Error>()
        .map_or_else(String::new, |error| format!(": {:?}", error.kind()));
    let last = if told + 1 == MOST_LINES {
        " (later failures are not told)"
    } else {
        ""
    };
    Some(format!("vulpine: {what}{kind}{last}\n"))
}

/// Tell a failed call on stderr: `what`, and the kind when the error is an `io::Error`. A stderr that cannot take the
/// line is no panic (`eprintln!` would be one), so this is safe in a `Drop`.
pub fn note<T, E: 'static>(what: &str, result: Result<T, E>) {
    let Err(error) = result else { return };
    let told = TOLD.fetch_add(1, Ordering::Relaxed);
    if let Some(line) = line_after(told, what, &error) {
        // REASON: stderr is the last channel; when it refuses the line there is nowhere left to say so.
        std::io::stderr()
            .write_all(line.as_bytes())
            .unwrap_or_default();
    }
}

/// The other end of a pipe or a socket went away: its choice, and not worth a line.
fn other_end_left(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::BrokenPipe
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::NotConnected
    )
}

fn unless_left(what: &str, result: std::io::Result<()>) {
    if !matches!(&result, Err(error) if other_end_left(error.kind())) {
        note(what, result);
    }
}

/// Tell a write or a flush that failed. A reader that left is quiet.
pub fn said(result: std::io::Result<()>) {
    unless_left("write to the output", result);
}

/// Tell a socket shutdown that failed. One the peer already closed is quiet.
pub fn shut(result: std::io::Result<()>) {
    unless_left("shut the socket", result);
}

/// Tell a socket option (a timeout, the blocking mode) that could not be set. macOS answers EINVAL for a socket the
/// peer already closed; that is quiet, and std's own refusal of a zero timeout, which carries no errno, is told.
pub fn socket_set(result: std::io::Result<()>) {
    const EINVAL: i32 = 22;
    if !matches!(&result, Err(error) if error.raw_os_error() == Some(EINVAL)) {
        unless_left("set a socket option", result);
    }
}

/// Tell a joined thread that panicked. Its own message is on stderr already; this says which join met it.
pub fn joined<T>(what: &str, result: std::thread::Result<T>) {
    note(what, result);
}

fn unless_gone(what: &str, result: std::io::Result<()>) {
    if !matches!(&result, Err(error) if error.kind() == ErrorKind::NotFound) {
        note(what, result);
    }
}

/// Remove a scratch file; a file that is not there is the goal.
pub fn remove_file(path: impl AsRef<Path>) {
    unless_gone("remove a scratch file", std::fs::remove_file(path));
}

/// Remove a scratch folder the same way.
pub fn remove_dir_all(path: impl AsRef<Path>) {
    unless_gone("remove a scratch folder", std::fs::remove_dir_all(path));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_is_told_by_reason_and_kind_and_never_by_its_text() {
        let error = Error::new(ErrorKind::PermissionDenied, "a/private/path token=abc");
        assert_eq!(
            line_after(0, "write the receipt", &error).as_deref(),
            Some("vulpine: write the receipt: PermissionDenied\n")
        );
        let text = String::from("a/private/path token=abc");
        assert_eq!(
            line_after(0, "write the receipt", &text).as_deref(),
            Some("vulpine: write the receipt\n")
        );
    }

    #[test]
    fn a_process_tells_its_share_and_then_stops() {
        let error = Error::from(ErrorKind::StorageFull);
        let last = line_after(MOST_LINES - 1, "x", &error);
        assert_eq!(
            last.as_deref(),
            Some("vulpine: x: StorageFull (later failures are not told)\n")
        );
        assert_eq!(line_after(MOST_LINES, "x", &error), None);
    }

    #[test]
    fn a_peer_that_left_is_quiet_and_a_refused_write_is_not() {
        assert!(other_end_left(ErrorKind::BrokenPipe));
        assert!(other_end_left(ErrorKind::ConnectionReset));
        assert!(other_end_left(ErrorKind::NotConnected));
        assert!(!other_end_left(ErrorKind::PermissionDenied));
        assert!(!other_end_left(ErrorKind::StorageFull));
    }

    #[test]
    fn removing_works_and_removing_what_is_not_there_is_no_failure() {
        let dir = std::env::temp_dir().join(format!("vulpine-best-effort-{}", std::process::id()));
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
