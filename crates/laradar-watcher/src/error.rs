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

    /// The proxy is not given in a form that can be used. Holds the rule it breaks, never the value, which
    /// may contain a password.
    #[error("LARADAR_PROXY cannot be used: {0}")]
    InvalidProxy(&'static str),

    /// The file that `LARADAR_CA_FILE` names cannot be read.
    #[error("LARADAR_CA_FILE cannot be used: cannot read {}: {cause}", path.display())]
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
    #[error("LARADAR_CA_FILE cannot be used: {} is not a PEM file with certificates", .0.display())]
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
