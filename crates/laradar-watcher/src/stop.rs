use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::Duration;
use std::{io, process, thread};

use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

/// How long the watcher may go on after it was told to stop.
const DEADLINE: Duration = Duration::from_secs(5);

/// Tells whether the watcher should stop.
pub struct Stop {
    requested: Receiver<()>,
}

impl Stop {
    /// Listens for `SIGTERM` and `SIGINT` from now on.
    ///
    /// After either, the process ends successfully within the deadline, even in the middle of an upload
    /// or of sealing. That is safe, because the next start settles whatever is left.
    pub fn listen() -> io::Result<Self> {
        let mut signals = Signals::new([SIGTERM, SIGINT])?;
        let (sender, requested) = mpsc::channel();
        thread::Builder::new().spawn(move || {
            if signals.forever().next().is_some() {
                let _ = sender.send(());
                thread::sleep(DEADLINE);
                process::exit(0);
            }
        })?;
        Ok(Self { requested })
    }

    /// Waits for `pause`. Returns early, and `true`, when the watcher should stop.
    pub fn requested_within(&self, pause: Duration) -> bool {
        self.requested.recv_timeout(pause) != Err(RecvTimeoutError::Timeout)
    }
}
