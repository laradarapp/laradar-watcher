use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// `O_NOFOLLOW`: opening a symbolic link fails. The standard library does not name it, and its value depends
/// on the system and the processor.
#[cfg(target_os = "macos")]
const NO_FOLLOW: i32 = 0x0100;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const NO_FOLLOW: i32 = 0o400_000;
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const NO_FOLLOW: i32 = 0o100_000;

/// `O_NONBLOCK`: opening a pipe does not wait for somebody to write to it.
#[cfg(target_os = "macos")]
const NO_WAITING: i32 = 0x0004;
#[cfg(target_os = "linux")]
const NO_WAITING: i32 = 0o4_000;

/// What a message calls anything that is not a regular file.
pub const NOT_A_FILE: &str = "not a regular file";

/// Why a file of the spool was not read.
#[derive(Debug)]
pub enum Refusal {
    /// It is a link, a pipe, a directory or the like.
    NotAFile,
    /// It is larger than it may be.
    TooLarge,
    /// The operating system refused.
    Failed(io::Error),
}

impl From<io::Error> for Refusal {
    fn from(error: io::Error) -> Self {
        Self::Failed(error)
    }
}

impl From<Refusal> for io::Error {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::NotAFile => Self::other(NOT_A_FILE),
            Refusal::TooLarge => Self::other("too large"),
            Refusal::Failed(error) => error,
        }
    }
}

/// Opens whatever is at `path` for reading, unless it is a symbolic link. Never waits.
pub fn open_unfollowed(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(NO_FOLLOW | NO_WAITING)
        .open(path)
}

/// Opens a regular file for reading.
///
/// Every user of the shared group can put something else in the place of a file, at any moment. So nothing
/// is looked up by its path before: the open file itself says what it is. Only the words for a failure come
/// from a second look.
pub fn open(path: &Path) -> Result<File, Refusal> {
    let file = match open_unfollowed(path) {
        Ok(file) => file,
        Err(_) if is_something_else(path) => return Err(Refusal::NotAFile),
        Err(error) => return Err(error.into()),
    };
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(Refusal::NotAFile)
    }
}

/// Reads a regular file of at most `limit` bytes, and never more than that.
pub fn read(path: &Path, limit: u64) -> Result<Vec<u8>, Refusal> {
    let file = open(path)?;
    let size = file.metadata()?.len();
    if size > limit {
        return Err(Refusal::TooLarge);
    }
    let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or_default());
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(Refusal::TooLarge);
    }
    Ok(bytes)
}

/// Whether there is something at `path` that is not a regular file. A link is not one, wherever it leads.
pub fn is_something_else(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|found| !found.is_file())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;

    use super::*;

    #[test]
    fn reads_a_file_up_to_its_limit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("file");
        fs::write(&path, "12345").unwrap();

        assert_eq!(read(&path, 5).unwrap(), b"12345");
        assert!(matches!(read(&path, 4), Err(Refusal::TooLarge)));
        assert!(matches!(
            read(&directory.path().join("missing"), 5),
            Err(Refusal::Failed(error)) if error.kind() == io::ErrorKind::NotFound
        ));
    }

    /// With a wrong value of its flag, a link would be followed. That of the other one shows in
    /// `tests/delivery.rs`, where a pipe would be waited for.
    #[test]
    fn opens_nothing_but_regular_files() {
        let directory = tempfile::tempdir().unwrap();
        let at = |name| directory.path().join(name);
        fs::write(at("file"), "content").unwrap();
        fs::create_dir(at("directory")).unwrap();
        symlink(at("file"), at("link")).unwrap();
        symlink("nowhere", at("dangling")).unwrap();
        let _socket = UnixListener::bind(at("socket")).unwrap();

        for name in ["directory", "link", "dangling", "socket"] {
            assert!(matches!(open(&at(name)), Err(Refusal::NotAFile)), "{name}");
            assert!(
                matches!(read(&at(name), 100), Err(Refusal::NotAFile)),
                "{name}"
            );
        }
        for name in ["link", "dangling"] {
            assert!(open_unfollowed(&at(name)).is_err(), "{name}");
        }
    }

    #[test]
    fn does_not_read_a_sparse_file_that_is_too_large() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sparse");
        File::create(&path).unwrap().set_len(1 << 40).unwrap();

        assert!(matches!(read(&path, 1024), Err(Refusal::TooLarge)));
    }
}
