use std::time::Duration;

/// How long to wait at most after the first failure of a batch.
const FIRST_RETRY_DELAY: Duration = Duration::from_secs(10);
/// How long to wait at most after any number of failures.
const MAX_RETRY_DELAY: Duration = Duration::from_mins(5);

/// Whether an HTTP status confirms that the server holds the batch, so the local copy may go.
///
/// Only an exact 202 does. A proxy's 200 error page must never destroy data.
#[must_use]
pub fn is_confirmed(status: u16) -> bool {
    status == 202
}

/// How long to leave a batch alone after it failed `failures` times in a row.
///
/// The limit doubles with every failure. The delay is the point in the upper half of that limit which
/// `random` picks, so that many hosts do not return in step after an outage.
#[must_use]
pub fn retry_delay(failures: u32, random: u32) -> Duration {
    let factor = 2_u32.saturating_pow(failures.saturating_sub(1));
    let limit = FIRST_RETRY_DELAY
        .saturating_mul(factor)
        .min(MAX_RETRY_DELAY);
    let half = limit / 2;
    half + half.mul_f64(f64::from(random) / f64::from(u32::MAX))
}

/// Why a server probably answered with a status that does not confirm a batch, if that is known.
#[must_use]
pub fn likely_cause(status: u16) -> Option<&'static str> {
    match status {
        300..=399 => Some("LARADAR_URL redirects; use the final address"),
        400 => Some("The ingest headers did not arrive intact; a proxy may have changed them"),
        401 => Some("LARADAR_TOKEN is wrong, or was replaced in Laradar"),
        404 | 405 => Some(
            "LARADAR_URL is wrong, or the versions do not match: the server does not know this protocol",
        ),
        408 => Some(
            "The server stopped waiting for the request: the connection is slow, or the server is busy",
        ),
        413 => Some(
            "The batch is over the size limit of Laradar or of a proxy in front of it, which must allow 9 MB",
        ),
        422 => Some("The upload was damaged on the way"),
        500 => Some("Laradar failed; see its log"),
        503 => Some(
            "Laradar cannot accept batches for now: its database is down or its disk is nearly full",
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_202_confirms_a_batch() {
        let cases = [
            (200, false),
            (201, false),
            (202, true),
            (203, false),
            (204, false),
            (302, false),
            (401, false),
            (422, false),
            (503, false),
        ];
        for (status, expected) in cases {
            assert_eq!(is_confirmed(status), expected, "status {status}");
        }
    }

    #[test]
    fn doubles_the_delay_up_to_five_minutes() {
        let cases = [
            (1, 5, 10),
            (2, 10, 20),
            (3, 20, 40),
            (4, 40, 80),
            (5, 80, 160),
            (6, 150, 300),
            (7, 150, 300),
            (8, 150, 300),
            (u32::MAX, 150, 300),
        ];
        for (failures, shortest, longest) in cases {
            let delay = |random| retry_delay(failures, random);
            assert_eq!(delay(0), Duration::from_secs(shortest), "{failures}");
            assert_eq!(delay(u32::MAX), Duration::from_secs(longest), "{failures}");
            let middle = delay(u32::MAX / 2);
            assert!(delay(0) < middle && middle < delay(u32::MAX), "{failures}");
        }
    }

    #[test]
    fn names_the_likely_cause_of_known_statuses() {
        let cases = [
            (200, None),
            (301, Some("LARADAR_URL redirects")),
            (302, Some("LARADAR_URL redirects")),
            (308, Some("LARADAR_URL redirects")),
            (400, Some("headers")),
            (401, Some("LARADAR_TOKEN is wrong")),
            (404, Some("versions do not match")),
            (405, Some("versions do not match")),
            (408, Some("stopped waiting for the request")),
            (413, Some("size limit")),
            (422, Some("damaged")),
            (500, Some("Laradar failed")),
            (502, None),
            (503, Some("cannot accept batches for now")),
        ];
        for (status, expected) in cases {
            let cause = likely_cause(status);
            assert_eq!(cause.is_some(), expected.is_some(), "status {status}");
            assert!(
                cause
                    .unwrap_or_default()
                    .contains(expected.unwrap_or_default()),
                "status {status}"
            );
        }
    }
}
