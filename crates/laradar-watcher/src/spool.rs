use std::collections::BTreeSet;
use std::fs::{self, File, Permissions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::write::GzEncoder;
use uuid::Uuid;
use watcher_core::{Chunk, append_chunk};

use crate::error::Error;

const CHUNK_SUFFIX: &str = ".ndjson";
const BATCH_SUFFIX: &str = ".gz";
const SOURCES_SUFFIX: &str = ".sources";
const TEMPORARY_SUFFIX: &str = ".gz.tmp";

/// Lets the monitored app's users and the watcher share `batches/` through a common group.
const DIRECTORY_MODE: u32 = 0o2775;

/// Complete chunks that are not in a batch yet.
pub struct Waiting {
    /// The usable chunks, in name order.
    pub chunks: Vec<Chunk>,
    /// Why others were left out. Their files are untouched.
    pub skipped: Vec<Error>,
}

/// The directory shared with `laradar-beacon`.
pub trait Spool {
    /// Lists the chunks that wait to be sealed.
    fn waiting(&self) -> Result<Waiting, Error>;

    /// Turns chunks into one batch under a new id and deletes them.
    ///
    /// Chunks that cannot be read are left out and stay where they are. Returns why, for each.
    fn seal(&self, chunks: &[Chunk]) -> Result<Vec<Error>, Error>;

    /// Ids of the batches that may be sent, oldest first.
    fn sendable(&self) -> Result<Vec<String>, Error>;

    /// The compressed content of a batch.
    fn read(&self, batch_id: &str) -> Result<Vec<u8>, Error>;

    /// Deletes a batch that the server has confirmed.
    fn remove(&self, batch_id: &str) -> Result<(), Error>;
}

/// A [`Spool`] on the local disk.
pub struct DiskSpool {
    root: PathBuf,
    ready: PathBuf,
    batches: PathBuf,
    sync_directory: fn(&Path) -> Result<(), Error>,
}

impl DiskSpool {
    /// Uses the spool at `root`, which does not have to exist yet.
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            ready: root.join("ready"),
            batches: root.join("batches"),
            sync_directory,
        }
    }

    fn batch_file(&self, batch_id: &str, suffix: &str) -> PathBuf {
        self.batches.join(format!("{batch_id}{suffix}"))
    }

    /// Creates `batches/` with a mode that does not depend on the umask.
    fn ensure_batches_directory(&self) -> Result<(), Error> {
        match fs::create_dir(&self.batches) {
            Ok(()) => {
                fs::set_permissions(&self.batches, Permissions::from_mode(DIRECTORY_MODE))
                    .map_err(Error::spool("set the mode of", &self.batches))?;
                (self.sync_directory)(&self.root)
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(Error::spool("create", &self.batches)(error)),
        }
    }

    /// Puts the source list and then the compressed batch durably on disk.
    fn write_batch(&self, batch_id: &str, batch: &Batch) -> Result<(), Error> {
        let sources: String = batch
            .sources
            .iter()
            .flat_map(|name| [name.as_str(), "\n"])
            .collect();
        write_durably(
            &self.batch_file(batch_id, SOURCES_SUFFIX),
            sources.as_bytes(),
        )?;
        (self.sync_directory)(&self.batches)?;

        let temporary = self.batch_file(batch_id, TEMPORARY_SUFFIX);
        write_durably(&temporary, &batch.compressed)?;
        let sealed = self.batch_file(batch_id, BATCH_SUFFIX);
        fs::rename(&temporary, &sealed).map_err(Error::spool("rename a batch to", &sealed))?;
        (self.sync_directory)(&self.batches)
    }

    /// Reads and compresses chunks in memory, before anything about the batch is on disk.
    ///
    /// This settles which chunks the batch holds, so the source list written next names exactly
    /// those. Returns the batch, unless no chunk was readable, and why each other chunk was left out.
    fn assemble(&self, chunks: &[Chunk]) -> Result<(Option<Batch>, Vec<Error>), Error> {
        let mut content = Vec::new();
        let mut sources = Vec::new();
        let mut skipped = Vec::new();
        for chunk in chunks {
            let path = self.ready.join(&chunk.name);
            match fs::read(&path) {
                Ok(bytes) => {
                    append_chunk(&mut content, &bytes);
                    sources.push(chunk.name.clone());
                }
                Err(error) => skipped.push(Error::spool("read", &path)(error)),
            }
        }
        if sources.is_empty() {
            return Ok((None, skipped));
        }

        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        let compressed = encoder
            .write_all(&content)
            .and_then(|()| encoder.finish())
            .map_err(Error::spool("compress chunks from", &self.ready))?;
        let batch = Batch {
            sources,
            compressed,
        };
        Ok((Some(batch), skipped))
    }

    /// Deletes the source chunks. One that is already gone counts as deleted.
    ///
    /// When not even the first can be deleted, the batch is withdrawn, so that a spool with wrong
    /// permissions does not fill up with copies of the same chunks.
    fn delete_sources(&self, batch_id: &str, sources: &[String]) -> Result<(), Error> {
        for (index, name) in sources.iter().enumerate() {
            let path = self.ready.join(name);
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    if index == 0 {
                        self.withdraw(batch_id);
                    }
                    return Err(Error::spool("delete", &path)(error));
                }
            }
        }
        (self.sync_directory)(&self.ready)
    }

    /// Removes what was written for a batch whose chunks are all still in `ready/`.
    ///
    /// The source list goes last, and only once the batch is durably gone. A power cut must not bring
    /// back the batch without the list that keeps it from being sent.
    fn withdraw(&self, batch_id: &str) {
        let removed = [TEMPORARY_SUFFIX, BATCH_SUFFIX].iter().all(|suffix| {
            match fs::remove_file(self.batch_file(batch_id, suffix)) {
                Ok(()) => true,
                Err(error) => error.kind() == ErrorKind::NotFound,
            }
        });
        if removed && (self.sync_directory)(&self.batches).is_ok() {
            let _ = fs::remove_file(self.batch_file(batch_id, SOURCES_SUFFIX));
        }
    }
}

/// A batch in memory.
struct Batch {
    /// Names of the chunks it holds.
    sources: Vec<String>,
    compressed: Vec<u8>,
}

impl Spool for DiskSpool {
    fn waiting(&self) -> Result<Waiting, Error> {
        let mut chunks = Vec::new();
        let mut skipped = Vec::new();
        for name in file_names(&self.ready)? {
            if name.ends_with(CHUNK_SUFFIX) {
                let path = self.ready.join(&name);
                match file_size(&path) {
                    Ok(size) => chunks.push(Chunk { name, size }),
                    Err(error) => skipped.push(Error::spool("inspect", &path)(error)),
                }
            }
        }
        Ok(Waiting { chunks, skipped })
    }

    fn seal(&self, chunks: &[Chunk]) -> Result<Vec<Error>, Error> {
        let (batch, skipped) = self.assemble(chunks)?;
        let Some(batch) = batch else {
            return Ok(skipped);
        };

        self.ensure_batches_directory()?;
        let batch_id = Uuid::now_v7().to_string();

        if let Err(error) = self.write_batch(&batch_id, &batch) {
            self.withdraw(&batch_id);
            return Err(error);
        }
        self.delete_sources(&batch_id, &batch.sources)?;

        let sources = self.batch_file(&batch_id, SOURCES_SUFFIX);
        fs::remove_file(&sources).map_err(Error::spool("delete", &sources))?;
        Ok(skipped)
    }

    fn sendable(&self) -> Result<Vec<String>, Error> {
        let names = file_names(&self.batches)?;
        Ok(names
            .iter()
            .filter_map(|name| name.strip_suffix(BATCH_SUFFIX))
            .filter(|batch_id| !names.contains(&format!("{batch_id}{SOURCES_SUFFIX}")))
            .map(str::to_owned)
            .collect())
    }

    fn read(&self, batch_id: &str) -> Result<Vec<u8>, Error> {
        let path = self.batch_file(batch_id, BATCH_SUFFIX);
        fs::read(&path).map_err(Error::spool("read", &path))
    }

    fn remove(&self, batch_id: &str) -> Result<(), Error> {
        let path = self.batch_file(batch_id, BATCH_SUFFIX);
        fs::remove_file(&path).map_err(Error::spool("delete", &path))
    }
}

/// The names in a directory, in order. A missing directory is an empty one.
fn file_names(directory: &Path) -> Result<BTreeSet<String>, Error> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(error) => return Err(Error::spool("list", directory)(error)),
    };

    let mut names = BTreeSet::new();
    for entry in entries {
        let entry = entry.map_err(Error::spool("list", directory))?;
        if let Ok(name) = entry.file_name().into_string() {
            names.insert(name);
        }
    }
    Ok(names)
}

/// The size of a regular file. Anything else is refused, because reading a pipe could block forever.
fn file_size(path: &Path) -> io::Result<u64> {
    let metadata = fs::metadata(path)?;
    if metadata.is_file() {
        Ok(metadata.len())
    } else {
        Err(io::Error::other("not a regular file"))
    }
}

fn write_durably(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    File::create_new(path)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .map_err(Error::spool("write", path))
}

/// Makes renames and deletions in a directory survive a power cut.
fn sync_directory(directory: &Path) -> Result<(), Error> {
    File::open(directory)
        .and_then(|file| file.sync_all())
        .map_err(Error::spool("sync", directory))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use std::io::Read;

    use flate2::read::GzDecoder;
    use tempfile::TempDir;

    use super::*;

    const FIRST: &str = "01a2c14b-0000-7000-8000-000000000001.ndjson";
    const SECOND: &str = "01a2c14b-0000-7000-8000-000000000002.ndjson";

    fn fixture(name: &str) -> Vec<u8> {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/Formats/fixtures");
        fs::read(directory.join(name)).unwrap()
    }

    /// A spool as the beacon leaves it, with both fixture chunks waiting.
    fn spool_with_chunks() -> (TempDir, DiskSpool) {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("tmp")).unwrap();
        fs::create_dir(root.path().join("ready")).unwrap();
        fs::write(root.path().join("tmp/unfinished.ndjson"), "{").unwrap();
        fs::write(root.path().join("usage"), "ok").unwrap();
        fs::write(
            root.path().join("ready").join(SECOND),
            fixture("chunk-no-final-newline.ndjson"),
        )
        .unwrap();
        fs::write(
            root.path().join("ready").join(FIRST),
            fixture("chunk-requests.ndjson"),
        )
        .unwrap();
        let spool = DiskSpool::new(root.path());
        (root, spool)
    }

    fn names_in(root: &TempDir, directory: &str) -> Vec<String> {
        file_names(&root.path().join(directory))
            .unwrap()
            .into_iter()
            .collect()
    }

    #[test]
    fn a_missing_spool_has_nothing_to_do() {
        let root = tempfile::tempdir().unwrap();
        let spool = DiskSpool::new(&root.path().join("missing"));

        assert_eq!(spool.waiting().unwrap().chunks, []);
        assert_eq!(spool.sendable().unwrap(), [] as [std::string::String; 0]);
    }

    #[test]
    fn lists_waiting_chunks_in_name_order() {
        let (root, spool) = spool_with_chunks();
        fs::write(root.path().join("ready/.DS_Store"), "x").unwrap();

        let chunks = spool.waiting().unwrap().chunks;

        let names: Vec<_> = chunks.iter().map(|chunk| chunk.name.as_str()).collect();
        assert_eq!(names, [FIRST, SECOND]);
        assert_eq!(chunks[0].size, 722);
    }

    #[test]
    fn seals_chunks_into_one_sendable_batch() {
        let (root, spool) = spool_with_chunks();

        spool.seal(&spool.waiting().unwrap().chunks).unwrap();

        assert_eq!(names_in(&root, "ready"), [] as [std::string::String; 0]);
        let files = names_in(&root, "batches");
        assert_eq!(files.len(), 1);
        let batch_id = files[0].strip_suffix(".gz").unwrap();
        assert_eq!(
            Uuid::parse_str(batch_id).unwrap().get_version_num(),
            7,
            "batch id {batch_id}"
        );
        assert_eq!(spool.sendable().unwrap(), [batch_id]);

        let mut content = Vec::new();
        GzDecoder::new(spool.read(batch_id).unwrap().as_slice())
            .read_to_end(&mut content)
            .unwrap();
        assert_eq!(content, fixture("batch.ndjson"));

        assert_eq!(names_in(&root, "tmp"), ["unfinished.ndjson"]);
        assert_eq!(fs::read(root.path().join("usage")).unwrap(), b"ok");

        spool.remove(batch_id).unwrap();
        assert_eq!(names_in(&root, "batches"), [] as [std::string::String; 0]);
    }

    #[test]
    fn creates_the_batches_directory_for_the_shared_group() {
        let (root, spool) = spool_with_chunks();

        spool.seal(&spool.waiting().unwrap().chunks).unwrap();

        let mode = fs::metadata(root.path().join("batches"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, DIRECTORY_MODE);
    }

    #[test]
    fn a_batch_with_a_source_list_is_not_sendable() {
        let (root, spool) = spool_with_chunks();
        let batches = root.path().join("batches");
        fs::create_dir(&batches).unwrap();
        for name in ["a.gz", "a.sources", "b.gz", "c.gz.tmp", "d.sources"] {
            fs::write(batches.join(name), "").unwrap();
        }

        assert_eq!(spool.sendable().unwrap(), ["b"]);
    }

    fn failing_sync(path: &Path) -> Result<(), Error> {
        Err(Error::spool("sync", path)(io::Error::other("broken")))
    }

    fn failing_sync_of_ready(path: &Path) -> Result<(), Error> {
        if path.ends_with("ready") {
            failing_sync(path)
        } else {
            sync_directory(path)
        }
    }

    fn write_batch_of(spool: &DiskSpool, batch_id: &str, names: &[&str]) {
        let sources = names.iter().map(|&name| name.to_owned()).collect();
        let batch = Batch {
            sources,
            compressed: b"content".to_vec(),
        };
        spool.ensure_batches_directory().unwrap();
        spool.write_batch(batch_id, &batch).unwrap();
    }

    #[test]
    fn leaves_out_chunks_that_cannot_be_inspected() {
        let (root, spool) = spool_with_chunks();
        let ready = root.path().join("ready");
        fs::create_dir(ready.join("0-directory.ndjson")).unwrap();
        std::os::unix::fs::symlink("nowhere", ready.join("0-dangling.ndjson")).unwrap();

        let waiting = spool.waiting().unwrap();

        let names: Vec<_> = waiting.chunks.iter().map(|chunk| &chunk.name).collect();
        assert_eq!(names, [FIRST, SECOND]);
        assert_eq!(waiting.skipped.len(), 2);
    }

    /// A directory stands in for an unreadable file, because the tests may run as root.
    #[test]
    fn seals_the_readable_chunks_and_lists_only_those_as_sources() {
        let (root, mut spool) = spool_with_chunks();
        fs::create_dir(root.path().join("ready/0.ndjson")).unwrap();
        let mut chunks = spool.waiting().unwrap().chunks;
        chunks.insert(
            0,
            Chunk {
                name: "0.ndjson".to_owned(),
                size: 0,
            },
        );

        spool.sync_directory = failing_sync_of_ready;
        assert!(spool.seal(&chunks).is_err());

        let files = names_in(&root, "batches");
        assert_eq!(files.len(), 2, "{files:?}");
        let sources = fs::read_to_string(root.path().join("batches").join(&files[1])).unwrap();
        assert_eq!(sources, format!("{FIRST}\n{SECOND}\n"));
        let mut content = Vec::new();
        GzDecoder::new(File::open(root.path().join("batches").join(&files[0])).unwrap())
            .read_to_end(&mut content)
            .unwrap();
        assert_eq!(content, fixture("batch.ndjson"));
        assert_eq!(names_in(&root, "ready"), ["0.ndjson"]);
    }

    #[test]
    fn writes_no_batch_when_no_chunk_is_readable() {
        let (root, spool) = spool_with_chunks();
        let missing = [Chunk {
            name: "missing.ndjson".to_owned(),
            size: 0,
        }];

        assert_eq!(spool.seal(&missing).unwrap().len(), 1);

        assert_eq!(names_in(&root, "batches"), [] as [String; 0]);
        assert_eq!(names_in(&root, "ready"), [FIRST, SECOND]);
    }

    #[test]
    fn a_source_that_is_already_gone_counts_as_deleted() {
        let (root, spool) = spool_with_chunks();

        for sources in [["gone.ndjson", FIRST], [FIRST, SECOND]] {
            spool
                .delete_sources("batch", &sources.map(str::to_owned))
                .unwrap();
        }

        assert_eq!(names_in(&root, "ready"), [] as [String; 0]);
    }

    #[test]
    fn deletes_the_sources_after_a_missing_one_in_the_middle() {
        let (root, spool) = spool_with_chunks();

        spool
            .delete_sources("batch", &[FIRST, "gone.ndjson", SECOND].map(str::to_owned))
            .unwrap();

        assert_eq!(names_in(&root, "ready"), [] as [String; 0]);
    }

    #[test]
    fn withdraws_a_batch_whose_first_source_cannot_be_deleted() {
        let (root, spool) = spool_with_chunks();
        fs::create_dir(root.path().join("ready/0.ndjson")).unwrap();
        write_batch_of(&spool, "batch", &["0.ndjson", FIRST]);

        let sources = ["0.ndjson", FIRST].map(str::to_owned);
        assert!(spool.delete_sources("batch", &sources).is_err());

        assert_eq!(names_in(&root, "ready"), ["0.ndjson", FIRST, SECOND]);
        assert_eq!(names_in(&root, "batches"), [] as [String; 0]);
    }

    #[test]
    fn keeps_a_batch_whose_first_source_is_gone_and_second_cannot_be_deleted() {
        let (root, spool) = spool_with_chunks();
        fs::create_dir(root.path().join("ready/0.ndjson")).unwrap();
        write_batch_of(&spool, "batch", &["gone.ndjson", "0.ndjson"]);

        let sources = ["gone.ndjson", "0.ndjson"].map(str::to_owned);
        assert!(spool.delete_sources("batch", &sources).is_err());

        assert_eq!(names_in(&root, "batches"), ["batch.gz", "batch.sources"]);
    }

    #[test]
    fn withdrawing_keeps_the_source_list_until_the_batch_is_durably_gone() {
        let (root, mut spool) = spool_with_chunks();
        write_batch_of(&spool, "batch", &[FIRST]);

        spool.sync_directory = failing_sync;
        spool.withdraw("batch");

        assert_eq!(names_in(&root, "batches"), ["batch.sources"]);
    }
}
