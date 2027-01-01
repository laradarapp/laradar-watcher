use std::fs::{self, File, OpenOptions, Permissions, TryLockError};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::error::Error;
use crate::file;

const LOCK_FILE: &str = "watcher.lock";

/// Lets a watcher that runs as another user of the shared group open the file. Others must not: whoever can
/// open it can hold the lock.
const LOCK_MODE: u32 = 0o660;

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
        lock.correct_mode();
        Ok(lock.is_current()?.then_some(lock))
    }

    /// Corrects the mode of a file that an older version made. Being refused is fine: it then belongs to
    /// another user.
    fn correct_mode(&self) {
        let is_wrong = |found: fs::Metadata| found.mode() & 0o7777 != LOCK_MODE;
        if self.file.metadata().is_ok_and(is_wrong) {
            let _ = self.file.set_permissions(Permissions::from_mode(LOCK_MODE));
        }
    }

    /// Whether the locked file is still the one that another watcher would find.
    ///
    /// It says nothing about what happens next, so ask right before anything that needs the lock.
    pub fn is_current(&self) -> Result<bool, Error> {
        let found = match fs::symlink_metadata(&self.path) {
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
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(LOCK_MODE)
        .open(path)
    {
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
    file::open(path).map_err(io::Error::from)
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
    fn corrects_the_mode_of_an_existing_file_and_keeps_it() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(LOCK_FILE);
        fs::write(&path, "").unwrap();
        let before = fs::metadata(&path).unwrap().ino();

        for mode in [0o664, 0o600] {
            fs::set_permissions(&path, Permissions::from_mode(mode)).unwrap();
            assert!(SpoolLock::acquire(root.path()).unwrap().is_some());

            let found = fs::metadata(&path).unwrap();
            assert_eq!(found.mode() & 0o7777, LOCK_MODE);
            assert_eq!(found.ino(), before);
        }
    }

    #[test]
    fn does_not_lock_what_a_link_leads_to() {
        let root = tempfile::tempdir().unwrap();
        let other = root.path().join("other");
        fs::write(&other, "").unwrap();
        fs::set_permissions(&other, Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&other, root.path().join(LOCK_FILE)).unwrap();

        let error = SpoolLock::acquire(root.path()).unwrap_err();

        assert!(error.to_string().ends_with("not a regular file"), "{error}");
        assert_eq!(fs::metadata(&other).unwrap().mode() & 0o7777, 0o644);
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
