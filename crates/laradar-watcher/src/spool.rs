use std::collections::BTreeSet;
use std::fs::{self, File, Permissions};
use std::io::{ErrorKind, Write};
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

/// The directory shared with `laradar-beacon`.
pub trait Spool {
    /// Complete chunks that are not in a batch yet, in name order.
    fn waiting(&self) -> Result<Vec<Chunk>, Error>;

    /// Turns chunks into one batch under a new id and deletes them.
    fn seal(&self, chunks: &[Chunk]) -> Result<(), Error>;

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
}

impl DiskSpool {
    /// Uses the spool at `root`, which does not have to exist yet.
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            ready: root.join("ready"),
            batches: root.join("batches"),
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
                sync_directory(&self.root)
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(Error::spool("create", &self.batches)(error)),
        }
    }

    /// Puts the source list and then the compressed batch durably on disk.
    fn write_batch(&self, batch_id: &str, chunks: &[Chunk]) -> Result<(), Error> {
        let sources: String = chunks
            .iter()
            .flat_map(|chunk| [chunk.name.as_str(), "\n"])
            .collect();
        write_durably(
            &self.batch_file(batch_id, SOURCES_SUFFIX),
            sources.as_bytes(),
        )?;
        sync_directory(&self.batches)?;

        let temporary = self.batch_file(batch_id, TEMPORARY_SUFFIX);
        write_durably(&temporary, &self.compress(chunks)?)?;
        let batch = self.batch_file(batch_id, BATCH_SUFFIX);
        fs::rename(&temporary, &batch).map_err(Error::spool("rename a batch to", &batch))?;
        sync_directory(&self.batches)
    }

    fn compress(&self, chunks: &[Chunk]) -> Result<Vec<u8>, Error> {
        let mut content = Vec::new();
        for chunk in chunks {
            let path = self.ready.join(&chunk.name);
            let bytes = fs::read(&path).map_err(Error::spool("read", &path))?;
            append_chunk(&mut content, &bytes);
        }

        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(&content)
            .and_then(|()| encoder.finish())
            .map_err(Error::spool("compress chunks from", &self.ready))
    }

    /// Deletes the source chunks. When not even the first can be deleted, the batch is withdrawn, so
    /// that a spool with wrong permissions does not fill up with copies of the same chunks.
    fn delete_sources(&self, batch_id: &str, chunks: &[Chunk]) -> Result<(), Error> {
        for (index, chunk) in chunks.iter().enumerate() {
            let path = self.ready.join(&chunk.name);
            if let Err(error) = fs::remove_file(&path) {
                if index == 0 {
                    self.withdraw(batch_id);
                }
                return Err(Error::spool("delete", &path)(error));
            }
        }
        sync_directory(&self.ready)
    }

    /// Removes what was written for a batch whose chunks are all still in `ready/`.
    ///
    /// The source list goes last, and only once the batch is gone: while it exists, the batch cannot
    /// be sent.
    fn withdraw(&self, batch_id: &str) {
        let removed = [TEMPORARY_SUFFIX, BATCH_SUFFIX].iter().all(|suffix| {
            match fs::remove_file(self.batch_file(batch_id, suffix)) {
                Ok(()) => true,
                Err(error) => error.kind() == ErrorKind::NotFound,
            }
        });
        if removed {
            let _ = fs::remove_file(self.batch_file(batch_id, SOURCES_SUFFIX));
        }
    }
}

impl Spool for DiskSpool {
    fn waiting(&self) -> Result<Vec<Chunk>, Error> {
        let mut chunks = Vec::new();
        for name in file_names(&self.ready)? {
            if name.ends_with(CHUNK_SUFFIX) {
                let path = self.ready.join(&name);
                let metadata = fs::metadata(&path).map_err(Error::spool("inspect", &path))?;
                chunks.push(Chunk {
                    name,
                    size: metadata.len(),
                });
            }
        }
        Ok(chunks)
    }

    fn seal(&self, chunks: &[Chunk]) -> Result<(), Error> {
        self.ensure_batches_directory()?;
        let batch_id = Uuid::now_v7().to_string();

        if let Err(error) = self.write_batch(&batch_id, chunks) {
            self.withdraw(&batch_id);
            return Err(error);
        }
        self.delete_sources(&batch_id, chunks)?;

        let sources = self.batch_file(&batch_id, SOURCES_SUFFIX);
        fs::remove_file(&sources).map_err(Error::spool("delete", &sources))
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

        assert_eq!(spool.waiting().unwrap(), []);
        assert_eq!(spool.sendable().unwrap(), [] as [std::string::String; 0]);
    }

    #[test]
    fn lists_waiting_chunks_in_name_order() {
        let (root, spool) = spool_with_chunks();
        fs::write(root.path().join("ready/.DS_Store"), "x").unwrap();

        let chunks = spool.waiting().unwrap();

        let names: Vec<_> = chunks.iter().map(|chunk| chunk.name.as_str()).collect();
        assert_eq!(names, [FIRST, SECOND]);
        assert_eq!(chunks[0].size, 722);
    }

    #[test]
    fn seals_chunks_into_one_sendable_batch() {
        let (root, spool) = spool_with_chunks();

        spool.seal(&spool.waiting().unwrap()).unwrap();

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

        spool.seal(&spool.waiting().unwrap()).unwrap();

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

    #[test]
    fn a_failed_seal_keeps_the_chunks_and_leaves_no_batch() {
        let (root, spool) = spool_with_chunks();
        let mut unreadable = spool.waiting().unwrap();
        unreadable[1].name = "missing.ndjson".to_owned();
        assert!(spool.seal(&unreadable).is_err());

        fs::create_dir(root.path().join("ready/directory.ndjson")).unwrap();
        let ready_before = names_in(&root, "ready");
        let undeletable = [Chunk {
            name: "directory.ndjson".to_owned(),
            size: 0,
        }];
        spool
            .write_batch("undeletable", &spool.waiting().unwrap()[..2])
            .unwrap();
        assert!(spool.delete_sources("undeletable", &undeletable).is_err());

        assert_eq!(names_in(&root, "ready"), ready_before);
        assert_eq!(names_in(&root, "batches"), [] as [std::string::String; 0]);
    }
}
