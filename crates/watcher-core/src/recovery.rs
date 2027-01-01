use std::collections::BTreeSet;

use crate::batch::is_chunk_name;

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

/// The names in a source list, or nothing when it is damaged or was written by something else.
///
/// The watcher writes at least one name and ends each with a newline, and the list is durable before the
/// batch gets its name. A list that differs in any way therefore says nothing reliable about the batch.
#[must_use]
pub fn read_source_list(text: &str) -> Option<Vec<&str>> {
    let names: Vec<_> = text.strip_suffix('\n')?.split('\n').collect();
    names
        .iter()
        .all(|name| is_chunk_name(name))
        .then_some(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name, the files in `batches/`, and the expected plan.
    type Case<'a> = (&'a str, &'a [&'a str], &'a [(&'a str, Recovery)]);

    #[test]
    fn reads_only_a_list_of_plain_chunk_names() {
        assert_eq!(read_source_list("1.ndjson\n"), Some(vec!["1.ndjson"]));
        assert_eq!(
            read_source_list("1.ndjson\n2.ndjson\n"),
            Some(vec!["1.ndjson", "2.ndjson"])
        );
        for text in [
            "",
            "\n",
            "1.ndjson",
            "1.ndjson\n2.nd",
            "1.ndjson\n\n",
            "1.ndjson\r\n",
            "1.ndjson\n../2.ndjson\n",
            "/srv/app/1.ndjson\n",
            "a/1.ndjson\n",
            "..\n",
            ".env\n",
        ] {
            assert_eq!(read_source_list(text), None, "{text:?}");
        }
    }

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
