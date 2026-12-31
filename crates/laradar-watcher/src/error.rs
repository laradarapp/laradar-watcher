use std::io;
use std::path::{Path, PathBuf};

/// Why the watcher could not do something.
///
/// Every message includes its cause. The cause is therefore not also given as the `source()`, or `anyhow`
/// would print it twice.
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
    Unreachable(ureq::Error),

    /// The connection ended while a batch was being uploaded, so any answer was lost. The message therefore
    /// names no fault of the token or of a size limit.
    #[error(
        "the connection broke during the upload: {0}. The server or a proxy in front of it closed it \
         before the whole batch was answered for, as they do when a line is slow or when they restart"
    )]
    UploadBroken(ureq::Error),

    /// Another process holds the lock of the spool.
    #[error("another laradar-watcher already uses {}", .0.display())]
    SpoolInUse(PathBuf),

    /// The lock file was deleted or replaced while the spool was in use.
    #[error("the lock of {} was lost", .0.display())]
    LockLost(PathBuf),

    /// A file or directory of the spool could not be used.
    #[error("cannot {action} {}: {cause}", path.display())]
    Spool {
        /// What was attempted.
        action: &'static str,
        /// The file or directory involved.
        path: PathBuf,
        /// The error from the operating system.
        cause: io::Error,
    },
}

impl Error {
    /// Returns a function that wraps an I/O error with what was attempted, for use in `map_err`.
    pub fn spool(action: &'static str, path: &Path) -> impl FnOnce(io::Error) -> Self {
        move |cause| Self::Spool {
            action,
            path: path.to_owned(),
            cause,
        }
    }
}
