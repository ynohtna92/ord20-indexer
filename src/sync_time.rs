//! Persistent operational timing, independent of protocol state and hashes.
use crate::{
    progress::unix_seconds,
    store::{Store, StoredBlock, BLOCKS, META},
    types::BlockRef,
};
use anyhow::{ensure, Context, Result};
use redb::{ReadableTable, Table};
use serde::{Deserialize, Serialize};
use std::time::Instant;

const KEY: &str = "initial_sync_v1";

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Record {
    version: u32,
    started_at_unix_seconds: u64,
    completed_at_unix_seconds: Option<u64>,
    active_elapsed_millis: u64,
    observed_from_height: u32,
    full_history: bool,
    completion_checkpoint: Option<BlockRef>,
}

pub(crate) struct Session {
    started: Instant,
    base_millis: u64,
}
impl Session {
    fn elapsed(&self) -> u64 {
        self.base_millis
            .saturating_add(u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InitialSync {
    pub started_at_unix_seconds: u64,
    pub completed_at_unix_seconds: Option<u64>,
    pub elapsed_seconds: u64,
    pub complete: bool,
    /// False for databases whose original sync time was never recorded.
    pub full_history: bool,
    pub observed_from_height: u32,
    pub completion_checkpoint: Option<BlockRef>,
}

fn read(metadata: &impl ReadableTable<&'static str, &'static [u8]>) -> Result<Option<Record>> {
    let record = metadata
        .get(KEY)?
        .map(|v| serde_json::from_slice::<Record>(v.value()))
        .transpose()?;
    ensure!(
        record.as_ref().is_none_or(|r| r.version == 1),
        "unsupported initial sync timing version"
    );
    Ok(record)
}

impl Store {
    pub fn start_initial_sync_session(&self) -> Result<()> {
        let mut write = self.db.begin_write()?;
        write.set_quick_repair(true);
        let mut metadata = write.open_table(META)?;
        let record = match read(&metadata)? {
            Some(record) => record,
            None => {
                let tip = write.open_table(BLOCKS)?.last()?.map(|(h, _)| h.value());
                Record {
                    version: 1,
                    started_at_unix_seconds: unix_seconds(),
                    completed_at_unix_seconds: None,
                    active_elapsed_millis: 0,
                    observed_from_height: tip
                        .map(|h| h.saturating_add(1))
                        .unwrap_or(self.manifest.start_height),
                    full_history: tip.is_none(),
                    completion_checkpoint: None,
                }
            }
        };
        if record.completed_at_unix_seconds.is_some() {
            return Ok(());
        }
        let mut session = self
            .sync_session
            .lock()
            .map_err(|_| anyhow::anyhow!("sync timer lock poisoned"))?;
        if session.is_some() {
            return Ok(());
        }
        metadata.insert(KEY, serde_json::to_vec(&record)?.as_slice())?;
        drop(metadata);
        write.commit()?;
        *session = Some(Session {
            started: Instant::now(),
            base_millis: record.active_elapsed_millis,
        });
        Ok(())
    }

    pub(crate) fn checkpoint_initial_sync(
        &self,
        metadata: &mut Table<'_, &'static str, &'static [u8]>,
    ) -> Result<()> {
        let session = self
            .sync_session
            .lock()
            .map_err(|_| anyhow::anyhow!("sync timer lock poisoned"))?;
        if let Some(session) = session.as_ref() {
            let mut record = read(metadata)?.context("missing initial sync timer")?;
            record.active_elapsed_millis = session.elapsed();
            metadata.insert(KEY, serde_json::to_vec(&record)?.as_slice())?;
        }
        Ok(())
    }

    pub fn stop_initial_sync_session(&self) -> Result<()> {
        let mut write = self.db.begin_write()?;
        write.set_quick_repair(true);
        let mut metadata = write.open_table(META)?;
        self.checkpoint_initial_sync(&mut metadata)?;
        drop(metadata);
        write.commit()?;
        *self
            .sync_session
            .lock()
            .map_err(|_| anyhow::anyhow!("sync timer lock poisoned"))? = None;
        Ok(())
    }

    pub fn complete_initial_sync(&self, height: u32, hash: &str) -> Result<()> {
        if self
            .sync_session
            .lock()
            .map_err(|_| anyhow::anyhow!("sync timer lock poisoned"))?
            .is_none()
        {
            return Ok(());
        }
        let mut write = self.db.begin_write()?;
        write.set_quick_repair(true);
        let mut metadata = write.open_table(META)?;
        let Some(mut record) = read(&metadata)? else {
            return Ok(());
        };
        if record.completed_at_unix_seconds.is_some() {
            return Ok(());
        }
        let checkpoint = write
            .open_table(BLOCKS)?
            .last()?
            .map(|(_, v)| bincode::deserialize::<StoredBlock>(v.value()).map(|b| b.block))
            .transpose()?
            .context("initial sync cannot complete without indexed blocks")?;
        ensure!(
            checkpoint.height == height && checkpoint.hash == hash,
            "initial sync completion checkpoint changed"
        );
        let mut session = self
            .sync_session
            .lock()
            .map_err(|_| anyhow::anyhow!("sync timer lock poisoned"))?;
        if let Some(active) = session.as_ref() {
            record.active_elapsed_millis = active.elapsed();
        }
        record.completed_at_unix_seconds = Some(unix_seconds());
        record.completion_checkpoint = Some(checkpoint);
        metadata.insert(KEY, serde_json::to_vec(&record)?.as_slice())?;
        drop(metadata);
        write.commit()?;
        *session = None;
        Ok(())
    }

    pub(crate) fn initial_sync_from_metadata(
        &self,
        metadata: &impl ReadableTable<&'static str, &'static [u8]>,
    ) -> Result<Option<InitialSync>> {
        let Some(record) = read(metadata)? else {
            return Ok(None);
        };
        let complete = record.completed_at_unix_seconds.is_some();
        let elapsed = if complete {
            record.active_elapsed_millis
        } else {
            self.sync_session
                .lock()
                .map_err(|_| anyhow::anyhow!("sync timer lock poisoned"))?
                .as_ref()
                .map(Session::elapsed)
                .unwrap_or(record.active_elapsed_millis)
        };
        Ok(Some(InitialSync {
            started_at_unix_seconds: record.started_at_unix_seconds,
            completed_at_unix_seconds: record.completed_at_unix_seconds,
            elapsed_seconds: elapsed / 1000,
            complete,
            full_history: record.full_history,
            observed_from_height: record.observed_from_height,
            completion_checkpoint: record.completion_checkpoint,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{Chain, Network, ProtocolProfile},
        plugins::Registry,
        store::Manifest,
        types::BlockStats,
    };
    use std::time::Duration;

    #[test]
    fn duration_persists_across_restart_and_freezes_only_at_verified_first_tip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.redb");
        let registry = Registry::with_profile(
            Chain::Bitcoin,
            Network::Regtest,
            &[],
            ProtocolProfile::Standard,
        )
        .unwrap();
        let manifest = Manifest::new(Network::Regtest, &registry);
        let store = Store::open(&path, manifest.clone()).unwrap();
        let original = store.snapshot_hash().unwrap();
        store.start_initial_sync_session().unwrap();
        store.sync_session.lock().unwrap().as_mut().unwrap().started =
            Instant::now() - Duration::from_secs(3600);
        store.stop_initial_sync_session().unwrap();
        assert_eq!(
            store
                .status()
                .unwrap()
                .initial_sync
                .unwrap()
                .elapsed_seconds,
            3600
        );
        assert_eq!(original, store.snapshot_hash().unwrap());
        drop(store);
        let store = Store::open(&path, manifest).unwrap();
        store.start_initial_sync_session().unwrap();
        store.sync_session.lock().unwrap().as_mut().unwrap().started =
            Instant::now() - Duration::from_secs(60);
        let block = BlockRef {
            height: 0,
            hash: Chain::Bitcoin.params(Network::Regtest).genesis(),
            previous_hash: "0".repeat(64),
            timestamp: 1,
        };
        store
            .commit(block.clone(), |_| Ok(BlockStats::default()))
            .unwrap();
        assert!(store.complete_initial_sync(0, &"ff".repeat(32)).is_err());
        assert!(!store.status().unwrap().initial_sync.unwrap().complete);
        store.complete_initial_sync(0, &block.hash).unwrap();
        store.start_initial_sync_session().unwrap();
        assert!(store.sync_session.lock().unwrap().is_none());
        let status = store.status().unwrap().initial_sync.unwrap();
        assert!(status.complete && status.full_history);
        assert_eq!(status.elapsed_seconds, 3660);
        assert_eq!(status.completion_checkpoint.unwrap(), block);
        store.rollback_tip().unwrap();
        assert!(store.status().unwrap().initial_sync.unwrap().complete);
    }

    #[test]
    fn existing_index_does_not_claim_a_complete_historical_sync_duration() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::for_chain(Chain::Bitcoin, &[]).unwrap();
        let store = Store::open(
            &dir.path().join("index.redb"),
            Manifest::new(Network::Regtest, &registry),
        )
        .unwrap();
        let block = BlockRef {
            height: 0,
            hash: Chain::Bitcoin.params(Network::Regtest).genesis(),
            previous_hash: "0".repeat(64),
            timestamp: 1,
        };
        store.commit(block, |_| Ok(BlockStats::default())).unwrap();
        store.start_initial_sync_session().unwrap();
        let status = store.status().unwrap().initial_sync.unwrap();
        assert!(!status.full_history);
        assert_eq!(status.observed_from_height, 1);
    }
}
