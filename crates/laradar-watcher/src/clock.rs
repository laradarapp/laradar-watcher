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

/// A [`Clock`] that moves only when a test moves it.
#[cfg(test)]
pub struct FakeClock {
    now: std::cell::Cell<Instant>,
}

#[cfg(test)]
impl FakeClock {
    pub fn new() -> Self {
        Self {
            now: std::cell::Cell::new(Instant::now()),
        }
    }

    pub fn advance(&self, seconds: u64) {
        self.now
            .set(self.now.get() + std::time::Duration::from_secs(seconds));
    }
}

#[cfg(test)]
impl Clock for &FakeClock {
    fn now(&self) -> Instant {
        self.now.get()
    }
}
