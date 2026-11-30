mod common;
use axum::{
    body::{to_bytes, Body},
    http::Request,
    Router,
};
use ord_metaprotocols::{
    config::{Chain, Network, ProtocolProfile},
    indexer::RuntimeStatus,
    plugins::Registry,
    store::{Manifest, Store},
    types::{Anchor, BlockRef},
};
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    sync::{Arc, RwLock},
};
use tower::ServiceExt;
const HEIGHT: u32 = i32::MAX as u32;
fn inscription(id: u32) -> Value {
    let mut ins = common::event(id, None, None).inscription;
    ins.height = HEIGHT;
    serde_json::to_value(ins).unwrap()
}
fn commit(store: &Store, numbers: &[u32], names: &[&str], names_plugin: &str, maps_plugin: &str) {
    store
        .set_anchor(Some(Anchor {
            height: HEIGHT - 1,
            hash: "00".repeat(32),
        }))
        .unwrap();
    store.commit(BlockRef{height:HEIGHT,hash:"11".repeat(32),previous_hash:"00".repeat(32),timestamp:1},|state|{
        for (i,name) in names.iter().enumerate() {
            state.put_bytes(format!("plugin/{names_plugin}/name/{name}").as_bytes(),&serde_json::to_vec(&json!({"name":name,"claimed_height":null,"inscription":inscription(i as u32+1)}))?)?;
        }
        for (i,n) in numbers.iter().enumerate() {
            state.put_bytes(format!("plugin/{maps_plugin}/claim/{n}").as_bytes(),&serde_json::to_vec(&json!({"name":format!("{n}.bitmap"),"claimed_height":n,"inscription":inscription(i as u32+10000)}))?)?;
        }
        Ok(Default::default())
    }).unwrap();
}
async fn get(app: &Router, path: &str, status: u16) -> Value {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), status, "{path}");
    serde_json::from_slice(
        &to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap()
}
#[tokio::test]
async fn search_pages_use_existing_keys_in_numeric_or_unicode_order_and_preserve_state() {
    let mut numbers: BTreeSet<u32> = [
        0,
        1,
        2,
        9,
        10,
        11,
        12,
        19,
        20,
        99,
        100,
        101,
        109,
        110,
        119,
        120,
        129,
        199,
        1000,
        1001,
        10000,
        100000,
        2_000_000_000,
        2_147_483_647,
    ]
    .into_iter()
    .collect();
    let mut seed = 17u32;
    for _ in 0..600 {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        numbers.insert(seed % 1_000_000);
    }
    numbers.extend(1_000_000..1_002_000);
    let numbers: Vec<u32> = numbers.into_iter().collect();
    let names = [
        "alice.btc",
        "alice.sats",
        "alicia.sats",
        "allen.sats",
        "ally.btc",
        "bob.sats",
        "%_\\.sats",
        "i\u{307}z.sats",
        "a\u{3c2}.sats",
        "a\u{3c3}a.sats",
        "a\u{3c3}b.sats",
        "sigma.\u{3c3}",
        "sigma.\u{3c2}",
    ];
    for normalized in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let registry = Arc::new(
            Registry::with_profile(
                Chain::Bitcoin,
                Network::Regtest,
                &[],
                ProtocolProfile::Standard,
            )
            .unwrap(),
        );
        let mut manifest = Manifest::new(Network::Regtest, &registry);
        manifest.start_height = HEIGHT;
        let store = Arc::new(
            if normalized {
                Store::open_packed(&dir.path().join("index.redb"), manifest, Some(106), 16)
            } else {
                Store::open_with_cache(&dir.path().join("index.redb"), manifest, Some(106), 16)
            }
            .unwrap(),
        );
        commit(&store, &numbers, &names, "bns", "bitmaps");
        let before = store.snapshot_hash().unwrap();
        let app = ord_metaprotocols::api::router(ord_metaprotocols::api::AppState {
            store: store.clone(),
            registry,
            runtime: Arc::new(RwLock::new(RuntimeStatus {
                phase: "indexing".into(),
                ..Default::default()
            })),
        });
        for prefix in [
            "0",
            "1",
            "10",
            "12",
            "9",
            "2147483647",
            "2147483648",
            "00",
            "012",
        ] {
            let expected: Vec<u64> = numbers
                .iter()
                .filter(|n| n.to_string().starts_with(prefix))
                .map(|n| u64::from(*n))
                .collect();
            let mut actual = Vec::new();
            let mut after = None;
            loop {
                let path = format!(
                    "/v1/bitmap/search?prefix={prefix}&limit=17{}",
                    after.map_or(String::new(), |n| format!("&after={n}"))
                );
                let body = get(&app, &path, 200).await;
                let r = &body["result"];
                assert_eq!(r["prefix"], prefix);
                assert_eq!(r["limit"], 17);
                let rows = r["bitmaps"].as_array().unwrap();
                assert!(rows.len() <= 17);
                actual.extend(rows.iter().map(|row| {
                    assert_eq!(row["block_height"], HEIGHT);
                    row["bitmap_number"].as_u64().unwrap()
                }));
                if !r["has_more"].as_bool().unwrap() {
                    assert!(r["next_after"].is_null());
                    break;
                }
                let next = r["next_after"].as_u64().unwrap();
                assert!(after.is_none_or(|a| next > a));
                after = Some(next);
                assert!(actual.len() <= numbers.len());
            }
            assert_eq!(actual, expected, "prefix {prefix}, normalized={normalized}");
        }
        let r = get(&app, "/v1/sns/search?prefix=AL&namespace=SATS&limit=2", 200).await;
        assert_eq!(r["result"]["prefix"], "al");
        assert_eq!(r["result"]["namespace"], "sats");
        assert_eq!(
            r["result"]["names"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["alice.sats", "alicia.sats"]
        );
        assert_eq!(r["result"]["has_more"], true);
        assert_eq!(r["result"]["next_after"], "alicia.sats");
        let r = get(
            &app,
            "/v1/bns/search?prefix=AL&namespace=SATS&after=alicia.sats&limit=2",
            200,
        )
        .await;
        assert_eq!(r["result"]["names"][0]["name"], "allen.sats");
        assert_eq!(r["result"]["has_more"], false);
        assert!(r["result"]["next_after"].is_null());
        for (query, expected) in [
            (
                "prefix=a%CE%A3",
                vec!["a\u{3c2}.sats", "a\u{3c3}a.sats", "a\u{3c3}b.sats"],
            ),
            ("prefix=%C4%B0", vec!["i\u{307}z.sats"]),
            ("prefix=%25_%5C", vec!["%_\\.sats"]),
            (
                "prefix=sigma&namespace=%CE%A3",
                vec!["sigma.\u{3c2}", "sigma.\u{3c3}"],
            ),
        ] {
            let r = get(&app, &format!("/v1/sns/search?{query}"), 200).await;
            assert_eq!(
                r["result"]["names"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|r| r["name"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                expected
            );
        }
        for path in [
            "/v1/sns/search",
            "/v1/sns/search?prefix=",
            "/v1/sns/search?prefix=a&prefix=b",
            "/v1/sns/search?prefix%5B%5D=a",
            "/v1/sns/search?prefix=a&limit=0",
            "/v1/sns/search?prefix=a&limit=501",
            "/v1/sns/search?prefix=a&limit=1e2",
            "/v1/sns/search?prefix=a&namespace=%00",
            "/v1/bitmap/search?prefix=-1",
            "/v1/bitmap/search?prefix=1&after=",
            "/v1/bitmap/search?prefix=1&after=2147483648",
            "/v1/bitmap/search?prefix=12345678901",
            "/v1/bitmap/search?prefix=x",
        ] {
            let r = get(&app, path, 400).await;
            assert!(r["result"].is_null());
            assert!(r["error"].is_string());
        }
        get(&app, "/v1/brc20/search?prefix=x", 404).await;
        assert_eq!(store.snapshot_hash().unwrap(), before);
        store.rollback_tip().unwrap();
        let r = get(&app, "/v1/sns/search?prefix=a", 200).await;
        assert!(r["result"]["names"].as_array().unwrap().is_empty());
        let r = get(&app, "/v1/bitmap/search?prefix=1", 200).await;
        assert!(r["result"]["bitmaps"].as_array().unwrap().is_empty());
    }
    litecoin_search_checks().await;
}

async fn litecoin_search_checks() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Arc::new(
        Registry::with_profile(
            Chain::Litecoin,
            Network::Mainnet,
            &[],
            ProtocolProfile::Standard,
        )
        .unwrap(),
    );
    let mut manifest = Manifest::new(Network::Mainnet, &registry);
    manifest.start_height = HEIGHT;
    let store = Arc::new(
        Store::open_packed(&dir.path().join("index.redb"), manifest, Some(26), 16).unwrap(),
    );
    commit(
        &store,
        &[1, 10, 11, 100],
        &[
            "alice.ltc",
            "alicia.ltc",
            "bob.ltc",
            "a\u{3c2}.ltc",
            "a\u{3c3}a.ltc",
        ],
        "ltc_names",
        "litemaps",
    );
    let before = store.snapshot_hash().unwrap();
    let app = ord_metaprotocols::api::router(ord_metaprotocols::api::AppState {
        store: store.clone(),
        registry,
        runtime: Arc::new(RwLock::new(RuntimeStatus {
            phase: "indexing".into(),
            ..Default::default()
        })),
    });
    let r = get(
        &app,
        "/v1/ltc-names/search?prefix=AL&namespace=LTC&limit=1",
        200,
    )
    .await;
    assert_eq!(r["result"]["names"][0]["name"], "alice.ltc");
    assert_eq!(r["result"]["next_after"], "alice.ltc");
    let r = get(
        &app,
        "/v1/ltc_names/search?prefix=AL&namespace=LTC&after=alice.ltc&limit=1",
        200,
    )
    .await;
    assert_eq!(r["result"]["names"][0]["name"], "alicia.ltc");
    assert_eq!(r["result"]["has_more"], false);
    let r = get(&app, "/v1/ltc_names/search?prefix=a%CE%A3", 200).await;
    assert_eq!(r["result"]["names"].as_array().unwrap().len(), 2);
    let r = get(&app, "/v1/litemaps/search?prefix=1&limit=2", 200).await;
    assert_eq!(
        r["result"]["litemaps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["litemap_number"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [1, 10]
    );
    assert!(r["result"].get("bitmaps").is_none());
    assert_eq!(r["result"]["next_after"], 10);
    let r = get(&app, "/v1/litemaps/search?prefix=1&limit=2&after=10", 200).await;
    assert_eq!(
        r["result"]["litemaps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["litemap_number"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [11, 100]
    );
    assert_eq!(r["result"]["has_more"], false);
    get(&app, "/v1/sns/search?prefix=a", 404).await;
    get(&app, "/v1/bitmap/search?prefix=1", 404).await;
    assert_eq!(store.snapshot_hash().unwrap(), before);
}
