use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::write::GzEncoder;
use uuid::Uuid;
use watcher_core::{
    BATCH_SUFFIX, CHUNK_SUFFIX, Chunk, MAX_BATCH_BYTES, MAX_CHUNK_BYTES, Recovery, SOURCES_SUFFIX,
    append_chunk, is_chunk_name, plan_recovery, read_source_list,
};

use crate::disk::Disk;
use crate::error::Error;
use crate::file::{self, NOT_A_FILE, Refusal, is_something_else};
use crate::lock::SpoolLock;

const TEMPORARY_SUFFIX: &str = ".gz.tmp";

/// Lets the monitored app's users and the watcher share `batches/` through a common group, and nobody else
/// in.
const DIRECTORY_MODE: u32 = 0o2770;

/// The same for a spool that users outside the group write to. The app counts the files in `batches/` as one of
/// them, or its limits would not see what waits there.
const OPEN_DIRECTORY_MODE: u32 = 0o2775;

/// What a mode allows users outside the group, and the part of it that lets them write.
const OTHERS: u32 = 0o007;
const OTHERS_WRITE: u32 = 0o002;

/// What a mode allows the group.
const GROUP: u32 = 0o070;

/// The largest batch file. The server refuses a larger body, and 8 MB of records never compress to more.
const MAX_BATCH_FILE_BYTES: u64 = 9 * 1024 * 1024;

/// The largest source list, several times what the names of a batch of the smallest records take.
const MAX_SOURCES_BYTES: u64 = 16 * 1024 * 1024;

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
    /// Chunks may only be sealed when nothing but notices is returned. Otherwise some may be in a batch
    /// already. A notice is about what this watcher did not write, or about a batch that is never sent.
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
    /// Whether this process has closed the directories of the spool to users outside the group.
    is_closed: Cell<bool>,
    /// When the newest batch was made whose source list may not be read, in milliseconds. Chunks from before
    /// may be in it.
    unknown_until: Cell<Option<u128>>,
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
            is_closed: Cell::new(false),
            unknown_until: Cell::new(None),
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

    /// Deletes a file. One that is already gone counts as deleted. A directory in its place is left alone.
    fn delete(&self, path: &Path) -> Result<(), Error> {
        match self.disk.delete_file(path) {
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(_) if is_directory(path) => Err(left_alone(path, NOT_A_FILE)),
            result => result.map_err(Error::spool("delete", path)),
        }
    }

    /// Deletes a chunk that a batch holds. It is gone as well when there is a directory in its place, which
    /// can never be sealed again.
    fn delete_chunk(&self, name: &str) -> Result<(), Error> {
        match self.delete(&self.ready.join(name)) {
            Err(Error::LeftAlone { .. }) => Ok(()),
            result => result,
        }
    }

    fn directories(&self) -> [PathBuf; 4] {
        [
            self.root.clone(),
            self.root.join("tmp"),
            self.ready.clone(),
            self.batches.clone(),
        ]
    }

    /// Whether users outside the group can write to any directory of the spool. The app may then run as one of
    /// them, and needs the other directories as they are to get there. It does not matter whether a directory
    /// is reached through a link. One that cannot be inspected may be such a directory.
    fn is_open_to_all(&self) -> bool {
        self.directories()
            .iter()
            .any(|path| match fs::metadata(path) {
                Ok(found) => found.is_dir() && found.permissions().mode() & OTHERS_WRITE != 0,
                Err(error) => error.kind() != ErrorKind::NotFound,
            })
    }

    /// Takes from users outside the group what older versions let them do in the directories of the spool.
    /// Returns what could not be corrected.
    ///
    /// It changes all of them or none: see [`Self::is_open_to_all`]. Being refused is fine: the directory then
    /// belongs to another user, who has to do it.
    fn close(&self) -> Vec<Error> {
        if self.is_closed.replace(true) {
            return Vec::new();
        }
        if self.is_open_to_all() {
            return vec![Error::OpenToAll(self.root.clone())];
        }
        self.directories()
            .iter()
            .filter_map(|path| {
                let found = fs::symlink_metadata(path).ok()?;
                let mode = found.permissions().mode() & 0o7777;
                if !found.is_dir() || mode & OTHERS == 0 {
                    return None;
                }
                self.set_mode(path, mode & !OTHERS).err()
            })
            .collect()
    }

    /// Being refused is fine: the directory then belongs to another user, who has to set its mode.
    fn set_mode(&self, directory: &Path, mode: u32) -> Result<(), Error> {
        match self.disk.set_mode(directory, mode) {
            Err(error) if error.kind() == ErrorKind::PermissionDenied => Ok(()),
            result => result.map_err(Error::spool("set the mode of", directory)),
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

        self.set_batches_mode(existed)?;
        self.sync(&self.root)?;
        self.batches_durable.set(true);
        Ok(())
    }

    /// Where `batches/` is a link, whoever made it has to set the mode of what it leads to.
    ///
    /// In a spool that everybody can write to, one that exists stays as it is, unless the group has no access at
    /// all: then a watcher was stopped before it set the mode.
    fn set_batches_mode(&self, existed: bool) -> Result<(), Error> {
        let found =
            fs::symlink_metadata(&self.batches).map_err(Error::spool("inspect", &self.batches))?;
        let mode = found.permissions().mode() & 0o7777;
        let is_open = self.is_open_to_all();
        let wanted = if is_open {
            OPEN_DIRECTORY_MODE
        } else {
            DIRECTORY_MODE
        };
        if mode == wanted || !found.is_dir() || is_open && existed && mode & GROUP != 0 {
            return Ok(());
        }
        self.set_mode(&self.batches, wanted)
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
    /// those. Returns the batch, unless no chunk was readable, and why each other chunk was left out. Chunks
    /// that have grown since they were listed, so that the batch would be too large, wait for the next one.
    fn assemble(&self, chunks: &[Chunk]) -> Result<(Option<Batch>, Vec<Error>), Error> {
        let mut content = Vec::new();
        let mut sources = Vec::new();
        let mut skipped = Vec::new();
        for chunk in chunks {
            let path = self.ready.join(&chunk.name);
            match file::read(&path, MAX_CHUNK_BYTES) {
                Ok(bytes) => {
                    if (content.len() + bytes.len()) as u64 >= MAX_BATCH_BYTES {
                        break;
                    }
                    append_chunk(&mut content, &bytes);
                    sources.push(chunk.name.clone());
                }
                Err(refusal) => skipped.push(refused(&path, refusal)),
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
            self.delete_chunk(name)?;
        }
        self.sync(&self.ready)?;
        self.delete(&self.batch_file(batch_id, SOURCES_SUFFIX))
    }

    /// Finishes an interrupted batch. Its rename may not be durable yet, so that comes first.
    ///
    /// It is never withdrawn, even when no chunk can be deleted. After a power cut a later chunk may be
    /// gone already, and the batch is then the only copy.
    ///
    /// A list that the watcher did not write, or that is damaged, does not say which chunks the batch holds.
    /// The batch then stays as it is, and with the list beside it, it is never sent: its chunks may still be
    /// waiting, and are sealed into another batch. The same goes for a batch file that is none, because its
    /// chunks would be deleted without being in a batch.
    fn finish_interrupted(&self, batch_id: &str) -> Result<(), Error> {
        self.sync(&self.batches)?;
        let sealed = self.batch_file(batch_id, BATCH_SUFFIX);
        let found = fs::symlink_metadata(&sealed).map_err(Error::spool("inspect", &sealed))?;
        if !found.is_file() {
            return Err(left_alone(&sealed, NOT_A_FILE));
        }
        if found.len() > MAX_BATCH_FILE_BYTES {
            return Err(left_alone(&sealed, TOO_LARGE));
        }

        let path = self.batch_file(batch_id, SOURCES_SUFFIX);
        let bytes = file::read(&path, MAX_SOURCES_BYTES)
            .map_err(|refusal| sources_refused(&path, refusal))?;
        let sources = str::from_utf8(&bytes)
            .ok()
            .and_then(read_source_list)
            .ok_or_else(|| left_alone(&path, NOT_A_LIST))?;
        self.finish(batch_id, sources.into_iter())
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
        let sources = self.batch_file(batch_id, SOURCES_SUFFIX);
        if is_something_else(&sources) {
            return Err(left_alone(&sources, NOT_A_FILE));
        }
        self.delete(&self.batch_file(batch_id, TEMPORARY_SUFFIX))?;
        let sealed = self.batch_file(batch_id, BATCH_SUFFIX);
        match fs::symlink_metadata(&sealed) {
            Ok(_) => self.finish_interrupted(batch_id),
            Err(error) if error.kind() == ErrorKind::NotFound => self.forget(batch_id),
            Err(error) => Err(Error::spool("inspect", &sealed)(error)),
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
        self.is_closed.set(false);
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
        self.unknown_until.set(None);
        let mut problems = self.close();
        let names = match file_names(&self.batches) {
            Ok(names) => names,
            Err(error) => {
                problems.push(error);
                return problems;
            }
        };
        problems.extend(
            plan_recovery(&names)
                .iter()
                .filter_map(|(batch_id, recovery)| {
                    let error = match recovery {
                        Recovery::Undo => self.undo_interrupted(batch_id),
                        Recovery::Finish => self.finish_interrupted(batch_id),
                    }
                    .err()?;
                    if matches!(error, Error::UnreadableSources(_)) {
                        let unknown_until = self.unknown_until.get().max(made_at(batch_id));
                        self.unknown_until.set(unknown_until);
                    }
                    Some(error)
                }),
        );
        problems
    }

    /// Leaves out chunks that may be in a batch whose source list may not be read. Once it may, that batch is
    /// finished and sent, and they would arrive twice.
    fn waiting(&self) -> Result<Waiting, Error> {
        let unknown_until = self.unknown_until.get();
        let mut chunks = Vec::new();
        let mut skipped = Vec::new();
        for name in file_names(&self.ready)? {
            if let Some(id) = name.strip_suffix(CHUNK_SUFFIX) {
                if unknown_until.is_some() && made_at(id) <= unknown_until {
                    continue;
                }
                let path = self.ready.join(&name);
                match inspect_chunk(&path, &name) {
                    Ok(size) => chunks.push(Chunk { name, size }),
                    Err(error) => skipped.push(error),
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
        if let Some(first) = sources.next()
            && let Err(error) = self.delete_chunk(first)
        {
            if fs::symlink_metadata(self.ready.join(first)).is_ok() {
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
        file::read(&path, MAX_BATCH_FILE_BYTES).map_err(|refusal| refused(&path, refusal))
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

/// What is wrong with a file that is left alone.
const TOO_LARGE: &str = "larger than such a file can be";
const NOT_A_LIST: &str = "not a list of chunks, so its batch is not sent";
const NOT_A_NAME: &str = "its name is not that of a chunk";

fn left_alone(path: &Path, reason: &'static str) -> Error {
    Error::LeftAlone {
        path: path.to_owned(),
        reason,
    }
}

/// When an id was made, in milliseconds, if it is a `UUIDv7`. The names of chunks and batches are.
fn made_at(id: &str) -> Option<u128> {
    let id = Uuid::parse_str(id).ok()?;
    (id.get_version_num() == 7).then(|| id.as_u128() >> 80)
}

/// Says why a source list was not read. Only a refusal for want of permission lasts until somebody corrects it.
/// After any other failure the next attempt may succeed.
fn sources_refused(path: &Path, refusal: Refusal) -> Error {
    match refusal {
        Refusal::Failed(error) if error.kind() == ErrorKind::PermissionDenied => {
            Error::UnreadableSources(path.to_owned())
        }
        other => refused(path, other),
    }
}

/// Says why a file of the spool was not read.
fn refused(path: &Path, refusal: Refusal) -> Error {
    match refusal {
        Refusal::NotAFile => left_alone(path, NOT_A_FILE),
        Refusal::TooLarge => left_alone(path, TOO_LARGE),
        Refusal::Failed(error) => Error::spool("read", path)(error),
    }
}

/// The size of a file in `ready/`, to plan with. Whether it may be read is decided when it is open.
fn inspect_chunk(path: &Path, name: &str) -> Result<u64, Error> {
    if !is_chunk_name(name) {
        return Err(left_alone(path, NOT_A_NAME));
    }
    let found = fs::symlink_metadata(path).map_err(Error::spool("inspect", path))?;
    if !found.is_file() {
        Err(left_alone(path, NOT_A_FILE))
    } else if found.len() > MAX_CHUNK_BYTES {
        Err(left_alone(path, TOO_LARGE))
    } else {
        Ok(found.len())
    }
}

fn is_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|found| found.is_dir())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use std::fs::File;
    use std::io::Read;
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;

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

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
    }

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    /// Something that is neither a file nor a directory nor a link. A pipe takes a process to make, which would
    /// hold the locks of the tests that run beside this one, so those are in `tests/delivery.rs`.
    fn make_socket(path: &Path) {
        UnixListener::bind(path).unwrap();
    }

    fn messages(problems: &[Error]) -> Vec<String> {
        problems.iter().map(ToString::to_string).collect()
    }

    /// The content of the only batch that may be sent.
    fn sendable_content(spool: &DiskSpool<impl Disk>) -> Vec<u8> {
        let batch_ids = spool.sendable().unwrap();
        assert_eq!(batch_ids.len(), 1, "{batch_ids:?}");
        let mut content = Vec::new();
        GzDecoder::new(spool.read(&batch_ids[0]).unwrap().as_slice())
            .read_to_end(&mut content)
            .unwrap();
        content
    }

    #[test]
    fn writes_its_files_for_the_group_alone() {
        let (root, spool) = spool_with_chunks();

        spool.seal(&spool.waiting().unwrap().chunks).unwrap();
        let batches = root.path().join("batches");
        SystemDisk
            .write_durably(&batches.join("a.sources"), b"")
            .unwrap();

        let files = names_in(&root, "batches");
        assert_eq!(files.len(), 2);
        for name in files {
            assert_eq!(mode(&batches.join(&name)), 0o640, "{name}");
        }
    }

    #[test]
    fn closes_the_directories_of_an_older_version_to_other_users() {
        let (root, spool) = spool_with_chunks();
        let directories = ["", "tmp", "ready", "batches"].map(|name| root.path().join(name));
        fs::create_dir(&directories[3]).unwrap();
        for directory in &directories {
            set_mode(directory, 0o775);
        }

        assert_eq!(messages(&spool.recover()), [] as [String; 0]);

        for directory in &directories {
            assert_eq!(mode(directory), 0o770, "{}", directory.display());
        }
        set_mode(&directories[2], 0o775);
        spool.recover();
        assert_eq!(mode(&directories[2]), 0o775, "only once in a process");
    }

    /// The app may write there as a user outside the group. It would lose its events if it could no longer enter
    /// the spool.
    #[test]
    fn changes_no_mode_of_a_spool_that_others_write_to_and_says_so() {
        for modes in [
            [0o755, 0o777, 0o777, 0o755],
            [0o775, 0o777, 0o777, 0o770],
            [0o777, 0o775, 0o775, 0o775],
            [0o775, 0o775, 0o775, 0o777],
        ] {
            let (root, spool) = spool_with_chunks();
            let directories = ["", "tmp", "ready", "batches"].map(|name| root.path().join(name));
            fs::create_dir(&directories[3]).unwrap();
            for (directory, mode) in directories.iter().zip(modes) {
                set_mode(directory, mode);
            }

            let problems = spool.recover();
            spool.seal(&spool.waiting().unwrap().chunks).unwrap();

            assert_eq!(directories.each_ref().map(|path| mode(path)), modes);
            assert_eq!(problems.len(), 1, "{problems:?}");
            assert_eq!(problems[0].notice_about(), Some(root.path()));
            let command = format!(
                "sudo find '{}' -type d -exec chmod 2770 {{}} +",
                root.path().display()
            );
            assert!(problems[0].to_string().ends_with(&command), "{problems:?}");
        }
    }

    /// The directory behind a link is open as well, although its mode is never changed.
    #[test]
    fn changes_no_mode_when_others_write_to_what_a_link_leads_to() {
        let (root, spool) = spool_with_chunks();
        let other = tempfile::tempdir().unwrap();
        set_mode(other.path(), 0o777);
        set_mode(root.path(), 0o755);
        fs::remove_dir_all(root.path().join("tmp")).unwrap();
        symlink(other.path(), root.path().join("tmp")).unwrap();

        assert_eq!(spool.recover().len(), 1);

        assert_eq!(mode(root.path()), 0o755);
    }

    /// The app counts the batches against its limits, also as a user outside the group.
    #[test]
    fn creates_a_batches_directory_that_others_can_read_in_a_spool_they_write_to() {
        let (root, spool) = spool_with_chunks();
        set_mode(&root.path().join("ready"), 0o777);

        spool.seal(&spool.waiting().unwrap().chunks).unwrap();

        assert_eq!(mode(&root.path().join("batches")), OPEN_DIRECTORY_MODE);
    }

    #[test]
    fn repairs_a_batches_directory_without_its_mode_in_a_spool_that_others_write_to() {
        let (root, spool) = spool_with_chunks();
        let batches = root.path().join("batches");
        fs::create_dir(&batches).unwrap();
        set_mode(&batches, 0o700);
        set_mode(&root.path().join("ready"), 0o777);

        spool.seal(&spool.waiting().unwrap().chunks).unwrap();

        assert_eq!(mode(&batches), OPEN_DIRECTORY_MODE);
    }

    #[test]
    fn only_a_source_list_that_may_not_be_read_is_left_alone() {
        let path = Path::new("a.sources");
        let refused = |kind: ErrorKind| sources_refused(path, Refusal::Failed(kind.into()));

        let denied = refused(ErrorKind::PermissionDenied);
        assert!(matches!(denied, Error::UnreadableSources(_)), "{denied}");
        assert_eq!(denied.notice_about(), Some(path));
        for kind in [ErrorKind::Other, ErrorKind::NotFound, ErrorKind::TimedOut] {
            let error = refused(kind);
            assert!(matches!(error, Error::Spool { .. }), "{error}");
            assert_eq!(error.notice_about(), None);
        }
    }

    /// Of two chunks, the batch holds the older one, and the newer one came later.
    #[test]
    fn an_unreadable_source_list_holds_up_only_what_its_batch_may_hold() {
        const BATCH: &str = "01a2c14b-0001-7000-8000-000000000000";
        const NEWER: &str = "01a2c14b-0002-7000-8000-000000000000.ndjson";
        let (root, spool) = spool_with_chunks();
        let batches = root.path().join("batches");
        fs::create_dir(&batches).unwrap();
        let list = batches.join(format!("{BATCH}.sources"));
        fs::write(batches.join(format!("{BATCH}.gz")), "content").unwrap();
        fs::write(&list, format!("{FIRST}\n{SECOND}\n")).unwrap();
        fs::write(root.path().join("ready").join(NEWER), "new\n").unwrap();
        set_mode(&list, 0o000);
        if fs::read(&list).is_ok() {
            return; // Root may read everything.
        }

        let problems = spool.recover();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].notice_about().is_some(), "{problems:?}");
        spool.seal(&spool.waiting().unwrap().chunks).unwrap();

        assert_eq!(names_in(&root, "ready"), [FIRST, SECOND]);
        assert_eq!(sendable_content(&spool), b"new\n");

        set_mode(&list, 0o640);
        assert_eq!(messages(&spool.recover()), [] as [String; 0]);

        assert_eq!(names_in(&root, "ready"), [] as [String; 0]);
        assert_eq!(spool.sendable().unwrap().len(), 2);
    }

    #[test]
    fn does_not_change_the_mode_of_what_a_link_leads_to() {
        let (root, spool) = spool_with_chunks();
        let other = tempfile::tempdir().unwrap();
        set_mode(other.path(), 0o755);
        for name in ["tmp", "batches"] {
            let _ = fs::remove_dir_all(root.path().join(name));
            symlink(other.path(), root.path().join(name)).unwrap();
        }

        assert_eq!(messages(&spool.recover()), [] as [String; 0]);
        spool.seal(&spool.waiting().unwrap().chunks).unwrap();

        assert_eq!(mode(other.path()), 0o755);
        assert!(
            SystemDisk
                .set_mode(&root.path().join("tmp"), 0o700)
                .is_err()
        );
        assert_eq!(mode(other.path()), 0o755);
    }

    #[test]
    fn leaves_what_is_not_a_chunk_alone_and_seals_the_rest() {
        let (root, spool) = spool_with_chunks();
        let outside = tempfile::NamedTempFile::new().unwrap();
        fs::write(outside.path(), "private").unwrap();
        let ready = root.path().join("ready");
        symlink(outside.path(), ready.join("0-link.ndjson")).unwrap();
        make_socket(&ready.join("0-socket.ndjson"));
        fs::create_dir(ready.join("0-directory.ndjson")).unwrap();
        fs::write(ready.join("0-two\nlines.ndjson"), "{}\n").unwrap();
        File::create(ready.join("0-sparse.ndjson"))
            .unwrap()
            .set_len(MAX_CHUNK_BYTES + 1)
            .unwrap();
        let strange = names_in(&root, "ready").len() - 2;

        let waiting = spool.waiting().unwrap();
        let mut planned = waiting.chunks;
        assert_eq!(planned.len(), 2);
        assert_eq!(waiting.skipped.len(), strange);
        for problem in &waiting.skipped {
            assert!(problem.notice_about().is_some(), "{problem}");
        }

        for name in ["0-link", "0-socket", "0-directory", "0-sparse"] {
            let name = format!("{name}.ndjson");
            planned.insert(0, Chunk { name, size: 1 });
        }
        let skipped = spool.seal(&planned).unwrap();

        assert_eq!(skipped.len(), 4, "also when they took the place of a chunk");
        assert_eq!(sendable_content(&spool), fixture("batch.ndjson"));
        assert_eq!(names_in(&root, "ready").len(), strange);
        assert_eq!(fs::read(outside.path()).unwrap(), b"private");
    }

    #[test]
    fn takes_the_largest_chunk_that_there_can_be() {
        let (root, spool) = spool_with_chunks();
        let size = usize::try_from(MAX_CHUNK_BYTES).unwrap();
        fs::write(root.path().join("ready/0.ndjson"), vec![b'x'; size]).unwrap();

        let waiting = spool.waiting().unwrap();
        assert_eq!(waiting.skipped.len(), 0);
        assert_eq!(spool.seal(&waiting.chunks).unwrap().len(), 0);

        assert!(sendable_content(&spool).len() > size);
        assert_eq!(names_in(&root, "ready"), [] as [String; 0]);
    }

    #[test]
    fn a_batch_stays_within_its_limit_when_chunks_have_grown() {
        let (root, spool) = spool_with_chunks();
        let names: Vec<_> = (0..8).map(|number| format!("0-{number}.ndjson")).collect();
        let mut planned = spool.waiting().unwrap().chunks;
        for name in names {
            let size = usize::try_from(MAX_CHUNK_BYTES).unwrap();
            fs::write(root.path().join("ready").join(&name), vec![b'x'; size]).unwrap();
            planned.insert(0, Chunk { name, size: 1 });
        }

        assert_eq!(spool.seal(&planned).unwrap().len(), 0);

        assert!(sendable_content(&spool).len() as u64 <= MAX_BATCH_BYTES);
        assert_eq!(names_in(&root, "ready").len(), 4, "left for the next batch");
    }

    /// Such a list can lead out of the spool. Nothing it names is deleted, its batch is never sent, and the
    /// chunks go into another one.
    #[test]
    fn a_damaged_source_list_deletes_nothing_and_holds_up_nothing() {
        let parent = tempfile::tempdir().unwrap();
        let outside = parent.path().join("outside.ndjson");
        for forged in [
            format!("{FIRST}\n{}\n", outside.display()),
            format!("{FIRST}\n../../outside.ndjson\n"),
            format!("{FIRST}\n../usage\n"),
            format!("{FIRST}\n{SECOND}"),
            FIRST.to_owned(),
            String::new(),
        ] {
            fs::write(&outside, "private").unwrap();
            let (root, spool) = spool_with_chunks();
            interrupt_batch(&root, &[]);
            let list = root.path().join("batches/batch.sources");
            fs::write(&list, &forged).unwrap();

            for _ in 0..2 {
                let problems = spool.recover();
                assert_eq!(problems.len(), 1, "{forged:?}");
                assert_eq!(problems[0].notice_about(), Some(list.as_path()));
            }

            assert_eq!(names_in(&root, "ready"), [FIRST, SECOND], "{forged:?}");
            assert_eq!(spool.sendable().unwrap(), [] as [String; 0]);
            spool.seal(&spool.waiting().unwrap().chunks).unwrap();
            assert_eq!(sendable_content(&spool), fixture("batch.ndjson"));
            assert!(root.path().join("batches/batch.gz").exists());
            assert!(root.path().join("usage").exists());
            assert_eq!(fs::read(&outside).unwrap(), b"private");
        }
    }

    /// With and without a batch file beside it.
    #[test]
    fn leaves_a_source_list_alone_that_is_not_a_file() {
        type Make = fn(&Path);
        let cases: [(&str, Make); 4] = [
            ("socket", make_socket),
            ("directory", |path| fs::create_dir(path).unwrap()),
            ("link", |path| symlink("../usage", path).unwrap()),
            ("sparse", |path| {
                let file = File::create(path).unwrap();
                file.set_len(MAX_SOURCES_BYTES + 1).unwrap();
            }),
        ];
        for (case, make) in cases {
            for has_batch in [true, false] {
                if case == "sparse" && !has_batch {
                    continue;
                }
                let (root, spool) = spool_with_chunks();
                let batches = root.path().join("batches");
                fs::create_dir(&batches).unwrap();
                make(&batches.join("batch.sources"));
                if has_batch {
                    fs::write(batches.join("batch.gz"), "content").unwrap();
                }

                let problems = spool.recover();

                assert_eq!(problems.len(), 1, "{case}");
                assert!(problems[0].notice_about().is_some(), "{}", problems[0]);
                assert!(fs::symlink_metadata(batches.join("batch.sources")).is_ok());
                assert_eq!(names_in(&root, "ready"), [FIRST, SECOND]);
                assert_eq!(spool.sendable().unwrap(), [] as [String; 0]);
            }
        }
    }

    /// Otherwise the chunks would be gone without being in a batch.
    #[test]
    fn deletes_no_chunk_for_a_batch_that_is_not_a_file() {
        let (root, spool) = spool_with_chunks();
        interrupt_batch(&root, &[FIRST, SECOND]);
        let batch = root.path().join("batches/batch.gz");
        fs::remove_file(&batch).unwrap();
        fs::create_dir(&batch).unwrap();

        let problems = spool.recover();

        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].notice_about(), Some(batch.as_path()));
        assert_eq!(names_in(&root, "ready"), [FIRST, SECOND]);
    }

    #[test]
    fn a_directory_in_the_place_of_a_sealed_chunk_does_not_hold_up_its_batch() {
        let (root, spool) = spool_with_chunks();
        let chunk = root.path().join("ready").join(FIRST);
        fs::remove_file(&chunk).unwrap();
        fs::create_dir(&chunk).unwrap();
        interrupt_batch(&root, &[FIRST, SECOND]);

        assert_eq!(messages(&spool.recover()), [] as [String; 0]);

        assert_eq!(spool.sendable().unwrap(), ["batch"]);
        assert_eq!(names_in(&root, "ready"), [FIRST]);
    }

    #[test]
    fn reads_no_batch_that_is_not_a_file_or_is_too_large() {
        let (root, spool) = spool_with_chunks();
        let batches = root.path().join("batches");
        fs::create_dir(&batches).unwrap();
        make_socket(&batches.join("socket.gz"));
        symlink("../usage", batches.join("link.gz")).unwrap();
        fs::create_dir(batches.join("directory.gz")).unwrap();
        let sparse = File::create(batches.join("sparse.gz")).unwrap();
        sparse.set_len(MAX_BATCH_FILE_BYTES + 1).unwrap();

        for batch_id in spool.sendable().unwrap() {
            let error = spool.read(&batch_id).unwrap_err();
            assert!(error.notice_about().is_some(), "{error}");
        }
        assert_eq!(names_in(&root, "batches").len(), 4);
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
        symlink("nowhere", ready.join("0-dangling.ndjson")).unwrap();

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
