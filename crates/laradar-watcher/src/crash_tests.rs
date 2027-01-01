//! Stops the watcher, or lets one disk operation fail, at every point of sealing and delivering a
//! batch. Whatever happens, each event must arrive, and under one batch id only.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::{self, Permissions};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;

use flate2::read::GzDecoder;
use tempfile::TempDir;

use crate::agent::Agent;
use crate::clock::FakeClock;
use crate::disk::{Effect, FakeDisk, Fault};
use crate::error::Error;
use crate::shipper::Shipper;
use crate::spool::DiskSpool;

/// More operations than any run needs, so that a test cannot loop forever.
const MANY: usize = 100;

/// The operations of an undisturbed run. The first two close the directories to users outside the group.
const POINTS: usize = 15;

/// A spool with two waiting chunks, and the server it is delivered to.
struct World {
    root: TempDir,
    disk: FakeDisk,
    clock: FakeClock,
    /// Content of the batches that the server holds, by id.
    received: RefCell<BTreeMap<String, Vec<u8>>>,
}

/// Confirms every batch, unless the process that sends it was killed.
impl Shipper for &World {
    fn send(&self, batch_id: &str, body: &[u8]) -> Result<u16, Error> {
        if self.disk.is_stopped() {
            return Err(Error::Unreachable(ureq::Error::ConnectionFailed));
        }
        let mut received = self.received.borrow_mut();
        let known = received
            .entry(batch_id.to_owned())
            .or_insert_with(|| body.to_vec());
        assert_eq!(known, body, "batch {batch_id} changed");
        Ok(202)
    }
}

impl World {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("ready")).unwrap();
        for directory in ["", "ready"] {
            let path = root.path().join(directory);
            fs::set_permissions(path, Permissions::from_mode(0o775)).unwrap();
        }
        let world = Self {
            disk: FakeDisk::new(root.path()),
            clock: FakeClock::new(),
            received: RefCell::default(),
            root,
        };
        world.add_chunk("1");
        world.add_chunk("2");
        world
    }

    fn add_chunk(&self, event: &str) {
        let path = self.root.path().join(format!("ready/{event}.ndjson"));
        fs::write(path, format!("event {event}\n")).unwrap();
    }

    fn files(&self, directory: &str) -> Vec<String> {
        fs::read_dir(self.root.path().join(directory)).map_or_else(
            |_| Vec::new(),
            |entries| {
                entries
                    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                    .collect()
            },
        )
    }

    /// Runs a new watcher until it is stopped or has nothing left to do. Returns whether `fault`
    /// happened.
    fn run(&self, fault: Fault) -> bool {
        self.disk.restart(fault);
        let mut agent = Agent::new(
            DiskSpool::new(self.root.path(), &self.disk),
            self,
            &self.clock,
        );
        for _ in 0..MANY {
            agent.tick().unwrap();
            self.clock.advance(10);
            if self.disk.is_stopped() {
                self.assert_no_unlisted_temporary_file();
                return true;
            }
            if self.files("ready").is_empty() && self.files("batches").is_empty() {
                return self.disk.has_failed();
            }
        }
        panic!(
            "{fault:?} left {:?} and {:?}",
            self.files("ready"),
            self.files("batches")
        );
    }

    fn assert_no_unlisted_temporary_file(&self) {
        let files = self.files("batches");
        for batch_id in files.iter().filter_map(|name| name.strip_suffix(".gz.tmp")) {
            assert!(files.contains(&format!("{batch_id}.sources")), "{files:?}");
        }
    }

    fn assert_received_once(&self, expected: &[&str], case: &str) {
        let mut events = Vec::new();
        for body in self.received.borrow().values() {
            let mut content = String::new();
            GzDecoder::new(body.as_slice())
                .read_to_string(&mut content)
                .unwrap();
            events.extend(content.lines().map(str::to_owned));
        }
        events.sort();
        assert_eq!(events, expected, "{case}");
    }
}

#[test]
fn survives_a_stop_at_every_point() {
    for effect in [Effect::Nothing, Effect::Torn] {
        let points = (0..MANY)
            .take_while(|&after| {
                let world = World::new();
                let stopped = world.run(Fault::Stop { after, effect });
                world.add_chunk("3");
                world.run(Fault::Never);

                let case = format!("stopped after {after}, effect: {effect:?}");
                world.assert_received_once(&["event 1", "event 2", "event 3"], &case);
                stopped
            })
            .count();
        assert_eq!(points, POINTS, "operations of an undisturbed run");
    }
}

#[test]
fn survives_a_second_stop_while_recovering() {
    for (effect, effect_again) in [
        (Effect::Nothing, Effect::Nothing),
        (Effect::Torn, Effect::Nothing),
        (Effect::Nothing, Effect::Torn),
        (Effect::Torn, Effect::Torn),
    ] {
        for first in 0..POINTS {
            let points = (0..MANY)
                .take_while(|&second| {
                    let world = World::new();
                    assert!(world.run(Fault::Stop {
                        after: first,
                        effect
                    }));
                    world.add_chunk("3");
                    let stopped = world.run(Fault::Stop {
                        after: second,
                        effect: effect_again,
                    });
                    world.add_chunk("4");
                    world.run(Fault::Never);

                    let case = format!("stopped after {first} and {second}, effect: {effect:?}");
                    world
                        .assert_received_once(&["event 1", "event 2", "event 3", "event 4"], &case);
                    stopped
                })
                .count();
            assert!(points > 0 && points < MANY);
        }
    }
}

#[test]
fn survives_a_single_failure_at_every_point() {
    for effect in [Effect::Nothing, Effect::Torn, Effect::Full] {
        let points = (0..MANY)
            .take_while(|&after| {
                let world = World::new();
                let failed = world.run(Fault::Once { after, effect });

                let case = format!("operation {after} failed, effect: {effect:?}");
                world.assert_received_once(&["event 1", "event 2"], &case);
                failed
            })
            .count();
        assert_eq!(points, POINTS, "operations of an undisturbed run");
    }
}
