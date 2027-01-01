use std::fmt::Write;
use std::io::ErrorKind;
use std::time::Duration;

use sha2::{Digest, Sha256};
use ureq::http::Response;
use ureq::tls::{RootCerts, TlsConfig};
use ureq::{Agent, Body};

use crate::error::Error;
use crate::proxy::Proxy;

const INGEST_PATH: &str = "/api/v1/ingest";
/// The answer of a server that does not support `Expect`. It says nothing about the batch.
const EXPECTATION_FAILED: u16 = 417;
/// How long a request without a body may take, and at most how long finding and connecting to the server may.
const TIMEOUT: Duration = Duration::from_secs(30);
/// The slowest line, in bytes a second, that delivers a batch of any size.
const SLOWEST_LINE: usize = 16 * 1024;

/// A way to offer a batch to the server.
pub trait Shipper {
    /// Sends the compressed content of a batch once and returns the HTTP status of the answer.
    fn send(&self, batch_id: &str, body: &[u8]) -> Result<u16, Error>;
}

/// A [`Shipper`] that posts batches to a Laradar server.
pub struct HttpShipper {
    agent: Agent,
    /// Trusts the public authorities, where `agent` trusts those of `LARADAR_CA_FILE` only.
    public_agent: Option<Agent>,
    endpoint: String,
    authorization: String,
    proxy: Option<Proxy>,
}

impl HttpShipper {
    /// Delivers to the server at the base URL `url`, as the environment that `token` belongs to. With a
    /// `proxy`, every connection is a tunnel through it.
    ///
    /// Redirects are not followed, because that could hand the token to another host. Of the proxy variables
    /// only `LARADAR_PROXY` counts. Others, such as `HTTPS_PROXY`, are ignored, because the watcher is
    /// configured by its own variables only.
    ///
    /// The `authorities` are trusted in addition to the public ones. The HTTP client can trust either given
    /// certificates or its public list, never both, so there is a client for each.
    pub fn new(
        url: &str,
        token: &str,
        proxy: Option<&Proxy>,
        authorities: Option<&RootCerts>,
    ) -> Self {
        let public = agent(proxy, RootCerts::WebPki);
        let (agent, public_agent) = match authorities {
            Some(authorities) => (agent(proxy, authorities.clone()), Some(public)),
            None => (public, None),
        };
        Self {
            agent,
            public_agent,
            endpoint: format!("{}{INGEST_PATH}", url.trim_end_matches('/')),
            authorization: format!("Bearer {token}"),
            proxy: proxy.cloned(),
        }
    }

    /// Asks the server whether it knows the token, and returns the HTTP status of the answer.
    ///
    /// Only 204 means yes. It never confirms a batch.
    pub fn probe(&self) -> Result<u16, Error> {
        self.request(|agent| {
            agent
                .get(&self.endpoint)
                .header("Authorization", &self.authorization)
                .call()
        })
        .map_err(|error| self.explain(unanswered(error)))
    }

    /// Makes a request and returns the HTTP status of the answer.
    ///
    /// If the server's authority is not among those of `LARADAR_CA_FILE`, the same request goes out once more,
    /// trusting the public ones. The first ended before anything of it was sent, because the certificate
    /// is judged before.
    fn request(
        &self,
        make: impl Fn(&Agent) -> Result<Response<Body>, ureq::Error>,
    ) -> Result<u16, ureq::Error> {
        let answer = match (make(&self.agent), &self.public_agent) {
            (Err(error), Some(public_agent)) if is_untrusted(&error) => make(public_agent),
            (answer, _) => answer,
        };
        Ok(answer?.status().as_u16())
    }

    /// Names the proxy in an error, if there is one.
    fn explain(&self, error: Error) -> Error {
        match &self.proxy {
            Some(proxy) => proxy.explain(error),
            None => error,
        }
    }

    /// Posts a batch once. When `cautious`, the body goes out only after the server asked for it, or did
    /// not answer the headers for a second.
    ///
    /// Waiting for the answer has no limit of its own: on a slow line the system may still be sending what it
    /// has buffered.
    fn post(&self, batch_id: &str, body: &[u8], cautious: bool) -> Result<u16, ureq::Error> {
        let hash = sha256_hex(body);
        self.request(|agent| {
            let mut request = agent
                .post(&self.endpoint)
                .header("Authorization", &self.authorization)
                .header("Laradar-Batch-Id", batch_id)
                .header("Laradar-Content-SHA256", &hash)
                .content_type("application/gzip")
                .config()
                .timeout_global(Some(time_limit(body.len())))
                .build();
            if cautious {
                request = request.header("Expect", "100-continue");
            }
            request.send(body)
        })
    }
}

impl Shipper for HttpShipper {
    /// A server may refuse a batch and close the connection before it has read the body. The answer is
    /// then lost, so the batch is offered once more in a way that lets the answer arrive.
    ///
    /// That is not the normal way, because some servers and proxies ignore or refuse it.
    fn send(&self, batch_id: &str, body: &[u8]) -> Result<u16, Error> {
        match self.post(batch_id, body, false) {
            Ok(status) => Ok(status),
            Err(error) if is_broken_connection(&error) => match self.post(batch_id, body, true) {
                Ok(status) if status != EXPECTATION_FAILED => Ok(status),
                _ => Err(self.explain(Error::UploadBroken(error))),
            },
            Err(error) => Err(self.explain(unanswered(error))),
        }
    }
}

/// Builds an HTTP client that trusts only the authorities in `trusted`.
fn agent(proxy: Option<&Proxy>, trusted: RootCerts) -> Agent {
    Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .proxy(proxy.map(|proxy| proxy.settings().clone()))
        .tls_config(TlsConfig::builder().root_certs(trusted).build())
        .timeout_global(Some(TIMEOUT))
        .timeout_resolve(Some(TIMEOUT))
        .timeout_connect(Some(TIMEOUT))
        .build()
        .into()
}

/// Says why a request got no answer.
fn unanswered(error: ureq::Error) -> Error {
    if is_untrusted(&error) {
        Error::Untrusted(error)
    } else {
        Error::Unreachable(error)
    }
}

/// How long offering a body of this size may take in total, from finding the server to its answer.
///
/// A retry starts at the first byte, so a limit that a slow line cannot meet would keep the batch forever.
fn time_limit(body_bytes: usize) -> Duration {
    TIMEOUT + Duration::from_secs(body_bytes.div_ceil(SLOWEST_LINE) as u64)
}

/// Whether no trusted authority signed the certificate of the server. `BadSignature` means that one has the
/// name of the authority that did, but another key.
///
/// The HTTP client gives the reason only as a text. An expired certificate or one for another host is a
/// different fault, which another authority would not mend.
fn is_untrusted(error: &ureq::Error) -> bool {
    let ureq::Error::Io(error) = error else {
        return false;
    };
    let text = error.to_string();
    error.kind() == ErrorKind::InvalidData
        && ["UnknownIssuer", "BadSignature"]
            .iter()
            .any(|reason| text.contains(&format!("invalid peer certificate: {reason}")))
}

/// Whether a connection that had been made was lost.
pub fn is_broken_connection(error: &ureq::Error) -> bool {
    matches!(
        error,
        ureq::Error::Io(error) if matches!(
            error.kind(),
            ErrorKind::BrokenPipe
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::NotConnected
                | ErrorKind::UnexpectedEof
        )
    )
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;

    #[test]
    fn knows_an_authority_that_is_not_trusted_from_other_errors_of_tls() {
        let io = |kind, text: &str| ureq::Error::Io(io::Error::new(kind, text));
        let invalid = |text| io(ErrorKind::InvalidData, text);
        let cases = [
            (invalid("invalid peer certificate: UnknownIssuer"), true),
            (invalid("invalid peer certificate: BadSignature"), true),
            (
                invalid("invalid peer certificate: certificate expired: details"),
                false,
            ),
            (
                invalid("invalid peer certificate: certificate not valid for name \"h\""),
                false,
            ),
            (
                invalid("invalid peer certificate: CaUsedAsEndEntity"),
                false,
            ),
            (io(ErrorKind::ConnectionReset, "details"), false),
            (ureq::Error::Timeout(ureq::Timeout::Global), false),
        ];
        for (error, expected) in cases {
            assert_eq!(is_untrusted(&error), expected, "{error}");
        }
    }

    #[test]
    fn gives_a_large_body_the_time_that_a_slow_line_needs() {
        let cases = [(0, 30), (16 * 1024, 31), (9 * 1024 * 1024, 606)];
        for (body_bytes, seconds) in cases {
            assert_eq!(
                time_limit(body_bytes),
                Duration::from_secs(seconds),
                "{body_bytes} bytes"
            );
        }
    }

    #[test]
    fn hashes_the_compressed_fixture_as_the_specification_does() {
        let body = include_bytes!("../../../tests/Formats/fixtures/batch.ndjson.gz");
        let request = include_str!("../../../tests/Formats/fixtures/ingest-request.json");

        assert!(request.contains(&format!("\"content_sha256\": \"{}\"", sha256_hex(body))));
        assert!(request.contains(&format!("\"path\": \"{INGEST_PATH}\"")));
    }
}
