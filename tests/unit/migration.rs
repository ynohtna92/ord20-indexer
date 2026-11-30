use super::common;
use crate::tests::storage_copy::migrate;
use common::*;
use ord_metaprotocols::{
    config::{Chain, Network, ProtocolProfile},
    plugins::Registry,
    store::{Manifest, Store},
    types::{coin_key, BlockStats, Mark},
};
use std::sync::Arc;

#[test]
fn fresh_packed_indexes_and_existing_raw_indexes_are_distinguished() {
    let directory = tempfile::tempdir().unwrap();
    let manifest = manifest(Network::Mainnet);
    let fresh = directory.path().join("fresh.redb");
    let packed = Store::open_packed(&fresh, manifest.clone(), Some(10), 16).unwrap();
    assert_eq!(packed.manifest.schema, 6);
    assert_eq!(packed.status().unwrap().storage_format, "normalized-v1");
    drop(packed);
    let raw = directory.path().join("raw.redb");
    drop(Store::open(&raw, manifest.clone()).unwrap());
    let opened = Store::open_packed(&raw, manifest, None, 16).unwrap();
    assert_eq!(opened.manifest.schema, 4);
    assert_eq!(opened.status().unwrap().storage_format, "raw-v1");
}

#[test]
fn migration_preserves_all_values_roots_queries_and_retained_rollback_for_each_chain() {
    for chain in [Chain::Bitcoin, Chain::Litecoin, Chain::Dogecoin] {
        let directory = tempfile::tempdir().unwrap();
        let registry = Arc::new(
            Registry::with_profile(chain, Network::Regtest, &[], ProtocolProfile::Standard)
                .unwrap(),
        );
        let mut manifest = Manifest::new(Network::Regtest, &registry);
        manifest.start_height = 0;
        let source = Store::open(&directory.path().join("source.redb"), manifest.clone()).unwrap();
        let mut previous = String::new();
        let mut snapshots = Vec::new();
        let mut roots = Vec::new();
        for height in 0..4 {
            let mut reference = reference(height, &previous, 0);
            if height == 0 {
                reference.hash = chain.params(Network::Regtest).genesis();
            }
            previous = reference.hash.clone();
            source.commit(reference,|state| {
                let mark=Mark{id:format!("{}i{height}","12".repeat(32)),number:height as i64,sequence:height as u64,offset:0,cursed:false,vindicated:false,tracked:false};
                let mut value=100u64.to_le_bytes().to_vec();value.extend(bincode::serialize(&vec![mark])?);
                state.put_bytes(&coin_key(bitcoin::OutPoint::null()),&value)?;
                state.put_bytes(b"plugin/test/token/example",&serde_json::to_vec(&serde_json::json!({"height":height,"description":"repeat".repeat(1000)}))?)?;
                if height==2 {state.remove(b"delete-me")?;}else{state.put(b"delete-me",&height)?;}
                Ok(BlockStats::default())
            }).unwrap();
            snapshots.push(source.snapshot_hash().unwrap());
            roots.push(
                source
                    .state_hashes(&registry, None, None, None)
                    .unwrap()
                    .state_hash,
            );
        }
        let destination = directory.path().join("packed.redb");
        let report = migrate(&source, &destination, 16).unwrap();
        assert_eq!(report.checkpoint, source.tip().unwrap());
        assert_eq!(report.tables["undo"].rows, 4);
        assert!(
            migrate(&source, &destination, 16).is_err(),
            "must refuse existing output"
        );
        let packed = Store::open(&destination, manifest.clone()).unwrap();
        assert_eq!(packed.status().unwrap().storage_format, "normalized-v1");
        assert_eq!(packed.manifest.schema, 6);
        assert_eq!(
            source
                .query_snapshot(b"plugin/test/token/example")
                .unwrap()
                .data,
            packed
                .query_snapshot(b"plugin/test/token/example")
                .unwrap()
                .data
        );
        assert_eq!(
            source.page(b"plugin/test/token/", None, 1).unwrap().data,
            packed.page(b"plugin/test/token/", None, 1).unwrap().data
        );
        assert_eq!(packed.snapshot_hash().unwrap(), snapshots[3]);
        assert_eq!(
            packed
                .state_hashes(&registry, None, None, None)
                .unwrap()
                .state_hash,
            roots[3]
        );
        for height in (0..3).rev() {
            packed.rollback_tip().unwrap();
            assert_eq!(packed.snapshot_hash().unwrap(), snapshots[height]);
            assert_eq!(
                packed
                    .state_hashes(&registry, None, None, None)
                    .unwrap()
                    .state_hash,
                roots[height]
            );
        }
        drop(packed);
        let reopened = Store::open(&destination, manifest).unwrap();
        assert_eq!(reopened.snapshot_hash().unwrap(), snapshots[0]);
        // New writes in the migrated database must use the packed codec too.
        let tip = reopened.tip().unwrap().unwrap();
        reopened
            .commit(reference(1, &tip.hash, 0), |state| {
                state.put_bytes(b"new", &vec![7; 1000])?;
                Ok(BlockStats::default())
            })
            .unwrap();
        reopened.rollback_tip().unwrap();
        assert_eq!(reopened.snapshot_hash().unwrap(), snapshots[0]);
    }
}

#[test]
fn partial_migration_and_unknown_layout_are_rejected_without_changing_source() {
    use redb::{Database, TableDefinition};
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("incomplete.redb");
    let db = Database::create(&path).unwrap();
    let write = db.begin_write().unwrap();
    write
        .open_table(TableDefinition::<&str, &[u8]>::new("metadata"))
        .unwrap()
        .insert("storage_migration_incomplete", b"1".as_slice())
        .unwrap();
    write.commit().unwrap();
    drop(db);
    assert!(Store::open(&path, manifest(Network::Mainnet))
        .err()
        .unwrap()
        .to_string()
        .contains("migration is incomplete"));
    let db = Database::open(&path).unwrap();
    let write = db.begin_write().unwrap();
    let mut meta = write
        .open_table(TableDefinition::<&str, &[u8]>::new("metadata"))
        .unwrap();
    meta.remove("storage_migration_incomplete").unwrap();
    meta.insert("storage_format", b"unknown".as_slice())
        .unwrap();
    drop(meta);
    write.commit().unwrap();
    drop(db);
    assert!(Store::open(&path, manifest(Network::Mainnet))
        .err()
        .unwrap()
        .to_string()
        .contains("unsupported physical storage format"));
}

#[test]
fn parallel_storage_scan_cancels_workers_when_the_consumer_fails() {
    use redb::{Database, TableDefinition};
    let directory = tempfile::tempdir().unwrap();
    let db = Database::create(directory.path().join("scan.redb")).unwrap();
    let write = db.begin_write().unwrap();
    {
        let mut table = write
            .open_table(TableDefinition::<&[u8], &[u8]>::new("state"))
            .unwrap();
        for number in 0u32..10_000 {
            table
                .insert(number.to_be_bytes().as_slice(), b"value".as_slice())
                .unwrap();
        }
    }
    write.commit().unwrap();
    let read = db.begin_read().unwrap();
    let error =
        crate::tests::storage_copy::scan_state(&read, |_| anyhow::bail!("injected cancellation"))
            .unwrap_err();
    assert!(error.to_string().contains("injected cancellation"));
}
