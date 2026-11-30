mod common;
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use ord_metaprotocols::{
    api::{self, AppState},
    config::Network,
    indexer::RuntimeStatus,
};
use std::sync::{Arc, RwLock};
use tower::ServiceExt;

#[tokio::test]
async fn recovering_queries_fail_closed_but_status_remains_available() {
    let directory = tempfile::tempdir().unwrap();
    let store = common::store(&directory, Network::Mainnet);
    let runtime = Arc::new(RwLock::new(RuntimeStatus {
        phase: "recovering".into(),
        ..Default::default()
    }));
    let app = api::router(AppState {
        store,
        registry: common::registry(),
        runtime,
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
    let response = app
        .oneshot(
            Request::builder()
                .uri("/v1/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let status: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status["app"], "ord-metaprotocols");
    assert_eq!(
        status["index"]["identity"]["created_by"],
        "ord-metaprotocols"
    );
    assert_eq!(status["runtime"]["phase"], "recovering");
    assert_eq!(status["index"]["database_rows"]["state"], 0);
    assert_eq!(status["index"]["database_rows"]["blocks"], 0);
    assert_eq!(status["index"]["database_rows"]["undo"], 0);
    assert!(status["index"]["database_rows"]["total"].as_u64().unwrap() > 0);
    assert!(status["progress"].is_object());
    assert!(status["progress"]["eta_seconds"].is_null());
    assert_eq!(status["progress"]["blocks_per_second"], 0.0);
}

#[tokio::test]
async fn event_routes_are_not_shadowed_by_name_or_height_lookups() {
    let directory = tempfile::tempdir().unwrap();
    let store = common::store(&directory, Network::Mainnet);
    let mut block = common::reference(0, &"0".repeat(64), 0);
    block.hash = store.manifest.params().genesis();
    store.commit(block, |_| Ok(Default::default())).unwrap();
    while !store.backfill_activity_batch(1000).unwrap() {}
    let runtime = Arc::new(RwLock::new(RuntimeStatus {
        phase: "indexing".into(),
        ..Default::default()
    }));
    let app = api::router(AppState {
        store,
        registry: common::registry(),
        runtime,
    });
    for path in [
        "/v1/ltc-names/events?pkscript=00141111111111111111111111111111111111111111",
        "/v1/litemaps/events?pkscript=00141111111111111111111111111111111111111111",
        "/v1/ltc20/events?ticker=test",
    ] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let page: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page["data"], serde_json::json!([]));
    }
}

#[tokio::test]
async fn all_chain_routes_enforce_enabled_plugins_and_status_has_anchor_and_block_time() {
    use ord_metaprotocols::{
        config::Chain,
        plugins::Registry,
        store::{Manifest, Store},
        types::{Anchor, BlockStats},
    };
    for (chain, token, name, maps) in [
        (Chain::Bitcoin, "brc20", Some("bns"), "bitmaps"),
        (Chain::Litecoin, "ltc20", Some("ltc-names"), "litemaps"),
        (Chain::Dogecoin, "drc20", None, "dogemaps"),
    ] {
        let registry = Arc::new(Registry::for_chain(chain, &[]).unwrap());
        let directory = tempfile::tempdir().unwrap();
        let manifest = Manifest::new(Network::Mainnet, &registry);
        let store =
            Arc::new(Store::open(&directory.path().join("index.redb"), manifest.clone()).unwrap());
        let anchor = Anchor {
            height: manifest.start_height - 1,
            hash: format!("{:064x}", 77),
        };
        store.set_anchor(Some(anchor.clone())).unwrap();
        let mut block = common::reference(manifest.start_height, &anchor.hash, 0);
        block.timestamp = 1_704_340_143;
        store.commit(block, |_| Ok(BlockStats::default())).unwrap();
        while !store.backfill_activity_batch(1000).unwrap() {}
        let runtime = Arc::new(RwLock::new(RuntimeStatus {
            phase: "indexing".into(),
            ..Default::default()
        }));
        let app = api::router(AppState {
            store,
            registry,
            runtime,
        });
        let mut paths = vec![
            format!("/v1/{token}/tickers/statistics"),
            format!("/v1/{token}/events?ticker=test"),
            format!("/v1/{maps}/events?pkscript=00141111111111111111111111111111111111111111"),
        ];
        if let Some(name) = name {
            paths.push(format!(
                "/v1/{name}/events?pkscript=00141111111111111111111111111111111111111111"
            ));
        }
        for path in paths {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(&path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
        }
        let foreign = if chain == Chain::Bitcoin {
            "ltc20"
        } else {
            "brc20"
        };
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/v1/{foreign}/tickers/statistics"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(status["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(status["anchor"], serde_json::to_value(anchor).unwrap());
        assert_eq!(status["anchor_kind"], "predecessor");
        assert_eq!(status["indexed_block_timestamp"], 1_704_340_143);
        assert_eq!(status["indexed_block_time"], "2024-01-04T03:49:03Z");
        assert_eq!(
            status["progress"]["indexed_block_time"],
            status["indexed_block_time"]
        );
    }
}

#[tokio::test]
async fn custom_names_maps_and_tokens_use_generic_routes_and_guard_hash_checkpoints() {
    use ord_metaprotocols::{
        chain,
        config::Chain,
        plugins::{maps::MapProtocol, names::NameProtocol, tokens::TokenProtocol, Registry},
        store::{Manifest, Store},
        types::BlockStats,
    };
    let registry = Arc::new(
        Registry::with_chain_plugins(
            Chain::Litecoin,
            vec![
                Box::new(
                    NameProtocol::with_namespace(Chain::Litecoin, "aliases", ".test").unwrap(),
                ),
                Box::new(MapProtocol::with_namespace(Chain::Litecoin, "plots", ".plot").unwrap()),
                Box::new(
                    TokenProtocol::with_protocol(Chain::Litecoin, "coins", "test-20").unwrap(),
                ),
            ],
        )
        .unwrap(),
    );
    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(
        Store::open(
            &directory.path().join("index.redb"),
            Manifest::new(Network::Regtest, &registry),
        )
        .unwrap(),
    );
    let block = chain::block_ref(0, &common::genesis(Network::Regtest));
    store
        .commit(block.clone(), |state| {
            for (i, body) in [
                "alice.test",
                "0.plot",
                "1.plot",
                r#"{"p":"test-20","op":"deploy","tick":"TEST","max":"100"}"#,
            ]
            .into_iter()
            .enumerate()
            {
                registry.apply(
                    &block,
                    &common::event(i as u32, Some(body), Some(common::owner(1))),
                    state,
                )?;
            }
            Ok(BlockStats::default())
        })
        .unwrap();
    let app = api::router(AppState {
        store,
        registry,
        runtime: Arc::new(RwLock::new(RuntimeStatus {
            phase: "indexing".into(),
            ..Default::default()
        })),
    });
    for path in [
        "/v1/aliases/alice.test",
        "/v1/plots/0",
        "/v1/aliases/state-hash",
        "/v1/plots/state-hash",
        "/v1/coins/state-hash",
        "/v1/state-hashes",
    ] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        if path.contains("state-hash") {
            let report: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap())
                    .unwrap();
            assert_eq!(report["checkpoint"]["height"], 0);
            assert_eq!(report["algorithm"], "sha256");
            assert_eq!(report["state_hash"].as_str().unwrap().len(), 64);
        }
    }
    for (path, expected) in [
        ("/v1/plots/1", StatusCode::NOT_FOUND),
        ("/v1/state-hashes?height=1", StatusCode::CONFLICT),
        ("/v1/state-hashes?block_hash=wrong", StatusCode::CONFLICT),
        ("/v1/unknown/state-hash", StatusCode::NOT_FOUND),
    ] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{path}");
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let working = directory.path().to_path_buf();
    let forbidden = working.join("must-not-create");
    let data = forbidden.clone();
    let result = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_ord-metaprotocols"))
            .args([
                "state-hashes",
                "--url",
                &format!("http://{address}"),
                "--plugin",
                "coins",
            ])
            .current_dir(working)
            .env("DATA_DIR", data)
            .env("PLUGINS", "invalid-unused-plugin")
            .env("RPC_USER", "invalid-unused-rpc")
            .env_remove("RPC_PASSWORD")
            .env_remove("RPC_COOKIE_FILE")
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["plugins"][0]["id"], "coins");
    assert!(!forbidden.exists());
    server.abort();
}
