mod common;
use common::{event, owner, reference};
use ord_metaprotocols::{
    activity::{ActivityQuery, Order},
    config::{Chain, Network, ProtocolProfile},
    plugins::Registry,
    store::{Manifest, Store},
    types::{BlockRef, BlockStats, InscriptionEvent},
};
use serde_json::{json, Value};
use std::sync::{Arc, RwLock};

fn setup(chain: Chain) -> (tempfile::TempDir, Arc<Store>, Arc<Registry>) {
    let dir = tempfile::tempdir().unwrap();
    let registry = Arc::new(
        Registry::with_profile(chain, Network::Regtest, &[], ProtocolProfile::Standard).unwrap(),
    );
    let store = Arc::new(
        Store::open_packed(
            &dir.path().join("index.redb"),
            Manifest::new(Network::Regtest, &registry),
            None,
            16,
        )
        .unwrap(),
    );
    (dir, store, registry)
}
fn ready(store: &Store, batch: usize) {
    for _ in 0..100 {
        if store.backfill_activity_batch(batch).unwrap() {
            return;
        }
    }
    panic!("activity backfill did not finish");
}
fn block(store: &Store, height: u32, branch: u8) -> BlockRef {
    let previous = store
        .tip()
        .unwrap()
        .map(|b| b.hash)
        .unwrap_or_else(|| "0".repeat(64));
    let mut b = reference(height, &previous, branch);
    if height == 0 {
        b.hash = store.manifest.params().genesis();
    }
    b
}
fn commit(
    store: &Store,
    registry: &Registry,
    height: u32,
    events: &[InscriptionEvent],
    branch: u8,
) {
    let b = block(store, height, branch);
    store
        .commit(b.clone(), |state| {
            for event in events {
                registry.apply(&b, event, state)?;
            }
            Ok(BlockStats::default())
        })
        .unwrap();
}
fn history(store: &Store, registry: &Registry) {
    let chain = registry.chain();
    let tag = chain.token_profile().1;
    commit(store, registry, 0, &[], 1);
    let deploy = |id, tick: &str| {
        event(
            id,
            Some(&json!({"p":tag,"op":"deploy","tick":tick,"max":"1000","dec":"0"}).to_string()),
            Some(owner(1)),
        )
    };
    commit(
        store,
        registry,
        1,
        &[deploy(10, "TEST"), deploy(11, "OTHR")],
        1,
    );
    let mint = |id, tick: &str, amount: &str| {
        event(
            id,
            Some(&json!({"p":tag,"op":"mint","tick":tick,"amt":amount}).to_string()),
            Some(owner(1)),
        )
    };
    let mut events = vec![mint(12, "TEST", "80"), mint(13, "OTHR", "50")];
    if let Some((_, suffix)) = chain.name_profile() {
        events.push(event(20, Some(&format!("alice{suffix}")), Some(owner(1))));
    }
    events.push(event(
        21,
        Some(&format!("0{}", chain.map_profile().1)),
        Some(owner(1)),
    ));
    commit(store, registry, 2, &events, 1);
    let mut events = vec![event(
        30,
        Some(&json!({"p":tag,"op":"transfer","tick":"TEST","amt":"30"}).to_string()),
        Some(owner(1)),
    )];
    if chain.name_profile().is_some() {
        events.push(event(20, None, Some(owner(2))));
    }
    events.push(event(21, None, Some(owner(2))));
    commit(store, registry, 3, &events, 1);
    commit(store, registry, 4, &[event(30, None, Some(owner(2)))], 1);
}
fn query(script: u8, ticker: Option<&str>) -> ActivityQuery {
    ActivityQuery {
        pkscript: Some(owner(script).script),
        ticker: ticker.map(str::to_owned),
        ..Default::default()
    }
}
fn data(value: &Value) -> &Vec<Value> {
    value["data"].as_array().unwrap()
}

#[test]
fn token_backfill_is_complete_resumable_and_hash_neutral_on_every_chain() {
    for chain in [Chain::Bitcoin, Chain::Litecoin, Chain::Dogecoin] {
        let (dir, store, registry) = setup(chain);
        history(&store, &registry);
        let snapshot = store.snapshot_hash().unwrap();
        let roots =
            serde_json::to_value(store.state_hashes(&registry, None, None, None).unwrap()).unwrap();
        assert!(!store.backfill_activity_batch(1).unwrap());
        assert!(store
            .address_activity(chain.token_profile().0, query(1, Some("TEST")))
            .unwrap_err()
            .to_string()
            .contains("incomplete"));
        drop(store);
        let store = Store::open_packed(
            &dir.path().join("index.redb"),
            Manifest::new(Network::Regtest, &registry),
            None,
            16,
        )
        .unwrap();
        ready(&store, 1);
        ready(&store, 1); // Reopening/preparation cannot duplicate events.
        let id = chain.token_profile().0;
        let all = store
            .address_activity(id, ActivityQuery::default())
            .unwrap();
        assert_eq!(data(&all).len(), 6);
        assert_eq!(all["coverage"]["complete_for_requested_range"], true);
        let sender = store.address_activity(id, query(1, Some("TeSt"))).unwrap();
        assert_eq!(data(&sender).len(), 4);
        assert_eq!(
            data(&sender)
                .iter()
                .map(|v| v["action"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["deploy", "mint", "transfer-inscribe", "transfer-settle"]
        );
        let recipient = store.address_activity(id, query(2, Some("test"))).unwrap();
        assert_eq!(data(&recipient).len(), 1);
        assert_eq!(recipient["data"][0]["amount"], "30");
        for tag in [1, 2] {
            let activity = store
                .address_activity(id, query(tag, Some("test")))
                .unwrap();
            let mut available = 0i128;
            let mut reserved = 0i128;
            for row in data(&activity) {
                for participant in row["participants"].as_array().unwrap() {
                    if participant["pkscript"] == owner(tag).script {
                        available += participant["available_delta"]
                            .as_str()
                            .unwrap()
                            .parse::<i128>()
                            .unwrap();
                        reserved += participant["reserved_delta"]
                            .as_str()
                            .unwrap()
                            .parse::<i128>()
                            .unwrap();
                    }
                }
            }
            let balance = store
                .query_json(format!("plugin/{id}/balance/test/{}", owner(tag).script).as_bytes())
                .unwrap()
                .unwrap();
            assert_eq!(available.to_string(), balance["available"]);
            assert_eq!(reserved.to_string(), balance["reserved"]);
        }
        let ticker = store
            .address_activity(
                id,
                ActivityQuery {
                    ticker: Some("test".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(data(&ticker).len(), 4);
        assert_eq!(
            data(&store.address_activity(id, query(99, None)).unwrap()).len(),
            0
        );
        assert_eq!(store.snapshot_hash().unwrap(), snapshot);
        assert_eq!(
            serde_json::to_value(store.state_hashes(&registry, None, None, None).unwrap()).unwrap(),
            roots
        );
        let (_live_dir, live, live_registry) = setup(chain);
        ready(&live, 2);
        history(&live, &live_registry);
        assert_eq!(live.snapshot_hash().unwrap(), snapshot);
        assert_eq!(
            live.address_activity(id, ActivityQuery::default()).unwrap()["data"],
            all["data"]
        );
        assert_eq!(
            serde_json::to_value(live.state_hashes(&live_registry, None, None, None).unwrap())
                .unwrap(),
            roots
        );
        assert_eq!(store.status().unwrap().database_rows.activity_events, 6);
        let maps = store
            .address_activity(chain.map_profile().0, query(1, None))
            .unwrap();
        assert!(data(&maps).is_empty());
        assert_eq!(maps["coverage"]["from_height"], 5);
        assert_eq!(maps["coverage"]["complete_for_requested_range"], false);
        commit(&store, &registry, 5, &[event(21, None, Some(owner(3)))], 1);
        let maps = store
            .address_activity(
                chain.map_profile().0,
                ActivityQuery {
                    from_height: Some(5),
                    ..query(3, None)
                },
            )
            .unwrap();
        assert_eq!(data(&maps).len(), 1);
        assert_eq!(maps["coverage"]["complete_for_requested_range"], true);
    }
}

#[test]
fn missing_token_history_stops_backfill_instead_of_claiming_complete_coverage() {
    let (_dir, store, registry) = setup(Chain::Bitcoin);
    history(&store, &registry);
    let b = block(&store, 5, 1);
    store
        .commit(b, |state| {
            state.remove(b"plugin/brc20/history/0000000002/0000000000")?;
            Ok(BlockStats::default())
        })
        .unwrap();
    assert!(store
        .backfill_activity_batch(100)
        .unwrap_err()
        .to_string()
        .contains("source history is missing"));
    assert!(store
        .address_activity("brc20", ActivityQuery::default())
        .is_err());
}

#[test]
fn missing_accepted_events_are_detected_even_when_an_entire_block_is_absent() {
    for removed in [
        vec!["0000000002/0000000000"],
        vec!["0000000002/0000000000", "0000000002/0000000001"],
        vec!["0000000004/0000000000"],
    ] {
        let (_dir, store, registry) = setup(Chain::Bitcoin);
        history(&store, &registry);
        let b = block(&store, 5, 1);
        store
            .commit(b, |state| {
                for position in &removed {
                    state.remove(format!("opi/brc20/activity/{position}").as_bytes())?;
                }
                Ok(BlockStats::default())
            })
            .unwrap();
        assert!(
            store.backfill_activity_batch(100).is_err(),
            "missing source events must fail closed"
        );
        assert!(store
            .address_activity("brc20", ActivityQuery::default())
            .is_err());
    }
}

#[test]
fn address_pagination_survives_new_blocks_binds_filters_and_rejects_reorgs() {
    let (_dir, store, registry) = setup(Chain::Bitcoin);
    ready(&store, 2);
    history(&store, &registry);
    let mut q = query(1, Some("test"));
    q.limit = Some(2);
    let first = store.address_activity("brc20", q.clone()).unwrap();
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();
    commit(&store, &registry, 5, &[], 1);
    q.cursor = Some(cursor.clone());
    let second = store.address_activity("brc20", q.clone()).unwrap();
    assert_eq!(data(&first).len() + data(&second).len(), 4);
    assert_eq!(first["checkpoint"], second["checkpoint"]);
    assert_eq!(second["indexed_tip"]["height"], 5);
    q.ticker = Some("othr".into());
    assert!(store
        .address_activity("brc20", q.clone())
        .unwrap_err()
        .to_string()
        .contains("another query"));
    q = query(1, Some("test"));
    q.order = Some(Order::Desc);
    q.limit = Some(1);
    let first_desc = store.address_activity("brc20", q.clone()).unwrap();
    assert_eq!(first_desc["data"][0]["action"], "transfer-settle");
    q.cursor = Some(first_desc["next_cursor"].as_str().unwrap().into());
    assert_eq!(
        store.address_activity("brc20", q).unwrap()["data"][0]["action"],
        "transfer-inscribe"
    );
    store.rollback_tip().unwrap();
    store.rollback_tip().unwrap();
    commit(&store, &registry, 4, &[event(30, None, Some(owner(3)))], 2);
    let mut q = query(1, Some("test"));
    q.cursor = Some(cursor);
    assert!(store
        .address_activity("brc20", q)
        .unwrap_err()
        .to_string()
        .starts_with("checkpoint changed"));
    assert!(data(&store.address_activity("brc20", query(2, None)).unwrap()).is_empty());
    assert_eq!(
        data(&store.address_activity("brc20", query(3, None)).unwrap()).len(),
        1
    );
}

#[test]
fn new_names_maps_and_namespaces_include_both_sides_and_rollback_atomically() {
    let (_dir, store, registry) = setup(Chain::Bitcoin);
    ready(&store, 2);
    history(&store, &registry);
    for plugin in ["bns", "bitmaps"] {
        let sender = store.address_activity(plugin, query(1, None)).unwrap();
        // BNS also accepts the map's SNS name (0.bitmap).
        assert_eq!(data(&sender).len(), if plugin == "bns" { 4 } else { 2 });
        assert_eq!(sender["data"][0]["action"], "register");
        assert_eq!(data(&sender).last().unwrap()["action"], "move");
        assert_eq!(
            data(&store.address_activity(plugin, query(2, None)).unwrap()).len(),
            if plugin == "bns" { 2 } else { 1 }
        );
    }
    let snapshot = store.snapshot_hash().unwrap();
    let b = block(&store, 5, 1);
    let result = store.commit(b.clone(), |state| {
        registry.apply(&b, &event(20, None, Some(owner(3))), state)?;
        anyhow::bail!("cancelled block")
    });
    assert!(result.is_err());
    assert_eq!(snapshot, store.snapshot_hash().unwrap());
    assert!(data(&store.address_activity("bns", query(3, None)).unwrap()).is_empty());
    commit(
        &store,
        &registry,
        5,
        &[event(
            40,
            Some(r#"{"p":"sns","op":"ns","ns":"audit"}"#),
            Some(owner(1)),
        )],
        1,
    );
    let namespaces = store
        .address_activity(
            "bns",
            ActivityQuery {
                from_height: Some(5),
                ..query(1, None)
            },
        )
        .unwrap();
    assert_eq!(namespaces["data"][0]["action"], "namespace-register");
    assert_eq!(data(&namespaces).len(), 1);
    store.rollback_tip().unwrap();
    store.rollback_tip().unwrap();
    store.rollback_tip().unwrap();
    assert!(data(&store.address_activity("bns", query(2, None)).unwrap()).is_empty());
    assert!(data(&store.address_activity("bitmaps", query(2, None)).unwrap()).is_empty());
}

#[test]
fn fee_refunds_and_self_transfers_combine_roles_and_reconcile_deltas() {
    for fee in [false, true] {
        let (_dir, store, registry) = setup(Chain::Litecoin);
        ready(&store, 2);
        history(&store, &registry);
        store.rollback_tip().unwrap();
        let mut spend = event(30, None, Some(owner(if fee { 9 } else { 1 })));
        spend.sent_as_fee = fee;
        commit(&store, &registry, 4, &[spend], 2);
        let result = store
            .address_activity("ltc20", query(1, Some("test")))
            .unwrap();
        let settlement = data(&result).last().unwrap();
        assert_eq!(settlement["fee_refund"], fee);
        assert_eq!(settlement["participants"].as_array().unwrap().len(), 1);
        assert_eq!(settlement["participants"][0]["available_delta"], "30");
        assert_eq!(settlement["participants"][0]["reserved_delta"], "-30");
        assert!(data(&store.address_activity("ltc20", query(9, None)).unwrap()).is_empty());
    }
}

#[tokio::test]
async fn activity_api_supports_addresses_aliases_tickers_and_validation() {
    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
    };
    use ord_metaprotocols::{
        api::{self, AppState},
        indexer::RuntimeStatus,
    };
    use tower::ServiceExt;
    let (_dir, store, registry) = setup(Chain::Bitcoin);
    ready(&store, 2);
    history(&store, &registry);
    let app = api::router(AppState {
        store: store.clone(),
        registry,
        runtime: Arc::new(RwLock::new(RuntimeStatus {
            phase: "indexing".into(),
            ..Default::default()
        })),
    });
    let address = ord_metaprotocols::chain::address(
        &bitcoin::ScriptBuf::from_bytes(hex::decode(owner(1).script).unwrap()),
        store.manifest.params(),
    )
    .unwrap();
    for path in [
        format!("/v1/brc20/events?address={address}&ticker=TEST&limit=2"),
        "/v1/sns/events?limit=1".into(),
        "/v1/bitmap/events?limit=1".into(),
    ] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let value: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert!(!data(&value).is_empty());
    }
    for path in [
        "/v1/brc20/events?limit=201",
        "/v1/bns/events?ticker=test",
        "/v1/brc20/events?pkscript=zz",
        "/v1/brc20/events?address=bad",
        "/v1/brc20/events?order=bad",
        "/v1/brc20/events?unknown=1",
    ] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
    }
}

#[tokio::test]
async fn committed_queries_remain_available_while_derived_activity_is_preparing() {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use ord_metaprotocols::{
        api::{self, AppState},
        indexer::RuntimeStatus,
    };
    use tower::ServiceExt;
    let (_dir, store, registry) = setup(Chain::Bitcoin);
    history(&store, &registry);
    assert!(!store.backfill_activity_batch(1).unwrap());
    let app = api::router(AppState {
        store,
        registry,
        runtime: Arc::new(RwLock::new(RuntimeStatus {
            phase: "backfilling-activity".into(),
            ..Default::default()
        })),
    });
    for (path, expected) in [
        (
            "/v1/brc20/get_hash_of_all_activity?block_height=4",
            StatusCode::OK,
        ),
        ("/v1/brc20/ticker?ticker=test", StatusCode::OK),
        (
            "/v1/brc20/events?ticker=test",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{path}");
    }
}
