//! The two folders the tools read and write: `~/.config/vulpine` for the maps and env files a person edits, and
//! `~/.local/state/vulpine` for what the tools write themselves. An env var that names a file wins over both; the
//! caller checks it before asking here.

use std::path::{Path, PathBuf};

/// The folder's name under each base.
pub const VULPINE: &str = "vulpine";

/// One of the two folders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Root {
    /// `~/.config/vulpine`: maps and env files.
    Config,
    /// `~/.local/state/vulpine`: receipts, caches and stores.
    State,
}

impl Root {
    /// The base under the home directory.
    pub fn base(self) -> &'static str {
        match self {
            Root::Config => ".config",
            Root::State => ".local/state",
        }
    }
}

/// `<the folder>/<rest>` under `home`.
pub fn path_in(home: &Path, root: Root, rest: &str) -> PathBuf {
    let dir = home.join(root.base()).join(VULPINE);
    if rest.is_empty() {
        dir
    } else {
        dir.join(rest)
    }
}

/// The folder under `home`, as a string.
pub fn dir_str(home: &str, root: Root) -> String {
    path_in(Path::new(home), root, "")
        .to_string_lossy()
        .into_owned()
}

/// The `~/…` spelling of a path in the folder, for a default that is expanded later.
pub fn tilde(root: Root, rest: &str) -> String {
    if rest.is_empty() {
        format!("~/{}/{VULPINE}", root.base())
    } else {
        format!("~/{}/{VULPINE}/{rest}", root.base())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folders_are_under_the_home() {
        let home = Path::new("/home/user");
        assert_eq!(
            path_in(home, Root::Config, "home.json"),
            PathBuf::from("/home/user/.config/vulpine/home.json")
        );
        assert_eq!(
            dir_str("/home/user", Root::State),
            "/home/user/.local/state/vulpine"
        );
        assert_eq!(
            tilde(Root::Config, "rooms.json"),
            "~/.config/vulpine/rooms.json"
        );
        assert_eq!(tilde(Root::State, ""), "~/.local/state/vulpine");
    }
}
