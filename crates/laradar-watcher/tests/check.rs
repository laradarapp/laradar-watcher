//! Runs `laradar-watcher check` against a real spool and a real socket.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

mod proxy;
mod tls;

use proxy::{Decision, Proxy};
use tls::{Connection, Tls};

const TOKEN: &str = "secret-token";

/// Starts a server that answers the probe with `status` and refuses everything else. Returns its URL.
fn serve(status: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    thread::spawn(move || {
        for stream in listener.incoming() {
            answer(&stream.unwrap(), status);
        }
    });
    url
}

/// Reads the whole request, because closing a connection with unread data can destroy the answer.
fn answer(mut stream: &TcpStream, status: &str) {
    let mut reader = BufReader::new(stream);
    let lines: Vec<_> = reader
        .by_ref()
        .lines()
        .map(Result::unwrap_or_default)
        .take_while(|line| !line.is_empty())
        .map(|line| line.to_ascii_lowercase())
        .collect();
    let length = lines
        .iter()
        .find_map(|line| line.strip_prefix("content-length: "))
        .map_or(0, |length| length.parse().unwrap());
    let _ = reader.read_exact(&mut vec![0; length]);

    let is_probe = lines
        .first()
        .is_some_and(|line| line == "get /api/v1/ingest http/1.1")
        && lines.contains(&format!("authorization: bearer {TOKEN}"));
    let status = if is_probe { status } else { "400 Bad Request" };
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nLocation: /elsewhere\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
}

/// A spool as the beacon leaves it, with one waiting chunk.
fn spool() -> TempDir {
    let spool = tempfile::tempdir().unwrap();
    fs::create_dir(spool.path().join("ready")).unwrap();
    fs::write(spool.path().join("ready/1.ndjson"), "{}\n").unwrap();
    spool
}

fn command(spool: &Path, url: &str, token: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_laradar-watcher"));
    command
        .env_clear()
        .env("LARADAR_URL", url)
        .env("LARADAR_TOKEN", token)
        .env("LARADAR_SPOOL", spool);
    command
}

/// Runs the check. Returns whether it passed, and all it printed.
fn check(spool: &Path, url: &str, token: &str) -> (bool, String) {
    run_check(command(spool, url, token))
}

/// Runs the check through the proxy that `setting` names.
fn check_through(setting: &str, spool: &Path, url: &str) -> (bool, String) {
    let mut command = command(spool, url, TOKEN);
    command.env("LARADAR_PROXY", setting);
    run_check(command)
}

fn run_check(mut command: Command) -> (bool, String) {
    let output = command.arg("check").output().unwrap();
    let printed = [output.stdout, output.stderr].concat();
    let printed = String::from_utf8(printed).unwrap();
    assert!(!printed.contains(TOKEN), "{printed}");
    (output.status.success(), printed)
}

/// Every file below a directory, with its content.
fn files(directory: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(self::files(&path));
        } else {
            files.insert(path.display().to_string(), fs::read(&path).unwrap());
        }
    }
    files
}

/// Asserts that the check fails in exactly one respect, and says so.
fn assert_fails(spool: &Path, url: &str, token: &str, expected: &str) {
    assert_one_failure(check(spool, url, token), expected);
}

fn assert_one_failure((passed, printed): (bool, String), expected: &str) {
    assert!(!passed, "{printed}");
    let failures: Vec<_> = printed
        .lines()
        .filter(|line| line.starts_with("failed: "))
        .collect();
    assert_eq!(failures.len(), 1, "{printed}");
    assert!(printed.contains(expected), "{printed}");
}

#[test]
fn passes_on_a_correct_setup_and_changes_nothing() {
    let spool = spool();
    let url = serve("204 No Content");
    let before = files(spool.path());

    let (passed, printed) = check(spool.path(), &url, TOKEN);

    assert!(passed, "{printed}");
    assert_eq!(printed.lines().count(), 3, "{printed}");
    assert_eq!(files(spool.path()), before);
}

#[test]
fn passes_beside_a_running_watcher() {
    let spool = spool();
    let url = serve("204 No Content");
    let mut watcher = command(spool.path(), &url, TOKEN)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(watcher.stderr.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert!(line.contains("answered 400"), "{line}");
    let before = files(spool.path());

    let (passed, printed) = check(spool.path(), &url, TOKEN);

    let after = files(spool.path());
    let still_runs = watcher.try_wait().unwrap().is_none();
    watcher.kill().unwrap();
    watcher.wait().unwrap();
    assert!(passed, "{printed}");
    assert_eq!(printed.lines().count(), 5, "{printed}");
    assert_eq!(after, before);
    assert!(still_runs);
}

#[test]
fn names_what_is_wrong_with_the_server() {
    let spool = spool();
    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    };
    let cases = [
        (closed, "cannot reach the server"),
        (
            serve("401 Unauthorized"),
            "answered 401. LARADAR_TOKEN is wrong",
        ),
        (
            serve("503 Service Unavailable"),
            "answered 503. Laradar cannot accept",
        ),
        (serve("302 Found"), "answered 302. LARADAR_URL redirects"),
        (serve("200 OK"), "answered 200"),
    ];
    for (url, expected) in cases {
        assert_fails(spool.path(), &url, TOKEN, expected);
    }
}

#[test]
fn names_malformed_settings() {
    let spool = spool();
    let url = serve("204 No Content");
    let malformed = "LARADAR_URL or LARADAR_TOKEN is malformed";

    assert_fails(spool.path(), &url, &format!("{TOKEN}\n"), malformed);
    for url in [
        "laradar.example",
        "http://",
        "http://laradar example",
        "ftp://laradar.example",
    ] {
        assert_fails(spool.path(), url, TOKEN, malformed);
    }
}

#[test]
fn names_a_missing_spool_and_still_checks_the_server() {
    let spool = spool();
    let url = serve("401 Unauthorized");

    let (passed, printed) = check(&spool.path().join("missing"), &url, TOKEN);

    assert!(!passed);
    assert!(
        printed.contains("the app has not written to the spool yet"),
        "{printed}"
    );
    assert!(printed.contains("LARADAR_TOKEN is wrong"), "{printed}");
}

#[test]
fn does_not_call_a_spool_missing_that_it_cannot_look_up() {
    let spool = spool();
    let url = serve("204 No Content");

    let (passed, printed) = check(&spool.path().join("ready/1.ndjson/spool"), &url, TOKEN);

    assert!(!passed);
    assert!(printed.contains("failed: cannot list"), "{printed}");
    assert!(!printed.contains("does not exist"), "{printed}");
}

/// `ready/` is unusable by its mode, or a file when the tests run as root.
#[test]
fn names_an_unusable_directory() {
    let spool = spool();
    let url = serve("204 No Content");
    let ready = spool.path().join("ready");
    fs::set_permissions(&ready, fs::Permissions::from_mode(0o555)).unwrap();
    if fs::write(ready.join("probe"), "").is_ok() {
        fs::remove_dir_all(&ready).unwrap();
        fs::write(&ready, "").unwrap();
    }

    assert_fails(spool.path(), &url, TOKEN, &ready.display().to_string());

    fs::set_permissions(&ready, fs::Permissions::from_mode(0o755)).unwrap();
}

/// The chunk is unreadable by its mode, or a directory when the tests run as root.
#[test]
fn names_a_chunk_that_cannot_be_read() {
    let spool = spool();
    let url = serve("204 No Content");
    let chunk = spool.path().join("ready/1.ndjson");
    fs::set_permissions(&chunk, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&chunk).is_ok() {
        fs::remove_file(&chunk).unwrap();
        fs::create_dir(&chunk).unwrap();
    }

    assert_fails(spool.path(), &url, TOKEN, "1.ndjson");
}

#[test]
fn names_a_lock_file_that_a_watcher_could_not_use() {
    let spool = spool();
    let url = serve("204 No Content");
    let lock = spool.path().join("watcher.lock");

    fs::create_dir(&lock).unwrap();
    assert_fails(
        spool.path(),
        &url,
        TOKEN,
        "watcher.lock: not a regular file",
    );
    fs::remove_dir(&lock).unwrap();

    fs::write(&lock, "").unwrap();
    assert!(check(spool.path(), &url, TOKEN).0);
    fs::set_permissions(&lock, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&lock).is_err() {
        assert_fails(spool.path(), &url, TOKEN, "cannot open");
    }
}

/// The address of a server that only a proxy can find.
const BEHIND_PROXY: &str = "http://laradar.invalid";

#[test]
fn passes_through_a_proxy() {
    let spool = spool();
    let server = serve("204 No Content");
    let proxy = Proxy::start(server.trim_start_matches("http://"), |_, _| {
        Decision::Tunnel
    });

    let (passed, printed) = check_through(&proxy.url(), spool.path(), BEHIND_PROXY);

    assert!(passed, "{printed}");
    assert!(
        printed.contains(&format!(
            "ok: the server accepts LARADAR_URL and LARADAR_TOKEN, through the proxy {}\n",
            proxy.address()
        )),
        "{printed}"
    );
    assert!(
        printed.starts_with("warning: LARADAR_URL is not encrypted"),
        "{printed}"
    );
    assert_eq!(printed.matches("warning: ").count(), 1, "{printed}");
    assert_eq!(proxy.heads().len(), 1);
}

#[test]
fn names_what_is_wrong_on_the_way_through_a_proxy() {
    let spool = spool();
    let server = serve("401 Unauthorized");
    let target = server.trim_start_matches("http://");
    let answering = |answer| Proxy::start(target, move |_, _| Decision::Answer(answer));
    let tunnel = Proxy::start(target, |_, _| Decision::Tunnel);
    let wants_credentials = answering(
        "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic\r\n\r\n",
    );
    let refuses = answering("HTTP/1.1 403 Forbidden\r\n\r\n");
    let cannot_connect = answering("HTTP/1.1 503 Service Unavailable\r\n\r\n");
    let cases = [
        (
            tunnel.address(),
            "failed: the server was reached through the proxy {}, but answered 401. LARADAR_TOKEN is wrong",
        ),
        (
            wants_credentials.address(),
            "failed: the proxy {} answered 407. LARADAR_PROXY needs a user name and a password",
        ),
        (
            refuses.address(),
            "failed: the proxy {} refused the tunnel with 403. It must allow CONNECT",
        ),
        (
            cannot_connect.address(),
            "failed: the proxy {} refused the tunnel with 503. It could not reach the host and port of \
             LARADAR_URL: Laradar may be down, or the address wrong",
        ),
        ("127.0.0.1:1", "failed: cannot reach the proxy {}: "),
    ];
    for (address, expected) in cases {
        let setting = format!("http://user:p%40ss%2F@{address}");
        let (passed, printed) = check_through(&setting, spool.path(), BEHIND_PROXY);

        for form in ["p@ss/", "p%40ss%2F", "dXNlcjpwQHNzLw"] {
            assert!(!printed.contains(form), "{printed}");
        }
        assert_one_failure((passed, printed), &expected.replace("{}", address));
    }
}

#[test]
fn refuses_an_unusable_proxy() {
    let spool = spool();
    let url = serve("204 No Content");

    let (passed, printed) = check_through("https://user:hidden@127.0.0.1:3128", spool.path(), &url);

    assert!(!passed);
    assert_eq!(
        printed.trim_end(),
        "Error: LARADAR_PROXY cannot be used: it must begin with http://, because only HTTP proxies are \
         supported"
    );
}

#[test]
fn refuses_an_unusable_file_of_certificates() {
    let spool = spool();
    let url = serve("204 No Content");
    let file = spool.path().join("authority.pem");
    fs::write(&file, "hidden text").unwrap();
    let mut command = command(spool.path(), &url, TOKEN);
    command.env("LARADAR_CA_FILE", &file);

    let (passed, printed) = run_check(command);

    assert!(!passed);
    assert_eq!(
        printed.trim_end(),
        format!(
            "Error: LARADAR_CA_FILE cannot be used: {} is not a PEM file with certificates",
            file.display()
        )
    );
}

/// Runs the check over TLS, with this authority if there is one, directly or through a proxy. Returns its
/// result, what became of each connection, and how messages begin that name the proxy.
fn check_over_tls(
    authority: Option<&str>,
    is_proxied: bool,
) -> ((bool, String), Vec<Connection>, String) {
    let spool = spool();
    let target = serve("204 No Content");
    let server = Tls::start(target.trim_start_matches("http://"));
    let proxy = Proxy::start(server.address(), |_, _| Decision::Tunnel);
    let url = if is_proxied {
        "https://laradar.invalid".to_owned()
    } else {
        server.url()
    };
    let mut command = command(spool.path(), &url, TOKEN);
    if is_proxied {
        command.env("LARADAR_PROXY", proxy.url());
    }
    if let Some(name) = authority {
        command.env("LARADAR_CA_FILE", tls::file(name));
    }

    let result = run_check(command);

    let connections = server.connections();
    assert_eq!(
        proxy.heads().len(),
        if is_proxied { connections.len() } else { 0 }
    );
    let through = if is_proxied {
        format!("through the proxy {}", proxy.address())
    } else {
        String::new()
    };
    (result, connections, through)
}

#[test]
fn passes_with_a_certificate_of_a_private_authority() {
    for is_proxied in [false, true] {
        let ((passed, printed), connections, through) =
            check_over_tls(Some(tls::AUTHORITY), is_proxied);

        assert!(passed, "{printed}");
        assert!(printed.contains(&through), "{printed}");
        assert!(
            matches!(
                connections.as_slice(),
                [Connection::Received(bytes)] if bytes.starts_with(b"GET /api/v1/ingest ")
            ),
            "{connections:?}"
        );
    }
}

#[test]
fn names_a_certificate_that_is_not_trusted() {
    for is_proxied in [false, true] {
        for (authority, attempts) in [(None, 1), (Some(tls::SAME_NAME), 2), (Some(tls::OTHER), 2)] {
            let (result, connections, through) = check_over_tls(authority, is_proxied);

            let separator = if is_proxied { ": " } else { "" };
            assert_one_failure(
                result,
                &format!(
                    "failed: {through}{separator}the certificate of the server is not trusted: io: invalid \
                     peer certificate: UnknownIssuer. If an authority of your own signed it, LARADAR_CA_FILE \
                     must name a PEM file"
                ),
            );
            assert_eq!(
                connections,
                vec![Connection::Refused; attempts],
                "{authority:?}"
            );
        }
    }
}

#[test]
fn refuses_other_arguments() {
    for arguments in [["chekc"].as_slice(), &["check", "now"]] {
        let start = Instant::now();
        let output = command(Path::new("/nonexistent"), "http://127.0.0.1:1", TOKEN)
            .args(arguments)
            .output()
            .unwrap();

        assert!(!output.status.success());
        let message = String::from_utf8(output.stderr).unwrap();
        assert!(
            message.contains("usage: laradar-watcher [check]"),
            "{message}"
        );
        assert!(start.elapsed() < Duration::from_secs(10));
    }
}
