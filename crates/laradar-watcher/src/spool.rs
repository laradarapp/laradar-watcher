use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::write::GzEncoder;
use uuid::Uuid;
use watcher_core::{BATCH_SUFFIX, Chunk, Recovery, SOURCES_SUFFIX, append_chunk, plan_recovery};

use crate::disk::Disk;
use crate::error::Error;
use crate::lock::SpoolLock;

/// Ends the name of a complete chunk in `ready/`.
pub const CHUNK_SUFFIX: &str = ".ndjson";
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

/// Whether this watcher may use the spool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claim {
    /// It is locked, and was all along.
    Held,
    /// It was locked just now. Another watcher may have used it since the last claim, so anything known
    /// about its files is out of date.
    Renewed,
    /// There is no directory at this path yet, or no longer.
    Missing(PathBuf),
}

/// The directory shared with `laradar-beacon`.
pub trait Spool {
    /// Makes sure that no other watcher uses the spool. Fails when one does.
    ///
    /// Call it before every step that uses the spool. The lock file or the whole spool can be deleted or
    /// replaced while the watcher runs, and another watcher can then start.
    fn claim(&self) -> Result<Claim, Error>;

    /// Settles every batch whose sealing was interrupted, and returns why any could not be.
    ///
    /// Chunks may only be sealed when nothing is returned. Otherwise some may be in a batch already.
    fn recover(&self) -> Vec<Error>;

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
pub struct DiskSpool<D> {
    root: PathBuf,
    ready: PathBuf,
    batches: PathBuf,
    disk: D,
    lock: RefCell<Option<SpoolLock>>,
    /// Whether this process has made sure that `batches/` is durable.
    batches_durable: Cell<bool>,
}

impl<D: Disk> DiskSpool<D> {
    /// Uses the spool at `root`, which does not have to exist yet.
    pub fn new(root: &Path, disk: D) -> Self {
        Self {
            root: root.to_owned(),
            ready: root.join("ready"),
            batches: root.join("batches"),
            disk,
            lock: RefCell::default(),
            batches_durable: Cell::new(false),
        }
    }

    fn batch_file(&self, batch_id: &str, suffix: &str) -> PathBuf {
        self.batches.join(format!("{batch_id}{suffix}"))
    }

    fn sync(&self, directory: &Path) -> Result<(), Error> {
        self.disk
            .sync_directory(directory)
            .map_err(Error::spool("sync", directory))
    }

    fn write(&self, path: &Path, bytes: &[u8]) -> Result<(), Error> {
        self.disk
            .write_durably(path, bytes)
            .map_err(Error::spool("write", path))
    }

    /// Deletes a file. One that is already gone counts as deleted.
    fn delete(&self, path: &Path) -> Result<(), Error> {
        match self.disk.delete_file(path) {
            Err(error) if error.kind() != ErrorKind::NotFound => {
                Err(Error::spool("delete", path)(error))
            }
            _ => Ok(()),
        }
    }

    /// Creates `batches/`, with a mode that does not depend on the umask, and makes it durable.
    ///
    /// A directory that exists already may have been left by a process that was stopped before it got
    /// that far, so each process repeats the work once for it.
    fn ensure_batches_directory(&self) -> Result<(), Error> {
        let created = self.disk.create_directory(&self.batches);
        let existed = matches!(&created, Err(error) if error.kind() == ErrorKind::AlreadyExists);
        if existed && self.batches_durable.get() {
            return Ok(());
        }
        self.batches_durable.set(false);
        if !existed {
            created.map_err(Error::spool("create", &self.batches))?;
        }

        self.set_batches_mode()
            .map_err(Error::spool("set the mode of", &self.batches))?;
        self.sync(&self.root)?;
        self.batches_durable.set(true);
        Ok(())
    }

    /// Being refused is fine: the directory then belongs to another user, who has to set its mode.
    fn set_batches_mode(&self) -> io::Result<()> {
        let mode = fs::metadata(&self.batches)?.permissions().mode() & 0o7777;
        if mode == DIRECTORY_MODE {
            return Ok(());
        }
        match self.disk.set_mode(&self.batches, DIRECTORY_MODE) {
            Err(error) if error.kind() == ErrorKind::PermissionDenied => Ok(()),
            result => result,
        }
    }

    /// Puts the source list and then the compressed batch durably on disk.
    ///
    /// The lock is checked right before the rename, which commits to this batch. Another watcher can only
    /// have started before the check, and then the rename must not happen, or after it. In that case its
    /// recovery either finds the batch and finishes it under this id, or deletes the temporary file
    /// first, and the rename fails.
    fn write_batch(&self, batch_id: &str, batch: &Batch) -> Result<(), Error> {
        let sources: String = batch
            .sources
            .iter()
            .flat_map(|name| [name.as_str(), "\n"])
            .collect();
        self.write(
            &self.batch_file(batch_id, SOURCES_SUFFIX),
            sources.as_bytes(),
        )?;
        self.sync(&self.batches)?;

        let temporary = self.batch_file(batch_id, TEMPORARY_SUFFIX);
        self.write(&temporary, &batch.compressed)?;
        let sealed = self.batch_file(batch_id, BATCH_SUFFIX);
        if !self.is_locked()? {
            return Err(Error::LockLost(self.root.clone()));
        }
        self.disk
            .rename(&temporary, &sealed)
            .map_err(Error::spool("rename a batch to", &sealed))?;
        self.sync(&self.batches)
    }

    fn is_locked(&self) -> Result<bool, Error> {
        self.lock
            .borrow()
            .as_ref()
            .map_or(Ok(false), SpoolLock::is_current)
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

    /// Deletes the source chunks of a durable batch and then its source list, so that it may be sent.
    fn finish<'a>(
        &self,
        batch_id: &str,
        sources: impl Iterator<Item = &'a str>,
    ) -> Result<(), Error> {
        for name in sources {
            self.delete(&self.ready.join(name))?;
        }
        self.sync(&self.ready)?;
        self.delete(&self.batch_file(batch_id, SOURCES_SUFFIX))
    }

    /// Finishes an interrupted batch. Its rename may not be durable yet, so that comes first.
    ///
    /// It is never withdrawn, even when no chunk can be deleted. After a power cut a later chunk may be
    /// gone already, and the batch is then the only copy.
    fn finish_interrupted(&self, batch_id: &str) -> Result<(), Error> {
        self.sync(&self.batches)?;
        let path = self.batch_file(batch_id, SOURCES_SUFFIX);
        let sources = fs::read_to_string(&path).map_err(Error::spool("read", &path))?;
        self.finish(batch_id, sources.lines())
    }

    /// Withdraws a batch that is being sealed and whose chunks are all still in `ready/`.
    ///
    /// Without the lock it does nothing, because another watcher may have finished the batch, which is
    /// then the only copy.
    fn withdraw(&self, batch_id: &str) -> Result<(), Error> {
        if !self.is_locked()? {
            return Ok(());
        }
        self.delete(&self.batch_file(batch_id, TEMPORARY_SUFFIX))?;
        self.delete(&self.batch_file(batch_id, BATCH_SUFFIX))?;
        self.forget(batch_id)
    }

    /// Undoes an interrupted batch that had no batch file when `batches/` was listed.
    ///
    /// A watcher that has just lost its lock may still rename the temporary file. Without that file it
    /// cannot, so only then does looking for the batch file settle the question. If there is one after
    /// all, chunks may be gone already, and the batch is finished.
    fn undo_interrupted(&self, batch_id: &str) -> Result<(), Error> {
        self.delete(&self.batch_file(batch_id, TEMPORARY_SUFFIX))?;
        let sealed = self.batch_file(batch_id, BATCH_SUFFIX);
        if sealed
            .try_exists()
            .map_err(Error::spool("inspect", &sealed))?
        {
            self.finish_interrupted(batch_id)
        } else {
            self.forget(batch_id)
        }
    }

    /// Deletes the source list of a batch whose other files were deleted.
    ///
    /// The source list goes last, and only once the batch is durably gone. A power cut must not bring
    /// back the batch without the list that keeps it from being sent.
    fn forget(&self, batch_id: &str) -> Result<(), Error> {
        self.sync(&self.batches)?;
        self.delete(&self.batch_file(batch_id, SOURCES_SUFFIX))
    }
}

/// A batch in memory.
struct Batch {
    /// Names of the chunks it holds.
    sources: Vec<String>,
    compressed: Vec<u8>,
}

impl<D: Disk> Spool for DiskSpool<D> {
    fn claim(&self) -> Result<Claim, Error> {
        if self.is_locked()? {
            return Ok(Claim::Held);
        }

        self.batches_durable.set(false);
        let lock = SpoolLock::acquire(&self.root)?;
        let claim = if lock.is_some() {
            Claim::Renewed
        } else {
            Claim::Missing(self.root.clone())
        };
        self.lock.replace(lock);
        Ok(claim)
    }

    fn recover(&self) -> Vec<Error> {
        let names = match file_names(&self.batches) {
            Ok(names) => names,
            Err(error) => return vec![error],
        };
        plan_recovery(&names)
            .iter()
            .filter_map(|(batch_id, recovery)| {
                match recovery {
                    Recovery::Undo => self.undo_interrupted(batch_id),
                    Recovery::Finish => self.finish_interrupted(batch_id),
                }
                .err()
            })
            .collect()
    }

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

    /// Withdraws the batch when it cannot be written, or when not even its first chunk can be deleted.
    /// Otherwise a spool with wrong permissions would fill up with copies of the same chunks. After any
    /// other failure, and when withdrawing fails, [`Spool::recover`] settles the batch.
    ///
    /// Some filesystems report an error although they deleted the file. The batch is then the only copy,
    /// so it is withdrawn only when the first chunk is seen to be there.
    fn seal(&self, chunks: &[Chunk]) -> Result<Vec<Error>, Error> {
        let (batch, skipped) = self.assemble(chunks)?;
        let Some(batch) = batch else {
            return Ok(skipped);
        };

        self.ensure_batches_directory()?;
        let batch_id = Uuid::now_v7().to_string();
        let mut sources = batch.sources.iter().map(String::as_str);

        if let Err(error) = self.write_batch(&batch_id, &batch) {
            let _ = self.withdraw(&batch_id);
            return Err(error);
        }
        if let Some(first) = sources.next().map(|name| self.ready.join(name))
            && let Err(error) = self.delete(&first)
        {
            if fs::symlink_metadata(&first).is_ok() {
                let _ = self.withdraw(&batch_id);
            }
            return Err(error);
        }

        self.finish(&batch_id, sources)?;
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
        self.delete(&path)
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
pub fn file_size(path: &Path) -> io::Result<u64> {
    let metadata = fs::metadata(path)?;
    if metadata.is_file() {
        Ok(metadata.len())
    } else {
        Err(io::Error::other("not a regular file"))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use std::fs::File;
    use std::io::Read;

    use flate2::read::GzDecoder;
    use tempfile::TempDir;

    use super::*;
    use crate::disk::{Effect, FakeDisk, Fault, SystemDisk};

    const FIRST: &str = "01a2c14b-0000-7000-8000-000000000001.ndjson";
    const SECOND: &str = "01a2c14b-0000-7000-8000-000000000002.ndjson";

    fn fixture(name: &str) -> Vec<u8> {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/Formats/fixtures");
        fs::read(directory.join(name)).unwrap()
    }

    /// A spool as the beacon leaves it, with both fixture chunks waiting.
    fn spool_with_chunks() -> (TempDir, DiskSpool<SystemDisk>) {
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
        let spool = DiskSpool::new(root.path(), SystemDisk);
        spool.claim().unwrap();
        (root, spool)
    }

    /// The same, on a disk that refuses to delete or sync the given path of the spool.
    fn spool_refusing(path: &str) -> (TempDir, DiskSpool<FakeDisk>) {
        let (root, unlocked) = spool_with_chunks();
        drop(unlocked);
        let disk = FakeDisk::new(root.path());
        disk.refuse(&root.path().join(path));
        let spool = DiskSpool::new(root.path(), disk);
        spool.claim().unwrap();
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
        let spool = DiskSpool::new(&root.path().join("missing"), SystemDisk);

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

    /// Leaves a complete batch on disk with its source list, as if the watcher had been stopped there.
    fn interrupt_batch(root: &TempDir, names: &[&str]) {
        let batches = root.path().join("batches");
        fs::create_dir(&batches).unwrap();
        fs::write(batches.join("batch.gz"), "content").unwrap();
        fs::write(batches.join("batch.sources"), names.join("\n") + "\n").unwrap();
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
        let (root, spool) = spool_refusing("ready");
        fs::create_dir(root.path().join("ready/0.ndjson")).unwrap();
        let mut chunks = spool.waiting().unwrap().chunks;
        chunks.insert(
            0,
            Chunk {
                name: "0.ndjson".to_owned(),
                size: 0,
            },
        );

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
    fn gives_an_existing_batches_directory_the_shared_mode() {
        let (root, spool) = spool_with_chunks();
        let batches = root.path().join("batches");
        fs::create_dir(&batches).unwrap();
        fs::set_permissions(&batches, fs::Permissions::from_mode(0o700)).unwrap();

        spool.seal(&spool.waiting().unwrap().chunks).unwrap();

        let mode = fs::metadata(&batches).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, DIRECTORY_MODE);
    }

    #[test]
    fn makes_a_batches_directory_durable_again_when_it_was_removed() {
        let (root, spool) = spool_refusing("nothing");
        let first = Chunk {
            name: FIRST.to_owned(),
            size: 0,
        };
        spool.seal(&[first]).unwrap();
        fs::remove_dir_all(root.path().join("batches")).unwrap();

        spool.seal(&spool.waiting().unwrap().chunks).unwrap();

        let mode = fs::metadata(root.path().join("batches"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, DIRECTORY_MODE);
        assert_eq!(names_in(&root, "ready"), [] as [String; 0]);
    }

    #[test]
    fn makes_a_batches_directory_durable_whose_creation_reported_an_error() {
        let (root, spool) = spool_refusing("nothing");
        let chunks = spool.waiting().unwrap().chunks;
        spool.seal(&chunks[..1]).unwrap();
        fs::remove_dir_all(root.path().join("batches")).unwrap();
        spool.disk.restart(Fault::Once {
            after: 0,
            effect: Effect::Full,
        });

        assert!(spool.seal(&chunks[1..]).is_err());
        spool.seal(&chunks[1..]).unwrap();

        assert_eq!(names_in(&root, "ready"), [] as [String; 0]);
    }

    #[test]
    fn finishes_a_batch_whose_sources_are_partly_gone() {
        let (root, spool) = spool_with_chunks();
        interrupt_batch(&root, &["gone.ndjson", FIRST, "also-gone.ndjson"]);

        assert_eq!(spool.recover().len(), 0);

        assert_eq!(names_in(&root, "ready"), [SECOND]);
        assert_eq!(spool.sendable().unwrap(), ["batch"]);
    }

    #[test]
    fn withdraws_a_new_batch_whose_first_source_cannot_be_deleted() {
        let (root, spool) = spool_refusing(&format!("ready/{FIRST}"));

        assert!(spool.seal(&spool.waiting().unwrap().chunks).is_err());

        assert_eq!(names_in(&root, "ready"), [FIRST, SECOND]);
        assert_eq!(names_in(&root, "batches"), [] as [String; 0]);
    }

    #[test]
    fn keeps_a_new_batch_whose_second_source_cannot_be_deleted() {
        let (root, spool) = spool_refusing(&format!("ready/{SECOND}"));

        assert!(spool.seal(&spool.waiting().unwrap().chunks).is_err());

        assert_eq!(names_in(&root, "ready"), [SECOND]);
        assert_eq!(names_in(&root, "batches").len(), 2);
        assert_eq!(spool.sendable().unwrap(), [] as [String; 0]);
    }

    /// After a power cut the second chunk can be gone while the first is back.
    #[test]
    fn recovery_keeps_a_batch_whose_first_source_cannot_be_deleted() {
        let (root, spool) = spool_refusing(&format!("ready/{FIRST}"));
        fs::remove_file(root.path().join("ready").join(SECOND)).unwrap();
        interrupt_batch(&root, &[FIRST, SECOND]);

        assert_eq!(spool.recover().len(), 1);

        assert_eq!(names_in(&root, "ready"), [FIRST]);
        assert_eq!(names_in(&root, "batches"), ["batch.gz", "batch.sources"]);
        assert_eq!(spool.sendable().unwrap(), [] as [String; 0]);
    }

    #[test]
    fn withdrawing_keeps_the_source_list_until_the_batch_is_durably_gone() {
        let (root, spool) = spool_refusing("batches");
        interrupt_batch(&root, &[FIRST]);

        assert!(spool.withdraw("batch").is_err());

        assert_eq!(names_in(&root, "batches"), ["batch.sources"]);
    }

    #[test]
    fn claims_a_spool_again_that_was_replaced() {
        let (root, spool) = spool_with_chunks();
        let path = root.path().to_owned();
        assert_eq!(spool.claim().unwrap(), Claim::Held);

        fs::remove_file(path.join("watcher.lock")).unwrap();
        assert_eq!(spool.claim().unwrap(), Claim::Renewed);
        assert_eq!(spool.claim().unwrap(), Claim::Held);

        fs::remove_dir_all(&path).unwrap();
        assert_eq!(spool.claim().unwrap(), Claim::Missing(path.clone()));
        assert!(!path.exists());

        fs::create_dir(&path).unwrap();
        let other = DiskSpool::new(&path, SystemDisk);
        assert_eq!(other.claim().unwrap(), Claim::Renewed);
        assert!(matches!(spool.claim(), Err(Error::SpoolInUse(_))));
    }

    #[test]
    fn does_not_commit_to_a_batch_after_the_lock_was_lost() {
        let (root, spool) = spool_with_chunks();
        fs::remove_file(root.path().join("watcher.lock")).unwrap();

        let error = spool.seal(&spool.waiting().unwrap().chunks).unwrap_err();

        assert!(matches!(error, Error::LockLost(_)), "{error}");
        assert_eq!(names_in(&root, "ready"), [FIRST, SECOND]);
        assert_eq!(names_in(&root, "batches").len(), 2, "left for recovery");
        assert_eq!(spool.sendable().unwrap(), [] as [String; 0]);

        spool.claim().unwrap();
        assert_eq!(spool.recover().len(), 0);
        assert_eq!(names_in(&root, "ready"), [FIRST, SECOND]);
        assert_eq!(names_in(&root, "batches"), [] as [String; 0]);
    }

    #[test]
    fn finishes_a_batch_that_appears_while_it_is_being_undone() {
        let (root, spool) = spool_with_chunks();
        interrupt_batch(&root, &[FIRST]);

        spool.undo_interrupted("batch").unwrap();

        assert_eq!(names_in(&root, "batches"), ["batch.gz"]);
        assert_eq!(names_in(&root, "ready"), [SECOND]);
    }

    /// The new `batches/` was made by another process, which may not have synced the directory.
    #[test]
    fn makes_the_batches_directory_of_a_replaced_spool_durable() {
        let (root, spool) = spool_refusing("nothing");
        let chunks = spool.waiting().unwrap().chunks;
        spool.seal(&chunks[..1]).unwrap();
        fs::remove_file(root.path().join("watcher.lock")).unwrap();
        let batches = root.path().join("batches");
        fs::set_permissions(&batches, fs::Permissions::from_mode(0o700)).unwrap();

        spool.claim().unwrap();
        spool.seal(&chunks[1..]).unwrap();

        let mode = fs::metadata(&batches).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, DIRECTORY_MODE);
    }
}
