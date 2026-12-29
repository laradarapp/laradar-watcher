use std::fs::{self, File, OpenOptions, Permissions, TryLockError};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::error::Error;

const LOCK_FILE: &str = "watcher.lock";

/// Lets a watcher that runs as another user of the shared group open the file.
const LOCK_MODE: u32 = 0o664;

/// Keeps other watchers off a spool for as long as it exists. The operating system ends it with the
/// process, however that ends.
///
/// The lock belongs to the open file, while the spool is used by path. Deleting the file, or replacing
/// the whole spool, therefore frees the path for another watcher, and only [`SpoolLock::is_current`]
/// tells. So the watcher never deletes the file.
#[derive(Debug)]
pub struct SpoolLock {
    file: File,
    path: PathBuf,
}

impl SpoolLock {
    /// Locks the spool at `root`. Returns nothing while that directory does not exist, or when it was
    /// replaced meanwhile.
    pub fn acquire(root: &Path) -> Result<Option<Self>, Error> {
        let path = root.join(LOCK_FILE);
        let Some(file) = open(&path).map_err(Error::spool("open", &path))? else {
            return Ok(None);
        };
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(Error::SpoolInUse(root.to_owned())),
            Err(TryLockError::Error(error)) => return Err(Error::spool("lock", &path)(error)),
        }
        let lock = Self { file, path };
        Ok(lock.is_current()?.then_some(lock))
    }

    /// Whether the locked file is still the one that another watcher would find.
    ///
    /// It says nothing about what happens next, so ask right before anything that needs the lock.
    pub fn is_current(&self) -> Result<bool, Error> {
        let found = match fs::metadata(&self.path) {
            Ok(found) => found,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(Error::spool("inspect", &self.path)(error)),
        };
        let held = self
            .file
            .metadata()
            .map_err(Error::spool("inspect", &self.path))?;
        Ok((found.dev(), found.ino()) == (held.dev(), held.ino()))
    }
}

/// Tests whether a watcher could lock the spool at `root`, without locking it or creating the file.
///
/// Returns the path of the file, unless there is none yet.
pub fn inspect(root: &Path) -> Result<Option<PathBuf>, Error> {
    let path = root.join(LOCK_FILE);
    match open_existing(&path) {
        Ok(_) => Ok(Some(path)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::spool("open", &path)(error)),
    }
}

/// Opens the lock file, creating it if needed. Returns nothing when its directory is missing.
///
/// An existing file is opened for reading only, which is enough to lock it and needs no more rights than
/// another user may have.
fn open(path: &Path) -> io::Result<Option<File>> {
    match open_existing(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        result => return result.map(Some),
    }
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(file) => {
            file.set_permissions(Permissions::from_mode(LOCK_MODE))?;
            Ok(Some(file))
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => open_existing(path).map(Some),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Looks before it opens, because opening a pipe would wait for a writer forever.
fn open_existing(path: &Path) -> io::Result<File> {
    if fs::metadata(path)?.is_file() {
        File::open(path)
    } else {
        Err(io::Error::other("not a regular file"))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn a_spool_has_one_lock_at_a_time_and_keeps_its_file() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(LOCK_FILE);

        let first = SpoolLock::acquire(root.path()).unwrap();
        assert!(first.is_some());
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
            LOCK_MODE
        );
        let error = SpoolLock::acquire(root.path()).unwrap_err();
        assert!(matches!(error, Error::SpoolInUse(_)), "{error}");

        drop(first);
        assert!(path.exists());
        assert!(SpoolLock::acquire(root.path()).unwrap().is_some());
    }

    #[test]
    fn a_missing_spool_is_not_created() {
        let root = tempfile::tempdir().unwrap();
        let spool = root.path().join("missing");

        assert!(SpoolLock::acquire(&spool).unwrap().is_none());
        assert!(!spool.exists());
    }

    #[test]
    fn a_lock_is_current_until_its_file_is_gone_or_replaced() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(LOCK_FILE);
        let lock = SpoolLock::acquire(root.path()).unwrap().unwrap();
        assert!(lock.is_current().unwrap());

        fs::remove_file(&path).unwrap();
        assert!(!lock.is_current().unwrap());

        fs::write(&path, "").unwrap();
        assert!(!lock.is_current().unwrap());
        let new = SpoolLock::acquire(root.path()).unwrap().unwrap();
        assert!(new.is_current().unwrap());
    }
}
