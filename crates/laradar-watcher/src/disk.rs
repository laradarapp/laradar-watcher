use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use crate::file::open_unfollowed;

/// Lets the group read a batch and its source list, and nobody else, whatever the umask.
const FILE_MODE: u32 = 0o640;

/// Every operation that changes the spool, apart from the lock file, so that tests can stop between any
/// two of them.
pub trait Disk {
    /// Creates a directory whose parent exists.
    fn create_directory(&self, path: &Path) -> io::Result<()>;

    /// Sets the mode of a directory, whatever the umask. Fails for a link, wherever it leads.
    fn set_mode(&self, path: &Path, mode: u32) -> io::Result<()>;

    /// Writes a new file and waits until its content survives a power cut. Its name does so only once
    /// the directory is synced.
    fn write_durably(&self, path: &Path, bytes: &[u8]) -> io::Result<()>;

    /// Renames a file, replacing any file that has the new name.
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;

    /// Deletes a file.
    fn delete_file(&self, path: &Path) -> io::Result<()>;

    /// Makes creations, renames and deletions in a directory survive a power cut.
    fn sync_directory(&self, path: &Path) -> io::Result<()>;
}

/// The [`Disk`] of the operating system.
pub struct SystemDisk;

impl Disk for SystemDisk {
    fn create_directory(&self, path: &Path) -> io::Result<()> {
        fs::create_dir(path)
    }

    fn set_mode(&self, path: &Path, mode: u32) -> io::Result<()> {
        open_unfollowed(path)?.set_permissions(Permissions::from_mode(mode))
    }

    fn write_durably(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(FILE_MODE)
            .open(path)?;
        file.set_permissions(Permissions::from_mode(FILE_MODE))?;
        file.write_all(bytes)?;
        file.sync_all()
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn delete_file(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn sync_directory(&self, path: &Path) -> io::Result<()> {
        File::open(path)?.sync_all()
    }
}

#[cfg(test)]
pub use fake::{Effect, FakeDisk, Fault};

#[cfg(test)]
mod fake {
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    use super::*;

    /// What an operation that fails still does.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Effect {
        Nothing,
        /// A write leaves half of its bytes behind. Other operations do nothing.
        Torn,
        /// Everything, as on network filesystems that lose the answer.
        Full,
    }

    /// When a [`FakeDisk`] stops working.
    #[derive(Debug, Clone, Copy)]
    pub enum Fault {
        Never,
        /// Every operation after this many fails, as for a process that was killed.
        Stop {
            after: usize,
            effect: Effect,
        },
        /// Only the operation after this many fails.
        Once {
            after: usize,
            effect: Effect,
        },
    }

    /// Works on real files, except that it records syncs instead of doing them.
    ///
    /// It fails the test when a chunk is deleted before the batch would survive a power cut, or a source
    /// list before what it stands for would.
    pub struct FakeDisk {
        root: PathBuf,
        fault: Cell<Fault>,
        operations: Cell<usize>,
        refused: RefCell<Option<PathBuf>>,
        /// Directories with changes that a power cut could undo.
        unsynced: RefCell<BTreeSet<PathBuf>>,
    }

    impl FakeDisk {
        /// A working disk for the spool at `root`.
        pub fn new(root: &Path) -> Self {
            Self {
                root: root.to_owned(),
                fault: Cell::new(Fault::Never),
                operations: Cell::default(),
                refused: RefCell::default(),
                unsynced: RefCell::default(),
            }
        }

        /// Starts counting operations anew, as for a new process. What was synced is remembered.
        pub fn restart(&self, fault: Fault) {
            self.fault.set(fault);
            self.operations.set(0);
        }

        /// Whether the fault has happened.
        pub fn has_failed(&self) -> bool {
            match self.fault.get() {
                Fault::Never => false,
                Fault::Stop { after, .. } | Fault::Once { after, .. } => {
                    self.operations.get() > after
                }
            }
        }

        /// Whether the process that uses this disk counts as killed.
        pub fn is_stopped(&self) -> bool {
            matches!(self.fault.get(), Fault::Stop { .. }) && self.has_failed()
        }

        /// Fails every deletion and sync of `path` from now on.
        pub fn refuse(&self, path: &Path) {
            self.refused.replace(Some(path.to_owned()));
        }

        /// Counts an operation. An error says that it fails, and what it does all the same.
        fn begin(&self) -> Result<(), Effect> {
            let done = self.operations.get();
            self.operations.set(done + 1);
            match self.fault.get() {
                Fault::Stop { after, effect } | Fault::Once { after, effect } if done == after => {
                    Err(effect)
                }
                Fault::Stop { after, .. } if done > after => Err(Effect::Nothing),
                _ => Ok(()),
            }
        }

        fn perform(&self, operation: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
            match self.begin() {
                Ok(()) => operation(),
                Err(Effect::Full) => operation().and(Err(broken())),
                Err(_) => Err(broken()),
            }
        }

        /// Notes that the directory of `path` changed.
        fn changed(&self, path: &Path) {
            let directory = path.parent().map(Path::to_owned);
            self.unsynced.borrow_mut().extend(directory);
        }

        fn assert_deletable(&self, path: &Path) {
            let ready = self.root.join("ready");
            let is_chunk = path.starts_with(&ready);
            let is_source_list = path.extension().is_some_and(|suffix| suffix == "sources");
            let unsynced = self.unsynced.borrow();
            let early = unsynced
                .iter()
                .any(|directory| is_source_list || (is_chunk && *directory != ready));
            assert!(!early, "deleted {path:?} before syncing {unsynced:?}");
        }

        fn accept(&self, path: &Path) -> io::Result<()> {
            if self.refused.borrow().as_deref() == Some(path) {
                Err(broken())
            } else {
                Ok(())
            }
        }
    }

    fn broken() -> io::Error {
        io::Error::other("broken")
    }

    impl<D: Disk> Disk for &D {
        fn create_directory(&self, path: &Path) -> io::Result<()> {
            (*self).create_directory(path)
        }

        fn set_mode(&self, path: &Path, mode: u32) -> io::Result<()> {
            (*self).set_mode(path, mode)
        }

        fn write_durably(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
            (*self).write_durably(path, bytes)
        }

        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            (*self).rename(from, to)
        }

        fn delete_file(&self, path: &Path) -> io::Result<()> {
            (*self).delete_file(path)
        }

        fn sync_directory(&self, path: &Path) -> io::Result<()> {
            (*self).sync_directory(path)
        }
    }

    impl Disk for FakeDisk {
        fn create_directory(&self, path: &Path) -> io::Result<()> {
            self.perform(|| {
                SystemDisk.create_directory(path)?;
                self.changed(path);
                Ok(())
            })
        }

        fn set_mode(&self, path: &Path, mode: u32) -> io::Result<()> {
            self.perform(|| SystemDisk.set_mode(path, mode))
        }

        fn write_durably(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
            let (content, result) = match self.begin() {
                Ok(()) => (bytes, Ok(())),
                Err(Effect::Full) => (bytes, Err(broken())),
                Err(Effect::Torn) => (bytes.split_at(bytes.len() / 2).0, Err(broken())),
                Err(Effect::Nothing) => return Err(broken()),
            };
            File::create_new(path)?.write_all(content)?;
            self.changed(path);
            result
        }

        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            self.perform(|| {
                SystemDisk.rename(from, to)?;
                self.changed(to);
                Ok(())
            })
        }

        fn delete_file(&self, path: &Path) -> io::Result<()> {
            self.perform(|| {
                self.accept(path)?;
                self.assert_deletable(path);
                SystemDisk.delete_file(path)?;
                self.changed(path);
                Ok(())
            })
        }

        fn sync_directory(&self, path: &Path) -> io::Result<()> {
            self.perform(|| {
                self.accept(path)?;
                self.unsynced.borrow_mut().remove(path);
                Ok(())
            })
        }
    }
}
