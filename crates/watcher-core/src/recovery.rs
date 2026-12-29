use std::collections::BTreeSet;

/// Ends the name of a compressed batch in `batches/`.
pub const BATCH_SUFFIX: &str = ".gz";
/// Ends the name of the list of chunks that a batch was made from.
pub const SOURCES_SUFFIX: &str = ".sources";

/// What settles a batch whose sealing was interrupted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    /// Remove what was written. Every source chunk is still in `ready/`.
    Undo,
    /// Delete the source chunks that are left, then the source list.
    Finish,
}

/// Decides how to settle each interrupted batch, given the file names in `batches/`.
///
/// A source list marks a batch whose sealing did not end:
///
/// * Without the batch file, no source chunk has been deleted, because that happens only once the
///   batch is durable. The batch is undone, and its chunks are sealed again under a new id. The old id
///   was never sent.
/// * With the batch file, some chunks may be gone already, so the batch can be their only copy. It is
///   finished under its own id.
///
/// A batch file without a source list is complete and is left alone, as is any other file. What is in
/// `ready/` does not matter: a listed chunk that is gone counts as deleted.
#[must_use]
pub fn plan_recovery(names: &BTreeSet<String>) -> Vec<(String, Recovery)> {
    names
        .iter()
        .filter_map(|name| name.strip_suffix(SOURCES_SUFFIX))
        .map(|batch_id| {
            let recovery = if names.contains(&format!("{batch_id}{BATCH_SUFFIX}")) {
                Recovery::Finish
            } else {
                Recovery::Undo
            };
            (batch_id.to_owned(), recovery)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name, the files in `batches/`, and the expected plan.
    type Case<'a> = (&'a str, &'a [&'a str], &'a [(&'a str, Recovery)]);

    #[test]
    fn settles_every_batch_that_still_has_a_source_list() {
        let cases: [Case; 7] = [
            ("empty directory", &[], &[]),
            (
                "source list written",
                &["a.sources"],
                &[("a", Recovery::Undo)],
            ),
            (
                "temporary batch written",
                &["a.sources", "a.gz.tmp"],
                &[("a", Recovery::Undo)],
            ),
            (
                "batch renamed, whatever is left of its chunks",
                &["a.sources", "a.gz"],
                &[("a", Recovery::Finish)],
            ),
            ("complete batch", &["a.gz"], &[]),
            (
                "batches in different states",
                &["a.gz", "b.gz", "b.sources", "c.gz.tmp", "c.sources"],
                &[("b", Recovery::Finish), ("c", Recovery::Undo)],
            ),
            ("unrelated file", &[".DS_Store", "sources"], &[]),
        ];
        for (name, files, expected) in cases {
            let names = files.iter().map(|&file| file.to_owned()).collect();
            let plan = plan_recovery(&names);
            let plan: Vec<_> = plan
                .iter()
                .map(|(batch_id, recovery)| (batch_id.as_str(), *recovery))
                .collect();
            assert_eq!(plan, expected, "{name}");
        }
    }
}
