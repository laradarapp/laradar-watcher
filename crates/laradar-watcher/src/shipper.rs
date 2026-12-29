use std::fmt::Write;
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::error::Error;

const INGEST_PATH: &str = "/api/v1/ingest";
const TIMEOUT: Duration = Duration::from_secs(30);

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
}

impl HttpShipper {
    /// Delivers to the server at the base URL `url`, as the environment that `token` belongs to.
    ///
    /// Redirects are not followed, because that could hand the token to another host. Proxy variables
    /// are ignored, because the watcher is configured by its own variables only.
    pub fn new(url: &str, token: &str) -> Self {
        let agent = ureq::Agent::config_builder()
            .max_redirects(0)
            .http_status_as_error(false)
            .proxy(None)
            .timeout_global(Some(TIMEOUT))
            .build()
            .into();
        Self {
            agent,
            endpoint: format!("{}{INGEST_PATH}", url.trim_end_matches('/')),
            authorization: format!("Bearer {token}"),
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
            .call()?;
        Ok(response.status().as_u16())
    }
}

impl Shipper for HttpShipper {
    fn send(&self, batch_id: &str, body: &[u8]) -> Result<u16, Error> {
        let response = self
            .agent
            .post(&self.endpoint)
            .header("Authorization", &self.authorization)
            .header("Laradar-Batch-Id", batch_id)
            .header("Laradar-Content-SHA256", sha256_hex(body))
            .content_type("application/gzip")
            .send(body)?;
        Ok(response.status().as_u16())
    }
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
    fn hashes_the_compressed_fixture_as_the_specification_does() {
        let body = include_bytes!("../../../tests/Formats/fixtures/batch.ndjson.gz");
        let request = include_str!("../../../tests/Formats/fixtures/ingest-request.json");

        assert!(request.contains(&format!("\"content_sha256\": \"{}\"", sha256_hex(body))));
        assert!(request.contains(&format!("\"path\": \"{INGEST_PATH}\"")));
    }
}
