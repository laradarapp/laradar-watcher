//! Runs the watcher against a real spool and a real socket.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

mod proxy;
mod tls;

use proxy::{Decision, Proxy};
use tls::{Connection, Tls};

const TOKEN: &str = "secret-token";

const MIB: usize = 1024 * 1024;

const ACCEPTED: &str = "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

const REFUSED: &str = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

/// A running watcher, stopped when the test ends.
struct Watcher {
    process: Child,
    batches: PathBuf,
}

impl Watcher {
    fn start(spool: &Path, url: &str) -> Self {
        Self::start_with(spool, url, &[])
    }

    /// Starts a watcher with more environment variables than the required ones.
    fn start_with(spool: &Path, url: &str, variables: &[(&str, &str)]) -> Self {
        let process = command()
            .envs(variables.iter().copied())
            .env("LARADAR_URL", url)
            .env("LARADAR_TOKEN", TOKEN)
            .env("LARADAR_SPOOL", spool)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            process,
            batches: spool.join("batches"),
        }
    }

    fn batches(&self) -> Vec<String> {
        fs::read_dir(&self.batches)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    fn wait_for_empty_batches(&self) {
        let start = Instant::now();
        while !self.batches().is_empty() {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "the batch is still there"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Kills the watcher and returns everything it logged.
    fn kill(&mut self) -> String {
        self.process.kill().unwrap();
        let mut log = String::new();
        let mut stderr = self.process.stderr.take().unwrap();
        stderr.read_to_string(&mut log).unwrap();
        log
    }

    /// Asks the watcher to stop, as a service manager does.
    fn terminate(&self) {
        let status = Command::new("sh")
            .args(["-c", &format!("kill -TERM {}", self.process.id())])
            .status()
            .unwrap();
        assert!(status.success());
    }

    /// Waits until the watcher ends by itself. Returns whether it succeeded, and everything it logged.
    fn wait_for_exit(&mut self, limit: Duration) -> (bool, String) {
        let start = Instant::now();
        loop {
            if let Some(status) = self.process.try_wait().unwrap() {
                let mut log = String::new();
                let mut stderr = self.process.stderr.take().unwrap();
                stderr.read_to_string(&mut log).unwrap();
                return (status.success(), log);
            }
            assert!(start.elapsed() < limit, "the watcher is still running");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// The first line about the delivery. A warning about the address comes before it.
    fn first_log_line(&mut self) -> String {
        BufReader::new(self.process.stderr.take().unwrap())
            .lines()
            .map(Result::unwrap)
            .find(|line| !line.starts_with("warning: "))
            .unwrap()
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

struct Request {
    line: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

/// A spool that holds the two fixture chunks.
fn spool_with_chunks() -> TempDir {
    let spool = tempfile::tempdir().unwrap();
    let ready = spool.path().join("ready");
    fs::create_dir(&ready).unwrap();
    fs::write(ready.join("1.ndjson"), fixture("chunk-requests.ndjson")).unwrap();
    fs::write(
        ready.join("2.ndjson"),
        fixture("chunk-no-final-newline.ndjson"),
    )
    .unwrap();
    spool
}

fn command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_laradar-watcher"));
    command.env_clear();
    command
}

fn fixture(name: &str) -> Vec<u8> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/Formats/fixtures");
    fs::read(directory.join(name)).unwrap()
}

fn listen() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    (listener, url)
}

/// Accepts one connection, reads the request on it and sends `response`.
fn answer(listener: &TcpListener, response: &str) -> Request {
    let (mut stream, request) = receive(listener);
    stream.write_all(response.as_bytes()).unwrap();
    request
}

/// Accepts one connection and reads the request on it, without answering.
fn receive(listener: &TcpListener) -> (TcpStream, Request) {
    receive_within(listener, Duration::from_secs(20))
}

fn receive_within(listener: &TcpListener, limit: Duration) -> (TcpStream, Request) {
    receive_body(listener, limit, |length| length)
}

/// Accepts one connection, reads the headers and 64 KiB of the body, and closes it without an answer.
fn cut(listener: &TcpListener) -> Request {
    let (_stream, request) = receive_body(listener, Duration::from_secs(20), |_| 64 * 1024);
    request
}

/// Accepts one connection and reads the request on it, with as much of the body as `wanted` makes of its length.
fn receive_body(
    listener: &TcpListener,
    limit: Duration,
    wanted: fn(usize) -> usize,
) -> (TcpStream, Request) {
    let stream = accept_within(listener, limit);
    let mut reader = BufReader::new(&stream);

    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let mut headers = HashMap::new();
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).unwrap();
        let Some((name, value)) = header.trim_end().split_once(": ") else {
            break;
        };
        headers.insert(name.to_ascii_lowercase(), value.to_owned());
    }
    let mut body = vec![0; wanted(headers["content-length"].parse().unwrap())];
    reader.read_exact(&mut body).unwrap();

    let request = Request {
        line: line.trim_end().to_owned(),
        headers,
        body,
    };
    (stream, request)
}

/// The uncompressed content of the batch in a request.
fn content(request: &Request) -> Vec<u8> {
    let mut content = Vec::new();
    GzDecoder::new(request.body.as_slice())
        .read_to_end(&mut content)
        .unwrap();
    content
}

fn accept_within(listener: &TcpListener, limit: Duration) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let start = Instant::now();
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(limit)).unwrap();
                return stream;
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock && start.elapsed() < limit => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("no connection: {error}"),
        }
    }
}

#[test]
fn posts_a_batch_and_deletes_it_once_confirmed() {
    let (server, url) = listen();
    let spool = spool_with_chunks();
    let watcher = Watcher::start(spool.path(), &format!("{url}/"));

    let request = answer(&server, ACCEPTED);

    assert_eq!(request.line, "POST /api/v1/ingest HTTP/1.1");
    assert_eq!(request.headers["authorization"], format!("Bearer {TOKEN}"));
    assert_eq!(request.headers["content-type"], "application/gzip");
    let batch_id = uuid::Uuid::parse_str(&request.headers["laradar-batch-id"]).unwrap();
    assert_eq!(batch_id.get_version_num(), 7);

    let hash: String = Sha256::digest(&request.body)
        .iter()
        .flat_map(|byte| [byte >> 4, byte & 15])
        .map(|digit| char::from_digit(digit.into(), 16).unwrap())
        .collect();
    assert_eq!(request.headers["laradar-content-sha256"], hash);

    assert_eq!(content(&request), fixture("batch.ndjson"));

    watcher.wait_for_empty_batches();
}

#[test]
fn keeps_the_batch_and_does_not_follow_a_redirect() {
    let (server, url) = listen();
    let (target, target_url) = listen();
    let spool = spool_with_chunks();
    let mut watcher = Watcher::start(spool.path(), &url);

    let request = answer(
        &server,
        &format!(
            "HTTP/1.1 302 Found\r\nLocation: {target_url}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ),
    );

    let batch_id = &request.headers["laradar-batch-id"];
    let log = watcher.first_log_line();
    assert_eq!(
        log.trim_end(),
        format!(
            "batch {batch_id} kept: the server answered 302. \
             LARADAR_URL redirects; use the final address"
        )
    );
    assert_eq!(watcher.batches(), [format!("{batch_id}.gz")]);
    target.set_nonblocking(true).unwrap();
    assert_eq!(target.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

#[test]
fn resends_the_same_batch_after_being_killed_before_the_answer() {
    let (server, url) = listen();
    let spool = spool_with_chunks();
    let mut killed = Watcher::start(spool.path(), &url);
    let (_connection, first) = receive(&server);
    killed.kill();

    let watcher = Watcher::start(spool.path(), &url);
    let second = answer(&server, ACCEPTED);

    assert_eq!(
        second.headers["laradar-batch-id"],
        first.headers["laradar-batch-id"]
    );
    assert_eq!(second.body, first.body);
    watcher.wait_for_empty_batches();
}

#[test]
fn a_second_watcher_refuses_to_run_until_the_first_is_gone() {
    let (server, url) = listen();
    let spool = spool_with_chunks();
    let mut first = Watcher::start(spool.path(), &url);
    let (mut connection, _request) = receive(&server);

    let (succeeded, log) =
        Watcher::start(spool.path(), &url).wait_for_exit(Duration::from_secs(10));
    assert!(!succeeded);
    assert_eq!(
        log.trim_end(),
        format!(
            "Error: another laradar-watcher already uses {}",
            spool.path().display()
        )
    );

    connection.write_all(ACCEPTED.as_bytes()).unwrap();
    first.wait_for_empty_batches();
    first.kill();

    fs::write(
        spool.path().join("ready/3.ndjson"),
        fixture("chunk-requests.ndjson"),
    )
    .unwrap();
    let third = Watcher::start(spool.path(), &url);
    answer(&server, ACCEPTED);
    third.wait_for_empty_batches();
}

#[test]
fn waits_for_a_spool_that_does_not_exist_yet() {
    let (server, url) = listen();
    let parent = tempfile::tempdir().unwrap();
    let spool = parent.path().join("laradar");
    let mut watcher = Watcher::start(&spool, &url);
    let log = watcher.first_log_line();
    assert!(log.starts_with("waiting for "), "{log}");
    assert!(!spool.exists());

    let source = spool_with_chunks();
    fs::rename(source.path(), &spool).unwrap();

    answer(&server, ACCEPTED);
    watcher.wait_for_empty_batches();
}

#[test]
fn refuses_to_run_with_an_unusable_lock_file() {
    let (_server, url) = listen();
    let spool = spool_with_chunks();
    fs::create_dir(spool.path().join("watcher.lock")).unwrap();

    let (succeeded, log) =
        Watcher::start(spool.path(), &url).wait_for_exit(Duration::from_secs(10));

    assert!(!succeeded);
    assert_eq!(
        log.trim_end(),
        format!(
            "Error: cannot open {}: not a regular file",
            spool.path().join("watcher.lock").display()
        )
    );
}

#[test]
fn does_not_wait_for_a_pipe_in_place_of_the_lock_file() {
    let (_server, url) = listen();
    let spool = spool_with_chunks();
    let status = Command::new("mkfifo")
        .arg(spool.path().join("watcher.lock"))
        .status()
        .unwrap();
    assert!(status.success());

    let (succeeded, log) =
        Watcher::start(spool.path(), &url).wait_for_exit(Duration::from_secs(10));

    assert!(!succeeded);
    assert!(log.contains("not a regular file"), "{log}");
}

/// Confirms every batch, and keeps the content that arrived under each id.
fn confirm_all(listener: TcpListener) -> Arc<Mutex<BTreeMap<String, Vec<u8>>>> {
    let received = Arc::new(Mutex::new(BTreeMap::new()));
    let store = Arc::clone(&received);
    thread::spawn(move || {
        loop {
            let (mut stream, request) = receive_within(&listener, Duration::from_mins(5));
            store.lock().unwrap().insert(
                request.headers["laradar-batch-id"].clone(),
                content(&request),
            );
            let _ = stream.write_all(ACCEPTED.as_bytes());
        }
    });
    received
}

/// Runs a watcher, takes its lock away with `disturb`, and starts a second watcher on the same path while
/// chunks keep coming. One of the two has to give up, and every event has to arrive once.
fn two_watchers_after(disturb: fn(&Path)) {
    let (server, url) = listen();
    let received = confirm_all(server);
    let parent = tempfile::tempdir().unwrap();
    let spool = parent.path().join("laradar");
    fs::create_dir_all(spool.join("ready")).unwrap();
    let mut expected = Vec::new();
    let mut add_chunk = || {
        let event = format!("event {:04}", expected.len());
        let unfinished = parent.path().join("unfinished");
        fs::write(&unfinished, format!("{event}\n")).unwrap();
        fs::rename(&unfinished, spool.join(format!("ready/{event}.ndjson"))).unwrap();
        expected.push(event);
    };
    let arrived = || {
        let mut events: Vec<_> = received
            .lock()
            .unwrap()
            .values()
            .flat_map(|content| content.split(|&byte| byte == b'\n'))
            .filter(|line| !line.is_empty())
            .map(|line| String::from_utf8(line.to_vec()).unwrap())
            .collect();
        events.sort();
        events
    };

    add_chunk();
    let mut first = Watcher::start(&spool, &url);
    wait_until("the first event has arrived", || arrived().len() == 1);
    wait_until("the first batch is gone", || first.batches().is_empty());

    disturb(&spool);
    let mut second = Watcher::start(&spool, &url);
    let mut ended = [false, false];
    wait_until("one watcher has given up", || {
        add_chunk();
        ended =
            [&mut first, &mut second].map(|watcher| watcher.process.try_wait().unwrap().is_some());
        ended != [false, false]
    });
    assert_ne!(ended, [true, true]);
    let loser = if ended[0] { &mut first } else { &mut second };
    let (succeeded, log) = loser.wait_for_exit(Duration::from_secs(1));
    assert!(!succeeded);
    assert!(
        log.contains("another laradar-watcher already uses"),
        "{log}"
    );

    let last = expected.last().unwrap().clone();
    wait_until("the last event has arrived", || arrived().contains(&last));
    assert_eq!(arrived(), expected);
}

fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "waited until {what}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn only_one_watcher_goes_on_after_the_lock_file_was_deleted() {
    two_watchers_after(|spool| fs::remove_file(spool.join("watcher.lock")).unwrap());
}

#[test]
fn only_one_watcher_goes_on_after_the_spool_was_replaced() {
    two_watchers_after(|spool| {
        fs::rename(spool, spool.with_extension("old")).unwrap();
        fs::create_dir_all(spool.join("ready")).unwrap();
    });
}

#[test]
fn a_single_watcher_goes_on_after_the_spool_was_replaced() {
    let (server, url) = listen();
    let parent = spool_with_chunks();
    let spool = parent.path().join("laradar");
    fs::create_dir(&spool).unwrap();
    fs::rename(parent.path().join("ready"), spool.join("ready")).unwrap();
    let watcher = Watcher::start(&spool, &url);
    answer(&server, ACCEPTED);
    watcher.wait_for_empty_batches();

    fs::rename(&spool, parent.path().join("old")).unwrap();
    thread::sleep(Duration::from_millis(1500));
    assert!(!spool.exists());
    fs::create_dir_all(spool.join("ready")).unwrap();
    fs::write(
        spool.join("ready/3.ndjson"),
        fixture("chunk-requests.ndjson"),
    )
    .unwrap();

    let request = answer(&server, ACCEPTED);
    assert_eq!(content(&request), fixture("chunk-requests.ndjson"));
    watcher.wait_for_empty_batches();
    assert!(spool.join("watcher.lock").exists());
}

/// Runs a watcher with a batch of several megabytes against a server that reads the headers and
/// `body_bytes` of the body, sends `response` and closes the connection. Returns the first line logged.
fn log_when_refused_early(body_bytes: usize, response: &'static str) -> String {
    let (server, url) = listen();
    let spool = spool_with_a_large_chunk();
    let mut watcher = Watcher::start(spool.path(), &url);

    thread::spawn(move || {
        loop {
            let stream = accept_within(&server, Duration::from_mins(5));
            let mut reader = BufReader::new(&stream);
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|length| length > 2) {
                line.clear();
            }
            let _ = reader.read_exact(&mut vec![0; body_bytes]);
            let _ = (&stream).write_all(response.as_bytes());
        }
    });

    let log = watcher.first_log_line();
    assert_eq!(watcher.batches().len(), 1);
    log
}

/// A spool that holds six chunks of 1 MiB, together more than the system buffers of a connection.
fn spool_with_a_large_chunk() -> TempDir {
    let spool = tempfile::tempdir().unwrap();
    let ready = spool.path().join("ready");
    fs::create_dir(&ready).unwrap();
    for (index, chunk) in incompressible(6 * MIB).chunks(MIB).enumerate() {
        fs::write(ready.join(format!("{index}.ndjson")), chunk).unwrap();
    }
    spool
}

/// What a batch of those chunks holds: each of them, ended by a newline.
fn large_content() -> Vec<u8> {
    incompressible(6 * MIB)
        .chunks(MIB)
        .flat_map(|chunk| {
            let newline: &[u8] = if chunk.ends_with(b"\n") { b"" } else { b"\n" };
            [chunk, newline].concat()
        })
        .collect()
}

/// Bytes that gzip cannot make smaller.
fn incompressible(length: usize) -> Vec<u8> {
    let mut state: u64 = 1;
    (0..length)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[3]
        })
        .collect()
}

#[test]
fn learns_the_answer_of_a_server_that_does_not_read_the_batch() {
    let cases = [
        (REFUSED, "401. LARADAR_TOKEN is wrong"),
        (
            "HTTP/1.1 413 Content Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "413. The batch is over the size limit",
        ),
        (
            "HTTP/1.1 408 Request Timeout\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "408. The server stopped waiting for the request",
        ),
    ];
    for (response, expected) in cases {
        let log = log_when_refused_early(0, response);

        assert!(
            log.contains(&format!("the server answered {expected}")),
            "{log}"
        );
    }
}

/// An answer in the middle of the body is lost, so the message must not claim what it was.
#[test]
fn says_that_the_upload_was_cut() {
    for response in ["", REFUSED] {
        let log = log_when_refused_early(64 * 1024, response);

        assert!(
            log.contains("the connection broke during the upload"),
            "{log}"
        );
        assert!(
            log.contains("No answer arrived, so the reason is not known. The batch is sent again"),
            "{log}"
        );
        for claim in [
            "LARADAR_TOKEN",
            "9 MB",
            "check",
            "closed it",
            "slow",
            "restart",
        ] {
            assert!(!log.contains(claim), "{log}");
        }
    }
}

#[test]
fn sends_a_batch_again_unchanged_after_its_upload_was_cut() {
    let (server, url) = listen();
    let spool = spool_with_a_large_chunk();
    let watcher = Watcher::start(spool.path(), &url);

    let cut_uploads = [cut(&server), cut(&server)];
    let batch_id = &cut_uploads[0].headers["laradar-batch-id"];
    assert_eq!(watcher.batches(), [format!("{batch_id}.gz")]);
    let delivered = answer(&server, ACCEPTED);

    for upload in &cut_uploads {
        for name in [
            "laradar-batch-id",
            "laradar-content-sha256",
            "content-length",
        ] {
            assert_eq!(upload.headers[name], delivered.headers[name]);
        }
        assert!(delivered.body.starts_with(&upload.body));
    }
    assert!(content(&delivered) == large_content());
    watcher.wait_for_empty_batches();
}

#[test]
fn delivers_what_is_waiting_when_it_is_stopped() {
    let (server, url) = listen();
    let spool = spool_with_chunks();
    let mut watcher = Watcher::start(spool.path(), &url);
    answer(&server, ACCEPTED);
    watcher.wait_for_empty_batches();
    let ready = spool.path().join("ready");
    fs::write(ready.join("3.ndjson"), fixture("chunk-requests.ndjson")).unwrap();

    watcher.terminate();
    let request = answer(&server, ACCEPTED);
    let (succeeded, log) = watcher.wait_for_exit(Duration::from_secs(3));

    assert!(succeeded, "{log}");
    assert_eq!(content(&request), fixture("chunk-requests.ndjson"));
    assert_eq!(fs::read_dir(&ready).unwrap().count(), 0);
    assert_eq!(watcher.batches(), [] as [String; 0]);
}

#[test]
fn stops_within_seconds_although_the_server_never_answers() {
    let (server, url) = listen();
    let spool = spool_with_chunks();
    let mut watcher = Watcher::start(spool.path(), &url);
    let (_connection, first) = receive(&server);

    let start = Instant::now();
    watcher.terminate();
    let (succeeded, log) = watcher.wait_for_exit(Duration::from_secs(8));
    assert!(succeeded, "{log}");
    assert!(start.elapsed() > Duration::from_secs(4), "{log}");
    let batch_id = &first.headers["laradar-batch-id"];
    assert_eq!(watcher.batches(), [format!("{batch_id}.gz")]);

    let watcher = Watcher::start(spool.path(), &url);
    let second = answer(&server, ACCEPTED);
    assert_eq!(&second.headers["laradar-batch-id"], batch_id);
    assert_eq!(second.body, first.body);
    watcher.wait_for_empty_batches();
}

#[test]
fn warns_once_that_the_address_is_not_encrypted_and_works_all_the_same() {
    let parent = tempfile::tempdir().unwrap();
    for (url, warnings) in [
        ("http://laradar.invalid", 1),
        ("http://127.0.0.1:1", 0),
        ("https://laradar.invalid", 0),
    ] {
        let mut watcher = Watcher::start(&parent.path().join("laradar"), url);
        thread::sleep(Duration::from_millis(500));
        watcher.terminate();

        let (succeeded, log) = watcher.wait_for_exit(Duration::from_secs(3));
        assert!(succeeded, "{log}");
        let found = log
            .lines()
            .filter(|line| line.starts_with("warning: LARADAR_URL is not encrypted"))
            .count();
        assert_eq!(found, warnings, "{log}");
        assert!(!log.contains(TOKEN));
    }
}

#[test]
fn stops_while_it_waits_for_a_spool() {
    let (_server, url) = listen();
    let parent = tempfile::tempdir().unwrap();
    let mut watcher = Watcher::start(&parent.path().join("laradar"), &url);
    thread::sleep(Duration::from_millis(500));

    watcher.terminate();

    let (succeeded, log) = watcher.wait_for_exit(Duration::from_secs(3));
    assert!(succeeded, "{log}");
}

/// The file is unreadable by its mode, or a directory when the tests run as root.
#[test]
fn bad_chunks_are_logged_in_one_line_and_do_not_hold_up_others() {
    let (server, url) = listen();
    let spool = tempfile::tempdir().unwrap();
    let ready = spool.path().join("ready");
    fs::create_dir(&ready).unwrap();
    for name in ["01.ndjson", "02.ndjson"] {
        fs::create_dir(ready.join(name)).unwrap();
    }
    let bad = ready.join("0.ndjson");
    fs::write(&bad, "private content").unwrap();
    fs::set_permissions(&bad, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&bad).is_ok() {
        fs::remove_file(&bad).unwrap();
        fs::create_dir(&bad).unwrap();
    }
    fs::write(ready.join("1.ndjson"), fixture("chunk-requests.ndjson")).unwrap();
    let mut watcher = Watcher::start(spool.path(), &url);

    let request = answer(&server, ACCEPTED);
    assert_eq!(content(&request), fixture("chunk-requests.ndjson"));
    watcher.wait_for_empty_batches();

    let log = watcher.kill();
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(log.starts_with("3 problems, the first: "), "{log}");
    assert!(log.contains("/ready/0"), "{log}");
    assert!(!log.contains("private content"), "{log}");
    assert!(fs::symlink_metadata(&bad).is_ok());
}

/// Puts something at a path of a spool that neither the app nor the watcher would.
type Plant = fn(&Path, &Path);

fn make_pipe(path: &Path, _outside: &Path) {
    let status = Command::new("mkfifo").arg(path).status().unwrap();
    assert!(status.success());
}

fn make_sparse_file(path: &Path, _outside: &Path) {
    let file = fs::File::create(path).unwrap();
    file.set_len(64 * MIB as u64).unwrap();
}

const PLANTS: [(&str, Plant); 4] = [
    ("pipe", make_pipe),
    ("link", |path, outside| symlink(outside, path).unwrap()),
    ("directory", |path, _| fs::create_dir(path).unwrap()),
    ("sparse", make_sparse_file),
];

/// Delivers a chunk that waits beside something strange, and one that comes later. Returns the log.
fn deliver_beside(plant: impl FnOnce(&Path)) -> String {
    let (server, url) = listen();
    let spool = tempfile::tempdir().unwrap();
    for directory in ["ready", "batches"] {
        fs::create_dir(spool.path().join(directory)).unwrap();
    }
    plant(spool.path());
    let received = confirm_all(server);
    let add = |event: &str| {
        let chunk = spool.path().join(format!("ready/{event}.ndjson"));
        let unfinished = spool.path().join("unfinished");
        fs::write(&unfinished, format!("{event}\n")).unwrap();
        fs::rename(unfinished, chunk).unwrap();
    };
    let arrived = || {
        let contents: Vec<_> = received.lock().unwrap().values().cloned().collect();
        String::from_utf8(contents.concat()).unwrap()
    };

    add("zz-first");
    let mut watcher = Watcher::start(spool.path(), &url);
    wait_until("the first event has arrived", || !arrived().is_empty());
    add("zz-second");
    wait_until("the second event has arrived", || {
        arrived().contains("second")
    });

    let mut events: Vec<_> = arrived().lines().map(str::to_owned).collect();
    events.sort();
    assert_eq!(events, ["zz-first", "zz-second"]);
    watcher.kill()
}

/// A file outside the spool, which must never be read, sent or deleted.
fn private_file() -> tempfile::NamedTempFile {
    let mut file = tempfile::Builder::new()
        .suffix(".ndjson")
        .tempfile()
        .unwrap();
    file.write_all(b"private content\n").unwrap();
    file
}

fn assert_private_file_is_untouched(file: &tempfile::NamedTempFile, log: &str) {
    assert_eq!(fs::read(file.path()).unwrap(), b"private content\n");
    assert!(!log.contains("private content"), "{log}");
}

#[test]
fn leaves_strange_files_alone_and_delivers_what_comes_after_them() {
    thread::scope(|scope| {
        for name in ["ready/1.ndjson", "batches/1.sources", "batches/1.gz"] {
            for (kind, plant) in PLANTS {
                scope.spawn(move || {
                    let outside = private_file();
                    let log = deliver_beside(|spool| {
                        plant(&spool.join(name), outside.path());
                        if name.ends_with(".sources") {
                            fs::write(spool.join("batches/1.gz"), "not a batch").unwrap();
                        }
                    });

                    assert_eq!(log.lines().count(), 1, "{kind} as {name}: {log}");
                    assert!(
                        log.contains(&format!("/{name} was left alone: ")),
                        "{kind} as {name}: {log}"
                    );
                    assert_private_file_is_untouched(&outside, &log);
                });
            }
        }
    });
}

#[test]
fn a_forged_source_list_deletes_nothing_outside_the_spool() {
    let outside = private_file();
    let log = deliver_beside(|spool| {
        let list = format!("zz-first.ndjson\n{}\n", outside.path().display());
        fs::write(spool.join("batches/1.sources"), list).unwrap();
        fs::write(spool.join("batches/1.gz"), "not a batch").unwrap();
    });

    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(
        log.contains("/batches/1.sources was left alone: not a list of chunks"),
        "{log}"
    );
    assert_private_file_is_untouched(&outside, &log);
}

#[test]
fn a_file_name_cannot_write_to_the_terminal_or_forge_a_line() {
    let log = deliver_beside(|spool| {
        fs::create_dir(spool.join("ready/1\u{1b}[2J\nall is well.ndjson")).unwrap();
        fs::create_dir(spool.join("batches/2\u{1b}[2J\nall is well.gz")).unwrap();
    });

    assert_eq!(log.lines().count(), 2, "{log}");
    assert!(
        log.contains("/ready/1\u{fffd}[2J\u{fffd}all is well.ndjson was left alone"),
        "{log}"
    );
    assert!(
        log.contains("batch 2\u{fffd}[2J\u{fffd}all is well kept: "),
        "{log}"
    );
    assert!(!log.contains('\u{1b}'), "{log}");
}

/// The address of a server that only a proxy can find.
const BEHIND_PROXY: &str = "http://laradar.invalid:80";

/// Credentials of a proxy as a setting holds them, and each form of the password that no output may contain.
const CREDENTIALS: &str = "user:p%40ss%2F";
const PASSWORD_FORMS: [&str; 3] = ["p@ss/", "p%40ss%2F", "dXNlcjpwQHNzLw"];

fn assert_no_password(log: &str) {
    for form in PASSWORD_FORMS {
        assert!(!log.contains(form), "{log}");
    }
}

/// The address of a listener, as `host:port`.
fn address(listener: &TcpListener) -> String {
    listener.local_addr().unwrap().to_string()
}

fn assert_no_connection(listener: &TcpListener) {
    listener.set_nonblocking(true).unwrap();
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

#[test]
fn delivers_through_a_proxy() {
    let (server, url) = listen();
    let spool = spool_with_chunks();
    let watcher = Watcher::start(spool.path(), &url);
    let mut direct = answer(&server, ACCEPTED);
    watcher.wait_for_empty_batches();

    let proxy = Proxy::start(&address(&server), |_, _| Decision::Tunnel);
    let spool = spool_with_chunks();
    let watcher = Watcher::start_with(
        spool.path(),
        BEHIND_PROXY,
        &[("LARADAR_PROXY", &proxy.url())],
    );
    let mut tunnelled = answer(&server, ACCEPTED);
    watcher.wait_for_empty_batches();

    let heads = proxy.heads();
    assert_eq!(heads.len(), 1);
    assert!(
        heads[0].starts_with("CONNECT laradar.invalid:80 HTTP/1.1\r\n"),
        "{}",
        heads[0]
    );
    assert_eq!(content(&tunnelled), fixture("batch.ndjson"));
    assert_eq!(tunnelled.line, direct.line);
    assert_eq!(tunnelled.body, direct.body);
    for request in [&mut direct, &mut tunnelled] {
        for own in ["host", "laradar-batch-id"] {
            assert!(request.headers.remove(own).is_some());
        }
    }
    assert_eq!(tunnelled.headers, direct.headers);
}

#[test]
fn gives_the_proxy_its_credentials() {
    let (server, _) = listen();
    let proxy = Proxy::start(&address(&server), |_, _| Decision::Tunnel);
    let spool = spool_with_chunks();
    let setting = format!("http://{CREDENTIALS}@{}", proxy.address());
    let watcher = Watcher::start_with(spool.path(), BEHIND_PROXY, &[("LARADAR_PROXY", &setting)]);

    let request = answer(&server, ACCEPTED);
    watcher.wait_for_empty_batches();

    let head = proxy.heads().remove(0);
    assert!(
        head.contains("\r\nProxy-Authorization: Basic dXNlcjpwQHNzLw==\r\n"),
        "{head}"
    );
    assert!(!head.to_ascii_lowercase().contains("\r\nauthorization:"));
    assert!(!head.contains(TOKEN));
    assert!(!request.headers.contains_key("proxy-authorization"));
    assert_eq!(request.headers["authorization"], format!("Bearer {TOKEN}"));
}

#[test]
fn ignores_all_other_proxy_variables() {
    let (server, url) = listen();
    let (unused, unused_url) = listen();
    let others = |no_proxy| {
        [
            ("HTTPS_PROXY", unused_url.as_str()),
            ("https_proxy", &unused_url),
            ("HTTP_PROXY", &unused_url),
            ("http_proxy", &unused_url),
            ("ALL_PROXY", &unused_url),
            ("all_proxy", &unused_url),
            ("NO_PROXY", no_proxy),
            ("no_proxy", no_proxy),
        ]
    };

    let spool = spool_with_chunks();
    let watcher = Watcher::start_with(spool.path(), &url, &others("elsewhere.invalid"));
    answer(&server, ACCEPTED);
    watcher.wait_for_empty_batches();

    let proxy = Proxy::start(&address(&server), |_, _| Decision::Tunnel);
    let proxy_url = proxy.url();
    let variables = [
        others("*").as_slice(),
        &[("LARADAR_PROXY", proxy_url.as_str())],
    ]
    .concat();
    let spool = spool_with_chunks();
    let watcher = Watcher::start_with(spool.path(), &url, &variables);
    answer(&server, ACCEPTED);
    watcher.wait_for_empty_batches();

    assert_eq!(proxy.heads().len(), 1);
    assert_no_connection(&unused);
}

#[test]
fn does_not_follow_a_redirect_through_a_proxy() {
    let (server, _) = listen();
    let (target, target_url) = listen();
    let proxy = Proxy::start(&address(&server), |_, _| Decision::Tunnel);
    let spool = spool_with_chunks();
    let mut watcher = Watcher::start_with(
        spool.path(),
        BEHIND_PROXY,
        &[("LARADAR_PROXY", &proxy.url())],
    );

    let request = answer(
        &server,
        &format!(
            "HTTP/1.1 302 Found\r\nLocation: {target_url}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ),
    );

    let log = watcher.first_log_line();
    assert!(log.contains("the server answered 302"), "{log}");
    let batch_id = &request.headers["laradar-batch-id"];
    assert_eq!(watcher.batches(), [format!("{batch_id}.gz")]);
    assert_eq!(proxy.heads().len(), 1);
    assert_no_connection(&target);
}

#[test]
fn names_what_the_proxy_did() {
    let needs_credentials =
        "answered 407. LARADAR_PROXY needs a user name and a password that it accepts";
    let refused = |status| {
        format!(
            "refused the tunnel with {status}. It must allow CONNECT to the host and port of LARADAR_URL"
        )
    };
    let cases = [
        (
            "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic\r\n\r\n",
            needs_credentials.to_owned(),
        ),
        ("HTTP/1.1 403 Forbidden\r\n\r\n", refused(403)),
        (
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/\r\n\r\n",
            refused(302),
        ),
        (ACCEPTED, refused(202)),
        (
            "HTTP/1.1 503 Service Unavailable\r\n\r\n",
            "refused the tunnel with 503. It could not reach the host and port of LARADAR_URL: \
             Laradar may be down, or the address wrong"
                .to_owned(),
        ),
    ];
    for (response, expected) in cases {
        let (server, _) = listen();
        let proxy = Proxy::start(&address(&server), move |_, _| Decision::Answer(response));
        let spool = spool_with_chunks();
        let setting = format!("http://{CREDENTIALS}@{}", proxy.address());
        let mut watcher =
            Watcher::start_with(spool.path(), BEHIND_PROXY, &[("LARADAR_PROXY", &setting)]);

        let log = watcher.first_log_line();

        let batches = watcher.batches();
        assert_eq!(batches.len(), 1, "{log}");
        let batch_id = batches[0].strip_suffix(".gz").unwrap();
        assert_eq!(
            log.trim_end(),
            format!(
                "batch {batch_id} kept: the proxy {} {expected}",
                proxy.address()
            )
        );
        assert_no_password(&log);
        assert_no_connection(&server);
    }
}

/// Another program may take the free port before the proxy gets it. The test then begins again with another.
#[test]
fn names_a_proxy_that_is_away() {
    let found_its_port_free = (0..5).any(|_| delivers_once_the_proxy_is_there());
    assert!(found_its_port_free, "every port was taken by others");
}

/// Runs a watcher whose proxy starts only after the first attempt. Returns false, without having judged
/// anything, if the port of the proxy was taken meanwhile.
fn delivers_once_the_proxy_is_there() -> bool {
    let (server, _) = listen();
    let proxy_address = address(&listen().0);
    let spool = spool_with_chunks();
    let setting = format!("http://{CREDENTIALS}@{proxy_address}");
    let mut watcher =
        Watcher::start_with(spool.path(), BEHIND_PROXY, &[("LARADAR_PROXY", &setting)]);

    let log = watcher.first_log_line();
    let batches = watcher.batches();
    let Ok(listener) = TcpListener::bind(&proxy_address) else {
        return false;
    };
    assert_eq!(batches.len(), 1, "{log}");
    let batch_id = batches[0].strip_suffix(".gz").unwrap();
    assert!(
        log.starts_with(&format!(
            "batch {batch_id} kept: cannot reach the proxy {proxy_address}: "
        )),
        "{log}"
    );
    assert_no_password(&log);

    let _proxy = Proxy::start_on(listener, &address(&server), |_, _| Decision::Tunnel);
    let request = answer(&server, ACCEPTED);
    assert_eq!(request.headers["laradar-batch-id"], batch_id);
    watcher.wait_for_empty_batches();
    true
}

#[test]
fn sends_a_batch_again_unchanged_after_the_proxy_cut_it() {
    let (server, _) = listen();
    let proxy = Proxy::start(&address(&server), |number, _| match number {
        1 | 2 => Decision::Cut(64 * 1024),
        _ => Decision::Tunnel,
    });
    let spool = spool_with_a_large_chunk();
    let setting = format!("http://{CREDENTIALS}@{}", proxy.address());
    let mut watcher =
        Watcher::start_with(spool.path(), BEHIND_PROXY, &[("LARADAR_PROXY", &setting)]);

    let (mut connection, delivered) = receive(&server);
    let batch_id = &delivered.headers["laradar-batch-id"];
    assert_eq!(watcher.batches(), [format!("{batch_id}.gz")]);
    connection.write_all(ACCEPTED.as_bytes()).unwrap();
    watcher.wait_for_empty_batches();

    let cut_uploads = proxy.cut();
    assert_eq!(cut_uploads.len(), 2);
    for upload in &cut_uploads {
        assert_eq!(upload.len(), 64 * 1024);
        let end = upload
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .unwrap();
        let head = String::from_utf8(upload[..end].to_vec()).unwrap();
        let headers: HashMap<_, _> = head
            .lines()
            .filter_map(|line| line.split_once(": "))
            .map(|(name, value)| (name.to_ascii_lowercase(), value.to_owned()))
            .collect();
        for name in [
            "laradar-batch-id",
            "laradar-content-sha256",
            "content-length",
        ] {
            assert_eq!(headers[name], delivered.headers[name]);
        }
        assert!(delivered.body.starts_with(&upload[end + 4..]));
    }
    assert!(content(&delivered) == large_content());

    let log = watcher.kill();
    assert!(
        log.contains(&format!(
            "through the proxy {}: the connection broke during the upload",
            proxy.address()
        )),
        "{log}"
    );
    assert_no_password(&log);
}

/// The listener never answers, so it receives all that the watcher says before it trusts the server.
#[test]
fn sends_nothing_readable_through_the_proxy_for_https() {
    let (server, _) = listen();
    let proxy = Proxy::start(&address(&server), |_, _| Decision::Tunnel);
    let spool = spool_with_chunks();
    let _watcher = Watcher::start_with(
        spool.path(),
        "https://laradar.invalid",
        &[("LARADAR_PROXY", &proxy.url())],
    );

    let mut stream = accept_within(&server, Duration::from_secs(20));
    let mut sent = vec![0];
    stream.read_exact(&mut sent).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let _ = stream.read_to_end(&mut sent);

    let head = proxy.heads().remove(0);
    assert!(
        head.starts_with("CONNECT laradar.invalid:443 HTTP/1.1\r\n"),
        "{head}"
    );
    assert!(!head.contains(TOKEN));
    assert_eq!(sent[0], 22, "not a TLS handshake");
    assert!(sent.len() > 100);
    assert!(
        !sent
            .windows(TOKEN.len())
            .any(|bytes| bytes == TOKEN.as_bytes())
    );
}

#[test]
fn refuses_to_start_with_an_unusable_proxy() {
    let (server, url) = listen();
    let spool = spool_with_chunks();

    let (succeeded, log) = Watcher::start_with(
        spool.path(),
        &url,
        &[("LARADAR_PROXY", "https://user:hidden@127.0.0.1:3128")],
    )
    .wait_for_exit(Duration::from_secs(10));

    assert!(!succeeded);
    assert_eq!(
        log.trim_end(),
        "Error: LARADAR_PROXY cannot be used: it must begin with http://, because only HTTP proxies are \
         supported"
    );
    assert_no_connection(&server);
}

#[test]
fn refuses_to_start_with_an_unusable_file_of_certificates() {
    let (server, url) = listen();
    let spool = spool_with_chunks();
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("missing.pem");
    let text = directory.path().join("text.pem");
    fs::write(&text, "hidden text").unwrap();
    let cases = [
        (
            missing.as_path(),
            format!(
                "cannot read {}: No such file or directory (os error 2)",
                missing.display()
            ),
        ),
        (
            directory.path(),
            format!(
                "cannot read {}: Is a directory (os error 21)",
                directory.path().display()
            ),
        ),
        (
            &text,
            format!("{} is not a PEM file with certificates", text.display()),
        ),
    ];
    for (path, expected) in cases {
        let (succeeded, log) = Watcher::start_with(
            spool.path(),
            &url,
            &[("LARADAR_CA_FILE", path.to_str().unwrap())],
        )
        .wait_for_exit(Duration::from_secs(10));

        assert!(!succeeded);
        assert_eq!(
            log.trim_end(),
            format!("Error: LARADAR_CA_FILE cannot be used: {expected}")
        );
    }
    assert_no_connection(&server);
}

/// A file with two authorities, of which the second signed the certificate of the server.
fn two_authorities() -> tempfile::NamedTempFile {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    for name in [tls::OTHER, tls::AUTHORITY] {
        file.write_all(&fs::read(tls::file(name)).unwrap()).unwrap();
    }
    file
}

/// Asserts that the only connection was trusted, and that the token and the batch arrived on it.
fn assert_one_delivery(server: &Tls, request: &Request) {
    assert_eq!(request.line, "POST /api/v1/ingest HTTP/1.1");
    assert_eq!(request.headers["authorization"], format!("Bearer {TOKEN}"));
    assert_eq!(content(request), fixture("batch.ndjson"));

    let connections = server.connections();
    assert_eq!(connections.len(), 1, "{connections:?}");
    assert!(
        matches!(&connections[0], Connection::Received(bytes) if bytes.ends_with(&request.body)),
        "{connections:?}"
    );
}

/// The file is tried before the public authorities, or there would be a refused connection too.
#[test]
fn delivers_over_https_with_a_certificate_of_a_private_authority() {
    let both = two_authorities();
    for authorities in [
        tls::setting(tls::AUTHORITY).as_str(),
        both.path().to_str().unwrap(),
    ] {
        let (target, _) = listen();
        let server = Tls::start(&address(&target));
        let spool = spool_with_chunks();
        let watcher = Watcher::start_with(
            spool.path(),
            &server.url(),
            &[("LARADAR_CA_FILE", authorities)],
        );

        let request = answer(&target, ACCEPTED);
        watcher.wait_for_empty_batches();

        assert_one_delivery(&server, &request);
    }
}

/// Runs a watcher with these settings until it reports the batch, and asserts that the certificate was the
/// reason, that the batch is still there, and that the server received nothing in `connections` attempts.
fn assert_not_trusted(
    url: Option<&str>,
    variables: &[(&str, &str)],
    connections: usize,
    before: &str,
) {
    let (target, _) = listen();
    let server = Tls::start(&address(&target));
    let proxy = Proxy::start(server.address(), |_, _| Decision::Tunnel);
    let proxy_url = proxy.url();
    let mut variables = variables.to_vec();
    if url.is_some() {
        variables.push(("LARADAR_PROXY", &proxy_url));
    }
    let spool = spool_with_chunks();
    let mut watcher = Watcher::start_with(spool.path(), url.unwrap_or(&server.url()), &variables);

    let line = watcher.first_log_line();
    let _ = watcher.process.kill();
    let _ = watcher.process.wait();

    let before = before.replace("{}", proxy.address());
    assert!(
        line.contains(&format!(
            " kept: {before}the certificate of the server is not trusted: io: invalid peer certificate: \
             UnknownIssuer. If an authority of your own signed it, LARADAR_CA_FILE must name a PEM file with \
             the certificate of that authority"
        )),
        "{line}"
    );
    assert!(!line.contains(TOKEN));
    assert_eq!(watcher.batches().len(), 1);
    assert_eq!(
        server.connections(),
        vec![Connection::Refused; connections],
        "{variables:?}"
    );
    assert_no_connection(&target);

    let heads = proxy.heads();
    assert_eq!(heads.len(), if url.is_some() { connections } else { 0 });
    for head in heads {
        assert!(
            head.starts_with("CONNECT laradar.invalid:443 HTTP/1.1\r\n"),
            "{head}"
        );
        assert!(!head.contains(TOKEN));
    }
}

#[test]
fn keeps_the_batch_when_the_certificate_is_not_trusted() {
    assert_not_trusted(None, &[], 1, "");
    assert_not_trusted(None, &[("LARADAR_CA_FILE", "")], 1, "");
}

/// The second connection shows that the public authorities were asked as well.
#[test]
fn asks_the_public_authorities_too_when_the_file_does_not_know_the_servers() {
    for name in [tls::SAME_NAME, tls::OTHER] {
        let authorities = tls::setting(name);
        assert_not_trusted(None, &[("LARADAR_CA_FILE", &authorities)], 2, "");
    }
}

/// The watcher tells these apart from other errors by their text, and so takes the public authorities for both.
#[test]
fn an_authority_that_is_not_trusted_has_one_of_two_texts() {
    for (name, reason) in [
        (tls::SAME_NAME, "BadSignature"),
        (tls::OTHER, "UnknownIssuer"),
    ] {
        let pem = fs::read(tls::file(name)).unwrap();
        let authority = ureq::tls::Certificate::from_pem(&pem).unwrap();
        let client: ureq::Agent = ureq::Agent::config_builder()
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .root_certs([authority].into())
                    .build(),
            )
            .build()
            .into();
        let (target, _) = listen();
        let server = Tls::start(&address(&target));

        let error = client.get(server.url()).call().unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("io: invalid peer certificate: {reason}")
        );
        assert_eq!(server.connections(), [Connection::Refused]);
    }
}

/// The address of a server with TLS that only a proxy can find.
const HTTPS_BEHIND_PROXY: &str = "https://laradar.invalid";

#[test]
fn delivers_over_https_through_a_proxy_with_a_private_authority() {
    let (target, _) = listen();
    let server = Tls::start(&address(&target));
    let proxy = Proxy::start(server.address(), |_, _| Decision::Tunnel);
    let spool = spool_with_chunks();
    let watcher = Watcher::start_with(
        spool.path(),
        HTTPS_BEHIND_PROXY,
        &[
            ("LARADAR_PROXY", &proxy.url()),
            ("LARADAR_CA_FILE", &tls::setting(tls::AUTHORITY)),
        ],
    );

    let request = answer(&target, ACCEPTED);
    watcher.wait_for_empty_batches();

    assert_one_delivery(&server, &request);
    let heads = proxy.heads();
    assert_eq!(heads.len(), 1);
    assert!(
        heads[0].starts_with("CONNECT laradar.invalid:443 HTTP/1.1\r\n"),
        "{}",
        heads[0]
    );
    assert!(!heads[0].contains(TOKEN));
}

#[test]
fn keeps_the_batch_when_the_certificate_is_not_trusted_through_a_proxy() {
    let through = "through the proxy {}: ";
    let url = Some(HTTPS_BEHIND_PROXY);
    assert_not_trusted(url, &[], 1, through);
    for name in [tls::SAME_NAME, tls::OTHER] {
        let authorities = tls::setting(name);
        assert_not_trusted(url, &[("LARADAR_CA_FILE", &authorities)], 2, through);
    }
}

#[test]
fn refuses_to_start_without_configuration() {
    let output = command().output().unwrap();

    assert!(!output.status.success());
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(message.contains("LARADAR_URL"), "{message}");
}
