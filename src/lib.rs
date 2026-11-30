pub mod activity;
pub mod api;
pub mod chain;
pub mod config;
pub mod doginals;
pub mod envelope;
pub mod event_hash;
pub mod indexer;
pub mod memory;
pub mod monitor;
pub mod opi_report;

mod normalized;
pub mod plugins;
pub mod prevouts;
pub mod progress;
pub mod source;
pub mod state_hash;
mod storage_codec;
pub mod store;
pub mod sync_time;
pub mod types;

#[cfg(test)]
extern crate self as ord_metaprotocols;
#[cfg(test)]
#[path = "../tests/unit/mod.rs"]
mod tests;
