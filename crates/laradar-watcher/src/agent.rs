use std::fmt::Display;
use std::io::{self, Write};
use std::time::{Duration, Instant};

use watcher_core::{is_confirmed, plan_batches};

use crate::clock::Clock;
use crate::error::Error;
use crate::shipper::Shipper;
use crate::spool::Spool;

/// How long a chunk may wait for others before it is sealed anyway.
const FLUSH_INTERVAL: Duration = Duration::from_secs(10);
const PAUSE: Duration = Duration::from_secs(1);
const PAUSE_AFTER_FAILURE: Duration = Duration::from_secs(10);

/// Moves chunks from the spool to the server, one pass at a time.
pub struct Agent<S, H, C> {
    spool: S,
    shipper: H,
    clock: C,
    last_flush: Option<Instant>,
}

impl<S: Spool, H: Shipper, C: Clock> Agent<S, H, C> {
    /// An agent whose first pass seals everything that is waiting.
    pub fn new(spool: S, shipper: H, clock: C) -> Self {
        Self {
            spool,
            shipper,
            clock,
            last_flush: None,
        }
    }

    /// Seals what is due, tries every sendable batch once, and returns how long to wait before the
    /// next pass.
    ///
    /// Failures are logged and leave the files where they are, so a later pass tries again. A failure
    /// to seal does not stop the delivery of what is sealed already.
    pub fn tick(&mut self) -> Duration {
        let sealed = self.seal_due();
        let delivered = self.deliver();

        if sealed && delivered {
            PAUSE
        } else {
            PAUSE_AFTER_FAILURE
        }
    }

    /// Returns whether everything due was sealed. A batch or chunk that fails does not hold up others.
    ///
    /// Interrupted batches are settled first. While one cannot be, nothing new is sealed, because its
    /// chunks may still be waiting and would go into a second batch.
    fn seal_due(&mut self) -> bool {
        let unsettled = self.spool.recover();
        if !unsettled.is_empty() {
            unsettled.iter().for_each(log);
            return false;
        }

        let now = self.clock.now();
        let flush = self
            .last_flush
            .is_none_or(|last| now.duration_since(last) >= FLUSH_INTERVAL);
        if flush {
            self.last_flush = Some(now);
        }

        let waiting = match self.spool.waiting() {
            Ok(waiting) => waiting,
            Err(error) => {
                log(error);
                return false;
            }
        };

        let mut problems = waiting.skipped;
        for chunks in plan_batches(waiting.chunks, flush) {
            match self.spool.seal(&chunks) {
                Ok(skipped) => problems.extend(skipped),
                Err(error) => problems.push(error),
            }
        }
        problems.iter().for_each(log);
        problems.is_empty()
    }

    /// Returns whether every batch was confirmed and deleted.
    fn deliver(&self) -> bool {
        let batch_ids = match self.spool.sendable() {
            Ok(batch_ids) => batch_ids,
            Err(error) => {
                log(error);
                return false;
            }
        };

        let mut all_delivered = true;
        for batch_id in batch_ids {
            match self.deliver_batch(&batch_id) {
                Ok(status) if is_confirmed(status) => {}
                Ok(status) => {
                    log(format_args!(
                        "batch {batch_id} kept: the server answered {status}"
                    ));
                    all_delivered = false;
                }
                Err(error) => {
                    log(format_args!("batch {batch_id} kept: {error}"));
                    all_delivered = false;
                }
            }
        }
        all_delivered
    }

    /// Sends one batch, deletes it if that confirmed it, and returns the status.
    fn deliver_batch(&self, batch_id: &str) -> Result<u16, Error> {
        let status = self.shipper.send(batch_id, &self.spool.read(batch_id)?)?;
        if is_confirmed(status) {
            self.spool.remove(batch_id)?;
        }
        Ok(status)
    }
}

/// Writes a line to standard error. A closed standard error must not stop deliveries, so failing to
/// write is ignored.
fn log(message: impl Display) {
    let _ = writeln!(io::stderr(), "{message}");
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use watcher_core::{Chunk, MAX_BATCH_BYTES};

    use super::*;
    use crate::clock::FakeClock;
    use crate::spool::Waiting;

    #[derive(Default)]
    struct FakeSpool {
        waiting: RefCell<Vec<Chunk>>,
        batches: RefCell<Vec<String>>,
        /// Name of a chunk whose batch cannot be sealed.
        unsealable: Cell<Option<&'static str>>,
        /// Whether an interrupted batch cannot be settled.
        unrecoverable: Cell<bool>,
    }

    impl FakeSpool {
        fn add(&self, name: &str, size: u64) {
            self.waiting.borrow_mut().push(Chunk {
                name: name.to_owned(),
                size,
            });
        }

        fn error() -> Error {
            Error::Spool {
                action: "use",
                path: "fake".into(),
                source: io::Error::other("broken"),
            }
        }
    }

    /// Seals into a batch named after its chunks, such as `a+b`.
    impl Spool for &FakeSpool {
        fn recover(&self) -> Vec<Error> {
            self.unrecoverable
                .get()
                .then(FakeSpool::error)
                .into_iter()
                .collect()
        }

        fn waiting(&self) -> Result<Waiting, Error> {
            Ok(Waiting {
                chunks: self.waiting.borrow().clone(),
                skipped: Vec::new(),
            })
        }

        fn seal(&self, chunks: &[Chunk]) -> Result<Vec<Error>, Error> {
            let names: Vec<_> = chunks.iter().map(|chunk| chunk.name.as_str()).collect();
            if self
                .unsealable
                .get()
                .is_some_and(|name| names.contains(&name))
            {
                return Err(FakeSpool::error());
            }
            self.batches.borrow_mut().push(names.join("+"));
            self.waiting
                .borrow_mut()
                .retain(|chunk| !chunks.contains(chunk));
            Ok(Vec::new())
        }

        fn sendable(&self) -> Result<Vec<String>, Error> {
            Ok(self.batches.borrow().clone())
        }

        fn read(&self, batch_id: &str) -> Result<Vec<u8>, Error> {
            Ok(batch_id.as_bytes().to_vec())
        }

        fn remove(&self, batch_id: &str) -> Result<(), Error> {
            self.batches.borrow_mut().retain(|id| id != batch_id);
            Ok(())
        }
    }

    /// Answers with `status`, or fails like a broken connection when there is none.
    struct FakeShipper {
        status: Cell<Option<u16>>,
        sent: RefCell<Vec<String>>,
    }

    impl FakeShipper {
        fn answering(status: Option<u16>) -> Self {
            Self {
                status: Cell::new(status),
                sent: RefCell::default(),
            }
        }
    }

    impl Shipper for &FakeShipper {
        fn send(&self, batch_id: &str, body: &[u8]) -> Result<u16, Error> {
            assert_eq!(body, batch_id.as_bytes());
            self.sent.borrow_mut().push(batch_id.to_owned());
            self.status
                .get()
                .ok_or(Error::Unreachable(ureq::Error::ConnectionFailed))
        }
    }

    #[test]
    fn seals_a_part_filled_batch_only_every_ten_seconds() {
        let (spool, shipper, clock) = (
            FakeSpool::default(),
            FakeShipper::answering(Some(202)),
            FakeClock::new(),
        );
        let mut agent = Agent::new(&spool, &shipper, &clock);

        spool.add("a", 1);
        agent.tick();
        assert_eq!(*shipper.sent.borrow(), ["a"]);

        spool.add("b", 1);
        clock.advance(9);
        agent.tick();
        assert_eq!(*shipper.sent.borrow(), ["a"]);

        spool.add("c", 1);
        clock.advance(1);
        agent.tick();
        assert_eq!(*shipper.sent.borrow(), ["a", "b+c"]);
    }

    #[test]
    fn seals_a_full_batch_at_once() {
        let (spool, shipper, clock) = (
            FakeSpool::default(),
            FakeShipper::answering(Some(202)),
            FakeClock::new(),
        );
        let mut agent = Agent::new(&spool, &shipper, &clock);
        agent.tick();

        spool.add("a", MAX_BATCH_BYTES - 1);
        spool.add("b", 1);
        clock.advance(1);
        agent.tick();

        assert_eq!(*shipper.sent.borrow(), ["a"]);
        assert_eq!(spool.waiting.borrow().len(), 1);
    }

    #[test]
    fn deletes_a_batch_on_202_only() {
        let answers = [
            Some(200),
            Some(202),
            Some(204),
            Some(302),
            Some(400),
            Some(401),
            Some(404),
            Some(413),
            Some(422),
            Some(500),
            Some(503),
            None,
        ];
        for answer in answers {
            let (spool, shipper, clock) = (
                FakeSpool::default(),
                FakeShipper::answering(answer),
                FakeClock::new(),
            );
            spool.batches.replace(vec!["a".into(), "b".into()]);

            let pause = Agent::new(&spool, &shipper, &clock).tick();

            assert_eq!(*shipper.sent.borrow(), ["a", "b"], "answer {answer:?}");
            if answer == Some(202) {
                assert_eq!(spool.batches.borrow().len(), 0);
                assert_eq!(pause, PAUSE);
            } else {
                assert_eq!(*spool.batches.borrow(), ["a", "b"], "answer {answer:?}");
                assert_eq!(pause, PAUSE_AFTER_FAILURE, "answer {answer:?}");
            }
        }
    }

    #[test]
    fn resends_a_kept_batch_under_the_same_id() {
        let (spool, shipper, clock) = (
            FakeSpool::default(),
            FakeShipper::answering(Some(503)),
            FakeClock::new(),
        );
        let mut agent = Agent::new(&spool, &shipper, &clock);
        spool.add("a", 1);

        agent.tick();
        shipper.status.set(Some(202));
        clock.advance(10);
        agent.tick();

        assert_eq!(*shipper.sent.borrow(), ["a", "a"]);
        assert_eq!(spool.batches.borrow().len(), 0);
    }

    #[test]
    fn delivers_sealed_batches_when_sealing_fails() {
        let (spool, shipper, clock) = (
            FakeSpool::default(),
            FakeShipper::answering(Some(202)),
            FakeClock::new(),
        );
        spool.batches.replace(vec!["a".into()]);
        spool.add("b", 1);
        spool.unsealable.set(Some("b"));

        let pause = Agent::new(&spool, &shipper, &clock).tick();

        assert_eq!(*shipper.sent.borrow(), ["a"]);
        assert_eq!(spool.waiting.borrow().len(), 1);
        assert_eq!(pause, PAUSE_AFTER_FAILURE);
    }

    #[test]
    fn seals_nothing_new_while_an_interrupted_batch_is_unsettled() {
        let (spool, shipper, clock) = (
            FakeSpool::default(),
            FakeShipper::answering(Some(202)),
            FakeClock::new(),
        );
        spool.batches.replace(vec!["a".into()]);
        spool.add("b", 1);
        spool.unrecoverable.set(true);
        let mut agent = Agent::new(&spool, &shipper, &clock);

        agent.tick();
        assert_eq!(*shipper.sent.borrow(), ["a"]);
        assert_eq!(spool.waiting.borrow().len(), 1);

        spool.unrecoverable.set(false);
        clock.advance(10);
        agent.tick();
        assert_eq!(*shipper.sent.borrow(), ["a", "b"]);
    }

    #[test]
    fn a_batch_that_cannot_be_sealed_does_not_hold_up_later_ones() {
        let (spool, shipper, clock) = (
            FakeSpool::default(),
            FakeShipper::answering(Some(202)),
            FakeClock::new(),
        );
        spool.add("a", MAX_BATCH_BYTES);
        spool.add("b", MAX_BATCH_BYTES);
        spool.add("c", 1);
        spool.unsealable.set(Some("a"));

        let pause = Agent::new(&spool, &shipper, &clock).tick();

        assert_eq!(*shipper.sent.borrow(), ["b", "c"]);
        assert_eq!(spool.waiting.borrow().len(), 1);
        assert_eq!(pause, PAUSE_AFTER_FAILURE);
    }
}
