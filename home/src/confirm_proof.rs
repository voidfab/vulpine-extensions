//! Homectl acts `--confirmed` only on a proof the gateway minted.
//!
//! `--confirmed` with any `--confirm-code` would not be enough: a process with a shell could unlock the door or switch a
//! hazard by passing its own. So the gateway, at the moment it vouches
//! for the operator's confirmation, passes as `--confirm-code` a proof: an HMAC-SHA256, under a key only the
//! operator's account can read, over the exact act (subject, verb, value, room, query), a fresh nonce and a short
//! expiry. homectl recomputes it, refuses it past its expiry (wall clock, never the fixture clock), and spends its
//! nonce once (a marker file created exclusively), so a proof read from a process list cannot be replayed.
//!
//! A `--confirmed` whose code does not verify is not a confirmation: the act runs as if `--confirmed` were absent
//! (a plain light still switches; an unlock, a hazard or a confirm subject is refused `confirmation_required`), and
//! the receipt says why in `confirm_proof`. Proof format: `vp1.<nonce: 32 hex>.<expiry: unix s>.<mac: 64 hex>`.
//!
//! The key is `~/.config/vulpine/home-confirm.key` (64 hex characters, owner-only), where `~` is the account's home
//! from the password database, never `$HOME`, so a caller cannot point homectl at a key of its own. The gateway
//! makes it at its first start (`home_actions::confirm_proof` in vulpine-voice-gateway mints with the same rule;
//! the shared vector in this module's tests holds the two equal). Limit: a process running as the same account can
//! read that file; the proof closes the "pass your own flags" hole, not a same-account attacker who reads secrets.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use vulpine_helper_support::best_effort;

/// The proof's version tag.
pub const PREFIX: &str = "vp1";
/// The key file's name under `~/.config/vulpine`.
pub const KEY_FILE: &str = "home-confirm.key";
/// The spent-nonce folder's name, beside the key.
pub const SPENT_DIR: &str = "home-confirm.spent";
/// The longest expiry a proof may carry, ahead of now (the gateway mints 30 s).
pub const MAX_AHEAD_S: u64 = 120;
/// How long a spent marker is kept: past every expiry a proof could carry.
const SPENT_KEEP_S: u64 = 600;

/// What the proof is bound to: the act exactly as homectl received it.
#[derive(Debug, Clone, Copy)]
pub struct Bound<'a> {
    pub subject: &'a str,
    pub verb: &'a str,
    /// `format!("{}", value)` of the `--value` float, or empty.
    pub value: &'a str,
    pub room: &'a str,
    pub query: &'a str,
}

/// Why a `--confirmed` code was not taken as the gateway's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unverified {
    /// No code, or a blank one.
    Missing,
    /// Not a `vp1.` proof (a hand-made code).
    Malformed,
    /// No readable owner-only key on this account.
    NoKey,
    /// The MAC does not match this act under the key.
    Mismatch,
    /// Past its expiry, or further ahead than any the gateway mints.
    Expired,
    /// Its nonce was spent already.
    Replayed,
}

impl Unverified {
    /// The receipt's `confirm_proof` word.
    pub fn as_str(self) -> &'static str {
        match self {
            Unverified::Missing => "missing",
            Unverified::Malformed => "malformed",
            Unverified::NoKey => "no_key",
            Unverified::Mismatch => "mismatch",
            Unverified::Expired => "expired",
            Unverified::Replayed => "replayed",
        }
    }
}

/// HMAC-SHA256 (RFC 2104).
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// The signed bytes: a domain tag, then every field length-prefixed so no two acts share a message.
pub fn message(bound: &Bound<'_>, nonce: &str, exp: u64) -> Vec<u8> {
    let mut out = b"vulpine-home-confirm.v1\n".to_vec();
    let exp = exp.to_string();
    for field in [
        bound.subject,
        bound.verb,
        bound.value,
        bound.room,
        bound.query,
        nonce,
        exp.as_str(),
    ] {
        out.extend_from_slice(format!("{}:", field.len()).as_bytes());
        out.extend_from_slice(field.as_bytes());
        out.push(b'\n');
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

/// The proof the gateway would mint (tests and the shared vector; the gateway has its own minter).
pub fn mint(key: &[u8], bound: &Bound<'_>, nonce: &str, exp: u64) -> String {
    let mac = hmac_sha256(key, &message(bound, nonce, exp));
    format!("{PREFIX}.{nonce}.{exp}.{}", hex(&mac))
}

/// Constant-time equality of two MACs.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Check `code` against the act under `key` at `now_s`; spend its nonce in `spent` (when given) only once the rest
/// held, so a forged code cannot burn a real nonce.
pub fn verify(
    code: Option<&str>,
    bound: &Bound<'_>,
    key: Option<&[u8]>,
    now_s: u64,
    spent: Option<&Path>,
) -> Result<(), Unverified> {
    let code = code
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .ok_or(Unverified::Missing)?;
    let mut parts = code.split('.');
    let (Some(PREFIX), Some(nonce), Some(exp), Some(mac), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return Err(Unverified::Malformed);
    };
    let nonce_ok = nonce.len() == 32 && nonce.bytes().all(|b| b.is_ascii_hexdigit());
    let exp_s = exp.parse::<u64>().ok().filter(|_| nonce_ok);
    let (Some(exp_s), Some(mac)) = (exp_s, unhex(mac).filter(|m| m.len() == 32)) else {
        return Err(Unverified::Malformed);
    };
    let key = key.ok_or(Unverified::NoKey)?;
    if !same(&hmac_sha256(key, &message(bound, nonce, exp_s)), &mac) {
        return Err(Unverified::Mismatch);
    }
    if exp_s < now_s || exp_s > now_s.saturating_add(MAX_AHEAD_S) {
        return Err(Unverified::Expired);
    }
    if let Some(dir) = spent {
        spend(dir, nonce, now_s)?;
    }
    Ok(())
}

/// Record `nonce` as spent: an exclusive create, so of two callers with the same proof only one gets through.
fn spend(dir: &Path, nonce: &str, now_s: u64) -> Result<(), Unverified> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(Unverified::NoKey),
    }
    let handle = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)
        .map_err(|_unusable| Unverified::NoKey)?;
    if !handle.metadata().is_ok_and(|m| m.is_dir()) {
        return Err(Unverified::NoKey);
    }
    prune(dir, now_s);
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir.join(nonce.to_ascii_lowercase()))
    {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(Unverified::Replayed),
        Err(_) => Err(Unverified::NoKey),
    }
}

/// Drop markers older than every expiry they could guard (best effort: a failure keeps them).
fn prune(dir: &Path, now_s: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .is_some_and(|t| t.as_secs().saturating_add(SPENT_KEEP_S) < now_s);
        if old {
            best_effort::remove_file(entry.path());
        }
    }
}

/// The account's home from the password database (never `$HOME`).
fn account_home() -> Option<PathBuf> {
    let mut buf = vec![0 as libc::c_char; 4096];
    // SAFETY: passwd is a plain C struct of integers and pointers; all-zero is a valid value of it.
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: getuid takes nothing and cannot fail.
    let uid = unsafe { libc::getuid() };
    // SAFETY: getpwuid_r writes into `pwd` and `buf`, both owned here and alive for the call; `result` is null or
    // points at `pwd`, whose `pw_dir` points into `buf`.
    let rc = unsafe { libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut result) };
    if rc != 0 || result.is_null() || pwd.pw_dir.is_null() {
        return None;
    }
    // SAFETY: pw_dir is a NUL-terminated string inside `buf`.
    let dir = unsafe { std::ffi::CStr::from_ptr(pwd.pw_dir) };
    Some(PathBuf::from(dir.to_string_lossy().into_owned()))
}

/// `~/.config/vulpine` of the account.
pub fn key_dir() -> Option<PathBuf> {
    account_home().map(|home| home.join(".config").join("vulpine"))
}

/// The key, when its file is a regular, owner-only file of this account holding 64 hex characters.
pub fn load_key(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read as _;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    if !meta.is_file() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return None;
    }
    let mut raw = Vec::new();
    file.take(1025).read_to_end(&mut raw).ok()?;
    if raw.len() > 1024 {
        return None;
    }
    let text = std::str::from_utf8(&raw).ok()?;
    unhex(text.trim()).filter(|k| k.len() == 32)
}

/// Production: verify against this account's key and spend into its spent folder, at the wall clock.
pub fn verify_for_account(code: Option<&str>, bound: &Bound<'_>) -> Result<(), Unverified> {
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dir = key_dir();
    let key = dir.as_ref().and_then(|d| load_key(&d.join(KEY_FILE)));
    let spent = dir.as_ref().map(|d| d.join(SPENT_DIR));
    verify(code, bound, key.as_deref(), now_s, spent.as_deref())
}

/// `act --confirmed`'s check: `None` when the code is the gateway's proof for exactly this act (or `--confirmed` was
/// not passed), else why it is not. `value` is the `--value` float as argparse read it.
pub fn check_act(
    confirmed: bool,
    code: Option<&str>,
    subject: &str,
    verb: &str,
    value: Option<f64>,
    room: Option<&str>,
    query: Option<&str>,
) -> Option<Unverified> {
    if !confirmed {
        return None;
    }
    let value = value.map(|v| format!("{v}")).unwrap_or_default();
    let bound = Bound {
        subject,
        verb,
        value: &value,
        room: room.unwrap_or_default(),
        query: query.unwrap_or_default(),
    };
    verify_for_account(code, &bound).err()
}

#[cfg(test)]
#[path = "confirm_proof_tests.rs"]
mod tests;
