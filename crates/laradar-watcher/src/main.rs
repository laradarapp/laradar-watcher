//! Ships the files that `laradar-beacon` leaves in a spool directory to a Laradar server.
//!
//! It is configured by the environment variables `LARADAR_URL`, `LARADAR_TOKEN` and `LARADAR_SPOOL`,
//! serves one environment, and runs until it is stopped.

mod agent;
mod clock;
mod config;
#[cfg(test)]
mod crash_tests;
mod disk;
mod error;
mod shipper;
mod spool;

use std::{env, thread};

use crate::agent::Agent;
use crate::clock::SystemClock;
use crate::config::Config;
use crate::disk::SystemDisk;
use crate::shipper::HttpShipper;
use crate::spool::DiskSpool;

fn main() -> anyhow::Result<()> {
    let config = Config::read(|name| env::var_os(name))?;
    let mut agent = Agent::new(
        DiskSpool::new(&config.spool, SystemDisk),
        HttpShipper::new(&config.url, &config.token),
        SystemClock,
    );

    loop {
        thread::sleep(agent.tick());
    }
}
