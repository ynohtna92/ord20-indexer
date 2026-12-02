mod common;
use common::*;
use ord_metaprotocols::{
    config::Network,
    store::{Manifest, Store},
    types::BlockStats,
};

#[test]
fn token_cache_spans_blocks_expires_and_discards_aborted_values() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_packed(
        &dir.path().join("cache.redb"),
        manifest(Network::Mainnet),
        Some(106),
        16,
    )
    .unwrap();
    store.configure_catchup(10, 1).unwrap();
    store.set_catchup(true);
    let key = b"plugin/ltc20/balance/test/script";
    let mut previous = String::new();
    for height in 0..1001 {
        let block = reference(height, &previous, 0);
        previous = block.hash.clone();
        store
            .commit(block, |state| {
                if height == 0 {
                    state.put_bytes(key, b"7")?;
                }
                let before = state.protocol_cache_stats();
                assert_eq!(state.bytes(key)?.unwrap(), b"7");
                let after = state.protocol_cache_stats();
                if height == 1000 {
                    assert_eq!(after.1, before.1 + 1);
                } else {
                    assert_eq!(after.0, before.0 + 1);
                }
                Ok(BlockStats::default())
            })
            .unwrap();
    }
    let next = reference(1001, &previous, 0);
    assert!(store
        .commit(next.clone(), |state| {
            state.put_bytes(key, b"9")?;
            anyhow::bail!("abort cached write")
        })
        .is_err());
    store
        .commit(next, |state| {
            assert_eq!(state.bytes(key)?.unwrap(), b"7");
            state.put_bytes(key, b"8")?;
            Ok(BlockStats::default())
        })
        .unwrap();
    store.rollback_tip().unwrap();
    store
        .commit(reference(1001, &previous, 1), |state| {
            assert_eq!(state.bytes(key)?.unwrap(), b"7");
            Ok(BlockStats::default())
        })
        .unwrap();
    store.flush().unwrap();
}

#[test]
fn write_buffer_preserves_prefix_reads_deletes_and_undo() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_packed(
        &dir.path().join("buffer.redb"),
        manifest(Network::Mainnet),
        Some(106),
        16,
    )
    .unwrap();
    let genesis = reference(0, "", 0);
    store
        .commit(genesis.clone(), |state| {
            state.put_bytes(b"buffer/a", b"old")?;
            state.put_bytes(b"buffer/c", b"remove")?;
            Ok(BlockStats::default())
        })
        .unwrap();
    let original = store.snapshot_hash().unwrap();
    store
        .commit(reference(1, &genesis.hash, 0), |state| {
            state.put_bytes(b"buffer/a", b"first")?;
            state.put_bytes(b"buffer/a", b"last")?;
            state.put_bytes(b"buffer/b", b"new")?;
            state.remove(b"buffer/c")?;
            assert_eq!(
                state.logical_keys(b"buffer/")?,
                vec![b"buffer/a".to_vec(), b"buffer/b".to_vec()]
            );
            assert_eq!(state.bytes(b"buffer/a")?.unwrap(), b"last");
            assert!(state.bytes(b"buffer/c")?.is_none());
            Ok(BlockStats::default())
        })
        .unwrap();
    store.rollback_tip().unwrap();
    assert_eq!(store.snapshot_hash().unwrap(), original);
}

#[test]
fn catchup_crash_child() {
    let Some(path) = std::env::var_os("ORD_TEST_BATCH_CRASH_DATABASE") else {
        return;
    };
    let store = Store::open_packed(
        std::path::Path::new(&path),
        manifest(Network::Mainnet),
        Some(106),
        16,
    )
    .unwrap();
    store.configure_catchup(10, 1).unwrap();
    store.set_catchup(true);
    let mut previous = String::new();
    for height in 0..10 {
        let block = reference(height, &previous, 0);
        previous = block.hash.clone();
        store
            .commit(block, |state| {
                state.put(b"batch-height", &height)?;
                Ok(BlockStats::default())
            })
            .unwrap();
    }
    // Skip all destructors, including redb's shutdown flush.
    std::process::exit(0);
}

#[test]
fn process_crash_keeps_the_last_durable_catchup_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("crash-batch.redb");
    assert!(std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "catchup_crash_child", "--nocapture"])
        .env("ORD_TEST_BATCH_CRASH_DATABASE", &path)
        .status()
        .unwrap()
        .success());
    let store = Store::open_packed(&path, manifest(Network::Mainnet), Some(106), 16).unwrap();
    assert_eq!(store.tip().unwrap().unwrap().height, 0);
    assert_eq!(
        store.read_bytes_many(&[b"batch-height".to_vec()]).unwrap()[0].as_deref(),
        Some(0u32.to_le_bytes().as_slice())
    );
}

#[test]
fn status_counts_committed_records_through_failure_retention_and_rollback() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("counts.redb");
    let store = Store::open_packed(&path, manifest(Network::Mainnet), Some(1), 16).unwrap();
    let initial = store.status().unwrap();
    assert_eq!(initial.database_rows.state, 0);
    assert_eq!(initial.database_rows.blocks, 0);
    assert_eq!(initial.database_rows.undo, 0);
    let genesis = reference(0, "", 0);
    let next = reference(1, &genesis.hash, 0);
    store
        .commit(genesis, |state| {
            state.put(b"first", &1u64)?;
            state.put(b"first", &2u64)?;
            state.put(b"second", &3u64)?;
            Ok(BlockStats::default())
        })
        .unwrap();
    let first = store.status().unwrap();
    assert_eq!(first.database_rows.state, 2);
    assert_eq!(first.database_rows.blocks, 1);
    assert_eq!(first.database_rows.undo, 1);
    assert!(store
        .commit(next.clone(), |state| {
            state.put(b"aborted", &4u64)?;
            anyhow::bail!("injected failure")
        })
        .is_err());
    assert_eq!(store.status().unwrap().database_rows, first.database_rows);
    store
        .commit(next, |state| {
            state.remove(b"first")?;
            Ok(BlockStats::default())
        })
        .unwrap();
    let second = store.status().unwrap();
    assert_eq!(second.indexed_tip.unwrap().height, 1);
    assert_eq!(second.database_rows.state, 1);
    assert_eq!(second.database_rows.blocks, 2);
    assert_eq!(second.database_rows.undo, 1);
    assert_eq!(second.database_rows.undo, second.undo_blocks);
    assert_eq!(
        second.database_rows.total,
        second.database_rows.state
            + second.database_rows.blocks
            + second.database_rows.undo
            + second.database_rows.metadata
    );
    store.rollback_tip().unwrap();
    let rolled_back = store.status().unwrap();
    assert_eq!(rolled_back.indexed_tip.unwrap().height, 0);
    assert_eq!(rolled_back.database_rows.state, 2);
    assert_eq!(rolled_back.database_rows.blocks, 1);
    assert_eq!(rolled_back.database_rows.undo, 0);
    drop(store);
    let reopened = Store::open_packed(&path, manifest(Network::Mainnet), Some(1), 16).unwrap();
    assert_eq!(
        reopened.status().unwrap().database_rows,
        rolled_back.database_rows
    );
}

#[test]
fn quick_repair_crash_child() {
    let Some(path) = std::env::var_os("ORD_TEST_CRASH_DATABASE") else {
        return;
    };
    let store = Store::open(std::path::Path::new(&path), manifest(Network::Mainnet)).unwrap();
    store
        .commit(reference(0, "", 0), |state| {
            state.put(b"durable", &123u64)?;
            Ok(BlockStats::default())
        })
        .unwrap();
    // Skip destructors, leaving redb's dirty-open marker set after a durable commit.
    std::process::exit(0);
}

#[test]
fn interrupted_process_resumes_without_a_full_database_repair() {
    use redb::{Database, TableDefinition};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("crash.redb");
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "quick_repair_crash_child", "--nocapture"])
        .env("ORD_TEST_CRASH_DATABASE", &path)
        .status()
        .unwrap();
    assert!(child.success());
    let repairs = Arc::new(AtomicUsize::new(0));
    let observed = repairs.clone();
    let mut builder = Database::builder();
    builder.set_repair_callback(move |_| {
        observed.fetch_add(1, Ordering::Relaxed);
    });
    let db = builder.open(&path).unwrap();
    let read = db.begin_read().unwrap();
    let table = read
        .open_table(TableDefinition::<&[u8], &[u8]>::new("state"))
        .unwrap();
    assert_eq!(
        bincode::deserialize::<u64>(table.get(b"durable".as_slice()).unwrap().unwrap().value())
            .unwrap(),
        123
    );
    assert_eq!(
        repairs.load(Ordering::Relaxed),
        0,
        "allocator snapshot must avoid a full repair"
    );
}

#[test]
fn block_failure_does_not_commit_state_or_checkpoint() {
    let directory = tempfile::tempdir().unwrap();
    let store = store(&directory, Network::Mainnet);
    let before = store.snapshot_hash().unwrap();
    let result = store.commit(reference(0, "", 0), |state| {
        state.put(b"partial", &123u64)?;
        anyhow::bail!("injected plugin failure")
    });
    assert!(result.is_err());
    assert_eq!(store.tip().unwrap(), None);
    assert_eq!(store.snapshot_hash().unwrap(), before);
    assert_eq!(store.status().unwrap().undo_blocks, 0);
}

#[test]
fn full_undo_history_and_restart_restore_exact_state() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("index.redb");
    let mut store = Store::open(&path, manifest(Network::Mainnet)).unwrap();
    let mut previous = String::new();
    let mut checkpoint = String::new();
    for height in 0..=602 {
        let reference = reference(height, &previous, 0);
        previous = reference.hash.clone();
        store
            .commit(reference, |state| {
                state.put(b"counter", &height)?;
                state.put(b"same-key", &1u64)?;
                state.put(b"same-key", &2u64)?;
                if height % 2 == 0 {
                    state.remove(b"same-key")?;
                }
                Ok(BlockStats::default())
            })
            .unwrap();
        if height == 1 {
            checkpoint = store.snapshot_hash().unwrap();
        }
    }
    assert_eq!(store.status().unwrap().undo_blocks, 603);
    for _ in 0..300 {
        store.rollback_tip().unwrap();
    }
    drop(store);
    store = Store::open(&path, manifest(Network::Mainnet)).unwrap();
    while store.tip().unwrap().unwrap().height > 1 {
        store.rollback_tip().unwrap();
    }
    assert_eq!(store.snapshot_hash().unwrap(), checkpoint);
    assert_eq!(store.status().unwrap().undo_blocks, 2);
    assert!(Store::open(
        &directory.path().join("other.redb"),
        Manifest::new(Network::Regtest, &registry())
    )
    .is_ok());
    drop(store);
    assert!(Store::open(&path, Manifest::new(Network::Regtest, &registry())).is_err());
}

#[test]
fn version_010_manifest_migrates_in_place_and_missing_anchor_is_reconstructed() {
    use ord_metaprotocols::{config::Chain, plugins::PluginInfo, types::Anchor};
    use redb::{Database, TableDefinition};
    use serde::Serialize;
    #[derive(Serialize)]
    struct OldManifest {
        schema: u32,
        start_height: u32,
        network: Network,
        ruleset: String,
        plugins: Vec<PluginInfo>,
    }
    const META: TableDefinition<&str, &[u8]> = TableDefinition::new("metadata");
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("index.redb");
    let manifest = Manifest::new(Network::Mainnet, &registry());
    let store = Store::open(&path, manifest.clone()).unwrap();
    let anchor = Anchor {
        height: manifest.start_height - 1,
        hash: format!("{:064x}", 77),
    };
    store.set_anchor(Some(anchor.clone())).unwrap();
    let mut block = reference(manifest.start_height, &anchor.hash, 0);
    block.timestamp = 1_704_340_143;
    store
        .commit(block.clone(), |state| {
            state.put(b"preserved", &7u32)?;
            Ok(BlockStats::default())
        })
        .unwrap();
    let hash = store.snapshot_hash().unwrap();
    drop(store);
    let previous = OldManifest {
        schema: 2,
        start_height: manifest.start_height,
        network: manifest.network,
        ruleset: manifest.ruleset.clone(),
        plugins: manifest.plugins.clone(),
    };
    {
        let db = Database::open(&path).unwrap();
        let txn = db.begin_write().unwrap();
        {
            let mut meta = txn.open_table(META).unwrap();
            meta.insert(
                "manifest",
                bincode::serialize(&previous).unwrap().as_slice(),
            )
            .unwrap();
            meta.remove("anchor").unwrap();
            meta.remove("identity").unwrap();
        }
        txn.commit().unwrap();
    }
    let registry = ord_metaprotocols::plugins::Registry::for_chain(Chain::Bitcoin, &[]).unwrap();
    assert!(
        Store::open(&path, Manifest::new(Network::Mainnet, &registry)).is_err(),
        "legacy state must never be assigned to Bitcoin"
    );
    let store = Store::open(&path, manifest.clone()).unwrap();
    assert_eq!(store.manifest.schema, 4);
    assert_eq!(store.manifest.chain, Chain::Litecoin);
    assert_eq!(
        store.status().unwrap().identity.created_with_version,
        "0.1.0"
    );
    assert_eq!(store.anchor().unwrap(), Some(anchor.clone()));
    assert_eq!(store.snapshot_hash().unwrap(), hash);
    assert_eq!(
        store.status().unwrap().indexed_block_time.as_deref(),
        Some("2024-01-04T03:49:03Z")
    );
    assert_eq!(store.status().unwrap().undo_blocks, 1);
    drop(store);
    // Corruption is rejected; a present, mismatching anchor is not overwritten.
    {
        let db = Database::open(&path).unwrap();
        let txn = db.begin_write().unwrap();
        {
            let mut meta = txn.open_table(META).unwrap();
            meta.insert(
                "anchor",
                bincode::serialize(&Anchor {
                    height: anchor.height,
                    hash: "wrong".into(),
                })
                .unwrap()
                .as_slice(),
            )
            .unwrap();
        }
        txn.commit().unwrap();
    }
    assert!(Store::open(&path, manifest.clone()).is_err());
    {
        let db = Database::open(&path).unwrap();
        let txn = db.begin_write().unwrap();
        {
            txn.open_table(META)
                .unwrap()
                .insert("anchor", bincode::serialize(&anchor).unwrap().as_slice())
                .unwrap();
        }
        txn.commit().unwrap();
    }
    let store = Store::open(&path, manifest).unwrap();
    store.rollback_tip().unwrap();
    assert!(store.tip().unwrap().is_none());
    assert_eq!(store.status().unwrap().undo_blocks, 0);
    assert!(store.read_bytes_many(&[b"preserved".to_vec()]).unwrap()[0].is_none());
}

#[test]
fn schema3_profiles_migrate_atomically_without_rewriting_state_or_undo() {
    use ord_metaprotocols::{
        config::Chain,
        plugins::{PluginInfo, Registry},
        types::Anchor,
    };
    use redb::{Database, TableDefinition};
    use serde::Serialize;
    #[derive(Serialize)]
    struct OldManifest {
        schema: u32,
        start_height: u32,
        network: Network,
        ruleset: String,
        plugins: Vec<PluginInfo>,
        chain: Chain,
    }
    const META: TableDefinition<&str, &[u8]> = TableDefinition::new("metadata");
    for chain in [Chain::Bitcoin, Chain::Litecoin, Chain::Dogecoin] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("index.redb");
        let registry = Registry::for_chain(chain, &[]).unwrap();
        let manifest = Manifest::new(Network::Mainnet, &registry);
        let store = Store::open(&path, manifest.clone()).unwrap();
        let anchor = Anchor {
            height: manifest.start_height - 1,
            hash: format!("{:064x}", 7),
        };
        store.set_anchor(Some(anchor.clone())).unwrap();
        store
            .commit(reference(manifest.start_height, &anchor.hash, 0), |state| {
                state.put(b"sentinel", &123u32)?;
                Ok(BlockStats::default())
            })
            .unwrap();
        let original = store.snapshot_hash().unwrap();
        let undo_bytes = store.status().unwrap().undo_bytes;
        drop(store);
        let old = OldManifest {
            schema: 3,
            start_height: manifest.start_height,
            network: manifest.network,
            ruleset: manifest.ruleset.clone(),
            plugins: manifest.plugins.clone(),
            chain,
        };
        let bytes = bincode::serialize(&old).unwrap();
        for trailing in [true, false] {
            let db = Database::open(&path).unwrap();
            let tx = db.begin_write().unwrap();
            {
                let mut meta = tx.open_table(META).unwrap();
                let mut stored = bytes.clone();
                if trailing {
                    stored.push(0);
                }
                meta.insert("manifest", stored.as_slice()).unwrap();
                meta.remove("identity").unwrap();
            }
            tx.commit().unwrap();
            drop(db);
            if trailing {
                assert!(Store::open(&path, manifest.clone()).is_err());
            }
        }
        let store = Store::open(&path, manifest).unwrap();
        assert_eq!(store.manifest.schema, 4);
        assert_eq!(store.snapshot_hash().unwrap(), original);
        let status = store.status().unwrap();
        assert_eq!(status.undo_bytes, undo_bytes);
        assert_eq!(status.undo_blocks, 1);
        assert_eq!(status.identity.created_with_version, "unknown");
        assert_eq!(status.identity.provenance, "inferred_from_schema_3");
        store.rollback_tip().unwrap();
        assert!(store.tip().unwrap().is_none());
        assert!(store.read_bytes_many(&[b"sentinel".to_vec()]).unwrap()[0].is_none());
    }
}

#[test]
fn incomplete_historical_consolidation_is_still_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("index.redb");
    let expected = manifest(Network::Mainnet);
    drop(Store::open_packed(&path, expected.clone(), None, 16).unwrap());
    let db = redb::Database::open(&path).unwrap();
    let write = db.begin_write().unwrap();
    {
        let mut metadata = write
            .open_table(redb::TableDefinition::<&str, &[u8]>::new("metadata"))
            .unwrap();
        metadata
            .insert("consolidation_incomplete", b"unfinished".as_slice())
            .unwrap();
    }
    write.commit().unwrap();
    drop(db);
    assert!(Store::open_packed(&path, expected, None, 16).is_err());
}
