//! The decisions of the Laradar watcher: which chunks go into which batch, how to settle an
//! interrupted batch, when a batch is safe to delete, and when to try one again.
//!
//! Nothing here touches the disk, the network, the clock or the environment. The `laradar-watcher`
//! binary does that and passes the results in.

mod batch;
mod delivery;
mod recovery;

pub use batch::{
    CHUNK_SUFFIX, Chunk, MAX_BATCH_BYTES, MAX_CHUNK_BYTES, append_chunk, is_chunk_name,
    plan_batches,
};
pub use delivery::{is_confirmed, likely_cause, retry_delay};
pub use recovery::{BATCH_SUFFIX, Recovery, SOURCES_SUFFIX, plan_recovery, read_source_list};
