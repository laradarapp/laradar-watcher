//! A small server that ends TLS in a thread of the test and hands each request to a plain listener.
//!
//! `make-certificates.sh` made its certificates. The one of the server is for `laradar.invalid`, `localhost` and
//! `127.0.0.1`, and `authority.pem` signed it. `same-name-authority.pem` has the same subject and another key, and
//! `other-authority.pem` has another subject.
//!
//! Two test programs share it, and neither uses all of it.
#![allow(dead_code)]

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rustls::crypto::aws_lc_rs;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

/// The authority that signed the certificate of the server.
pub const AUTHORITY: &str = "authority.pem";
/// An authority of the same name that did not.
pub const SAME_NAME: &str = "same-name-authority.pem";
/// An authority of another name.
pub const OTHER: &str = "other-authority.pem";

/// The path of a file beside this one.
pub fn file(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/tls")
        .join(name)
}

/// The same path, as the value of a setting.
pub fn setting(name: &str) -> String {
    file(name).into_os_string().into_string().unwrap()
}

/// What became of a connection.
#[derive(Clone, Debug, PartialEq)]
pub enum Connection {
    /// The client ended the handshake, with or without an alert.
    Refused,
    /// The handshake succeeded, and then this arrived, decrypted.
    Received(Vec<u8>),
}

/// A running server. It ends with the test program.
pub struct Tls {
    address: String,
    connections: Arc<Mutex<Vec<Connection>>>,
}

impl Tls {
    /// Starts a server that takes one connection after the other and passes its request to `target`.
    pub fn start(target: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = Self {
            address: listener.local_addr().unwrap().to_string(),
            connections: Arc::default(),
        };
        let connections = Arc::clone(&server.connections);
        let target = target.to_owned();
        let config = Arc::new(config());
        thread::spawn(move || {
            for client in listener.incoming() {
                let client = client.unwrap();
                serve(&client, &config, &target, &connections);
            }
        });
        server
    }

    /// Where the server listens, as `host:port`.
    pub fn address(&self) -> &str {
        &self.address
    }

    /// The address of the server, as `LARADAR_URL` takes it.
    pub fn url(&self) -> String {
        format!("https://{}", self.address)
    }

    /// Every connection so far. Call it only when no client is connecting any more.
    ///
    /// The server works through its connections in order. So once it has closed an empty one of our own, which
    /// does not count, it has recorded all before it.
    pub fn connections(&self) -> Vec<Connection> {
        let mut own = TcpStream::connect(&self.address).unwrap();
        own.shutdown(Shutdown::Write).unwrap();
        let _ = own.read_to_end(&mut Vec::new());

        let mut connections = self.connections.lock().unwrap();
        assert_eq!(connections.pop(), Some(Connection::Refused));
        connections.clone()
    }
}

fn config() -> ServerConfig {
    let certificate = CertificateDer::from_pem_file(file("server.pem")).unwrap();
    let key = PrivateKeyDer::from_pem_file(file("test-only-server.key")).unwrap();
    ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certificate], key)
        .unwrap()
}

/// Serves one connection. It is recorded before the request goes on to `target`, and so before any answer.
fn serve(
    mut client: &TcpStream,
    config: &Arc<ServerConfig>,
    target: &str,
    connections: &Mutex<Vec<Connection>>,
) {
    client
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut tls = ServerConnection::new(Arc::clone(config)).unwrap();
    while tls.is_handshaking() {
        if tls.complete_io(&mut client).is_err() {
            connections.lock().unwrap().push(Connection::Refused);
            return;
        }
    }

    let mut stream = StreamOwned::new(tls, client);
    let request = read_request(&mut stream);
    connections
        .lock()
        .unwrap()
        .push(Connection::Received(request.clone()));
    let _ = pass_on(&request, target, &mut stream);
}

/// Reads a request up to the end of its body, or whatever arrives before the client stops.
fn read_request(stream: &mut impl Read) -> Vec<u8> {
    let mut request = Vec::new();
    let mut byte = [0];
    while !request.ends_with(b"\r\n\r\n") {
        if !matches!(stream.read(&mut byte), Ok(1)) {
            return request;
        }
        request.extend(byte);
    }

    let length = String::from_utf8_lossy(&request)
        .to_ascii_lowercase()
        .lines()
        .find_map(|line| line.strip_prefix("content-length: ")?.parse().ok())
        .unwrap_or(0);
    let _ = stream.take(length).read_to_end(&mut request);
    request
}

/// Sends a request to `target`, and its answer back to the client.
fn pass_on(
    request: &[u8],
    target: &str,
    stream: &mut StreamOwned<ServerConnection, &TcpStream>,
) -> io::Result<()> {
    let mut server = TcpStream::connect(target)?;
    server.write_all(request)?;
    io::copy(&mut server, stream)?;
    stream.conn.send_close_notify();
    stream.flush()
}
