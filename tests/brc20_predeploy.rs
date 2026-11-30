mod common;
use bitcoin::{absolute, transaction, Transaction, TxIn, Witness};
use common::{event, owner, reference};
use ord_metaprotocols::{
    config::{Chain, Network, ProtocolProfile},
    plugins::brc20::predeploy::Predeploy,
    plugins::{tokens::TokenProtocol, Registry},
    store::{Manifest, Store},
    types::{Anchor, BlockStats},
};
use serde_json::{json, Value};

#[test]
fn live_activity_keeps_history_positions_when_predeploys_interleave() {
    use ord_metaprotocols::activity::ActivityQuery;
    let registry = Registry::with_chain_plugins(
        Chain::Bitcoin,
        vec![Box::new(TokenProtocol::with_predeploy(Network::Mainnet))],
    )
    .unwrap();
    let mut manifest = Manifest::new(Network::Mainnet, &registry);
    manifest.start_height = 912680;
    let mut canonical = None;
    for enabled in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.redb");
        let store = Store::open_packed(&path, manifest.clone(), Some(4), 16).unwrap();
        store
            .set_anchor(Some(Anchor {
                height: 912679,
                hash: "previous".into(),
            }))
            .unwrap();
        if enabled {
            assert!(store.backfill_activity_batch(100).unwrap());
        }
        let before = store.snapshot_hash().unwrap();
        let block = reference(912680, "previous", 0);
        let make = |id, body: Value| event(id, Some(&body.to_string()), Some(owner(1)));
        let events = vec![
            make(1, json!({"p":"brc-20","op":"predeploy","hash":"first"})),
            make(
                2,
                json!({"p":"brc-20","op":"deploy","tick":"TEST","max":"100","dec":"0"}),
            ),
            make(
                3,
                json!({"p":"brc-20","op":"mint","tick":"TEST","amt":"50"}),
            ),
            make(4, json!({"p":"brc-20","op":"predeploy","hash":"middle"})),
            make(
                5,
                json!({"p":"brc-20","op":"transfer","tick":"TEST","amt":"20"}),
            ),
            event(5, None, Some(owner(2))),
            make(6, json!({"p":"brc-20","op":"predeploy","hash":"last"})),
        ];
        let commit = |store: &Store| {
            store.commit(block.clone(), |state| {
                for event in &events {
                    registry.apply(&block, event, state)?;
                }
                Ok(BlockStats::default())
            })
        };
        commit(&store).unwrap();
        assert_eq!(
            store
                .query_json(b"opi/brc20/hash/0000912680")
                .unwrap()
                .unwrap()["event_count"],
            7
        );
        let snapshot = store.snapshot_hash().unwrap();
        if let Some(expected) = &canonical {
            assert_eq!(&snapshot, expected);
        } else {
            canonical = Some(snapshot.clone());
        }
        if enabled {
            let query = || {
                store
                    .address_activity("brc20", ActivityQuery::default())
                    .unwrap()
            };
            let activity = query();
            assert_eq!(activity["data"].as_array().unwrap().len(), 4);
            assert_eq!(
                activity["data"][0]["inscription_id"],
                events[1].inscription.id
            );
            assert_eq!(activity["data"][3]["action"], "transfer-settle");
            store.rollback_tip().unwrap();
            assert_eq!(store.snapshot_hash().unwrap(), before);
            assert!(query()["data"].as_array().unwrap().is_empty());
            commit(&store).unwrap();
            assert_eq!(query(), activity);
            drop(store);
            let reopened = Store::open_packed(&path, manifest.clone(), Some(4), 16).unwrap();
            assert_eq!(reopened.snapshot_hash().unwrap(), snapshot);
            assert_eq!(
                reopened
                    .address_activity("brc20", ActivityQuery::default())
                    .unwrap(),
                activity
            );
        }
    }
}

#[test]
fn first_divergent_block_decodes_all_92_predeploys_from_core_witnesses() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/brc20-predeploy-912680.json")).unwrap();
    let transactions = fixture["transactions"].as_array().unwrap();
    let expected = fixture["expected_events"].as_array().unwrap();
    assert_eq!(expected.len(), 92);
    for row in expected {
        let tx = transactions
            .iter()
            .find(|tx| {
                row["inscription_id"]
                    .as_str()
                    .unwrap()
                    .starts_with(tx["txid"].as_str().unwrap())
            })
            .unwrap();
        let witnesses = tx["witnesses"].as_array().unwrap();
        let mut inputs = vec![
            TxIn::default();
            witnesses
                .iter()
                .map(|w| w["input"].as_u64().unwrap() as usize)
                .max()
                .unwrap()
                + 1
        ];
        for input in witnesses {
            let witness: Vec<Vec<u8>> = input["witness"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| hex::decode(s.as_str().unwrap()).unwrap())
                .collect();
            inputs[input["input"].as_u64().unwrap() as usize].witness =
                Witness::from_slice(&witness);
        }
        let tx = Transaction {
            version: transaction::Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input: inputs,
            output: vec![],
        };
        let envelopes = ord_metaprotocols::envelope::from_transaction(&tx);
        let values: Vec<Value> = envelopes
            .iter()
            .filter_map(|e| {
                ord_metaprotocols::plugins::tokens::token_json(e.payload.body.as_deref()?)
            })
            .collect();
        let value = values
            .iter()
            .find(|v| v["op"] == "predeploy" && v["hash"] == row["hash"])
            .unwrap();
        let owner = ord_metaprotocols::types::Owner {
            script: row["predeployer_pkScript"].as_str().unwrap().into(),
            address: Some(row["predeployer_wallet"].as_str().unwrap().into()),
        };
        let predeploy = Predeploy::parse(
            Network::Mainnet,
            912680,
            row["inscription_id"].as_str().unwrap(),
            &owner,
            value,
        )
        .unwrap();
        assert_eq!(predeploy.event(), *row);
    }
}

#[test]
fn commitments_are_recorded_verbatim_at_the_acceptance_boundary() {
    for hash in ["", "BAD", "a;b|c", "1234"] {
        let value = json!({"p":"brc-20","op":"predeploy","hash":hash});
        assert!(Predeploy::parse(Network::Mainnet, 912679, "id", &owner(1), &value).is_none());
        let record = Predeploy::parse(Network::Mainnet, 912680, "id", &owner(1), &value).unwrap();
        assert_eq!(record.hash, hash);
        assert_eq!(
            record.event_row(),
            format!("predeploy-inscribe;id;{};{hash};912680", owner(1).script)
        );
    }
    for value in [
        json!({"p":"brc-20","op":"predeploy"}),
        json!({"p":"brc-20","op":"predeploy","hash":1}),
        json!({"p":"brc-20","op":"predeploy","hash":null}),
        json!({"p":"brc20","op":"predeploy","hash":"x"}),
    ] {
        assert!(Predeploy::parse(Network::Mainnet, 912680, "id", &owner(1), &value).is_none());
    }
}

#[test]
fn six_byte_commitments_bind_original_ticker_salt_script_and_age() {
    use bitcoin::hashes::{sha256d, Hash};
    let script = owner(1);
    let mut material = b"Ab-c12".to_vec();
    material.extend([0x12, 0x34]);
    material.extend(hex::decode(&script.script).unwrap());
    let hash = hex::encode(sha256d::Hash::hash(&material).to_byte_array());
    assert_eq!(
        hash,
        "0f51cc04e93bbbf3a1f781fc2cacbbff5e3a0a16302ae448ba349a7c0d47c53d"
    );
    let record = Predeploy::parse(
        Network::Mainnet,
        912687,
        "id",
        &script,
        &json!({"p":"brc-20","op":"predeploy","hash":hash}),
    )
    .unwrap();
    assert!(record.permits_deployment(Network::Mainnet, 912690, "Ab-c12", "1234"));
    assert!(!record.permits_deployment(Network::Mainnet, 912689, "Ab-c12", "1234"));
    assert!(!record.permits_deployment(Network::Mainnet, 912690, "ab-c12", "1234"));
    assert!(!record.permits_deployment(Network::Mainnet, 912690, "Ab-c12", "1235"));
    assert!(!record.permits_deployment(Network::Mainnet, 912690, "Ab-c12", "123"));
    let mut recent = record.clone();
    recent.block_height = 912688;
    assert!(!recent.permits_deployment(Network::Mainnet, 912690, "Ab-c12", "1234"));
    let mut changed = record.clone();
    changed.predeployer = owner(2);
    assert!(!changed.permits_deployment(Network::Mainnet, 912690, "Ab-c12", "1234"));
    use ord_metaprotocols::plugins::brc20::predeploy::valid_ticker;
    assert!(valid_ticker("\u{212a}ABC"));
    assert!(valid_ticker("ABC-12"));
    assert!(!valid_ticker("abcde"));
    assert!(!valid_ticker("abc_def"));
    assert!(!valid_ticker("ab\u{e9}cd"));
}

#[test]
fn predeploy_commit_is_atomic_undoable_and_requires_a_distinct_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Registry::with_chain_plugins(
        Chain::Bitcoin,
        vec![Box::new(TokenProtocol::with_predeploy(Network::Mainnet))],
    )
    .unwrap();
    let mut manifest = Manifest::new(Network::Mainnet, &registry);
    manifest.start_height = 912680;
    let path = dir.path().join("index.redb");
    let store = Store::open_packed(&path, manifest.clone(), Some(4), 16).unwrap();
    let block = reference(912680, "previous", 0);
    store
        .set_anchor(Some(Anchor {
            height: 912679,
            hash: "previous".into(),
        }))
        .unwrap();
    let operation = event(
        1,
        Some(r#"{"p":"brc-20","op":"predeploy","hash":"not-yet-a-digest"}"#),
        Some(owner(1)),
    );
    let staged = |state: &mut ord_metaprotocols::store::State<'_>| {
        registry.apply(&block, &operation, state)?;
        Ok(BlockStats::default())
    };
    assert!(store
        .commit(block.clone(), |state| {
            staged(state)?;
            anyhow::bail!("injected failure")
        })
        .is_err());
    assert!(store
        .query_json(format!("plugin/brc20/predeploy/{}", operation.inscription.id).as_bytes())
        .unwrap()
        .is_none());
    store.commit(block.clone(), staged).unwrap();
    let stored = store
        .query_json(format!("plugin/brc20/predeploy/{}", operation.inscription.id).as_bytes())
        .unwrap()
        .unwrap();
    assert_eq!(stored["hash"], "not-yet-a-digest");
    assert_eq!(
        store
            .query_json(b"opi/brc20/hash/0000912680")
            .unwrap()
            .unwrap()["event_count"],
        1
    );
    let hash = store.snapshot_hash().unwrap();
    drop(store);
    let reopened = Store::open_packed(&path, manifest.clone(), Some(4), 16).unwrap();
    assert_eq!(reopened.snapshot_hash().unwrap(), hash);
    drop(reopened);
    let old = Registry::with_profile(
        Chain::Bitcoin,
        Network::Mainnet,
        &["brc20".into()],
        ProtocolProfile::Standard,
    )
    .unwrap();
    let mut old_manifest = Manifest::new(Network::Mainnet, &old);
    old_manifest.start_height = 912680;
    assert_ne!(old_manifest.plugin_setup, manifest.plugin_setup);
    assert!(Store::open_packed(&path, old_manifest, Some(4), 16).is_err());
    let reopened = Store::open_packed(&path, manifest, Some(4), 16).unwrap();
    reopened.rollback_tip().unwrap();
    assert!(reopened
        .query_json(format!("plugin/brc20/predeploy/{}", operation.inscription.id).as_bytes())
        .unwrap()
        .is_none());
}

#[test]
fn six_byte_deployment_requires_a_validated_parent_and_uses_existing_token_accounting() {
    use bitcoin::hashes::{sha256d, Hash};
    let dir = tempfile::tempdir().unwrap();
    let registry = Registry::with_chain_plugins(
        Chain::Bitcoin,
        vec![Box::new(TokenProtocol::with_predeploy(Network::Mainnet))],
    )
    .unwrap();
    let mut manifest = Manifest::new(Network::Mainnet, &registry);
    manifest.start_height = 912687;
    let store = Store::open_packed(&dir.path().join("index.redb"), manifest, Some(10), 16).unwrap();
    store
        .set_anchor(Some(Anchor {
            height: 912686,
            hash: "previous".into(),
        }))
        .unwrap();
    let mut material = b"Ab-c12".to_vec();
    material.extend([0x12, 0x34]);
    material.extend(hex::decode(owner(1).script).unwrap());
    let commitment = hex::encode(sha256d::Hash::hash(&material).to_byte_array());
    let predeploy = event(
        1,
        Some(&json!({"p":"brc-20","op":"predeploy","hash":commitment}).to_string()),
        Some(owner(1)),
    );
    let mut deploy = event(
        2,
        Some(
            r#"{"p":"brc-20","op":"deploy","tick":"Ab-c12","salt":"1234","max":"100","lim":"50","dec":"0"}"#,
        ),
        Some(owner(2)),
    );
    deploy.parent_id = Some(predeploy.inscription.id.clone());
    let mint = event(
        3,
        Some(r#"{"p":"brc-20","op":"mint","tick":"ab-C12","amt":"40"}"#),
        Some(owner(2)),
    );
    let mut previous = "previous".to_string();
    for height in 912687..=912691 {
        let block = reference(height, &previous, 0);
        store
            .commit(block.clone(), |state| {
                if height == 912687 {
                    assert_eq!(registry.apply(&block, &predeploy, state)?.events, 1);
                }
                if height == 912688 {
                    assert_eq!(registry.apply(&block, &deploy, state)?.events, 0);
                }
                if height == 912690 {
                    let mut no_parent = deploy.clone();
                    no_parent.parent_id = None;
                    assert_eq!(registry.apply(&block, &no_parent, state)?.events, 0);
                    let mut wrong_parent = deploy.clone();
                    wrong_parent.parent_id = Some("missing".into());
                    assert_eq!(registry.apply(&block, &wrong_parent, state)?.events, 0);
                    assert_eq!(registry.apply(&block, &deploy, state)?.events, 1);
                }
                if height == 912691 {
                    assert_eq!(registry.apply(&block, &mint, state)?.events, 1);
                }
                Ok(BlockStats::default())
            })
            .unwrap();
        previous = block.hash;
    }
    let token = store
        .query_json(b"plugin/brc20/token/ab-c12")
        .unwrap()
        .unwrap();
    assert_eq!(token["minted"], "40");
    assert_eq!(token["maximum"], "100");
    assert_eq!(token["self_mint"], Value::Null);
    store.rollback_tip().unwrap();
    assert_eq!(
        store
            .query_json(b"plugin/brc20/token/ab-c12")
            .unwrap()
            .unwrap()["minted"],
        "0"
    );
    store.rollback_tip().unwrap();
    assert!(store
        .query_json(b"plugin/brc20/token/ab-c12")
        .unwrap()
        .is_none());
}

#[test]
fn corrected_first_block_matches_opi_event_and_cumulative_hashes() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/brc20-predeploy-912680.json")).unwrap();
    let mut corrected = ord_metaprotocols::event_hash::Stream::default();
    let mut classic = ord_metaprotocols::event_hash::Stream::default();
    for row in fixture["all_reference_events"].as_array().unwrap() {
        let string = |key: &str| row[key].as_str().unwrap_or("");
        let id = string("inscription_id");
        let kind = string("event_type");
        if kind == "predeploy-inscribe" {
            let record = Predeploy {
                inscription_id: id.into(),
                predeployer: ord_metaprotocols::types::Owner {
                    script: string("predeployer_pkScript").into(),
                    address: None,
                },
                hash: string("hash").into(),
                block_height: 912680,
            };
            corrected.push(record.event_row().as_bytes());
            continue;
        }
        let metadata = fixture["traditional_activity"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| {
                event["inscription_id"] == id
                    && if kind == "transfer-transfer" {
                        event["action"] == "transfer-settle"
                    } else if kind == "deploy-inscribe" {
                        event["action"] == "deploy"
                    } else {
                        event["action"] == kind
                    }
            })
            .unwrap();
        let decimals = metadata["decimals"].as_u64().unwrap() as u8;
        let amount = |field: &str| {
            let scaled = string(field).parse::<u128>().unwrap();
            let divisor = 10u128.pow(18 - u32::from(decimals));
            assert_eq!(scaled % divisor, 0);
            ord_metaprotocols::event_hash::decimal(scaled / divisor, decimals)
        };
        let text = match kind {
            "transfer-inscribe" => format!(
                "{kind};{id};{};{};{};{}",
                string("source_pkScript"),
                string("tick"),
                string("original_tick"),
                amount("amount")
            ),
            "transfer-transfer" => format!(
                "{kind};{id};{};{};{};{};{}",
                string("source_pkScript"),
                string("spent_pkScript"),
                string("tick"),
                string("original_tick"),
                amount("amount")
            ),
            "deploy-inscribe" => format!(
                "{kind};{id};{};{};{};{};{decimals};{};{}",
                string("deployer_pkScript"),
                string("tick"),
                string("original_tick"),
                amount("max_supply"),
                amount("limit_per_mint"),
                string("is_self_mint")
            ),
            other => panic!("unexpected event in captured boundary block: {other}"),
        };
        corrected.push(text.as_bytes());
        classic.push(text.as_bytes());
    }
    assert_eq!(classic.records, 42);
    assert_eq!(corrected.records, 134);
    assert_eq!(
        classic.finish(),
        fixture["expected_local_classic_block_hash"]
    );
    let block = corrected.finish();
    assert_eq!(block, fixture["expected_reference_block_hash"]);
    assert_eq!(
        ord_metaprotocols::event_hash::cumulative(
            fixture["previous_cumulative_hash"].as_str(),
            &block
        ),
        fixture["expected_reference_cumulative_hash"]
    );
}

#[test]
fn predeploy_respects_inscription_eligibility_and_preserves_classic_rules() {
    let dir = tempfile::tempdir().unwrap();
    let extended = Registry::with_chain_plugins(
        Chain::Bitcoin,
        vec![Box::new(TokenProtocol::with_predeploy(Network::Mainnet))],
    )
    .unwrap();
    let classic = Registry::with_profile(
        Chain::Bitcoin,
        Network::Mainnet,
        &["brc20".into()],
        ProtocolProfile::Standard,
    )
    .unwrap();
    let mut manifest = Manifest::new(Network::Mainnet, &extended);
    manifest.start_height = 912680;
    let store = Store::open_packed(&dir.path().join("index.redb"), manifest, Some(4), 16).unwrap();
    store
        .set_anchor(Some(Anchor {
            height: 912679,
            hash: "previous".into(),
        }))
        .unwrap();
    let block = reference(912680, "previous", 0);
    let valid = event(
        1,
        Some(r#"{"p":"brc-20","op":"predeploy","hash":"x"}"#),
        Some(owner(1)),
    );
    store
        .commit(block.clone(), |state| {
            assert_eq!(classic.apply(&block, &valid, state)?.events, 0);
            let mut invalid = valid.clone();
            invalid.inscription.cursed = true;
            assert_eq!(extended.apply(&block, &invalid, state)?.events, 0);
            let mut invalid = valid.clone();
            invalid.inscription.vindicated = true;
            assert_eq!(extended.apply(&block, &invalid, state)?.events, 0);
            let mut invalid = valid.clone();
            invalid.sent_as_fee = true;
            assert_eq!(extended.apply(&block, &invalid, state)?.events, 0);
            let mut invalid = valid.clone();
            invalid.inscription.location = ord_metaprotocols::types::Location::Unbound;
            assert_eq!(extended.apply(&block, &invalid, state)?.events, 0);
            let mut invalid = valid.clone();
            invalid.content_type = Some("image/png".into());
            assert_eq!(extended.apply(&block, &invalid, state)?.events, 0);
            assert_eq!(extended.apply(&block, &valid, state)?.events, 1);
            Ok(BlockStats::default())
        })
        .unwrap();
    assert_eq!(
        store
            .query_json(b"opi/brc20/hash/0000912680")
            .unwrap()
            .unwrap()["event_count"],
        1
    );
}

#[test]
fn six_byte_self_mint_is_optional_and_uses_the_deployment_parent() {
    use bitcoin::hashes::{sha256d, Hash};
    for flag in [json!("true"), json!("false"), json!(true), Value::Null] {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::with_chain_plugins(
            Chain::Bitcoin,
            vec![Box::new(TokenProtocol::with_predeploy(Network::Mainnet))],
        )
        .unwrap();
        let mut manifest = Manifest::new(Network::Mainnet, &registry);
        manifest.start_height = 912687;
        let store =
            Store::open_packed(&dir.path().join("index.redb"), manifest, Some(10), 16).unwrap();
        store
            .set_anchor(Some(Anchor {
                height: 912686,
                hash: "previous".into(),
            }))
            .unwrap();
        let mut material = b"SELF-1".to_vec();
        material.extend(hex::decode(owner(1).script).unwrap());
        let commitment = hex::encode(sha256d::Hash::hash(&material).to_byte_array());
        let predeploy = event(
            1,
            Some(&json!({"p":"brc-20","op":"predeploy","hash":commitment}).to_string()),
            Some(owner(1)),
        );
        let mut value =
            json!({"p":"brc-20","op":"deploy","tick":"SELF-1","salt":"","max":"0","dec":"0"});
        if !flag.is_null() {
            value["self_mint"] = flag.clone();
        }
        let mut deploy = event(2, Some(&value.to_string()), Some(owner(2)));
        deploy.parent_id = Some(predeploy.inscription.id.clone());
        let enabled = flag == "true";
        let mut previous = "previous".to_string();
        for height in 912687..=912691 {
            let block = reference(height, &previous, 0);
            store
                .commit(block.clone(), |state| {
                    if height == 912687 {
                        registry.apply(&block, &predeploy, state)?;
                    }
                    if height == 912690 {
                        assert_eq!(
                            registry.apply(&block, &deploy, state)?.events,
                            u32::from(enabled)
                        );
                    }
                    if height == 912691 && enabled {
                        let mut mint = event(
                            3,
                            Some(r#"{"p":"brc-20","op":"mint","tick":"self-1","amt":"1"}"#),
                            Some(owner(2)),
                        );
                        assert_eq!(registry.apply(&block, &mint, state)?.events, 0);
                        mint.parent_id = Some(predeploy.inscription.id.clone());
                        assert_eq!(registry.apply(&block, &mint, state)?.events, 0);
                        mint.parent_id = Some(deploy.inscription.id.clone());
                        assert_eq!(registry.apply(&block, &mint, state)?.events, 1);
                    }
                    Ok(BlockStats::default())
                })
                .unwrap();
            previous = block.hash;
        }
        let token = store.query_json(b"plugin/brc20/token/self-1").unwrap();
        if enabled {
            let token = token.unwrap();
            assert_eq!(token["self_mint"], true);
            assert_eq!(token["maximum"], u64::MAX.to_string());
            assert_eq!(token["minted"], "1");
        } else {
            assert!(token.is_none());
        }
    }
}
