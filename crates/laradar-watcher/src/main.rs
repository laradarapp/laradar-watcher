//! Ships the files that `laradar-beacon` leaves in a spool directory to a Laradar server.
//!
//! It is configured by the environment variables `LARADAR_URL`, `LARADAR_TOKEN` and `LARADAR_SPOOL`,
//! serves one environment, and runs until it is stopped by `SIGTERM` or `SIGINT`.

mod agent;
mod clock;
mod config;
#[cfg(test)]
mod crash_tests;
mod disk;
mod error;
mod lock;
mod shipper;
mod spool;
mod stop;

use std::env;
use std::path::Path;
use std::time::Duration;

use crate::agent::{Agent, log};
use crate::clock::SystemClock;
use crate::config::Config;
use crate::disk::SystemDisk;
use crate::error::Error;
use crate::lock::SpoolLock;
use crate::shipper::HttpShipper;
use crate::spool::DiskSpool;
use crate::stop::Stop;

const SPOOL_POLL_INTERVAL: Duration = Duration::from_secs(1);

fn main() -> anyhow::Result<()> {
    let config = Config::read(|name| env::var_os(name))?;
    let stop = Stop::listen()?;
    let Some(_lock) = lock_spool(&config.spool, &stop)? else {
        return Ok(());
    };
    let mut agent = Agent::new(
        DiskSpool::new(&config.spool, SystemDisk),
        HttpShipper::new(&config.url, &config.token),
        SystemClock,
    );

    while !stop.requested_within(agent.tick()) {}
    agent.finish();
    Ok(())
}

/// Locks the spool, waiting for the app to create it first. Returns nothing when told to stop meanwhile.
///
/// The watcher does not create it, because it could give it a group that the app is not in.
fn lock_spool(spool: &Path, stop: &Stop) -> Result<Option<SpoolLock>, Error> {
    let mut logged = false;
    loop {
        if let Some(lock) = SpoolLock::acquire(spool)? {
            return Ok(Some(lock));
        }
        if !logged {
            log(format_args!(
                "waiting for {}, which the app creates with its first request",
                spool.display()
            ));
            logged = true;
        }
        if stop.requested_within(SPOOL_POLL_INTERVAL) {
            return Ok(None);
        }
    }
}
