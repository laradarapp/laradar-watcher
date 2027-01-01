use std::fmt::Display;
use std::io;
use std::path::{Path, PathBuf};

/// A text as it may stand in a line of the log or on a terminal. Every user of the shared group can choose a
/// file name, so control characters are replaced.
pub fn printable(text: impl Display) -> String {
    text.to_string().replace(char::is_control, "\u{fffd}")
}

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

    /// The proxy is not given in a form that can be used. Holds the rule it breaks, never the value, which
    /// may contain a password.
    #[error("LARADAR_PROXY cannot be used: {0}")]
    InvalidProxy(&'static str),

    /// The file that `LARADAR_CA_FILE` names cannot be read.
    #[error("LARADAR_CA_FILE cannot be used: cannot read {}: {cause}", printable(path.display()))]
    UnreadableAuthorities {
        /// The file.
        path: PathBuf,
        /// The error from the operating system.
        cause: io::Error,
    },

    /// `LARADAR_CA_FILE` names no file and may be the content of one instead. The value is left out, because
    /// it may include a key.
    #[error("LARADAR_CA_FILE cannot be used: it must be the full path of a file, not its content")]
    PastedAuthorities,

    /// The file that `LARADAR_CA_FILE` names holds no certificates, or a damaged one. The error of the parser
    /// is left out, because it quotes the file, which may hold a key.
    #[error("LARADAR_CA_FILE cannot be used: {} is not a PEM file with certificates", printable(.0.display()))]
    InvalidAuthorities(PathBuf),

    /// The server could not be reached, or did not answer in time.
    #[error("cannot reach the server: {0}")]
    Unreachable(ureq::Error),

    /// No authority that the watcher trusts signed the certificate of the server. Nothing was sent to it.
    #[error(
        "the certificate of the server is not trusted: {0}. If an authority of your own signed it, \
         LARADAR_CA_FILE must name a PEM file with the certificate of that authority"
    )]
    Untrusted(ureq::Error),

    /// The connection ended while a batch was being uploaded, without an answer. The server, a proxy or the
    /// network may have ended it, and a refusal may have been lost with it, so the message names no cause.
    #[error(
        "the connection broke during the upload: {0}. No answer arrived, so the reason is not known. \
         The batch is sent again"
    )]
    UploadBroken(ureq::Error),

    /// The proxy could not be reached, or ended the connection without an answer.
    #[error("cannot reach the proxy {proxy}: {cause}")]
    ProxyUnreachable {
        /// The proxy, as `host:port`.
        proxy: String,
        /// What the HTTP client reported.
        cause: ureq::Error,
    },

    /// The proxy wants credentials, or refused those it was given.
    #[error(
        "the proxy {proxy} answered 407. LARADAR_PROXY needs a user name and a password that it accepts"
    )]
    ProxyCredentials {
        /// The proxy, as `host:port`.
        proxy: String,
    },

    /// The proxy did not open a tunnel to the server.
    #[error(
        "the proxy {proxy} refused the tunnel with {status}. It must allow CONNECT to the host and port \
         of LARADAR_URL"
    )]
    ProxyRefused {
        /// The proxy, as `host:port`.
        proxy: String,
        /// The HTTP status that it answered.
        status: u16,
    },

    /// The proxy failed to open a tunnel, mostly because it could not reach the server itself.
    #[error(
        "the proxy {proxy} refused the tunnel with {status}. It could not reach the host and port of \
         LARADAR_URL: Laradar may be down, or the address wrong"
    )]
    ProxyFailed {
        /// The proxy, as `host:port`.
        proxy: String,
        /// The HTTP status that it answered, 500 or above.
        status: u16,
    },

    /// Something failed on the way through the proxy, and it is not known on which side of it.
    #[error("through the proxy {proxy}: {error}")]
    ThroughProxy {
        /// The proxy, as `host:port`.
        proxy: String,
        /// What failed.
        error: Box<Error>,
    },

    /// Another process holds the lock of the spool.
    #[error("another laradar-watcher already uses {}", printable(.0.display()))]
    SpoolInUse(PathBuf),

    /// Something in the spool that neither the app nor a watcher leaves there, or a file that is damaged. It is
    /// neither sent nor deleted, and nothing else waits for it.
    #[error("{} was left alone: {reason}", printable(path.display()))]
    LeftAlone {
        /// What it is.
        path: PathBuf,
        /// What is wrong with it.
        reason: &'static str,
    },

    /// The list of files that belongs to a batch may not be read. Nothing is known about that batch until it is.
    #[error(
        "{} was left alone: this user may not read it. Its batch waits until that is corrected, and so does every \
         chunk that may be in the batch",
        printable(.0.display())
    )]
    UnreadableSources(PathBuf),
    /// Users outside the shared group can write to a directory of the spool. Perhaps the app itself relies on
    /// that, so no mode in it is changed.
    #[error(
        "every user of this machine can write to the spool {path}, so its modes were left as they are. Once every \
         user that writes to it is in the group that it shares with the watcher, close it: \
         sudo find '{path}' -type d -exec chmod 2770 {{}} +",
        path = printable(.0.display())
    )]
    OpenToAll(PathBuf),

    /// The lock file was deleted or replaced while the spool was in use.
    #[error("the lock of {} was lost", printable(.0.display()))]
    LockLost(PathBuf),

    /// A file or directory of the spool could not be used.
    #[error("cannot {action} {}: {cause}", printable(path.display()))]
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
    /// The file or directory that this is only a notice about. Anything else is a problem to solve, during which
    /// the files of a batch may be in an unknown state.
    pub fn notice_about(&self) -> Option<&Path> {
        match self {
            Self::LeftAlone { path, .. }
            | Self::UnreadableSources(path)
            | Self::OpenToAll(path) => Some(path),
            _ => None,
        }
    }

    /// Returns a function that wraps an I/O error with what was attempted, for use in `map_err`.
    pub fn spool(action: &'static str, path: &Path) -> impl FnOnce(io::Error) -> Self {
        move |cause| Self::Spool {
            action,
            path: path.to_owned(),
            cause,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_control_characters_in_file_names() {
        let path = PathBuf::from("/spool/ready/\u{1b}[2J\nbatch 1 kept\r\u{9b}.ndjson");
        let shown = "/spool/ready/\u{fffd}[2J\u{fffd}batch 1 kept\u{fffd}\u{fffd}.ndjson";
        let left_alone = Error::LeftAlone {
            path: path.clone(),
            reason: "not a regular file",
        };

        assert_eq!(
            left_alone.to_string(),
            format!("{shown} was left alone: not a regular file")
        );
        assert_eq!(
            Error::spool("read", &path)(io::Error::other("broken")).to_string(),
            format!("cannot read {shown}: broken")
        );
    }
}
