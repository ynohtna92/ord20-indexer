use super::common;
use common::*;
use ord_metaprotocols::{
    config::{Chain, Network, ProtocolProfile},
    plugins::Registry,
    store::{Manifest, Store},
    types::{BlockRef, BlockStats, Location},
};
use serde_json::{json, Value};
use std::sync::{Arc, RwLock};

fn setup(chain: Chain) -> (tempfile::TempDir, Arc<Store>, Arc<Registry>) {
    let directory = tempfile::tempdir().unwrap();
    let registry = Arc::new(
        Registry::with_profile(chain, Network::Regtest, &[], ProtocolProfile::Standard).unwrap(),
    );
    let store = Arc::new(
        Store::open_packed(
            &directory.path().join("index.redb"),
            Manifest::new(Network::Regtest, &registry),
            None,
            16,
        )
        .unwrap(),
    );
    (directory, store, registry)
}
fn block(chain: Chain, height: u32, previous: &str, branch: u8) -> BlockRef {
    let mut block = reference(height, previous, branch);
    if height == 0 {
        block.hash = chain.params(Network::Regtest).genesis();
    }
    block
}
fn hashes(store: &Store, id: &str, height: u32) -> Value {
    store
        .query_json(format!("opi/{id}/hash/{height:010}").as_bytes())
        .unwrap()
        .unwrap()
}
fn sha(rows: &[String]) -> String {
    use bitcoin::hashes::{sha256, Hash};
    sha256::Hash::hash(rows.join("|").as_bytes()).to_string()
}

#[test]
fn standard_profile_preserves_the_previous_configuration_alias() {
    use clap::ValueEnum;
    let standard = ProtocolProfile::from_str("standard", false).unwrap();
    let previous = ProtocolProfile::from_str("opi-classic", false).unwrap();
    assert_eq!(standard, previous);
    assert_eq!(standard.to_possible_value().unwrap().get_name(), "standard");
    for chain in [Chain::Bitcoin, Chain::Litecoin, Chain::Dogecoin] {
        let registry = Registry::with_profile(chain, Network::Mainnet, &[], standard).unwrap();
        let previous = Registry::with_profile(chain, Network::Mainnet, &[], previous).unwrap();
        assert_eq!(
            Manifest::new(Network::Mainnet, &registry),
            Manifest::new(Network::Mainnet, &previous)
        );
    }
}

#[test]
fn fee_release_precedes_later_token_operations_in_the_same_block() {
    use bitcoin::{hashes::Hash, OutPoint, Txid};
    use ord_metaprotocols::{
        indexer::apply_block_with_values, plugins::tokens::Balance, prevouts::InputValues,
    };
    let (_directory, store, registry) = setup(Chain::Litecoin);
    let genesis = genesis(Network::Regtest);
    let mut values = InputValues::new();
    apply_block_with_values(&store, &registry, 0, &genesis, 0, &values).unwrap();
    let mut previous = genesis.block_hash();
    let mut note = None;
    for (height, body) in [
        (
            1,
            r#"{"p":"ltc-20","op":"deploy","tick":"TEST","max":"100","dec":"0"}"#,
        ),
        (2, r#"{"p":"ltc-20","op":"mint","tick":"TEST","amt":"80"}"#),
        (
            3,
            r#"{"p":"ltc-20","op":"transfer","tick":"TEST","amt":"30"}"#,
        ),
    ] {
        let input = OutPoint {
            txid: Txid::from_byte_array([height as u8; 32]),
            vout: 0,
        };
        values.insert(input, 100);
        let tx = transaction(vec![(input, Some(body))], vec![output(100, 1)]);
        if height == 3 {
            note = Some(OutPoint {
                txid: tx.compute_txid(),
                vout: 0,
            });
        }
        let block = common::block(
            previous,
            height,
            vec![
                coinbase(height, vec![output(Network::Regtest.subsidy(height), 9)]),
                tx,
            ],
        );
        apply_block_with_values(&store, &registry, height, &block, 0, &values).unwrap();
        previous = block.block_hash();
    }
    let note = note.unwrap();
    values.insert(note, 100);
    let fees = transaction(vec![(note, None)], vec![]);
    let input = OutPoint {
        txid: Txid::from_byte_array([4; 32]),
        vout: 0,
    };
    values.insert(input, 100);
    let next = transaction(
        vec![(
            input,
            Some(r#"{"p":"ltc-20","op":"transfer","tick":"TEST","amt":"80"}"#),
        )],
        vec![output(100, 1)],
    );
    let block = common::block(
        previous,
        4,
        vec![
            coinbase(4, vec![output(Network::Regtest.subsidy(4) + 100, 9)]),
            fees,
            next,
        ],
    );
    apply_block_with_values(&store, &registry, 4, &block, 0, &values).unwrap();
    let balance: Balance = serde_json::from_value(
        store
            .query_json(format!("plugin/ltc20/balance/test/{}", owner(1).script).as_bytes())
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(balance.available.0, 0);
    assert_eq!(balance.reserved.0, 80);
    assert_eq!(hashes(&store, "ltc20", 4)["event_count"], 2);
    let fee = store
        .query_json(b"opi/ltc20/activity/0000000004/0000000000")
        .unwrap()
        .unwrap();
    assert_eq!(fee["using_tx_id"], "4:1");
    let report = store.state_hashes(&registry, None, None, None).unwrap();
    assert_eq!(report.engine.unwrap().schema, "opi-inscription-engine-v1");
}

#[test]
fn upstream_reference_vectors_and_amount_boundaries() {
    let fixture: Value =
        serde_json::from_str(include_str!("../fixtures/event-hashes.json")).unwrap();
    assert_eq!(fixture["revision"], ord_metaprotocols::event_hash::REVISION);
    for vector in fixture["vectors"].as_array().unwrap() {
        let mut stream = ord_metaprotocols::event_hash::Stream::default();
        for row in vector["rows"].as_array().unwrap() {
            stream.push(row.as_str().unwrap().as_bytes());
        }
        let hash = stream.finish();
        assert_eq!(hash, vector["block_event_hash"]);
        assert_eq!(ord_metaprotocols::event_hash::cumulative(None, &hash), hash);
        assert_eq!(
            ord_metaprotocols::event_hash::cumulative(Some(&hash), &hash),
            vector["second_cumulative_event_hash"]
        );
    }
    for (amount, decimals, expected) in [
        (1, 0, "1"),
        (1, 2, "0.01"),
        (100, 2, "1.00"),
        (1, 18, "0.000000000000000001"),
    ] {
        assert_eq!(
            ord_metaprotocols::event_hash::decimal(amount, decimals),
            expected
        );
    }
    assert_eq!(
        ord_metaprotocols::event_hash::scaled(u64::MAX as u128, 0).unwrap(),
        (u64::MAX as u128) * 10u128.pow(18)
    );
    assert!(ord_metaprotocols::event_hash::scaled(u128::MAX, 0).is_err());
    assert!(
        ord_metaprotocols::event_hash::sort_key("\u{10000}")
            < ord_metaprotocols::event_hash::sort_key("\u{e000}")
    );
}

#[test]
fn invalid_amounts_and_vindicated_tokens_cannot_poison_a_block() {
    let (_directory, store, registry) = setup(Chain::Bitcoin);
    let b0 = block(Chain::Bitcoin, 0, "", 0);
    store.commit(b0.clone(),|state|{
        registry.apply(&b0,&event(40,Some(r#"{"p":"brc-20","op":"deploy","tick":"TEST","max":"100","dec":"bad"}"#),Some(owner(1))),state)?;
        registry.apply(&b0,&event(41,Some(r#"{"p":"brc-20","op":"deploy","tick":"TEST","max":"100","extra":1e999}"#),Some(owner(1))),state)?;
        registry.apply(&b0,&event(1,Some(r#"{"p":"brc-20","op":"deploy","tick":"TEST","max":"100","dec":"0","lim":"340282366920938463463374607431768211455"}"#),Some(owner(1))),state)?;
        registry.apply(&b0,&event(2,Some(r#"{"p":"brc-20","op":"deploy","tick":"TEST","max":"100","dec":0}"#),Some(owner(1))),state)?;
        let mut vindicated=event(3,Some(r#"{"p":"brc-20","op":"mint","tick":"TEST","amt":"1"}"#),Some(owner(1)));vindicated.inscription.vindicated=true;
        registry.apply(&b0,&vindicated,state)?;
        vindicated.body=Some(b"alice.btc".to_vec());registry.apply(&b0,&vindicated,state)?;
        Ok(BlockStats::default())
    }).unwrap();
    assert_eq!(hashes(&store, "brc20", 0)["event_count"], 1);
    let token = store
        .query_json(b"plugin/brc20/token/test")
        .unwrap()
        .unwrap();
    assert_eq!(token["decimals"], 18);
    assert_eq!(token["minted"], "0");
    assert_eq!(hashes(&store, "bns", 0)["event_count"], 1);
}

#[test]
fn all_chains_emit_exact_classic_events_and_reorg_hashes_atomically() {
    for chain in [Chain::Bitcoin, Chain::Litecoin, Chain::Dogecoin] {
        let (directory, mut store, registry) = setup(chain);
        let tag = chain.token_profile().1;
        let token = chain.token_profile().0;
        let maps = chain.map_profile().0;
        let b0 = block(chain, 0, "", 0);
        let deploy = event(
            1,
            Some(&format!(
                r#"{{"p":"{tag}","op":"deploy","tick":"TEST","max":"100","dec":"2"}}"#
            )),
            Some(owner(1)),
        );
        let mint = event(
            2,
            Some(&format!(
                r#"{{"p":"{tag}","op":"mint","tick":"tEsT","amt":"80"}}"#
            )),
            Some(owner(1)),
        );
        let transfer = event(
            3,
            Some(&format!(
                r#"{{"p":"{tag}","op":"transfer","tick":"TeST","amt":"30"}}"#
            )),
            Some(owner(1)),
        );
        store
            .commit(b0.clone(), |state| {
                for e in [&deploy, &mint, &transfer] {
                    registry.apply(&b0, e, state)?;
                }
                registry.apply(
                    &b0,
                    &event(
                        4,
                        Some(&format!("0{}", chain.map_profile().1)),
                        Some(owner(1)),
                    ),
                    state,
                )?;
                Ok(BlockStats::default())
            })
            .unwrap();
        let script = owner(1).script;
        let rows = vec![
            format!(
                "deploy-inscribe;{};{script};test;TEST;100.00;2;100.00;false",
                deploy.inscription.id
            ),
            format!(
                "mint-inscribe;{};{script};test;tEsT;80.00;",
                mint.inscription.id
            ),
            format!(
                "transfer-inscribe;{};{script};test;TeST;30.00",
                transfer.inscription.id
            ),
        ];
        let first = hashes(&store, token, 0);
        assert_eq!(first["block_event_hash"], sha(&rows));
        assert_eq!(first["cumulative_event_hash"], first["block_event_hash"]);
        assert_eq!(
            hashes(&store, maps, 0)["block_event_hash"],
            sha(&[format!("inscribe;{:064x}i0;0", 4)])
        );
        let b1 = block(chain, 1, &b0.hash, 0);
        let mut moved = transfer.clone();
        moved.created = false;
        moved.body = None;
        moved.inscription.owner = Some(owner(2));
        moved.destination = Some(owner(2));
        store
            .commit(b1.clone(), |state| {
                registry.apply(&b1, &moved, state)?;
                Ok(BlockStats::default())
            })
            .unwrap();
        let second = hashes(&store, token, 1);
        assert_eq!(
            second["block_event_hash"],
            sha(&[format!(
                "transfer-transfer;{};{script};{};test;TeST;30.00",
                transfer.inscription.id,
                owner(2).script
            )])
        );
        assert_eq!(hashes(&store, maps, 1)["block_event_hash"], sha(&[]));
        // Pinned before the public profile/module rename: metadata, logical
        // commitments and raw stored state must all remain identical.
        let fixture: Value =
            serde_json::from_str(include_str!("../fixtures/event-hashes.json")).unwrap();
        let mut report =
            serde_json::to_value(store.state_hashes(&registry, None, None, None).unwrap()).unwrap();
        report
            .as_object_mut()
            .unwrap()
            .remove("application_version");
        let mut logical_manifest = store.manifest.clone();
        logical_manifest.schema = 4; // Physical layout is independent of this frozen logical contract.
        let contract = json!({"manifest":logical_manifest,"report":report,"storage_hash":store.snapshot_hash().unwrap()});
        assert_eq!(
            contract,
            fixture["identities"][serde_json::to_value(chain).unwrap().as_str().unwrap()]
        );
        let state_before = store.snapshot_hash().unwrap();
        let packed = directory.path().join("packed.redb");
        crate::tests::storage_copy::migrate(&store, &packed, 16).unwrap();
        store = Arc::new(Store::open(&packed, Manifest::new(Network::Regtest, &registry)).unwrap());
        assert_eq!(store.snapshot_hash().unwrap(), state_before);
        let mut migrated_report =
            serde_json::to_value(store.state_hashes(&registry, None, None, None).unwrap()).unwrap();
        migrated_report
            .as_object_mut()
            .unwrap()
            .remove("application_version");
        assert_eq!(migrated_report, report);
        assert_eq!(hashes(&store, token, 1), second);
        store.rollback_tip().unwrap();
        assert!(store
            .query_json(format!("opi/{token}/hash/0000000001").as_bytes())
            .unwrap()
            .is_none());
        store
            .commit(b1.clone(), |state| {
                registry.apply(&b1, &moved, state)?;
                Ok(BlockStats::default())
            })
            .unwrap();
        assert_eq!(state_before, store.snapshot_hash().unwrap());
        store.rollback_tip().unwrap();
        moved.sent_as_fee = true;
        let fork = block(chain, 1, &b0.hash, 1);
        store
            .commit(fork.clone(), |state| {
                registry.apply(&fork, &moved, state)?;
                Ok(BlockStats::default())
            })
            .unwrap();
        assert_ne!(
            hashes(&store, token, 1)["cumulative_event_hash"],
            second["cumulative_event_hash"]
        );
        assert_eq!(hashes(&store, token, 0), first);
    }
}

#[test]
fn sns_scope_namespaces_and_self_mint_parents_match_classic_rules() {
    let (directory, store, registry) = setup(Chain::Bitcoin);
    let b0 = block(Chain::Bitcoin, 0, "", 0);
    store.commit(b0.clone(),|state|{
        for (id,body) in [(1," Alice.BTC ignored"),(2,"alice.btc"),(3,"{p:'sns',op:'ns',ns:'DEMO'}"),(4,"z.sats"),(5,".btc")] {
            registry.apply(&b0,&event(id,Some(body),Some(owner(1))),state)?;
        }
        registry.apply(&b0,&event(6,Some(r#"{"p":"brc-20","op":"deploy","tick":"FIVES","max":"0","dec":"0","self_mint":"true"}"#),Some(owner(1))),state)?;
        let mut mint=event(7,Some(r#"{"p":"brc-20","op":"mint","tick":"FIVES","amt":"1"}"#),Some(owner(1)));
        registry.apply(&b0,&mint,state)?;
        mint.inscription.id=format!("{:064x}i0",8);mint.parent_id=Some(format!("{:064x}i0",6));
        registry.apply(&b0,&mint,state)?;
        Ok(BlockStats::default())
    }).unwrap();
    let rows = vec![
        format!("register;{:064x}i0;alice.btc;btc", 1),
        format!("ns_register;{:064x}i0;demo", 3),
        format!("register;{:064x}i0;z.sats;sats", 4),
        format!("register;{:064x}i0;.btc;btc", 5),
    ];
    assert_eq!(hashes(&store, "bns", 0)["block_event_hash"], sha(&rows));
    assert_eq!(hashes(&store, "brc20", 0)["event_count"], 2);
    let legacy = Registry::for_chain(Chain::Bitcoin, &[]).unwrap();
    drop(store);
    assert!(Store::open(
        &directory.path().join("index.redb"),
        Manifest::new(Network::Regtest, &legacy)
    )
    .is_err());
}

#[test]
fn sats_names_share_bns_hashes_and_rollback_without_changing_other_protocols() {
    let (_directory, store, registry) = setup(Chain::Bitcoin);
    let b0 = block(Chain::Bitcoin, 0, "", 0);
    store
        .commit(b0.clone(), |_| Ok(BlockStats::default()))
        .unwrap();
    let before = store.state_hashes(&registry, None, None, None).unwrap();
    let b1 = block(Chain::Bitcoin, 1, &b0.hash, 0);
    store
        .commit(b1.clone(), |state| {
            for (id, body) in [
                (1, "Alice.SATS"),
                (2, r#"{"p":"sns","op":"reg","name":"alice.sats"}"#),
                (3, "alice.btc"),
            ] {
                registry.apply(&b1, &event(id, Some(body), Some(owner(id as u8))), state)?;
            }
            Ok(BlockStats::default())
        })
        .unwrap();
    let after = store.state_hashes(&registry, None, None, None).unwrap();
    for (original, current) in before.plugins.iter().zip(&after.plugins) {
        assert_eq!(original.id, current.id);
        if original.id == "bns" {
            assert_ne!(original.digest.hash, current.digest.hash);
        } else {
            assert_eq!(original.digest.hash, current.digest.hash);
            assert_eq!(hashes(&store, &original.id, 1)["event_count"], 0);
        }
    }
    assert_eq!(
        hashes(&store, "bns", 1)["block_event_hash"],
        sha(&[
            format!("register;{:064x}i0;alice.sats;sats", 1),
            format!("register;{:064x}i0;alice.btc;btc", 3),
        ])
    );
    store.rollback_tip().unwrap();
    assert!(store
        .query_json(b"plugin/bns/name/alice.sats")
        .unwrap()
        .is_none());
    assert!(store
        .query_json(b"opi/bns/hash/0000000001")
        .unwrap()
        .is_none());
    assert_eq!(
        store
            .state_hashes(&registry, None, None, None)
            .unwrap()
            .state_hash,
        before.state_hash
    );
    store
        .commit(b1.clone(), |state| {
            registry.apply(&b1, &event(4, Some("alice.sats"), Some(owner(4))), state)?;
            Ok(BlockStats::default())
        })
        .unwrap();
    assert_eq!(
        store
            .query_json(b"plugin/bns/name/alice.sats")
            .unwrap()
            .unwrap()["inscription"]["id"],
        format!("{:064x}i0", 4)
    );
}

#[tokio::test]
async fn api_current_historical_hashes_and_error_envelopes() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use tower::ServiceExt;
    let (directory, store, registry) = setup(Chain::Bitcoin);
    let b0 = block(Chain::Bitcoin, 0, "", 0);
    store
        .commit(b0.clone(), |state| {
            for (id, body) in [
                (
                    1,
                    r#"{"p":"brc-20","op":"deploy","tick":"TEST","max":"100","dec":"0"}"#,
                ),
                (2, r#"{"p":"brc-20","op":"mint","tick":"TEST","amt":"80"}"#),
                (
                    3,
                    r#"{"p":"brc-20","op":"transfer","tick":"TEST","amt":"30"}"#,
                ),
                (4, "alice.btc"),
                (5, "0.bitmap"),
                (6, "Alice.SATS"),
                (7, r#"{"p":"sns","op":"reg","name":"bob.sats"}"#),
                (8, r#"{"p":"sns","op":"reg","name":"ALICE.SATS"}"#),
            ] {
                registry.apply(&b0, &event(id, Some(body), Some(owner(1))), state)?;
            }
            Ok(BlockStats::default())
        })
        .unwrap();
    let packed = directory.path().join("api-packed.redb");
    crate::tests::storage_copy::migrate(&store, &packed, 16).unwrap();
    let store = Arc::new(Store::open(&packed, Manifest::new(Network::Regtest, &registry)).unwrap());
    let app = ord_metaprotocols::api::router(ord_metaprotocols::api::AppState {
        store: store.clone(),
        registry: registry.clone(),
        runtime: Arc::new(RwLock::new(ord_metaprotocols::indexer::RuntimeStatus {
            phase: "indexing".into(),
            ..Default::default()
        })),
    });
    let script = owner(1).script;
    // OPI batch contracts: normalized ids, request order, duplicates and missing records.
    for (endpoint, field, row_field) in [
        ("/v1/sns/by_inscriptions", "names", "name"),
        ("/v1/brc20/events_by_inscriptions", "inscriptions", "events"),
    ] {
        let known = format!("{:064x}i0", if row_field == "name" { 6 } else { 3 });
        let missing = format!("{}i0", "ab".repeat(32));
        let response = app.clone().oneshot(Request::builder().method("POST").uri(endpoint)
            .header("content-type", "application/json")
            .body(Body::from(json!({"inscription_ids":[known,missing.to_uppercase().replace('I', "i"),known]}).to_string())).unwrap()).await.unwrap();
        assert_eq!(response.status(), 200, "{endpoint}");
        assert_eq!(
            response.headers()["content-type"],
            "application/json; charset=utf-8"
        );
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap())
                .unwrap();
        assert_eq!(body["result"]["block_height"], 0);
        let entries = body["result"][field].as_array().unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0], entries[2]);
        assert_eq!(entries[0]["inscription_id"], known);
        assert_eq!(entries[1]["inscription_id"], missing);
        if row_field == "name" {
            assert_eq!(entries[0][row_field]["name"], "alice.sats");
            assert!(entries[1][row_field].is_null());
        } else {
            assert!(!entries[0][row_field].as_array().unwrap().is_empty());
            assert_eq!(entries[0][row_field][0]["inscription_id"], known);
            assert_eq!(entries[1][row_field], json!([]));
        }
        for invalid in [
            json!({"inscription_ids":[]}),
            json!({"inscription_ids":["bad"]}),
            json!({"inscription_ids":[format!("{:064x}i4294967296",1)]}),
            json!({"inscription_ids":vec![known.clone();501]}),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(endpoint)
                        .body(Body::from(invalid.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), 400);
            let body: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap())
                    .unwrap();
            assert!(body["error"].is_string());
            assert!(body["result"].is_null());
        }
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(endpoint)
                    .body(Body::from(vec![b' '; 2 * 1024 * 1024 + 1]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 413);
    }
    // Query echo is text, as OPI's Express-compatible handler specifies.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/sns/get_hash_of_all_activity?block_height=0000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap();
    assert_eq!(body["result"]["block_height"], "0000");
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/sns/ip")
                .header("x-forwarded-for", "203.0.113.9")
                .extension(axum::extract::ConnectInfo(
                    "127.0.0.1:1234".parse::<std::net::SocketAddr>().unwrap(),
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()["content-type"],
        "text/html; charset=utf-8"
    );
    assert_eq!(
        &to_bytes(response.into_body(), 1024).await.unwrap()[..],
        b"127.0.0.1"
    );
    for (plugin, id, expected) in [
        (
            "sns",
            6,
            json!({"inscription_id":format!("{:064x}i0",6),"inscription_number":6,"block_height":0,"name":"alice.sats","namespace":"sats"}),
        ),
        (
            "bitmap",
            5,
            json!({"inscription_id":format!("{:064x}i0",5),"inscription_number":5,"block_height":0,"bitmap_number":0}),
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/v1/{plugin}/by_inscription?inscription_id={id:064x}i0"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap())
                .unwrap();
        assert_eq!(body, json!({"error":null,"result":expected}));
    }
    for (path, expected) in [
        (
            format!("/v1/sns/by_inscription?inscription_id={:064x}i0", 8),
            404,
        ),
        ("/v1/sns/by_inscription".into(), 400),
        (
            "/v1/bitmap/by_inscription?inscription_id=unknown".into(),
            404,
        ),
        (
            "/v1/brc20/by_inscription?inscription_id=unknown".into(),
            404,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    for (name, id) in [("0.bitmap", 5), ("Alice.SATS", 6), ("bob.sats", 7)] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/v1/bns/{name}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap())
                .unwrap();
        assert_eq!(body["data"]["inscription"]["id"], format!("{id:064x}i0"));
    }
    let expected = sha(&[format!(
        "{script};test;80000000000000000000;50000000000000000000"
    )]);
    for (path, key, value) in [
        (
            "/v1/brc20/get_hash_of_all_current_balances".into(),
            "current_balances_hash",
            json!(expected),
        ),
        (
            "/v1/bitmap/get_hash_of_all_bitmaps".into(),
            "current_bitmaps_hash",
            json!(sha(&[format!("0;{:064x}i0", 5)])),
        ),
        (
            "/v1/sns/get_hash_of_all_registered_names".into(),
            "current_sns_names_hash",
            json!(sha(&[
                format!("alice.btc;btc;{:064x}i0;4", 4),
                format!("0.bitmap;bitmap;{:064x}i0;5", 5),
                format!("alice.sats;sats;{:064x}i0;6", 6),
                format!("bob.sats;sats;{:064x}i0;7", 7)
            ])),
        ),
        (
            format!("/v1/brc20/balance_on_block?block_height=1&pkscript={script}&ticker=TEST"),
            "available_balance",
            json!("50000000000000000000"),
        ),
        (
            "/v1/bitmap/get_inscription_id_of_bitmap?bitmap_number=0".into(),
            "inscription_id",
            json!(format!("{:064x}i0", 5)),
        ),
        (
            "/v1/sns/get_info_of_sns?name=alice.btc".into(),
            "domain",
            json!("btc"),
        ),
        (
            "/v1/sns/get_info_of_sns?name=alice.sats".into(),
            "inscription_id",
            json!(format!("{:064x}i0", 6)),
        ),
        (
            "/v1/bns/get_info_of_sns?name=bob.sats".into(),
            "domain",
            json!("sats"),
        ),
        (
            format!("/v1/brc20/get_valid_tx_notes_of_wallet?pkscript={script}"),
            "unused_txes",
            json!([{"tick":"test","inscription_id":format!("{:064x}i0",3),"amount":"30000000000000000000","genesis_height":0}]),
        ),
    ] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(&path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{path}");
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap())
                .unwrap();
        assert!(body["error"].is_null());
        if let Some(version) = body["result"].get("indexer_version") {
            assert_eq!(
                version,
                &json!(format!("ord-metaprotocols {}", env!("CARGO_PKG_VERSION")))
            );
        }
        assert_eq!(body["result"][key], value, "{path}");
    }
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/sns/get_inscriptions_of_domain?domain=sats")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap();
    assert_eq!(
        body["result"],
        json!([
            {"inscription_id":format!("{:064x}i0",6),"inscription_number":6,"sns_name":"alice.sats"},
            {"inscription_id":format!("{:064x}i0",7),"inscription_number":7,"sns_name":"bob.sats"}
        ])
    );
    for (path, status) in [
        ("/v1/brc20/get_hash_of_all_activity?block_height=1", 400),
        (
            "/v1/sns/get_hash_of_all_registered_names?block_height=1",
            409,
        ),
        ("/v1/brc20/get_hash_of_all_activity", 400),
    ] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap())
                .unwrap();
        assert!(body["error"].is_string());
        assert!(body["result"].is_null());
    }
    // Burn event keeps the protocol marker in the hash, without crediting a burn address.
    let b1 = block(Chain::Bitcoin, 1, &b0.hash, 0);
    let mut burn = event(3, None, None);
    burn.inscription.location = Location::Burned;
    store
        .commit(b1.clone(), |state| {
            registry.apply(&b1, &burn, state)?;
            Ok(BlockStats::default())
        })
        .unwrap();
    assert_eq!(
        hashes(&store, "brc20", 1)["block_event_hash"],
        sha(&[format!(
            "transfer-transfer;{:064x}i0;{script};6a;test;TEST;30",
            3
        )])
    );
    for (height, overall) in [(1, "80000000000000000000"), (2, "50000000000000000000")] {
        let response=app.clone().oneshot(Request::builder().uri(format!("/v1/brc20/balance_on_block?block_height={height}&pkscript={script}&ticker=test")).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(response.status(), 200);
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap())
                .unwrap();
        assert_eq!(body["result"]["overall_balance"], overall);
    }
}
