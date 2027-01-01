use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

use uuid::Uuid;
use watcher_core::{CHUNK_SUFFIX, likely_cause};

use crate::config::Config;
use crate::error::{Error, printable};
use crate::file::{self, Refusal};
use crate::lock;
use crate::proxy::Proxy;
use crate::shipper::HttpShipper;

/// Tests the spool and the server that `config` names, and prints a line for each result.
///
/// Returns whether everything is in order. It takes no lock and leaves the spool as it was, so it may run
/// beside a watcher.
pub fn check(config: &Config) -> bool {
    let server = HttpShipper::new(
        &config.url,
        &config.token,
        config.proxy.as_ref(),
        config.authorities.as_ref(),
    )
    .probe();
    let mut results = check_spool(&config.spool);
    results.push(judge_answer(server, config.proxy.as_ref().map(Proxy::name)));

    let mut output = io::stdout();
    if let Some(warning) = config.warning() {
        let _ = writeln!(output, "{warning}");
    }
    for result in &results {
        let _ = match result {
            Ok(message) => writeln!(output, "ok: {message}"),
            Err(message) => writeln!(output, "failed: {message}"),
        };
    }
    results.iter().all(Result::is_ok)
}

/// What was found to be right, or what is wrong.
type Finding = Result<String, String>;

fn check_spool(root: &Path) -> Vec<Finding> {
    let ready = root.join("ready");
    let batches = root.join("batches");
    if let Some(missing) = [root, &ready].into_iter().find(|path| is_missing(path)) {
        return vec![Err(format!(
            "{} does not exist; the app has not written to the spool yet",
            printable(missing.display())
        ))];
    }

    let mut directories = vec![root, &ready];
    if !is_missing(&batches) {
        directories.push(&batches);
    }
    let mut findings: Vec<Finding> = directories
        .into_iter()
        .map(|directory| match use_directory(directory) {
            Ok(()) => Ok(format!("{} can be used", printable(directory.display()))),
            Err(error) => Err(error.to_string()),
        })
        .collect();
    match lock::inspect(root) {
        Ok(Some(path)) => findings.push(Ok(format!("{} can be used", printable(path.display())))),
        Ok(None) => {}
        Err(error) => findings.push(Err(error.to_string())),
    }
    findings
}

/// Whether a path is known not to exist. One that cannot be looked up is a problem of its own.
fn is_missing(path: &Path) -> bool {
    matches!(path.try_exists(), Ok(false))
}

/// Does in a directory what the watcher needs to do there.
///
/// Deleting a chunk takes write access to its directory, not to the chunk, so a file of our own shows
/// whether that works.
fn use_directory(directory: &Path) -> Result<(), Error> {
    if let Some(chunk) = first_chunk(directory)? {
        open_chunk(&chunk).map_err(Error::spool("read", &chunk))?;
    }

    let probe = directory.join(format!(".laradar-check-{}", Uuid::now_v7()));
    File::create_new(&probe).map_err(Error::spool("create", &probe))?;
    fs::remove_file(&probe).map_err(Error::spool("delete", &probe))
}

/// Finds a waiting chunk. There is none outside `ready/`.
fn first_chunk(directory: &Path) -> Result<Option<PathBuf>, Error> {
    for entry in fs::read_dir(directory).map_err(Error::spool("list", directory))? {
        let entry = entry.map_err(Error::spool("list", directory))?;
        if entry.file_name().to_string_lossy().ends_with(CHUNK_SUFFIX) {
            return Ok(Some(entry.path()));
        }
    }
    Ok(None)
}

/// A chunk that has just gone is fine: a running watcher took it.
fn open_chunk(path: &Path) -> io::Result<()> {
    match file::open(path) {
        Err(Refusal::Failed(error)) if error.kind() == ErrorKind::NotFound => Ok(()),
        opened => Ok(opened.map(drop)?),
    }
}

/// Judges the answer of the server, which was asked through `proxy` if there is one.
fn judge_answer(answer: Result<u16, Error>, proxy: Option<&str>) -> Finding {
    let through = proxy.map_or_else(String::new, |name| format!(" through the proxy {name}"));
    match answer {
        Ok(204) => {
            let separator = if proxy.is_some() { "," } else { "" };
            Ok(format!(
                "the server accepts LARADAR_URL and LARADAR_TOKEN{separator}{through}"
            ))
        }
        Ok(status) => {
            let cause = likely_cause(status).map_or_else(String::new, |cause| format!(". {cause}"));
            Err(format!(
                "the server was reached{through}, but answered {status}{cause}"
            ))
        }
        Err(Error::Unreachable(error @ (ureq::Error::Http(_) | ureq::Error::BadUri(_)))) => Err(
            format!("LARADAR_URL or LARADAR_TOKEN is malformed: {error}"),
        ),
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chunk_that_has_just_gone_is_fine() {
        assert!(open_chunk(Path::new("/nonexistent/1.ndjson")).is_ok());
    }

    #[test]
    fn only_204_passes_the_check() {
        let cases = [
            (200, "answered 200"),
            (202, "answered 202"),
            (302, "LARADAR_URL redirects"),
            (401, "LARADAR_TOKEN is wrong"),
            (404, "LARADAR_URL is wrong"),
            (405, "versions do not match"),
            (503, "cannot accept batches for now"),
        ];
        assert!(judge_answer(Ok(204), None).is_ok());
        for (status, expected) in cases {
            let message = judge_answer(Ok(status), None).err().unwrap_or_default();
            assert!(message.contains(expected), "status {status}: {message}");
        }
    }
}
