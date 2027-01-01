use std::fmt::Write;
use std::io::ErrorKind;
use std::time::Duration;

use sha2::{Digest, Sha256};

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
    agent: ureq::Agent,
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
    pub fn new(url: &str, token: &str, proxy: Option<&Proxy>) -> Self {
        let agent = ureq::Agent::config_builder()
            .max_redirects(0)
            .http_status_as_error(false)
            .proxy(proxy.map(|proxy| proxy.settings().clone()))
            .timeout_global(Some(TIMEOUT))
            .timeout_resolve(Some(TIMEOUT))
            .timeout_connect(Some(TIMEOUT))
            .build()
            .into();
        Self {
            agent,
            endpoint: format!("{}{INGEST_PATH}", url.trim_end_matches('/')),
            authorization: format!("Bearer {token}"),
            proxy: proxy.cloned(),
        }
    }

    /// Asks the server whether it knows the token, and returns the HTTP status of the answer.
    ///
    /// Only 204 means yes. It never confirms a batch.
    pub fn probe(&self) -> Result<u16, Error> {
        let response = self
            .agent
            .get(&self.endpoint)
            .header("Authorization", &self.authorization)
            .call()
            .map_err(|error| self.explain(Error::Unreachable(error)))?;
        Ok(response.status().as_u16())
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
        let mut request = self
            .agent
            .post(&self.endpoint)
            .header("Authorization", &self.authorization)
            .header("Laradar-Batch-Id", batch_id)
            .header("Laradar-Content-SHA256", sha256_hex(body))
            .content_type("application/gzip")
            .config()
            .timeout_global(Some(time_limit(body.len())))
            .build();
        if cautious {
            request = request.header("Expect", "100-continue");
        }
        Ok(request.send(body)?.status().as_u16())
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
            Err(error) => Err(self.explain(Error::Unreachable(error))),
        }
    }
}

/// How long offering a body of this size may take in total, from finding the server to its answer.
///
/// A retry starts at the first byte, so a limit that a slow line cannot meet would keep the batch forever.
fn time_limit(body_bytes: usize) -> Duration {
    TIMEOUT + Duration::from_secs(body_bytes.div_ceil(SLOWEST_LINE) as u64)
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
    use super::*;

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
