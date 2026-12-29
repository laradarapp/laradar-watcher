use std::fs::{File, OpenOptions, Permissions, TryLockError};
use std::io::{self, ErrorKind};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::error::Error;

const LOCK_FILE: &str = "watcher.lock";

/// Lets a watcher that runs as another user of the shared group open the file.
const LOCK_MODE: u32 = 0o664;

/// Keeps other watchers off a spool for as long as it exists. The operating system ends it with the
/// process, however that ends.
///
/// The file stays, because a new file of the same name would be a second lock.
#[derive(Debug)]
pub struct SpoolLock {
    _file: File,
}

impl SpoolLock {
    /// Locks the spool at `root`. Returns nothing while that directory does not exist.
    pub fn acquire(root: &Path) -> Result<Option<Self>, Error> {
        let path = root.join(LOCK_FILE);
        let Some(file) = open(&path).map_err(Error::spool("open", &path))? else {
            return Ok(None);
        };
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(TryLockError::WouldBlock) => Err(Error::SpoolInUse(root.to_owned())),
            Err(TryLockError::Error(error)) => Err(Error::spool("lock", &path)(error)),
        }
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

fn open_existing(path: &Path) -> io::Result<File> {
    let file = File::open(path)?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(io::Error::other("not a regular file"))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::fs;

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
}
