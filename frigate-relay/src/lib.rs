//! vulpine-frigate-relay: Frigate's review alerts, signed, to the gateway's webhook intake.
//! The gateway is whatever program listens on the loopback URL.
//!
//! ```text
//! vulpine-frigate-relay run   [--env-file F] [--url U] [--mqtt-env F] [--topic-prefix P]   resident
//! vulpine-frigate-relay probe [--env-file F] [--url U]                                      one signed relay.probe
//! vulpine-frigate-relay check [--env-file F] [--url U]                                      the install's gate
//! vulpine-frigate-relay env-file [--env-file F]                                             the file, never the value
//! vulpine-frigate-relay new-secret --env-file F                                             append a fresh secret
//! ```
//!
//! It subscribes to `frigate/reviews` on the MQTT broker (vulpine-home's MQTT 3.1.1 subscriber, its own client id),
//! keeps Frigate's ALERTS, sends each review id once, and POSTs one Standard Webhooks-signed JSON body per alert to
//! the loopback intake. The secret (`VULPINE_WEBHOOK_FRIGATE_SECRET`) is read from an owner-only env file and never
//! reaches argv, a log line or stdout. Every line it prints is one JSON object.
//!
//! It replaced a Python script and keeps its behavior: argparse's algorithm and the Python `json` reader and writer are
//! vulpine-home's copies, `urllib.parse.urlsplit`'s host rule, `base64.b64decode(validate=True)` with binascii's
//! errors, `pathlib`'s path spelling and `os.path.expanduser` are here. The documented difference is a crash: the Python traceback becomes its last line.
//!
//! Hermetic mode, for tests: `VULPINE_FRIGATE_RELAY_FIXED_TIME_MS` starts a virtual clock that moves only by
//! the relay's own sleeps; `VULPINE_FRIGATE_RELAY_MAX_RECONNECTS` ends `run` with exit 3 after that many disconnects.

mod body;
mod cli;
mod envfile;
pub mod help;
mod post;
mod process;
mod run;
mod sign;

pub use body::*;
pub use cli::*;
pub use envfile::*;
pub use post::*;
pub use process::*;
pub use run::*;
pub use sign::*;

use std::collections::{HashSet, VecDeque};
use std::io::Write;

use sha2::{Digest, Sha256};
use vulpine_helper_support::roots::{self, Root};
use vulpine_home::argparse::{Exit, Kind, Opt, Parser};
use vulpine_home::mqtt::Subscriber;
use vulpine_home::net::{self, PyErr};
use vulpine_home::pyjson::{self, py_str, py_strip_cp, repr_str, str_of, Value};

pub const SECRET_VAR: &str = "VULPINE_WEBHOOK_FRIGATE_SECRET";
pub const SECRET_PREFIX: &str = "whsec_";
pub const DEFAULT_URL: &str = "http://127.0.0.1:8796/hooks/frigate";
pub const GATEWAY_ENV_FILE: &str = "~/.local/state/vulpine/gateway.env";
pub const MIRROR_ENV_FILE: &str = "~/.local/state/vulpine/overlay.env.mirror";
pub const CLIENT_ID: &str = "vulpine-frigate-relay";
pub const PROBE_KIND: &str = "relay.probe";
pub const SEEN_MAX: usize = 1024;
pub const POST_TIMEOUT_S: f64 = 5.0;
pub const POST_ATTEMPTS: u32 = 3;
pub const OBJECT_ORDER: [&str; 7] = [
    "person",
    "dog",
    "cat",
    "car",
    "package",
    "bicycle",
    "motorcycle",
];
pub const KIND_MAX: usize = 64;
/// `MAX_FIELD_CHARS`: the longest object, zone or camera text a body carries.
pub(crate) const MAX_FIELD_CHARS: usize = 128;
/// `MAX_ENV_BYTES`, `MAX_RESPONSE_BYTES`, `MAX_PAYLOAD_BYTES`.
pub(crate) const MAX_ENV_BYTES: usize = 64 * 1024;
pub(crate) const MAX_RESPONSE_BYTES: usize = 64 * 1024;
pub(crate) const MAX_PAYLOAD_BYTES: usize = 256 * 1024;
/// The broker the Python defaults to when neither the env file nor the environment names one.
pub(crate) const DEFAULT_MQTT_HOST: &str = "127.0.0.1";

/// An uncaught Python exception: the traceback's last line.
#[derive(Debug)]
pub struct Crash(pub String);

impl From<PyErr> for Crash {
    fn from(e: PyErr) -> Crash {
        Crash(e.last_line())
    }
}

pub(crate) fn value_error(msg: impl Into<String>) -> PyErr {
    PyErr::new("ValueError", msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vulpine_helper_support::best_effort;

    const SPEC_SECRET: &str = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";

    #[test]
    fn signature_is_the_standard_webhooks_vector() {
        let sig = sign(
            &str_of(SPEC_SECRET),
            &str_of("msg_p5jXN8AQM9LWM0D4loKWxJek"),
            1614265330,
            b"{\"test\": 2432232314}",
        )
        .unwrap();
        assert_eq!(sig, "v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE=");
    }

    #[test]
    fn tags_and_kinds_follow_the_python() {
        assert_eq!(tag(&str_of("Front Door")), "front_door");
        assert_eq!(tag(&str_of("\u{212a}9 \u{130}")), "k9_i");
        assert_eq!(clean_field(&str_of(" a\u{0}b\u{9f} ")), str_of("ab"));
        assert_eq!(clean_field(&str_of(&"x".repeat(300))).len(), 128);
        let objects = vec![str_of("car"), str_of("person-verified")];
        assert_eq!(kind_for(&objects, &str_of("acme_1")), "person.acme_1");
        assert_eq!(kind_for(&[], &str_of("...")), "alert.camera");
        assert!(
            !id_ok(&str_of("r-1\n"))
                && !id_ok(&str_of("\n"))
                && !id_ok(&str_of("a b"))
                && id_ok(&str_of("r-1"))
        );
    }

    #[test]
    fn base64_errors_are_binasciis() {
        let err = |s: &str| b64decode_validate(&str_of(s)).unwrap_err().msg;
        assert_eq!(err("AA!A"), "Non-base64 digit found");
        assert_eq!(err("AAAAA"), "Invalid base64-encoded string: number of data characters (5) cannot be 1 more than a multiple of 4");
        assert_eq!(err("AAAAAA"), "Incorrect padding");
        assert_eq!(b64decode_validate(&str_of("AAAAAA==")).unwrap().len(), 4);
    }

    #[test]
    fn paths_spell_like_pathlib() {
        assert_eq!(pure_path("a//b/./c/"), "a/b/c");
        assert_eq!(pure_path(""), ".");
        assert_eq!(pure_path("//x"), "//x");
        assert_eq!(pure_path("///x"), "/x");
        assert_eq!(pure_path("./a/../b"), "a/../b");
    }

    #[test]
    fn the_intake_is_loopback_only() {
        assert!(loopback_url("HTTP://LocalHost:8796/x").unwrap());
        assert!(loopback_url("http://[::1]:8796/").unwrap());
        assert!(!loopback_url("http://127.0.0.1@192.0.2.1/").unwrap());
        assert!(!loopback_url("https://127.0.0.1/").unwrap());
        assert!(!loopback_url("http://[::1/").unwrap());
        assert!(!loopback_url("http://u:p@127.0.0.1:1/").unwrap());
        assert!(!loopback_url("http://127.0.0.1:0/").unwrap());
        assert!(!loopback_url("http://127.0.0.1:abc/").unwrap());
        assert!(!loopback_url("http://127.0.0.\t1:8796/").unwrap());
        assert!(loopback_url("http://127.0.0.1:/").unwrap());
    }

    #[test]
    fn env_helpers_reject_symlinks_fifos_and_oversized_files() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir =
            std::env::temp_dir().join(format!("vulpine-frigate-hardening-{}", std::process::id()));
        best_effort::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let real = dir.join("real.env");
        std::fs::write(&real, format!("{SECRET_VAR}={SPEC_SECRET}\n")).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("link.env");
        symlink(&real, &link).unwrap();
        let link_s = link.to_string_lossy().into_owned();
        assert!(load_secret(&link_s).is_err());
        assert!(read_env_optional(&link_s).is_err());
        assert!(new_secret(&link_s).is_err());
        assert_eq!(inspect_owner_only_env(&link_s).unwrap(), (false, false));

        let real_s = real.to_string_lossy().into_owned();
        assert_eq!(inspect_owner_only_env(&real_s).unwrap(), (true, true));
        let missing_s = dir.join("missing.env").to_string_lossy().into_owned();
        assert!(read_env_optional(&missing_s).unwrap().is_empty());
        assert_eq!(inspect_owner_only_env(&missing_s).unwrap(), (false, false));

        let fifo = dir.join("pipe.env");
        let c_fifo = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        // SAFETY: mkfifo with valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let fifo_s = fifo.to_string_lossy().into_owned();
        assert!(read_env_optional(&fifo_s).is_err());
        assert!(load_secret(&fifo_s).is_err());
        assert_eq!(inspect_owner_only_env(&fifo_s).unwrap(), (false, false));

        let near_cap = dir.join("near-cap.env");
        std::fs::write(&near_cap, format!("#{}\n", "x".repeat(MAX_ENV_BYTES - 10))).unwrap();
        std::fs::set_permissions(&near_cap, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(new_secret(&near_cap.to_string_lossy()).is_err());

        let over_cap = dir.join("over-cap.env");
        std::fs::write(&over_cap, vec![b'a'; MAX_ENV_BYTES + 1]).unwrap();
        std::fs::set_permissions(&over_cap, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_env_optional(&over_cap.to_string_lossy()).is_err());
        assert!(inspect_owner_only_env(&over_cap.to_string_lossy()).is_err());

        best_effort::remove_dir_all(&dir);
    }

    #[test]
    fn new_secret_without_randomness_writes_nothing() {
        let dir = std::env::temp_dir().join(format!("vulpine-relay-secret-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("relay.env");
        let path = file.to_string_lossy().into_owned();
        let none = |_n: usize| Err(PyErr::new("OSError", "no randomness"));
        assert_eq!(
            new_secret_with(&path, none).unwrap_err().msg,
            "no randomness"
        );
        assert!(!file.exists());
        new_secret(&path).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        let secret = text.trim_end().split_once('=').unwrap().1;
        assert_ne!(secret, format!("{SECRET_PREFIX}{}", net::b64(&[0u8; 32])));
        best_effort::note("remove the scratch folder", std::fs::remove_dir_all(&dir));
    }
}
