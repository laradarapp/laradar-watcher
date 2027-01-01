//! Ships the files that `laradar-beacon` leaves in a spool directory to a Laradar server.
//!
//! It is configured by the environment variables `LARADAR_URL`, `LARADAR_TOKEN` and `LARADAR_SPOOL`, and
//! by `LARADAR_PROXY` where the server is reached through an HTTP proxy, and `LARADAR_CA_FILE` where a
//! private authority signed its certificate. It serves one environment, and runs until it is stopped by
//! `SIGTERM` or `SIGINT`. With the argument `check` it tests that configuration instead.

mod agent;
mod check;
mod clock;
mod config;
#[cfg(test)]
mod crash_tests;
mod disk;
mod error;
mod file;
mod lock;
mod proxy;
mod shipper;
mod spool;
mod stop;

use std::env;
use std::io::{self, Write};
use std::process::ExitCode;

use crate::agent::Agent;
use crate::check::check;
use crate::clock::SystemClock;
use crate::config::Config;
use crate::disk::SystemDisk;
use crate::shipper::HttpShipper;
use crate::spool::DiskSpool;
use crate::stop::Stop;

fn main() -> anyhow::Result<ExitCode> {
    let arguments: Vec<_> = env::args_os().skip(1).collect();
    let checks = match arguments.as_slice() {
        [] => false,
        [command] if command == "check" => true,
        _ => anyhow::bail!("usage: laradar-watcher [check]"),
    };

    let config = Config::read(|name| env::var_os(name))?;
    if !checks {
        run(&config)?;
    } else if !check(&config) {
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}

/// Delivers until told to stop.
fn run(config: &Config) -> anyhow::Result<()> {
    let stop = Stop::listen()?;
    if let Some(warning) = config.warning() {
        let _ = writeln!(io::stderr(), "{warning}");
    }
    let mut agent = Agent::new(
        DiskSpool::new(&config.spool, SystemDisk),
        HttpShipper::new(
            &config.url,
            &config.token,
            config.proxy.as_ref(),
            config.authorities.as_ref(),
        ),
        SystemClock,
    );

    while !stop.requested_within(agent.tick()?) {}
    agent.finish()?;
    Ok(())
}
