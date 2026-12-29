/// Whether an HTTP status confirms that the server holds the batch, so the local copy may go.
///
/// Only an exact 202 does. A proxy's 200 error page must never destroy data.
#[must_use]
pub fn is_confirmed(status: u16) -> bool {
    status == 202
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
}
