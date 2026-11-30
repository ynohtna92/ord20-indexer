use super::common;
use crate::tests::storage_copy::migrate;
use common::*;
use ord_metaprotocols::{
    config::{Chain, Network, ProtocolProfile},
    plugins::Registry,
    store::{Manifest, Store},
    types::{inscription_key, BlockStats},
};
use serde_json::{json, Value};

fn api_records(store: &Store, registry: &Registry) -> Value {
    let mut plugins = serde_json::Map::new();
    for p in registry.info() {
        let (_, rows) = store
            .protocol_read(&p.id, |view, _| {
                let mut rows = Vec::new();
                view.scan(b"", &mut |k, v| {
                    rows.push(json!([hex::encode(k), serde_json::from_slice::<Value>(v)?]));
                    Ok(())
                })?;
                Ok(Value::Array(rows))
            })
            .unwrap();
        plugins.insert(p.id, rows);
    }
    Value::Object(plugins)
}

#[test]
fn normalization_preserves_all_protocols_apis_roots_and_rollback_across_chains() {
    for chain in [Chain::Bitcoin, Chain::Litecoin, Chain::Dogecoin] {
        let directory = tempfile::tempdir().unwrap();
        let registry =
            Registry::with_profile(chain, Network::Regtest, &[], ProtocolProfile::Standard)
                .unwrap();
        let mut manifest = Manifest::new(Network::Regtest, &registry);
        manifest.start_height = 0;
        let raw = Store::open(&directory.path().join("raw.redb"), manifest.clone()).unwrap();
        let owner = ord_metaprotocols::chain::owner(&script(1), manifest.params());
        let tag = chain.token_profile().1;
        let deploy = event(
            1,
            Some(&format!(
                r#"{{"p":"{tag}","op":"deploy","tick":"TEST","max":"100","dec":"0"}}"#
            )),
            Some(owner.clone()),
        );
        let mint = event(
            2,
            Some(&format!(
                r#"{{"p":"{tag}","op":"mint","tick":"tEsT","amt":"80"}}"#
            )),
            Some(owner.clone()),
        );
        let transfer = event(
            3,
            Some(&format!(
                r#"{{"p":"{tag}","op":"transfer","tick":"TEST","amt":"25"}}"#
            )),
            Some(owner.clone()),
        );
        let mut b0 = reference(0, "", 0);
        b0.hash = manifest.params().genesis();
        raw.commit(b0.clone(), |state| {
            for e in [&deploy, &mint] {
                registry.apply(&b0, e, state)?;
            }
            registry.apply(
                &b0,
                &event(
                    4,
                    Some(&format!("0{}", chain.map_profile().1)),
                    Some(owner.clone()),
                ),
                state,
            )?;
            if let Some((_, suffix)) = chain.name_profile() {
                registry.apply(
                    &b0,
                    &event(5, Some(&format!("alice{suffix}")), Some(owner.clone())),
                    state,
                )?;
            }
            Ok(BlockStats::default())
        })
        .unwrap();
        let first = raw.snapshot_hash().unwrap();
        let b1 = reference(1, &b0.hash, 0);
        raw.commit(b1.clone(), |state| {
            registry.apply(&b1, &transfer, state)?;
            state.put(
                &inscription_key(&transfer.inscription.id),
                &transfer.inscription,
            )?;
            Ok(BlockStats::default())
        })
        .unwrap();
        let snapshot = raw.snapshot_hash().unwrap();
        let root = raw
            .state_hashes(&registry, None, None, None)
            .unwrap()
            .state_hash;
        let api = api_records(&raw, &registry);
        let report = migrate(&raw, &directory.path().join("normalized.redb"), 16).unwrap();
        assert_eq!(report.owner_rows, 1);
        let normalized =
            Store::open(&directory.path().join("normalized.redb"), manifest.clone()).unwrap();
        assert_eq!(normalized.manifest.schema, 6);
        assert_eq!(normalized.snapshot_hash().unwrap(), snapshot);
        assert_eq!(
            normalized
                .state_hashes(&registry, None, None, None)
                .unwrap()
                .state_hash,
            root
        );
        assert_eq!(api_records(&normalized, &registry), api);
        assert_eq!(
            raw.page(
                format!("plugin/{}/history/", chain.token_profile().0).as_bytes(),
                None,
                1
            )
            .unwrap()
            .data,
            normalized
                .page(
                    format!("plugin/{}/history/", chain.token_profile().0).as_bytes(),
                    None,
                    1
                )
                .unwrap()
                .data
        );
        assert_eq!(normalized.status().unwrap().database_rows.owners, 1);
        let second_path = directory.path().join("normalized-again.redb");
        migrate(&normalized, &second_path, 16).unwrap();
        let again = Store::open(&second_path, manifest.clone()).unwrap();
        assert_eq!(again.snapshot_hash().unwrap(), snapshot);
        again.rollback_tip().unwrap();
        assert_eq!(again.snapshot_hash().unwrap(), first);
        again
            .commit(b1.clone(), |state| {
                registry.apply(&b1, &transfer, state)?;
                state.put(
                    &inscription_key(&transfer.inscription.id),
                    &transfer.inscription,
                )?;
                Ok(BlockStats::default())
            })
            .unwrap();
        assert_eq!(again.snapshot_hash().unwrap(), snapshot);
        let b2 = reference(2, &b1.hash, 0);
        let mut spent = transfer.clone();
        spent.created = false;
        spent.body = None;
        spent.inscription.owner = Some(ord_metaprotocols::chain::owner(
            &script(2),
            manifest.params(),
        ));
        spent.destination = spent.inscription.owner.clone();
        for db in [&raw, &again] {
            db.commit(b2.clone(), |state| {
                registry.apply(&b2, &spent, state)?;
                state.put(&inscription_key(&spent.inscription.id), &spent.inscription)?;
                Ok(BlockStats::default())
            })
            .unwrap();
        }
        assert_eq!(again.status().unwrap().database_rows.owners, 2);
        assert_eq!(again.snapshot_hash().unwrap(), raw.snapshot_hash().unwrap());
        assert_eq!(api_records(&again, &registry), api_records(&raw, &registry));
        drop(again);
        let reopened = Store::open(&second_path, manifest.clone()).unwrap();
        assert_eq!(
            reopened.snapshot_hash().unwrap(),
            raw.snapshot_hash().unwrap()
        );
        reopened.rollback_tip().unwrap();
        assert_eq!(reopened.snapshot_hash().unwrap(), snapshot);
        assert_eq!(
            reopened.status().unwrap().database_rows.owners,
            2,
            "storage identities remain stable after rollback"
        );
    }
}

#[test]
fn packed_v1_migrates_and_incompatible_dictionary_fails_closed() {
    use redb::{Database, ReadableTable, TableDefinition};
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("packed-v1.redb");
    let manifest = manifest(Network::Mainnet);
    let raw = Store::open(&path, manifest.clone()).unwrap();
    raw.commit(reference(0, "", 0), |state| {
        state.put_bytes(
            b"plugin/ltc20/token/test",
            br#"{"tick":"test","maximum":"100"}"#,
        )?;
        Ok(BlockStats::default())
    })
    .unwrap();
    let snapshot = raw.snapshot_hash().unwrap();
    drop(raw);
    let db = Database::open(&path).unwrap();
    let w = db.begin_write().unwrap();
    {
        let mut t = w
            .open_table(TableDefinition::<&[u8], &[u8]>::new("state"))
            .unwrap();
        let rows: Vec<_> = t
            .iter()
            .unwrap()
            .map(|r| {
                let (k, v) = r.unwrap();
                (k.value().to_vec(), [vec![0], v.value().to_vec()].concat())
            })
            .collect();
        for (k, v) in rows {
            t.insert(k.as_slice(), v.as_slice()).unwrap();
        }
    }
    {
        let mut m = w
            .open_table(TableDefinition::<&str, &[u8]>::new("metadata"))
            .unwrap();
        let mut manifest = manifest.clone();
        manifest.schema = 5;
        m.insert(
            "manifest",
            bincode::serialize(&manifest).unwrap().as_slice(),
        )
        .unwrap();
        m.insert("storage_format", b"packed-v1".as_slice()).unwrap();
    }
    w.commit().unwrap();
    drop(db);
    let packed = Store::open_packed(&path, manifest.clone(), None, 16).unwrap();
    assert_eq!(packed.status().unwrap().storage_format, "packed-v1");
    assert_eq!(packed.snapshot_hash().unwrap(), snapshot);
    let output = directory.path().join("normalized.redb");
    migrate(&packed, &output, 16).unwrap();
    let normalized = Store::open(&output, manifest.clone()).unwrap();
    assert_eq!(normalized.snapshot_hash().unwrap(), snapshot);
    drop(normalized);
    let db = Database::open(&output).unwrap();
    let w = db.begin_write().unwrap();
    w.open_table(TableDefinition::<&str, &[u8]>::new("metadata"))
        .unwrap()
        .insert("normalization_dictionary", b"wrong".as_slice())
        .unwrap();
    w.commit().unwrap();
    drop(db);
    assert!(Store::open(&output, manifest)
        .err()
        .unwrap()
        .to_string()
        .contains("dictionary differs"));
}

#[test]
fn different_storage_owner_ids_have_identical_logical_commitments() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = manifest(Network::Mainnet);
    let left =
        Store::open_packed(&dir.path().join("left.redb"), manifest.clone(), None, 16).unwrap();
    let right =
        Store::open_packed(&dir.path().join("right.redb"), manifest.clone(), None, 16).unwrap();
    let put = |store: &Store, tag| {
        store.commit(reference(0,"",0),|s|{
        let owner=owner(tag);
        s.protocol_event("ltc20","fixture",json!({"event_type":"mint-inscribe","inscription_id":format!("{}i0","ab".repeat(32)),"minted_pkScript":owner.script,"minted_wallet":owner.address.unwrap()}))?;
        Ok(BlockStats::default())
    }).unwrap();
    };
    put(&left, 1);
    left.rollback_tip().unwrap();
    put(&left, 2);
    put(&right, 2);
    assert_eq!(left.status().unwrap().database_rows.owners, 2);
    assert_eq!(right.status().unwrap().database_rows.owners, 1);
    assert_eq!(
        left.snapshot_hash().unwrap(),
        right.snapshot_hash().unwrap()
    );
    assert_eq!(
        left.state_hashes(&registry(), None, None, None)
            .unwrap()
            .state_hash,
        right
            .state_hashes(&registry(), None, None, None)
            .unwrap()
            .state_hash
    );
    let path = dir.path().join("renumbered.redb");
    migrate(&left, &path, 16).unwrap();
    let renumbered = Store::open(&path, manifest).unwrap();
    assert_eq!(renumbered.status().unwrap().database_rows.owners, 1);
    assert_eq!(
        renumbered.snapshot_hash().unwrap(),
        left.snapshot_hash().unwrap()
    );
}
