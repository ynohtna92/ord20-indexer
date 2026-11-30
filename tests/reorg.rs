mod common;
use axum::{extract::State, routing::post, Json, Router};
use clap::Parser;
use common::*;
use ord_metaprotocols::{
    config::{Args, Network},
    indexer::{Indexer, RuntimeStatus},
    source::Core,
    store::{Manifest, Store},
    types::{Anchor, BlockStats},
};
use serde_json::{json, Value};
use std::sync::{Arc, RwLock};

async fn rpc(
    State(chain): State<Arc<RwLock<Vec<String>>>>,
    Json(request): Json<Value>,
) -> Json<Value> {
    let chain = chain.read().unwrap();
    let result = match request["method"].as_str().unwrap() {
        "getblockchaininfo" => {
            json!({"chain":"main","blocks":chain.len()-1,"headers":chain.len()-1,"bestblockhash":chain.last().unwrap(),"initialblockdownload":false,"pruned":false})
        }
        "getblockhash" => json!(chain[request["params"][0].as_u64().unwrap() as usize]),
        _ => Value::Null,
    };
    Json(json!({"id":request["id"],"error":null,"result":result}))
}

async fn check_reorg(length: u32, fork: u32, shorten: Option<u32>) {
    check_reorg_retained(length, fork, shorten, None).await;
}
async fn check_reorg_retained(
    length: u32,
    fork: u32,
    shorten: Option<u32>,
    retention: Option<u32>,
) {
    let directory = tempfile::tempdir().unwrap();
    let store = if let Some(retain) = retention {
        Arc::new(
            Store::open_retained(
                &directory.path().join("index.redb"),
                manifest(Network::Mainnet),
                retain,
            )
            .unwrap(),
        )
    } else {
        store(&directory, Network::Mainnet)
    };
    let registry = registry();
    let mut hashes = Vec::new();
    let mut previous = String::new();
    for height in 0..=length {
        let block = reference(height, &previous, 0);
        previous = block.hash.clone();
        hashes.push(previous.clone());
        store
            .commit(block, |state| {
                state.put(b"height", &height)?;
                Ok(BlockStats::default())
            })
            .unwrap();
    }
    if let Some(height) = shorten {
        hashes.truncate(height as usize + 1);
    } else {
        for height in fork..=length {
            hashes[height as usize] = reference(height, "", 1).hash;
        }
    }
    let remote = Arc::new(RwLock::new(hashes));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().route("/", post(rpc)).with_state(remote),
        )
        .await
        .unwrap();
    });
    let args = Args::try_parse_from([
        "test",
        "--chain",
        "litecoin",
        "--rpc-url",
        &format!("http://{address}"),
        "--transport",
        "rpc",
    ])
    .unwrap();
    let mut core = Core::new(&args).unwrap();
    core.initialize().await.unwrap();
    let runtime = Arc::new(RwLock::new(RuntimeStatus::default()));
    let indexer = Indexer {
        core,
        store: store.clone(),
        registry,
        runtime: runtime.clone(),
        prefetch: 4,
    };
    let expected = shorten.unwrap_or_else(|| fork - 1);
    let before = store.snapshot_hash().unwrap();
    let result = indexer.reconcile().await;
    if retention.is_some_and(|retain| length - expected > retain) {
        assert!(format!("{:#}", result.unwrap_err()).contains("reorg exceeds retained undo window"));
        assert_eq!(store.tip().unwrap().unwrap().height, length);
        assert_eq!(before, store.snapshot_hash().unwrap());
        server.abort();
        return;
    }
    result.unwrap();
    assert_eq!(store.tip().unwrap().unwrap().height, expected);
    assert_eq!(
        store.status().unwrap().undo_blocks,
        retention
            .map(|retain| retain.min(length + 1).saturating_sub(length - expected))
            .unwrap_or(expected + 1) as u64
    );
    assert_eq!(runtime.read().unwrap().last_reorg_depth, length - expected);
    indexer.reconcile().await.unwrap();
    assert_eq!(store.tip().unwrap().unwrap().height, expected);
    server.abort();
}

#[tokio::test]
async fn retained_reorgs_recover_and_expired_reorgs_preserve_the_checkpoint() {
    check_reorg_retained(20, 19, None, Some(3)).await;
    check_reorg_retained(20, 5, None, Some(3)).await;
}

#[tokio::test]
async fn one_block_same_height_reorg_undoes_one_block() {
    check_reorg(20, 20, None).await;
}
#[tokio::test]
async fn fork_larger_than_500_has_no_undo_expiry() {
    check_reorg(520, 5, None).await;
}
#[tokio::test]
async fn reduced_core_tip_undoes_only_the_removed_suffix() {
    check_reorg(20, 0, Some(17)).await;
}

#[tokio::test]
async fn reorg_below_sparse_anchor_undoes_every_indexed_block_and_reanchors() {
    for shortened in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let registry = registry();
        let mut manifest = Manifest::new(Network::Mainnet, &registry);
        manifest.start_height = 5;
        let store = Arc::new(Store::open(&directory.path().join("index.redb"), manifest).unwrap());
        let empty = store.snapshot_hash().unwrap();
        let mut hashes: Vec<_> = (0..=20)
            .map(|height| reference(height, "", 0).hash)
            .collect();
        store
            .set_anchor(Some(Anchor {
                height: 4,
                hash: hashes[4].clone(),
            }))
            .unwrap();
        for height in 5..=20 {
            store
                .commit(
                    reference(height, &hashes[height as usize - 1], 0),
                    |state| {
                        state.put(b"height", &height)?;
                        Ok(BlockStats::default())
                    },
                )
                .unwrap();
        }
        assert!(store.set_anchor(None).is_err());
        for height in 3..=20 {
            hashes[height as usize] = reference(height, "", 1).hash;
        }
        if shortened {
            hashes.truncate(3);
        }
        let remote = Arc::new(RwLock::new(hashes));
        let server_state = remote.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route("/", post(rpc)).with_state(server_state),
            )
            .await
            .unwrap();
        });
        let args = Args::try_parse_from([
            "test",
            "--chain",
            "litecoin",
            "--rpc-url",
            &format!("http://{address}"),
            "--transport",
            "rpc",
        ])
        .unwrap();
        let mut core = Core::new(&args).unwrap();
        core.initialize().await.unwrap();
        let runtime = Arc::new(RwLock::new(RuntimeStatus::default()));
        let indexer = Indexer {
            core,
            store: store.clone(),
            registry,
            runtime: runtime.clone(),
            prefetch: 4,
        };
        indexer.reconcile().await.unwrap();
        assert!(store.tip().unwrap().is_none());
        assert_eq!(store.snapshot_hash().unwrap(), empty);
        assert_eq!(store.status().unwrap().undo_blocks, 0);
        assert_eq!(runtime.read().unwrap().last_reorg_depth, 16);
        if shortened {
            assert!(store.anchor().unwrap().is_none());
            *remote.write().unwrap() = (0..=20)
                .map(|height| reference(height, "", u8::from(height >= 3)).hash)
                .collect();
            indexer.reconcile().await.unwrap();
        }
        assert_eq!(
            store.anchor().unwrap().unwrap().hash,
            reference(4, "", 1).hash
        );
        store
            .commit(reference(5, &reference(4, "", 1).hash, 1), |_| {
                Ok(BlockStats::default())
            })
            .unwrap();
        assert_eq!(store.tip().unwrap().unwrap().height, 5);
        server.abort();
    }
}

#[tokio::test]
async fn core_initial_sync_does_not_delay_indexing_its_available_tip() {
    async fn initial_sync(
        state: State<Arc<RwLock<Vec<String>>>>,
        request: Json<Value>,
    ) -> Json<Value> {
        let mut response = rpc(state, request).await.0;
        if response["result"].get("blocks").is_some() {
            response["result"]["initialblockdownload"] = json!(true);
        }
        Json(response)
    }
    let directory = tempfile::tempdir().unwrap();
    let store = store(&directory, Network::Mainnet);
    let registry = registry();
    let genesis = reference(0, "", 0);
    let hash = genesis.hash.clone();
    store
        .commit(genesis, |_| Ok(BlockStats::default()))
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let remote = Arc::new(RwLock::new(vec![hash.clone()]));
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .route("/", post(initial_sync))
                .with_state(remote),
        )
        .await
        .unwrap();
    });
    let args = Args::try_parse_from([
        "test",
        "--chain",
        "litecoin",
        "--rpc-url",
        &format!("http://{address}"),
        "--transport",
        "rpc",
    ])
    .unwrap();
    let mut core = Core::new(&args).unwrap();
    core.initialize().await.unwrap();
    let runtime = Arc::new(RwLock::new(RuntimeStatus::default()));
    let indexer = Indexer {
        core,
        store: store.clone(),
        registry,
        runtime: runtime.clone(),
        prefetch: 4,
    };
    let (_sender, shutdown) = tokio::sync::watch::channel(false);
    indexer.synchronize(&shutdown).await.unwrap();
    assert_eq!(runtime.read().unwrap().phase, "tip");
    store
        .commit(reference(1, &hash, 0), |_| Ok(BlockStats::default()))
        .unwrap();
    let before = store.status().unwrap().undo_blocks;
    indexer.synchronize(&shutdown).await.unwrap();
    assert_eq!(runtime.read().unwrap().phase, "waiting-for-core");
    assert_eq!(store.status().unwrap().undo_blocks, before);
    server.abort();
}
