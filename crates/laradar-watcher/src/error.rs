use std::io;
use std::path::{Path, PathBuf};

/// Why the watcher could not do something.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A required environment variable is unset or empty.
    #[error("{0} is not set")]
    MissingVariable(&'static str),

    /// An environment variable that must be text is not.
    #[error("{0} is not valid UTF-8")]
    VariableNotText(&'static str),

    /// The server could not be reached, or did not answer in time.
    #[error("cannot reach the server: {0}")]
    Unreachable(#[from] ureq::Error),

    /// Another process holds the lock of the spool.
    #[error("another laradar-watcher already uses {}", .0.display())]
    SpoolInUse(PathBuf),

    /// A file or directory of the spool could not be used.
    #[error("cannot {action} {}: {source}", path.display())]
    Spool {
        /// What was attempted.
        action: &'static str,
        /// The file or directory involved.
        path: PathBuf,
        /// The error from the operating system.
        source: io::Error,
    },
}

impl Error {
    /// Returns a function that wraps an I/O error with what was attempted, for use in `map_err`.
    pub fn spool(action: &'static str, path: &Path) -> impl FnOnce(io::Error) -> Self {
        move |source| Self::Spool {
            action,
            path: path.to_owned(),
            source,
        }
    }
}
