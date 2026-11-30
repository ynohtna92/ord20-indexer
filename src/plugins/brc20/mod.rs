//! Bitcoin-native rules and execution used by the shared token plugin.
//! Generic BRC-20/LTC-20/DRC-20 token accounting remains in `plugins::tokens`.
pub mod execution;
pub mod predeploy;
pub mod programmable;
pub mod runtime;
pub mod unicode;
