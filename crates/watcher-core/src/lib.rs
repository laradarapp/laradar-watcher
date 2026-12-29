//! The decisions of the Laradar watcher: which chunks go into which batch, and when a batch is safe
//! to delete.
//!
//! Nothing here touches the disk, the network, the clock or the environment. The `laradar-watcher`
//! binary does that and passes the results in.
