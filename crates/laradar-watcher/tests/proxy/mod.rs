//! A small HTTP proxy that runs in a thread of the test.
//!
//! Two test programs share it, and neither uses all of it.
#![allow(dead_code)]

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

/// What the proxy does with a request for a tunnel.
pub enum Decision {
    /// Opens it and passes on everything in both directions.
    Tunnel,
    /// Sends this answer and closes the connection.
    Answer(&'static str),
    /// Opens it, reads this many bytes from it, and closes the connection.
    Cut(usize),
}

/// A running proxy. It ends with the test program.
pub struct Proxy {
    address: String,
    seen: Arc<Mutex<Seen>>,
}

#[derive(Default)]
struct Seen {
    heads: Vec<String>,
    cut: Vec<Vec<u8>>,
}

impl Proxy {
    /// Starts a proxy whose tunnels all lead to `target`, whatever they ask for. `decide` is given the
    /// number of the connection, from 1, and the head of its request.
    pub fn start(target: &str, decide: impl Fn(usize, &str) -> Decision + Send + 'static) -> Self {
        Self::start_on(TcpListener::bind("127.0.0.1:0").unwrap(), target, decide)
    }

    /// Starts a proxy, as `start()` does, on a port of the caller's choice.
    pub fn start_on(
        listener: TcpListener,
        target: &str,
        decide: impl Fn(usize, &str) -> Decision + Send + 'static,
    ) -> Self {
        let proxy = Self {
            address: listener.local_addr().unwrap().to_string(),
            seen: Arc::default(),
        };
        let seen = Arc::clone(&proxy.seen);
        let target = target.to_owned();
        thread::spawn(move || {
            for client in listener.incoming() {
                let mut client = client.unwrap();
                let head = read_head(&mut client);
                let number = {
                    let mut seen = seen.lock().unwrap();
                    seen.heads.push(head.clone());
                    seen.heads.len()
                };
                match decide(number, &head) {
                    Decision::Tunnel => relay(client, &target),
                    Decision::Answer(answer) => {
                        let _ = client.write_all(answer.as_bytes());
                    }
                    Decision::Cut(length) => {
                        let mut bytes = Vec::new();
                        open(&mut client);
                        let _ = (&client).take(length as u64).read_to_end(&mut bytes);
                        seen.lock().unwrap().cut.push(bytes);
                    }
                }
            }
        });
        proxy
    }

    /// Where the proxy listens, as `host:port`.
    pub fn address(&self) -> &str {
        &self.address
    }

    /// The setting that names this proxy, without credentials.
    pub fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    /// The head of each request for a tunnel so far.
    pub fn heads(&self) -> Vec<String> {
        self.seen.lock().unwrap().heads.clone()
    }

    /// What arrived in each tunnel that was cut so far.
    pub fn cut(&self) -> Vec<Vec<u8>> {
        self.seen.lock().unwrap().cut.clone()
    }
}

/// Reads up to the empty line and not a byte further, because what follows belongs to the tunnel.
fn read_head(client: &mut TcpStream) -> String {
    let mut head = Vec::new();
    let mut byte = [0];
    while !head.ends_with(b"\r\n\r\n") && client.read_exact(&mut byte).is_ok() {
        head.extend(byte);
    }
    String::from_utf8(head).unwrap()
}

fn open(client: &mut TcpStream) {
    let _ = client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n");
}

/// Connects to `target` and passes everything on until both sides are done.
fn relay(mut client: TcpStream, target: &str) {
    let server = TcpStream::connect(target).unwrap();
    open(&mut client);
    let ways = [
        (client.try_clone().unwrap(), server.try_clone().unwrap()),
        (server, client),
    ];
    for (mut from, mut to) in ways {
        thread::spawn(move || {
            let _ = io::copy(&mut from, &mut to);
            let _ = to.shutdown(Shutdown::Write);
        });
    }
}
