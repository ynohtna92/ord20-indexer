mod common;
use common::*;
use ord_metaprotocols::{
    config::{Chain, Network},
    plugins::{
        maps::MapProtocol, names::NameProtocol, tokens::TokenProtocol, Applied, PluginInfo,
        PluginState, ProtocolPlugin, Registry,
    },
    state_hash::{canonical, HashContext, HashView, HashWriter, StateDigest},
    store::{Manifest, Store},
    types::{inscription_key, BlockRef, BlockStats, InscriptionEvent},
};
use redb::ReadableTable;
use serde_json::{json, Value};
use std::sync::{Arc, Barrier};

#[test]
fn fixed_v1_encoding_has_independent_golden_vector() {
    let context = HashContext {
        chain: Chain::Litecoin,
        network: Network::Regtest,
        start_height: 0,
    };
    let mut writer =
        HashWriter::new(&context, "fixture", "fixture-v1", json!({"tag":"x"})).unwrap();
    writer
        .record(
            "a",
            json!({"amount":"340282366920938463463374607431768211455","id":"00i0"}),
        )
        .unwrap();
    writer
        .record("b", json!([null, true, false, 0, -1, "é"]))
        .unwrap();
    assert_eq!(
        writer.finish("fixture-v1").hash,
        "d9d40deed782f4b0b76059e2c1e1d28d7dfc29c798f44f1499f82b8ba8e7f590"
    );
    assert_eq!(
        canonical(&json!({"z":1,"a":[true,null,"x"]})).unwrap(),
        canonical(&serde_json::from_str::<Value>(r#"{"a":[true,null,"x"],"z":1}"#).unwrap())
            .unwrap()
    );
    assert!(canonical(&json!(1.5)).is_err());
}

fn initialize(store: &Store, registry: &Registry, reverse: bool) {
    let block = reference(0, "", 0);
    store
        .commit(block.clone(), |state| {
            let events = [
                event(
                    1,
                    Some(r#"{"p":"ltc-20","op":"deploy","tick":"TEST","max":"100","dec":"0"}"#),
                    Some(owner(1)),
                ),
                event(
                    2,
                    Some(r#"{"p":"ltc-20","op":"mint","tick":"TEST","amt":"80"}"#),
                    Some(owner(1)),
                ),
                event(
                    3,
                    Some(r#"{"p":"ltc-20","op":"transfer","tick":"TEST","amt":"30"}"#),
                    Some(owner(1)),
                ),
                event(4, Some("alice.ltc"), Some(owner(1))),
                event(5, Some("0.litemap"), Some(owner(1))),
            ];
            for event in events {
                registry.apply(&block, &event, state)?;
                if event.inscription.id == format!("{:064x}i0", 3) {
                    state.put(&inscription_key(&event.inscription.id), &event.inscription)?;
                }
            }
            // Two databases differ in physical insertion order and JSON formatting.
            let mut extra: Vec<_> = (0..20).map(|i| (100 + i, format!("n{i:03}.ltc"))).collect();
            if reverse {
                extra.reverse();
            }
            for (id, name) in extra {
                registry.apply(&block, &event(id, Some(&name), Some(owner(1))), state)?;
                if reverse {
                    let key = format!("plugin/ltc_names/name/{name}");
                    let value: Value =
                        serde_json::from_slice(&state.bytes(key.as_bytes())?.unwrap())?;
                    state.put_bytes(key.as_bytes(), &serde_json::to_vec_pretty(&value)?)?;
                }
            }
            Ok(BlockStats::default())
        })
        .unwrap();
}

fn hashes(store: &Store, registry: &Registry) -> Vec<String> {
    store
        .state_hashes(registry, None, None, None)
        .unwrap()
        .plugins
        .into_iter()
        .map(|p| p.digest.hash)
        .collect()
}

#[test]
fn independent_nodes_match_without_hashing_json_layout_history_or_app_metadata() {
    use redb::{Database, TableDefinition};
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let registry = registry();
    let a = store(&first, Network::Mainnet);
    let b = store(&second, Network::Mainnet);
    initialize(&a, &registry, false);
    initialize(&b, &registry, true);
    assert_eq!(hashes(&a, &registry), hashes(&b, &registry));
    let report = a
        .state_hashes(&registry, None, Some(0), Some(Network::Mainnet.genesis()))
        .unwrap();
    let golden: Value = serde_json::from_str(include_str!("fixtures/state-hash-v1.json")).unwrap();
    assert_eq!(report.engine.as_ref().unwrap().hash, golden["engine"]);
    for plugin in &report.plugins {
        assert_eq!(plugin.digest.hash, golden["plugins"][&plugin.id]);
    }
    assert_eq!(report.state_hash, golden["state_hash"]);
    assert_eq!(
        report.checkpoint_commitment,
        golden["checkpoint_commitment"]
    );
    let block = reference(1, Network::Mainnet.genesis(), 0);
    b.commit(block, |state| {
        state.put_bytes(
            b"plugin/ltc20/history/ignored",
            b"{\"different_history_format\":true}",
        )?;
        state.put_bytes(
            b"plugin/ltc20/balance/zero/owner",
            br#"{"available":"0","reserved":"0"}"#,
        )?;
        // Address formatting is display data; script and location remain equal.
        let mut name: Value =
            serde_json::from_slice(&state.bytes(b"plugin/ltc_names/name/alice.ltc")?.unwrap())?;
        name["inscription"]["owner"]["address"] = json!("a-new-display-format");
        state.put_bytes(
            b"plugin/ltc_names/name/alice.ltc",
            &serde_json::to_vec_pretty(&name)?,
        )?;
        Ok(BlockStats::default())
    })
    .unwrap();
    let changed = b.state_hashes(&registry, None, None, None).unwrap();
    assert_eq!(report.state_hash, changed.state_hash);
    assert_ne!(report.checkpoint_commitment, changed.checkpoint_commitment);
    assert!(b.state_hashes(&registry, None, Some(0), None).is_err());
    drop(b);
    // A future application version may record additional metadata without
    // changing the frozen ledger encoding or its roots.
    {
        const META: TableDefinition<&str, &[u8]> = TableDefinition::new("metadata");
        let db = Database::open(second.path().join("index.redb")).unwrap();
        let tx = db.begin_write().unwrap();
        {
            let mut table = tx.open_table(META).unwrap();
            let mut identity: Value =
                serde_json::from_slice(table.get("identity").unwrap().unwrap().value()).unwrap();
            identity["opened_with_versions"] = json!(["0.2.0", "99.0.0"]);
            table
                .insert(
                    "identity",
                    serde_json::to_vec(&identity).unwrap().as_slice(),
                )
                .unwrap();
        }
        tx.commit().unwrap();
    }
    let b = store(&second, Network::Mainnet);
    assert_eq!(
        changed.state_hash,
        b.state_hashes(&registry, None, None, None)
            .unwrap()
            .state_hash
    );
}

#[test]
fn balances_reservations_and_name_output_changes_are_detected_and_undo_restores_roots() {
    let directory = tempfile::tempdir().unwrap();
    let store = store(&directory, Network::Mainnet);
    let registry = registry();
    initialize(&store, &registry, false);
    let original = hashes(&store, &registry);
    let original_full = store.state_hashes(&registry, None, None, None).unwrap();
    for key in [
        format!("plugin/ltc20/balance/test/{}", owner(1).script),
        "plugin/ltc_names/name/alice.ltc".into(),
        "plugin/litemaps/claim/0".into(),
        format!("plugin/ltc20/transfer/{:064x}i0", 3),
    ] {
        let block = reference(1, Network::Mainnet.genesis(), 0);
        store
            .commit(block, |state| {
                let mut value: Value =
                    serde_json::from_slice(&state.bytes(key.as_bytes())?.unwrap())?;
                if key.contains("/balance/") {
                    value["available"] = json!("49");
                } else if key.contains("/transfer/") {
                    value["amount"] = json!("31");
                } else {
                    value["inscription"]["location"]["Output"]["offset"] = json!(1);
                }
                state.put_bytes(key.as_bytes(), &serde_json::to_vec(&value)?)?;
                Ok(BlockStats::default())
            })
            .unwrap();
        assert_ne!(original, hashes(&store, &registry), "{key}");
        store.rollback_tip().unwrap();
        assert_eq!(
            original_full.state_hash,
            store
                .state_hashes(&registry, None, None, None)
                .unwrap()
                .state_hash
        );
    }
}

#[test]
fn generic_plugins_reject_changed_parameters_with_the_same_id_and_version() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("index.redb");
    let registry = Registry::with_chain_plugins(
        Chain::Litecoin,
        vec![
            Box::new(
                NameProtocol::with_namespace(Chain::Litecoin, "custom_names", ".first").unwrap(),
            ),
            Box::new(
                MapProtocol::with_namespace(Chain::Litecoin, "custom_maps", ".firstmap").unwrap(),
            ),
            Box::new(
                TokenProtocol::with_protocol(Chain::Litecoin, "custom_tokens", "first-20").unwrap(),
            ),
        ],
    )
    .unwrap();
    let store = Store::open(&path, Manifest::new(Network::Regtest, &registry)).unwrap();
    assert_eq!(
        store.status().unwrap().identity.created_with_version,
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(store.manifest.plugin_setup.len(), 3);
    drop(store);
    let changed = Registry::with_chain_plugins(
        Chain::Litecoin,
        vec![
            Box::new(
                NameProtocol::with_namespace(Chain::Litecoin, "custom_names", ".second").unwrap(),
            ),
            Box::new(
                MapProtocol::with_namespace(Chain::Litecoin, "custom_maps", ".firstmap").unwrap(),
            ),
            Box::new(
                TokenProtocol::with_protocol(Chain::Litecoin, "custom_tokens", "first-20").unwrap(),
            ),
        ],
    )
    .unwrap();
    assert_eq!(registry.info(), changed.info());
    assert!(Store::open(&path, Manifest::new(Network::Regtest, &changed)).is_err());
    assert!(Store::open(&path, Manifest::new(Network::Testnet, &registry)).is_err());
}

struct PausedHash {
    started: Arc<Barrier>,
    resume: Arc<Barrier>,
}
impl ProtocolPlugin for PausedHash {
    fn chain(&self) -> Chain {
        Chain::Litecoin
    }
    fn info(&self) -> PluginInfo {
        PluginInfo {
            id: "paused".into(),
            version: "v1".into(),
        }
    }
    fn apply(
        &self,
        _: &BlockRef,
        _: &InscriptionEvent,
        _: &mut PluginState<'_, '_>,
    ) -> anyhow::Result<Applied> {
        Ok(Applied::default())
    }
    fn state_hash(
        &self,
        context: &HashContext,
        view: &dyn HashView,
    ) -> anyhow::Result<StateDigest> {
        self.started.wait();
        self.resume.wait();
        let value: Value = serde_json::from_slice(&view.get(b"value")?.unwrap())?;
        let mut writer = HashWriter::new(context, "paused", "fixture-v1", json!({}))?;
        writer.record("value", value)?;
        Ok(writer.finish("fixture-v1"))
    }
}

#[test]
fn hashing_keeps_the_original_checkpoint_while_indexing_continues() {
    let directory = tempfile::tempdir().unwrap();
    let started = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let registry = Arc::new(
        Registry::with_chain_plugins(
            Chain::Litecoin,
            vec![Box::new(PausedHash {
                started: started.clone(),
                resume: resume.clone(),
            })],
        )
        .unwrap(),
    );
    let mut manifest = Manifest::new(Network::Mainnet, &registry);
    manifest.start_height = 0;
    let store = Arc::new(Store::open(&directory.path().join("index.redb"), manifest).unwrap());
    store
        .commit(reference(0, "", 0), |state| {
            state.put_bytes(b"plugin/paused/value", b"0")?;
            Ok(BlockStats::default())
        })
        .unwrap();
    let reader = store.clone();
    let reg = registry.clone();
    let hash = std::thread::spawn(move || {
        reader
            .state_hashes(&reg, Some("paused"), Some(0), None)
            .unwrap()
    });
    started.wait();
    store
        .commit(reference(1, Network::Mainnet.genesis(), 0), |state| {
            state.put_bytes(b"plugin/paused/value", b"1")?;
            Ok(BlockStats::default())
        })
        .unwrap();
    resume.wait();
    let report = hash.join().unwrap();
    assert_eq!(report.checkpoint.unwrap().height, 0);
    assert_eq!(store.tip().unwrap().unwrap().height, 1);
    let mut expected = HashWriter::new(&report.context, "paused", "fixture-v1", json!({})).unwrap();
    expected.record("value", json!(0)).unwrap();
    assert_eq!(
        report.plugins[0].digest.hash,
        expected.finish("fixture-v1").hash
    );
}

#[test]
fn unrelated_ordinal_output_values_are_covered_by_the_engine_root() {
    use bitcoin::{hashes::Hash, OutPoint, Txid};
    use ord_metaprotocols::types::{coin_key, Mark};
    let directory = tempfile::tempdir().unwrap();
    let registry = registry();
    let store = store(&directory, Network::Mainnet);
    let key = coin_key(OutPoint {
        txid: Txid::all_zeros(),
        vout: 5,
    });
    let mark = Mark {
        id: format!("{:064x}i0", 1),
        number: 0,
        sequence: 0,
        cursed: false,
        vindicated: false,
        offset: 0,
        tracked: false,
    };
    let mut value = 100u64.to_le_bytes().to_vec();
    value.extend(bincode::serialize(&vec![mark]).unwrap());
    store
        .commit(reference(0, "", 0), |state| {
            state.put_bytes(&key, &value)?;
            Ok(BlockStats::default())
        })
        .unwrap();
    let before = store.state_hashes(&registry, None, None, None).unwrap();
    value[..8].copy_from_slice(&101u64.to_le_bytes());
    store
        .commit(reference(1, Network::Mainnet.genesis(), 0), |state| {
            state.put_bytes(&key, &value)?;
            Ok(BlockStats::default())
        })
        .unwrap();
    let after = store.state_hashes(&registry, None, None, None).unwrap();
    assert_ne!(before.engine.unwrap().hash, after.engine.unwrap().hash);
    assert_eq!(
        before
            .plugins
            .iter()
            .map(|p| &p.digest.hash)
            .collect::<Vec<_>>(),
        after
            .plugins
            .iter()
            .map(|p| &p.digest.hash)
            .collect::<Vec<_>>()
    );
    store.rollback_tip().unwrap();
    assert_eq!(
        before.state_hash,
        store
            .state_hashes(&registry, None, None, None)
            .unwrap()
            .state_hash
    );
}
