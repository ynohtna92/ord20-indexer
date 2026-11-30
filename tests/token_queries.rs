mod common;
use common::{event, owner, reference};
use ord_metaprotocols::{
    activity::tokens::TokenQuery,
    config::{Chain, Network, ProtocolProfile},
    plugins::Registry,
    store::{Manifest, Store},
    types::{inscription_key, BlockStats, InscriptionEvent},
};
use serde_json::{json, Value};
fn setup() -> (tempfile::TempDir, Store, Registry) {
    setup_for_chain(Chain::Litecoin)
}
fn setup_for_chain(chain: Chain) -> (tempfile::TempDir, Store, Registry) {
    let dir = tempfile::tempdir().unwrap();
    let registry =
        Registry::with_profile(chain, Network::Regtest, &[], ProtocolProfile::Standard).unwrap();
    let mut manifest = Manifest::new(Network::Regtest, &registry);
    manifest.start_height = 0;
    let store = Store::open_packed(&dir.path().join("index.redb"), manifest, None, 16).unwrap();
    (dir, store, registry)
}
fn apply(store: &Store, registry: &Registry, height: u32, mut events: Vec<InscriptionEvent>) {
    let previous = store
        .tip()
        .unwrap()
        .map(|b| b.hash)
        .unwrap_or_else(|| "0".repeat(64));
    let mut block = reference(height, &previous, 1);
    if height == 0 {
        block.hash = store.manifest.params().genesis();
    }
    store
        .commit(block.clone(), |state| {
            for event in &mut events {
                if event.created {
                    event.inscription.height = height;
                    if event.body.as_ref().is_some_and(|b| {
                        serde_json::from_slice::<Value>(b).is_ok_and(|v| v["op"] == "transfer")
                    }) {
                        state.put(&inscription_key(&event.inscription.id), &event.inscription)?;
                    }
                }
                registry.apply(&block, event, state)?;
            }
            Ok(BlockStats::default())
        })
        .unwrap();
}
fn op(id: u32, operation: &str, extra: Value) -> InscriptionEvent {
    let mut payload = json!({"p":"ltc-20","op":operation,"tick":"TEST"});
    payload
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    event(id, Some(&payload.to_string()), Some(owner(1)))
}
fn ready(store: &Store) {
    while !store.backfill_activity_batch(1000).unwrap() {}
}
fn query(store: &Store, kind: &str, query: TokenQuery) -> Value {
    store.token_query("ltc20", kind, query).unwrap()
}
fn token(store: &Store) -> Value {
    query(
        store,
        "token",
        TokenQuery {
            ticker: Some("test".into()),
            ..Default::default()
        },
    )["data"]
        .clone()
}
#[test]
fn live_token_counters_are_atomic_reorg_aware_and_hash_neutral() {
    let (_dir, store, registry) = setup();
    apply(&store, &registry, 0, vec![]);
    apply(
        &store,
        &registry,
        1,
        vec![op(10, "deploy", json!({"max":"1000","dec":"2"}))],
    );
    apply(
        &store,
        &registry,
        2,
        vec![
            op(11, "mint", json!({"amt":"10.25"})),
            op(12, "mint", json!({"amt":"2"})),
        ],
    );
    let before = store.snapshot_hash().unwrap();
    ready(&store);
    assert_eq!(store.snapshot_hash().unwrap(), before);
    let t = token(&store);
    assert_eq!(t["transactions"], 3);
    assert_eq!(t["supply_minted"], "12.25");
    assert_eq!(t["mint_start_id"], format!("{:064x}i0", 11));
    assert_eq!(t["mint_end_id"], format!("{:064x}i0", 12));
    apply(
        &store,
        &registry,
        3,
        vec![
            op(13, "transfer", json!({"amt":"1.25"})),
            op(14, "transfer", json!({"amt":"2"})),
        ],
    );
    let q = TokenQuery {
        address: Some(owner(1).script),
        ticker: Some("test".into()),
        limit: Some(1),
        page: Some(2),
        ..Default::default()
    };
    let notes = query(&store, "notes", q);
    assert_eq!(notes["total"], 2);
    assert_eq!(notes["data"][0]["inscription_num"], 14);
    assert_eq!(notes["data"][0]["amount"], "2");
    assert_eq!(token(&store)["transactions"], 5);
    let b = reference(4, &store.tip().unwrap().unwrap().hash, 2);
    assert!(store
        .commit(b.clone(), |state| {
            let mut e = op(15, "mint", json!({"amt":"1"}));
            e.inscription.height = 4;
            state.put(&inscription_key(&e.inscription.id), &e.inscription)?;
            registry.apply(&b, &e, state)?;
            anyhow::bail!("abort fixture")
        })
        .is_err());
    assert_eq!(token(&store)["transactions"], 5);
    assert_eq!(store.tip().unwrap().unwrap().height, 3);
    store.rollback_tip().unwrap();
    assert_eq!(token(&store)["transactions"], 3);
    store.rollback_tip().unwrap();
    let t = token(&store);
    assert_eq!(t["transactions"], 1);
    assert_eq!(t["supply_minted"], "0");
    assert!(t["mint_start_id"].is_null());
    assert!(t["mint_end_id"].is_null());
    apply(
        &store,
        &registry,
        2,
        vec![op(16, "mint", json!({"amt":"3"}))],
    );
    let t = token(&store);
    assert_eq!(t["transactions"], 2);
    assert_eq!(t["mint_start_id"], format!("{:064x}i0", 16));
    assert_eq!(t["mint_end_id"], format!("{:064x}i0", 16));
}
#[test]
fn native_token_sorts_and_page_boundaries_are_stable() {
    let (_dir, store, registry) = setup();
    apply(&store, &registry, 0, vec![]);
    ready(&store);
    let mut other = op(10, "deploy", json!({"max":"1000","dec":"0"}));
    other.body =
        Some(br#"{"p":"ltc-20","op":"deploy","tick":"OTHR","max":"1000","dec":"0"}"#.to_vec());
    apply(
        &store,
        &registry,
        1,
        vec![other, op(30, "deploy", json!({"max":"1000","dec":"0"}))],
    );
    let mut other = op(12, "mint", json!({"amt":"3"}));
    other.body = Some(br#"{"p":"ltc-20","op":"mint","tick":"OTHR","amt":"3"}"#.to_vec());
    let mut second = op(13, "mint", json!({"amt":"5"}));
    second.inscription.owner = Some(owner(2));
    second.destination = Some(owner(2));
    apply(
        &store,
        &registry,
        2,
        vec![op(11, "mint", json!({"amt":"10"})), other, second],
    );
    assert_eq!(
        query(
            &store,
            "tokens",
            TokenQuery {
                sort: Some("id".into()),
                limit: Some(1),
                ..Default::default()
            }
        )["data"][0]["ticker"],
        "othr"
    );
    for sort in ["holders", "transactions"] {
        let first = query(
            &store,
            "tokens",
            TokenQuery {
                sort: Some(sort.into()),
                limit: Some(1),
                ..Default::default()
            },
        );
        assert_eq!(first["total"], 2);
        assert_eq!(first["data"][0]["ticker"], "test");
        let second = query(
            &store,
            "tokens",
            TokenQuery {
                sort: Some(sort.into()),
                page: Some(2),
                limit: Some(1),
                ..Default::default()
            },
        );
        assert_eq!(second["data"][0]["ticker"], "othr");
    }
}

#[tokio::test]
async fn token_query_http_contract_rejects_unready_and_bad_queries() {
    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
    };
    use ord_metaprotocols::{
        api::{self, AppState},
        indexer::RuntimeStatus,
    };
    use std::sync::{Arc, RwLock};
    use tower::ServiceExt;
    let (_dir, store, registry) = setup();
    apply(&store, &registry, 0, vec![]);
    let store = Arc::new(store);
    let runtime = Arc::new(RwLock::new(RuntimeStatus {
        phase: "indexing".into(),
        ..Default::default()
    }));
    let app = api::router(AppState {
        store: store.clone(),
        registry: Arc::new(registry),
        runtime: runtime.clone(),
    });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/ltc20/tickers/statistics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    ready(&store);
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/ltc20/tickers/statistics?sort=transactions&page=1&limit=24")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap())
            .unwrap();
    assert_eq!(body["total"], 0);
    assert_eq!(body["indexed_tip"]["height"], 0);
    for path in [
        "/v1/ltc20/tickers/statistics?sort=invalid",
        "/v1/ltc20/tickers/statistics?limit=201",
        "/v1/ltc20/tickers/statistics?unknown=1",
    ] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    runtime.write().unwrap().phase = "recovering".into();
    let response = app
        .oneshot(
            Request::builder()
                .uri("/v1/ltc20/tickers/statistics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn opi_token_resources_share_units_pagination_and_reorgs_across_chains() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
        Router,
    };
    use ord_metaprotocols::{
        api::{self, AppState},
        indexer::RuntimeStatus,
    };
    use std::sync::{Arc, RwLock};
    use tower::ServiceExt;
    async fn get(app: &Router, path: &str, status: u16) -> Value {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{path}");
        serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap()
    }
    for chain in [Chain::Bitcoin, Chain::Litecoin, Chain::Dogecoin] {
        let (_dir, store, registry) = setup_for_chain(chain);
        let (plugin, protocol) = chain.token_profile();
        let params = store.manifest.params();
        let owner_for = |tag: u8| {
            let script = if chain == Chain::Dogecoin {
                let mut bytes = vec![0x76, 0xa9, 0x14];
                bytes.extend([tag; 20]);
                bytes.extend([0x88, 0xac]);
                bitcoin::ScriptBuf::from_bytes(bytes)
            } else {
                common::script(tag)
            };
            ord_metaprotocols::chain::owner(&script, params)
        };
        let op = |id, operation, extra| {
            let mut e = op(id, operation, extra);
            let mut payload: Value = serde_json::from_slice(e.body.as_ref().unwrap()).unwrap();
            payload["p"] = json!(protocol);
            e.body = Some(serde_json::to_vec(&payload).unwrap());
            e.inscription.owner = Some(owner_for(1));
            e.destination = Some(owner_for(1));
            e
        };
        apply(&store, &registry, 0, vec![]);
        apply(
            &store,
            &registry,
            1,
            vec![op(10, "deploy", json!({"max":"1000","dec":"2"}))],
        );
        let mut second = op(12, "mint", json!({"amt":"20"}));
        second.inscription.owner = Some(owner_for(2));
        second.destination = Some(owner_for(2));
        apply(
            &store,
            &registry,
            2,
            vec![op(11, "mint", json!({"amt":"10.25"})), second],
        );
        ready(&store);
        apply(
            &store,
            &registry,
            3,
            vec![op(13, "transfer", json!({"amt":"1.25"}))],
        );
        let address = owner_for(1).address.unwrap();
        let before = store.snapshot_hash().unwrap();
        let store = Arc::new(store);
        let app = api::router(AppState {
            store: store.clone(),
            registry: Arc::new(registry),
            runtime: Arc::new(RwLock::new(RuntimeStatus {
                phase: "tip".into(),
                ..Default::default()
            })),
        });
        let base = format!("/v1/{plugin}");
        let ticker = get(&app, &format!("{base}/ticker?ticker=TEST"), 200).await;
        assert!(ticker["error"].is_null());
        assert_eq!(ticker["result"]["tick"], "test");
        assert_eq!(ticker["result"]["decimals"], 18);
        assert_eq!(ticker["result"]["ticker_decimals"], 2);
        assert_eq!(ticker["result"]["max_supply"], "1000000000000000000000");
        assert_eq!(ticker["result"]["prog_holders"], 0);
        assert!(ticker["result"]["prog_contract_address"].is_null());
        let list = get(
            &app,
            &format!("{base}/tickers?search=TE&offset=0&limit=1"),
            200,
        )
        .await;
        assert_eq!(list["result"]["tickers"][0]["tick"], "test");
        assert_eq!(list["result"]["offset"], 0);
        assert_eq!(list["result"]["limit"], 1);
        assert_eq!(list["result"]["has_more"], false);
        let balances = get(
            &app,
            &format!("{base}/address/balances?address={address}&offset=0&limit=1"),
            200,
        )
        .await;
        assert_eq!(balances["result"]["address"], address);
        assert!(balances["result"]["evm_address"].is_null());
        let balance = &balances["result"]["balances"][0];
        assert_eq!(balance["balance"], "10250000000000000000");
        assert_eq!(balance["available_balance"], "9000000000000000000");
        assert_eq!(balance["prog_balance"], "0");
        assert_eq!(balance["total_balance"], balance["balance"]);
        assert_eq!(balance["decimals"], 18);
        assert_eq!(balance["ticker_decimals"], 2);
        let first = get(
            &app,
            &format!("{base}/ticker/holders?ticker=TEST&offset=0&limit=1"),
            200,
        )
        .await;
        assert_eq!(
            first["result"]["holders"][0]["balance"],
            "20000000000000000000"
        );
        assert_eq!(first["result"]["has_more"], true);
        let holders = get(
            &app,
            &format!("{base}/ticker/holders?ticker=test&offset=1&limit=1"),
            200,
        )
        .await;
        let holder = &holders["result"]["holders"][0];
        assert_eq!(holder["address"], address);
        assert_eq!(holder["available_balance"], "9000000000000000000");
        assert_eq!(holder["total_balance"], "10250000000000000000");
        assert_eq!(holder["prog_balance"], "0");
        assert!(holder["evm_address"].is_null());
        assert_eq!(holders["result"]["offset"], 1);
        assert_eq!(holders["result"]["has_more"], false);
        let empty = get(
            &app,
            &format!("{base}/ticker/holders?ticker=test&offset=2&limit=1"),
            200,
        )
        .await;
        assert_eq!(empty["result"]["holders"], json!([]));
        assert_eq!(empty["result"]["has_more"], false);
        // Unknown/invalid-looking addresses follow OPI's empty-wallet lookup contract.
        let unknown = get(
            &app,
            &format!("{base}/address/balances?address=unknown"),
            200,
        )
        .await;
        assert_eq!(unknown["result"]["balances"], json!([]));
        for path in [
            "ticker/holders?ticker=test&limit=0",
            "address/balances",
            "ticker/holders?ticker=test&offset=0&offset=1",
            "ticker/holders?ticker=test&limit[]=1",
        ] {
            let body = get(&app, &format!("{base}/{path}"), 400).await;
            assert!(body["result"].is_null());
            assert!(body["error"].is_string());
        }
        let missing = get(&app, &format!("{base}/ticker?ticker=none"), 404).await;
        assert_eq!(missing["error"], "ticker not found");
        for other in [chain.map_profile().0, "disabled-token"] {
            get(
                &app,
                &format!("/v1/{other}/ticker/holders?ticker=test"),
                404,
            )
            .await;
        }
        if chain != Chain::Bitcoin {
            get(
                &app,
                &format!(
                    "{base}/ticker/by_contract?contract_address=0x{}",
                    "11".repeat(20)
                ),
                404,
            )
            .await;
            get(&app, &format!("{base}/explorer/tokens"), 404).await;
        }
        assert_eq!(store.snapshot_hash().unwrap(), before);
        store.rollback_tip().unwrap();
        let restored = get(
            &app,
            &format!("{base}/address/balances?address={address}"),
            200,
        )
        .await;
        assert_eq!(restored["result"]["block_height"], 2);
        assert_eq!(
            restored["result"]["balances"][0]["available_balance"],
            "10250000000000000000"
        );
    }
}
