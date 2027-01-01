/// The most a batch may hold before compression.
///
/// The server refuses request bodies over 9 MB, so a larger batch might never be accepted.
pub const MAX_BATCH_BYTES: u64 = 8 * 1024 * 1024;

/// The most a chunk can hold: it is full at 1 MB, and the record that fills it, of 256 KB at most, is its
/// last. A larger file was not written by the beacon.
pub const MAX_CHUNK_BYTES: u64 = (1024 + 256) * 1024;

/// Ends the name of a complete chunk in `ready/`.
pub const CHUNK_SUFFIX: &str = ".ndjson";

/// Whether this is the plain name of a chunk, which leads to no other directory and fits on one line of a
/// source list.
#[must_use]
pub fn is_chunk_name(name: &str) -> bool {
    name.ends_with(CHUNK_SUFFIX) && !name.contains(|c: char| c == '/' || c.is_control())
}

/// A complete file of records waiting in `ready/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    /// File name within `ready/`.
    pub name: String,
    /// Size of the file in bytes.
    pub size: u64,
}

/// Groups chunks, given in name order, into batches of at most [`MAX_BATCH_BYTES`].
///
/// Every chunk counts one byte more than its size, for the newline that may be added after it. A
/// chunk too large for any batch gets one to itself.
///
/// Chunks that do not fill a batch are left out until `flush` is set, so that they can wait for more.
#[must_use]
pub fn plan_batches(chunks: Vec<Chunk>, flush: bool) -> Vec<Vec<Chunk>> {
    let mut batches = Vec::new();
    let mut current = Vec::new();
    let mut current_size: u64 = 0;

    for chunk in chunks {
        let size = chunk.size.saturating_add(1);
        if !current.is_empty() && current_size.saturating_add(size) > MAX_BATCH_BYTES {
            batches.push(std::mem::take(&mut current));
            current_size = 0;
        }
        current.push(chunk);
        current_size = current_size.saturating_add(size);
    }

    if !current.is_empty() && (flush || current_size >= MAX_BATCH_BYTES) {
        batches.push(current);
    }
    batches
}

/// Appends a chunk to the content of a batch, adding the final newline when the chunk lacks one.
///
/// The bytes are otherwise untouched, however damaged they are. The server decides what to do with
/// records it cannot read.
pub fn append_chunk(buffer: &mut Vec<u8>, bytes: &[u8]) {
    buffer.extend_from_slice(bytes);
    if !bytes.ends_with(b"\n") {
        buffer.push(b'\n');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX: u64 = MAX_BATCH_BYTES;

    /// A name, chunk sizes, and the batches expected without and with a flush.
    type Case<'a> = (&'a str, &'a [u64], &'a [&'a [u64]], &'a [&'a [u64]]);

    /// Plans chunks of the given sizes and returns the sizes in each batch.
    fn plan(sizes: &[u64], flush: bool) -> Vec<Vec<u64>> {
        let chunks = sizes
            .iter()
            .enumerate()
            .map(|(index, &size)| Chunk {
                name: format!("{index}.ndjson"),
                size,
            })
            .collect();
        plan_batches(chunks, flush)
            .iter()
            .map(|batch| batch.iter().map(|chunk| chunk.size).collect())
            .collect()
    }

    #[test]
    fn plans_batches_within_the_limit() {
        let half = MAX / 2;
        let cases: [Case; 7] = [
            ("empty input", &[], &[], &[]),
            ("part-filled", &[10, 20], &[], &[&[10, 20]]),
            (
                "exact fit",
                &[half - 1, half - 1],
                &[&[half - 1, half - 1]],
                &[&[half - 1, half - 1]],
            ),
            (
                "one byte over",
                &[half - 1, half],
                &[&[half - 1]],
                &[&[half - 1], &[half]],
            ),
            ("oversized alone", &[MAX + 1], &[&[MAX + 1]], &[&[MAX + 1]]),
            (
                "oversized between others",
                &[10, MAX + 1, 20],
                &[&[10], &[MAX + 1]],
                &[&[10], &[MAX + 1], &[20]],
            ),
            (
                "several full batches",
                &[MAX - 1, MAX - 1, 5],
                &[&[MAX - 1], &[MAX - 1]],
                &[&[MAX - 1], &[MAX - 1], &[5]],
            ),
        ];
        for (name, sizes, waiting, flushed) in cases {
            assert_eq!(plan(sizes, false), waiting, "{name}, without flush");
            assert_eq!(plan(sizes, true), flushed, "{name}, with flush");
        }
    }

    #[test]
    fn knows_the_plain_name_of_a_chunk() {
        for name in ["01a2c14b-0000-7000-8000-000000000001.ndjson", "1.ndjson"] {
            assert!(is_chunk_name(name), "{name}");
        }
        for name in [
            "",
            "..",
            "1.gz",
            "1.ndjson.tmp",
            "/1.ndjson",
            "../1.ndjson",
            "a/1.ndjson",
            "a\nb.ndjson",
            "a\r.ndjson",
            "a\0.ndjson",
        ] {
            assert!(!is_chunk_name(name), "{name:?}");
        }
    }

    #[test]
    fn adds_only_a_missing_final_newline() {
        let cases: [(&[u8], &[u8]); 4] = [
            (b"{}\n", b"{}\n"),
            (b"{}", b"{}\n"),
            (b"{\n\xff", b"{\n\xff\n"),
            (b"", b"\n"),
        ];
        for (chunk, expected) in cases {
            let mut buffer = Vec::new();
            append_chunk(&mut buffer, chunk);
            assert_eq!(buffer, expected);
        }
    }

    #[test]
    fn joins_the_fixture_chunks_into_the_fixture_batch() {
        let mut buffer = Vec::new();
        append_chunk(
            &mut buffer,
            include_bytes!("../../../tests/Formats/fixtures/chunk-requests.ndjson"),
        );
        append_chunk(
            &mut buffer,
            include_bytes!("../../../tests/Formats/fixtures/chunk-no-final-newline.ndjson"),
        );
        assert_eq!(
            buffer,
            include_bytes!("../../../tests/Formats/fixtures/batch.ndjson")
        );
    }
}
