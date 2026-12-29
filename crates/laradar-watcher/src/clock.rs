use std::time::Instant;

/// Where the time comes from.
pub trait Clock {
    /// The current time, which never goes backwards.
    fn now(&self) -> Instant;
}

/// The [`Clock`] of the operating system.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}
