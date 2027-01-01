use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use uuid::Uuid;
use watcher_core::{is_confirmed, likely_cause, plan_batches, retry_delay};

use crate::clock::Clock;
use crate::error::{Error, printable};
use crate::shipper::Shipper;
use crate::spool::{Claim, Spool};

/// How long a chunk may wait for others before it is sealed anyway.
const FLUSH_INTERVAL: Duration = Duration::from_secs(10);
const PAUSE: Duration = Duration::from_secs(1);
/// How long to leave the spool alone after it could not be used.
const PAUSE_AFTER_PROBLEM: Duration = Duration::from_secs(10);
/// How often a batch that keeps failing may be logged.
const LOG_INTERVAL: Duration = Duration::from_mins(1);

/// Moves chunks from the spool to the server, one pass at a time.
pub struct Agent<S, H, C> {
    spool: S,
    shipper: H,
    clock: C,
    last_flush: Option<Instant>,
    /// When to seal again after a problem.
    sealing_resumes: Option<Instant>,
    /// Whether it was logged that there is no spool.
    is_waiting: bool,
    /// Batches that were tried in vain, by id. A new process tries every batch at once.
    failures: HashMap<String, Failure>,
    /// What notices of the last pass were about. Each is logged once.
    noticed: HashSet<PathBuf>,
}

struct Failure {
    count: u32,
    retry_at: Instant,
    logged_at: Instant,
}

impl<S: Spool, H: Shipper, C: Clock> Agent<S, H, C> {
    /// An agent whose first pass seals everything that is waiting.
    pub fn new(spool: S, shipper: H, clock: C) -> Self {
        Self {
            spool,
            shipper,
            clock,
            last_flush: None,
            sealing_resumes: None,
            is_waiting: false,
            failures: HashMap::new(),
            noticed: HashSet::new(),
        }
    }

    /// Seals what is due, tries one batch, and returns how long to wait before the next pass.
    ///
    /// Sending one batch only keeps chunks from waiting unsealed while a server is slow to fail.
    /// Failures are logged and leave the files where they are, so a later pass tries again. A failure
    /// to seal does not stop the delivery of what is sealed already.
    ///
    /// An error means that the spool cannot be kept from other watchers, so this one has to end.
    pub fn tick(&mut self) -> Result<Duration, Error> {
        if !self.claim_spool()? {
            return Ok(PAUSE);
        }
        self.seal_due()?;
        if self.spool.claim()? != Claim::Held {
            return Ok(Duration::ZERO);
        }

        let batch_ids = match self.sendable() {
            Ok(batch_ids) => batch_ids,
            Err(error) => {
                log(error);
                return Ok(PAUSE_AFTER_PROBLEM);
            }
        };
        Ok(match self.next_due(&batch_ids) {
            Some(batch_id) => {
                self.deliver(batch_id);
                Duration::ZERO
            }
            None => PAUSE,
        })
    }

    /// Seals everything that is waiting and tries every sendable batch once, however recently it failed.
    ///
    /// For use before the watcher stops. What is not delivered stays on disk for the next start.
    pub fn finish(&mut self) -> Result<(), Error> {
        if !self.claim_spool()? {
            return Ok(());
        }
        let problems = self.seal(true)?;
        self.report(problems);
        match self.sendable() {
            Ok(batch_ids) => {
                for batch_id in batch_ids {
                    if self.spool.claim()? != Claim::Held {
                        break;
                    }
                    self.deliver(&batch_id);
                }
            }
            Err(error) => log(error),
        }
        Ok(())
    }

    /// Returns whether the spool exists and is ours. Logs once that it does not exist.
    ///
    /// The watcher does not create it, because it could give it a group that the app is not in.
    fn claim_spool(&mut self) -> Result<bool, Error> {
        let claim = self.spool.claim()?;
        if let Claim::Missing(path) = &claim
            && !self.is_waiting
        {
            log(format_args!(
                "waiting for {}, which the app creates with its first request",
                printable(path.display())
            ));
        }
        self.is_waiting = matches!(claim, Claim::Missing(_));
        Ok(!self.is_waiting)
    }

    fn seal_due(&mut self) -> Result<(), Error> {
        let now = self.clock.now();
        if self.sealing_resumes.is_some_and(|resumes| now < resumes) {
            return Ok(());
        }
        let flush = self
            .last_flush
            .is_none_or(|last| now.duration_since(last) >= FLUSH_INTERVAL);
        if flush {
            self.last_flush = Some(now);
        }

        let problems = self.seal(flush)?;
        self.sealing_resumes = self
            .report(problems)
            .then(|| self.clock.now() + PAUSE_AFTER_PROBLEM);
        Ok(())
    }

    /// Logs what went wrong in a pass, and returns whether there is a problem to wait for.
    ///
    /// A notice stays true in every pass, so it is logged once. When there are problems as well, the pass may
    /// have ended early, without coming to what earlier notices were about.
    fn report(&mut self, found: Vec<Error>) -> bool {
        let has_problem = found.iter().any(|error| error.notice_about().is_none());
        let present: HashSet<PathBuf> = found
            .iter()
            .filter_map(|error| error.notice_about().map(Into::into))
            .collect();
        let new: Vec<_> = found
            .into_iter()
            .filter(|error| {
                error
                    .notice_about()
                    .is_none_or(|path| !self.noticed.contains(path))
            })
            .collect();
        log_problems(&new);

        if !has_problem {
            self.noticed.clear();
        }
        self.noticed.extend(present);
        has_problem
    }

    /// Seals the waiting chunks, and returns what went wrong. A batch or chunk that fails does not hold
    /// up others.
    ///
    /// Interrupted batches are settled first. While one cannot be, nothing new is sealed, because its
    /// chunks may still be waiting and would go into a second batch. One that is left alone for good holds up
    /// nothing, because it is never sent.
    ///
    /// The spool is claimed again before each batch, because a backlog takes long to seal. The pass ends
    /// when another watcher may have been at work, as an interrupted batch of it has to be settled first.
    fn seal(&self, flush: bool) -> Result<Vec<Error>, Error> {
        let mut problems = self.spool.recover();
        if problems.iter().any(|error| error.notice_about().is_none()) {
            return Ok(problems);
        }

        let waiting = match self.spool.waiting() {
            Ok(waiting) => waiting,
            Err(error) => {
                problems.push(error);
                return Ok(problems);
            }
        };
        problems.extend(waiting.skipped);
        for chunks in plan_batches(waiting.chunks, flush) {
            if self.spool.claim()? != Claim::Held {
                break;
            }
            match self.spool.seal(&chunks) {
                Ok(skipped) => problems.extend(skipped),
                Err(error) => problems.push(error),
            }
        }
        Ok(problems)
    }

    /// Lists the sendable batches, oldest first, and forgets the failures of all others.
    fn sendable(&mut self) -> Result<Vec<String>, Error> {
        let batch_ids = self.spool.sendable()?;
        let present: HashSet<_> = batch_ids.iter().collect();
        self.failures
            .retain(|batch_id, _| present.contains(batch_id));
        Ok(batch_ids)
    }

    /// The oldest batch that has not failed yet, or else the failed one whose wait ended first.
    fn next_due<'a>(&self, batch_ids: &'a [String]) -> Option<&'a str> {
        let now = self.clock.now();
        batch_ids
            .iter()
            .find(|batch_id| !self.failures.contains_key(*batch_id))
            .or_else(|| {
                batch_ids
                    .iter()
                    .filter_map(|batch_id| Some((self.failures.get(batch_id)?.retry_at, batch_id)))
                    .filter(|(retry_at, _)| *retry_at <= now)
                    .min()
                    .map(|(_, batch_id)| batch_id)
            })
            .map(String::as_str)
    }

    /// Tries a batch once. Anything but a confirmed and deleted batch is a failure. What is left alone is
    /// reported the first time only.
    fn deliver(&mut self, batch_id: &str) {
        let mut is_known = false;
        let reason = match self.send(batch_id) {
            Ok(status) if is_confirmed(status) => return,
            Ok(status) => match likely_cause(status) {
                Some(cause) => format!("the server answered {status}. {cause}"),
                None => format!("the server answered {status}"),
            },
            Err(error) => {
                is_known = error.notice_about().is_some() && self.failures.contains_key(batch_id);
                error.to_string()
            }
        };
        if self.note_failure(batch_id) && !is_known {
            log(format_args!("batch {} kept: {reason}", printable(batch_id)));
        }
    }

    /// Sends one batch, deletes it if that confirmed it, and returns the status.
    fn send(&self, batch_id: &str) -> Result<u16, Error> {
        let status = self.shipper.send(batch_id, &self.spool.read(batch_id)?)?;
        if is_confirmed(status) {
            self.spool.remove(batch_id)?;
        }
        Ok(status)
    }

    /// Makes a failed batch wait before it is tried again. Returns whether to log the failure.
    fn note_failure(&mut self, batch_id: &str) -> bool {
        let now = self.clock.now();
        let previous = self.failures.get(batch_id);
        let count = previous.map_or(1, |failure| failure.count.saturating_add(1));
        let logged_at = previous
            .map(|failure| failure.logged_at)
            .filter(|&logged_at| now.duration_since(logged_at) < LOG_INTERVAL);
        self.failures.insert(
            batch_id.to_owned(),
            Failure {
                count,
                retry_at: now + retry_delay(count, random()),
                logged_at: logged_at.unwrap_or(now),
            },
        );
        logged_at.is_none()
    }
}

/// A random number, from the part of a `UUIDv7` that holds neither time nor counter.
fn random() -> u32 {
    let [.., a, b, c, d] = Uuid::now_v7().into_bytes();
    u32::from_be_bytes([a, b, c, d])
}

/// Logs all problems of a pass in one line, because there can be one for each of many chunks.
fn log_problems(problems: &[Error]) {
    if let Some(summary) = summarise(problems) {
        log(summary);
    }
}

fn summarise(problems: &[Error]) -> Option<String> {
    let (first, others) = problems.split_first()?;
    Some(if others.is_empty() {
        first.to_string()
    } else {
        format!("{} problems, the first: {first}", problems.len())
    })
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
        /// What the next claims return, or an error once another watcher holds the lock.
        claim: RefCell<Option<Claim>>,
        in_use: Cell<bool>,
        /// Becomes the claim as soon as a batch is sealed.
        claim_after_sealing: RefCell<Option<Claim>>,
        /// Whether batches cannot be deleted.
        undeletable: Cell<bool>,
        /// What is left alone in each pass.
        strange: RefCell<Vec<&'static str>>,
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
                cause: io::Error::other("broken"),
            }
        }
    }

    /// Seals into a batch named after its chunks, such as `a+b`.
    impl Spool for &FakeSpool {
        fn claim(&self) -> Result<Claim, Error> {
            if self.in_use.get() {
                return Err(Error::SpoolInUse("fake".into()));
            }
            Ok(self.claim.borrow().clone().unwrap_or(Claim::Held))
        }

        fn recover(&self) -> Vec<Error> {
            let strange = self.strange.borrow();
            let notices = strange.iter().map(|path| Error::LeftAlone {
                path: path.into(),
                reason: "strange",
            });
            let problem = self.unrecoverable.get().then(FakeSpool::error);
            notices.chain(problem).collect()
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
            if let Some(claim) = self.claim_after_sealing.take() {
                self.claim.replace(Some(claim));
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
            if self.undeletable.get() {
                return Err(FakeSpool::error());
            }
            self.batches.borrow_mut().retain(|id| id != batch_id);
            Ok(())
        }
    }

    /// Answers with `status`, or fails like a broken connection when there is none.
    struct FakeShipper {
        status: Cell<Option<u16>>,
        /// Whether a missing answer is a timeout instead of a broken connection.
        times_out: Cell<bool>,
        /// A batch that is answered with 422 whatever the status.
        refused: Cell<Option<&'static str>>,
        sent: RefCell<Vec<String>>,
    }

    impl FakeShipper {
        fn answering(status: Option<u16>) -> Self {
            Self {
                status: Cell::new(status),
                times_out: Cell::default(),
                refused: Cell::default(),
                sent: RefCell::default(),
            }
        }
    }

    impl Shipper for &FakeShipper {
        fn send(&self, batch_id: &str, body: &[u8]) -> Result<u16, Error> {
            assert_eq!(body, batch_id.as_bytes());
            self.sent.borrow_mut().push(batch_id.to_owned());
            if self.refused.get() == Some(batch_id) {
                return Ok(422);
            }
            self.status
                .get()
                .ok_or(Error::Unreachable(if self.times_out.get() {
                    ureq::Error::Timeout(ureq::Timeout::Global)
                } else {
                    ureq::Error::ConnectionFailed
                }))
        }
    }

    #[test]
    fn what_is_left_alone_holds_up_nothing_and_is_noticed_once() {
        let (spool, server, clock) = (
            FakeSpool::default(),
            FakeShipper::answering(Some(202)),
            FakeClock::new(),
        );
        let mut agent = Agent::new(&spool, &server, &clock);
        spool.strange.replace(vec!["a", "b"]);
        spool.add("1", 10);

        run(&mut agent);

        assert_eq!(*server.sent.borrow(), ["1"]);
        assert_eq!(agent.sealing_resumes, None);
        assert_eq!(agent.noticed.len(), 2);

        spool.strange.replace(vec!["b"]);
        spool.unrecoverable.set(true);
        assert!(agent.seal_due().is_ok());
        assert_eq!(agent.noticed.len(), 2, "the pass ended early");

        spool.unrecoverable.set(false);
        clock.advance(10);
        assert!(agent.seal_due().is_ok());
        assert_eq!(agent.noticed, HashSet::from([PathBuf::from("b")]));
    }

    /// Runs passes until one finds nothing to send.
    fn run(agent: &mut Agent<&FakeSpool, &FakeShipper, &FakeClock>) {
        let passes = (0..100)
            .take_while(|_| matches!(agent.tick(), Ok(Duration::ZERO)))
            .count();
        assert!(passes < 100, "sends without a pause");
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
        run(&mut agent);
        assert_eq!(*shipper.sent.borrow(), ["a"]);

        spool.add("b", 1);
        clock.advance(9);
        run(&mut agent);
        assert_eq!(*shipper.sent.borrow(), ["a"]);

        spool.add("c", 1);
        clock.advance(1);
        run(&mut agent);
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
        run(&mut agent);

        spool.add("a", MAX_BATCH_BYTES - 1);
        spool.add("b", 1);
        clock.advance(1);
        run(&mut agent);

        assert_eq!(*shipper.sent.borrow(), ["a"]);
        assert_eq!(spool.waiting.borrow().len(), 1);
    }

    #[test]
    fn deletes_a_batch_on_202_only() {
        let answers = [
            Some(200),
            Some(201),
            Some(202),
            Some(203),
            Some(204),
            Some(301),
            Some(302),
            Some(400),
            Some(401),
            Some(404),
            Some(413),
            Some(422),
            Some(500),
            Some(502),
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

            run(&mut Agent::new(&spool, &shipper, &clock));

            assert_eq!(*shipper.sent.borrow(), ["a", "b"], "answer {answer:?}");
            if answer == Some(202) {
                assert_eq!(spool.batches.borrow().len(), 0);
            } else {
                assert_eq!(*spool.batches.borrow(), ["a", "b"], "answer {answer:?}");
            }
        }
    }

    #[test]
    fn keeps_a_batch_that_times_out() {
        let (spool, shipper, clock) = (
            FakeSpool::default(),
            FakeShipper::answering(None),
            FakeClock::new(),
        );
        shipper.times_out.set(true);
        spool.batches.replace(vec!["a".into(), "b".into()]);

        run(&mut Agent::new(&spool, &shipper, &clock));

        assert_eq!(*shipper.sent.borrow(), ["a", "b"]);
        assert_eq!(*spool.batches.borrow(), ["a", "b"]);
    }

    #[test]
    fn sends_one_batch_in_each_pass() {
        let (spool, shipper, clock) = (
            FakeSpool::default(),
            FakeShipper::answering(Some(503)),
            FakeClock::new(),
        );
        spool.batches.replace(vec!["a".into(), "b".into()]);
        let mut agent = Agent::new(&spool, &shipper, &clock);

        assert_eq!(agent.tick().ok(), Some(Duration::ZERO));
        assert_eq!(*shipper.sent.borrow(), ["a"]);
        assert_eq!(agent.tick().ok(), Some(Duration::ZERO));
        assert_eq!(*shipper.sent.borrow(), ["a", "b"]);
        assert_eq!(agent.tick().ok(), Some(PAUSE));
        assert_eq!(*shipper.sent.borrow(), ["a", "b"]);
    }

    #[test]
    fn resends_a_kept_batch_under_the_same_id_once_its_wait_is_over() {
        for answer in [Some(401), None] {
            let (spool, shipper, clock) = (
                FakeSpool::default(),
                FakeShipper::answering(answer),
                FakeClock::new(),
            );
            let mut agent = Agent::new(&spool, &shipper, &clock);
            spool.add("a", 1);

            run(&mut agent);
            clock.advance(4);
            run(&mut agent);
            assert_eq!(*shipper.sent.borrow(), ["a"]);

            clock.advance(6);
            run(&mut agent);
            clock.advance(9);
            run(&mut agent);
            assert_eq!(*shipper.sent.borrow(), ["a", "a"]);

            shipper.status.set(Some(202));
            clock.advance(11);
            run(&mut agent);
            assert_eq!(*shipper.sent.borrow(), ["a", "a", "a"]);
            assert_eq!(spool.batches.borrow().len(), 0);
        }
    }

    #[test]
    fn a_batch_that_is_always_refused_does_not_hold_up_others() {
        let (spool, shipper, clock) = (
            FakeSpool::default(),
            FakeShipper::answering(Some(202)),
            FakeClock::new(),
        );
        shipper.refused.set(Some("a"));
        let mut agent = Agent::new(&spool, &shipper, &clock);

        for chunk in ["a", "b", "c", "d"] {
            spool.add(chunk, 1);
            run(&mut agent);
            clock.advance(10);
        }

        assert_eq!(*spool.batches.borrow(), ["a"]);
        let sent = shipper.sent.borrow();
        for batch_id in ["b", "c", "d"] {
            assert_eq!(sent.iter().filter(|id| *id == batch_id).count(), 1);
        }
        assert!(sent.iter().filter(|id| *id == "a").count() > 1);
    }

    #[test]
    fn a_confirmed_batch_that_cannot_be_deleted_waits_too() {
        let (spool, shipper, clock) = (
            FakeSpool::default(),
            FakeShipper::answering(Some(202)),
            FakeClock::new(),
        );
        spool.batches.replace(vec!["a".into()]);
        spool.undeletable.set(true);
        let mut agent = Agent::new(&spool, &shipper, &clock);

        run(&mut agent);
        run(&mut agent);

        assert_eq!(*shipper.sent.borrow(), ["a"]);
    }

    #[test]
    fn forgets_the_failures_of_a_batch_that_is_gone() {
        let (spool, shipper, clock) = (
            FakeSpool::default(),
            FakeShipper::answering(Some(503)),
            FakeClock::new(),
        );
        spool.batches.replace(vec!["a".into()]);
        let mut agent = Agent::new(&spool, &shipper, &clock);
        run(&mut agent);
        assert_eq!(agent.failures.len(), 1);

        shipper.status.set(Some(202));
        clock.advance(10);
        run(&mut agent);

        assert_eq!(agent.failures.len(), 0);
    }

    #[test]
    fn logs_a_failing_batch_at_most_once_a_minute() {
        let (spool, shipper, clock) = (
            FakeSpool::default(),
            FakeShipper::answering(Some(503)),
            FakeClock::new(),
        );
        let mut agent = Agent::new(&spool, &shipper, &clock);

        let logged = (0..10)
            .filter(|_| {
                clock.advance(5);
                agent.note_failure("a")
            })
            .count();
        assert_eq!(logged, 1);
        assert!(agent.note_failure("b"));

        clock.advance(15);
        assert!(agent.note_failure("a"));
        assert!(!agent.note_failure("a"));
    }

    #[test]
    fn batches_that_fail_together_are_not_retried_together() {
        let (spool, shipper, clock) = (
            FakeSpool::default(),
            FakeShipper::answering(Some(503)),
            FakeClock::new(),
        );
        let mut agent = Agent::new(&spool, &shipper, &clock);

        for number in 0..100 {
            agent.note_failure(&number.to_string());
        }

        let times: HashSet<_> = agent.failures.values().map(|f| f.retry_at).collect();
        assert!(times.len() > 90, "{} different times", times.len());
    }

    #[test]
    fn retries_the_batch_whose_wait_ended_first() {
        let (spool, shipper, clock) = (
            FakeSpool::default(),
            FakeShipper::answering(Some(503)),
            FakeClock::new(),
        );
        spool.batches.replace(vec!["a".into(), "b".into()]);
        let mut agent = Agent::new(&spool, &shipper, &clock);
        agent.note_failure("b");
        clock.advance(10);
        agent.note_failure("a");
        clock.advance(10);

        run(&mut agent);

        assert_eq!(*shipper.sent.borrow(), ["b", "a"]);
    }

    #[test]
    fn leaves_a_spool_alone_that_is_missing_or_in_use() {
        let (spool, shipper, clock) = (
            FakeSpool::default(),
            FakeShipper::answering(Some(202)),
            FakeClock::new(),
        );
        spool.batches.replace(vec!["a".into()]);
        spool.add("b", 1);
        let mut agent = Agent::new(&spool, &shipper, &clock);

        spool.claim.replace(Some(Claim::Missing("fake".into())));
        assert_eq!(agent.tick().ok(), Some(PAUSE));
        assert!(agent.finish().is_ok());
        spool.in_use.set(true);
        assert!(matches!(agent.tick(), Err(Error::SpoolInUse(_))));
        assert!(matches!(agent.finish(), Err(Error::SpoolInUse(_))));

        assert_eq!(*shipper.sent.borrow(), [] as [String; 0]);
        assert_eq!(spool.waiting.borrow().len(), 1);
        assert_eq!(*spool.batches.borrow(), ["a"]);
    }

    #[test]
    fn stops_sealing_and_sending_once_the_lock_was_lost() {
        for finishing in [false, true] {
            let (spool, shipper, clock) = (
                FakeSpool::default(),
                FakeShipper::answering(Some(202)),
                FakeClock::new(),
            );
            spool.add("a", MAX_BATCH_BYTES);
            spool.add("b", MAX_BATCH_BYTES);
            spool.claim_after_sealing.replace(Some(Claim::Renewed));
            let mut agent = Agent::new(&spool, &shipper, &clock);

            if finishing {
                assert!(agent.finish().is_ok());
            } else {
                assert_eq!(agent.tick().ok(), Some(Duration::ZERO));
            }

            assert_eq!(*spool.batches.borrow(), ["a"]);
            assert_eq!(*shipper.sent.borrow(), [] as [String; 0]);
        }
    }

    #[test]
    fn sums_up_the_problems_of_a_pass_in_one_line() {
        let problems = |count| -> Vec<_> { (0..count).map(|_| FakeSpool::error()).collect() };

        assert_eq!(summarise(&problems(0)), None);
        assert_eq!(
            summarise(&problems(1)).as_deref(),
            Some("cannot use fake: broken")
        );
        assert_eq!(
            summarise(&problems(300)).as_deref(),
            Some("300 problems, the first: cannot use fake: broken")
        );
    }

    #[test]
    fn delivers_sealed_batches_while_sealing_waits_after_a_problem() {
        let (spool, shipper, clock) = (
            FakeSpool::default(),
            FakeShipper::answering(Some(202)),
            FakeClock::new(),
        );
        spool.batches.replace(vec!["a".into()]);
        spool.add("b", MAX_BATCH_BYTES);
        spool.unsealable.set(Some("b"));

        let mut agent = Agent::new(&spool, &shipper, &clock);
        run(&mut agent);
        assert_eq!(*shipper.sent.borrow(), ["a"]);
        assert_eq!(spool.waiting.borrow().len(), 1);

        spool.unsealable.set(None);
        clock.advance(9);
        run(&mut agent);
        assert_eq!(spool.waiting.borrow().len(), 1);

        clock.advance(1);
        run(&mut agent);
        assert_eq!(*shipper.sent.borrow(), ["a", "b"]);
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

        run(&mut agent);
        assert_eq!(*shipper.sent.borrow(), ["a"]);
        assert_eq!(spool.waiting.borrow().len(), 1);

        spool.unrecoverable.set(false);
        clock.advance(10);
        run(&mut agent);
        assert_eq!(*shipper.sent.borrow(), ["a", "b"]);
    }

    #[test]
    fn finishing_seals_what_is_not_due_and_tries_every_batch_once() {
        let (spool, shipper, clock) = (
            FakeSpool::default(),
            FakeShipper::answering(Some(503)),
            FakeClock::new(),
        );
        spool.add("a", 1);
        let mut agent = Agent::new(&spool, &shipper, &clock);
        run(&mut agent);
        spool.add("b", 1);
        run(&mut agent);
        assert_eq!(*shipper.sent.borrow(), ["a"]);

        assert!(agent.finish().is_ok());

        assert_eq!(*shipper.sent.borrow(), ["a", "a", "b"]);
        assert_eq!(*spool.batches.borrow(), ["a", "b"]);
    }

    #[test]
    fn finishing_seals_nothing_while_an_interrupted_batch_is_unsettled() {
        let (spool, shipper, clock) = (
            FakeSpool::default(),
            FakeShipper::answering(Some(202)),
            FakeClock::new(),
        );
        spool.batches.replace(vec!["a".into()]);
        spool.add("b", 1);
        spool.unrecoverable.set(true);

        assert!(Agent::new(&spool, &shipper, &clock).finish().is_ok());

        assert_eq!(*shipper.sent.borrow(), ["a"]);
        assert_eq!(spool.waiting.borrow().len(), 1);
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

        run(&mut Agent::new(&spool, &shipper, &clock));

        assert_eq!(*shipper.sent.borrow(), ["b", "c"]);
        assert_eq!(spool.waiting.borrow().len(), 1);
    }
}
