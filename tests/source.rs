use axum::{
    extract::Path,
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use clap::Parser;
use ord_metaprotocols::{
    config::{Args, Network},
    source::Core,
};
use serde_json::{json, Value};

fn reply(request: &Value) -> Value {
    let result = match request["method"].as_str().unwrap() {
        "getblockchaininfo" => {
            json!({"chain":"main","blocks":1,"bestblockhash":"tip","initialblockdownload":false,"pruned":false})
        }
        "getblockhash" => {
            if request["params"][0] == 0 {
                json!(Network::Mainnet.genesis())
            } else {
                json!("other-height")
            }
        }
        _ => Value::Null,
    };
    json!({"id":request["id"],"error":null,"result":result})
}

async fn rpc(Json(request): Json<Value>) -> Json<Value> {
    Json(if let Some(batch) = request.as_array() {
        Value::Array(batch.iter().rev().map(reply).collect())
    } else {
        reply(&request)
    })
}

#[tokio::test]
async fn binary_rest_decodes_and_rpc_batches_preserve_height_order() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/", post(rpc))
        .route(
            "/rest/chaininfo.json",
            get(|| async { Json(json!({"chain":"main"})) }),
        )
        .route(
            "/rest/block/{hash}",
            get(|Path(hash): Path<String>| async move {
                if hash != format!("{}.bin", Network::Mainnet.genesis()) {
                    return (StatusCode::NOT_FOUND, Vec::new());
                }
                (
                    StatusCode::OK,
                    hex::decode(include_str!("fixtures/genesis.hex").trim()).unwrap(),
                )
            }),
        );
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let args = Args::try_parse_from([
        "test",
        "--chain",
        "litecoin",
        "--rpc-url",
        &format!("http://{address}"),
        "--transport",
        "auto",
    ])
    .unwrap();
    let mut core = Core::new(&args).unwrap();
    core.initialize().await.unwrap();
    assert!(
        core.require_transaction_index().await.is_err(),
        "missing txindex must fail explicitly"
    );
    let fetched = core
        .fetch(0, Network::Mainnet.genesis().into())
        .await
        .unwrap();
    assert_eq!(
        fetched.decoded.block.block_hash().to_string(),
        Network::Mainnet.genesis()
    );
    assert_eq!(
        fetched.wire_bytes,
        hex::decode(include_str!("fixtures/genesis.hex").trim())
            .unwrap()
            .len() as u64
    );
    assert!(
        core.received_bytes() > fetched.wire_bytes,
        "traffic totals must include control RPC and block bodies"
    );
    assert_eq!(
        core.hashes(0, 2).await.unwrap(),
        vec![
            (0, Network::Mainnet.genesis().into()),
            (1, "other-height".into())
        ]
    );
    server.abort();
}

#[tokio::test]
async fn initial_sync_waits_for_core_to_finish_ibd_and_reports_its_source() {
    use ord_metaprotocols::{
        config::{Chain, ProtocolProfile},
        indexer::{Indexer, RuntimeStatus},
        plugins::Registry,
        store::{Manifest, Store},
        types::{BlockRef, BlockStats},
    };
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, RwLock,
    };
    let ibd = Arc::new(AtomicBool::new(true));
    let handler_ibd = ibd.clone();
    let genesis = Chain::Bitcoin.params(Network::Regtest).genesis();
    let rpc_genesis = genesis.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app=Router::new().route("/",post(move |Json(request):Json<Value>| {
        let ibd=handler_ibd.clone();let genesis=rpc_genesis.clone();
        async move {
            let result=match request["method"].as_str().unwrap() {
                "getblockchaininfo"=>json!({"chain":"regtest","blocks":0,"bestblockhash":genesis,"initialblockdownload":ibd.load(Ordering::SeqCst),"pruned":false}),
                "getblockhash"=>json!(genesis),
                other=>panic!("unexpected startup RPC {other}"),
            };
            Json(json!({"id":request["id"],"error":null,"result":result}))
        }
    }));
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let args = Args::try_parse_from([
        "test",
        "--chain",
        "bitcoin",
        "--network",
        "regtest",
        "--transport",
        "rpc",
        "--rpc-url",
        &format!("http://{address}"),
    ])
    .unwrap();
    let mut core = Core::new(&args).unwrap();
    core.initialize().await.unwrap();
    let registry = Arc::new(
        Registry::with_profile(
            Chain::Bitcoin,
            Network::Regtest,
            &[],
            ProtocolProfile::Standard,
        )
        .unwrap(),
    );
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        Store::open_packed(
            &dir.path().join("index.redb"),
            Manifest::new(Network::Regtest, &registry),
            None,
            16,
        )
        .unwrap(),
    );
    store
        .commit(
            BlockRef {
                height: 0,
                hash: genesis,
                previous_hash: "0".repeat(64),
                timestamp: 1,
            },
            |_| Ok(BlockStats::default()),
        )
        .unwrap();
    let runtime = Arc::new(RwLock::new(RuntimeStatus::default()));
    let indexer = Indexer {
        core,
        store: store.clone(),
        registry,
        runtime: runtime.clone(),
        prefetch: 4,
    };
    let (_sender, shutdown) = tokio::sync::watch::channel(false);
    indexer.run(true, shutdown.clone()).await.unwrap();
    assert!(!store.status().unwrap().initial_sync.unwrap().complete);
    assert!(runtime.read().unwrap().source_online);
    assert_eq!(runtime.read().unwrap().source_tip, Some(0));
    ibd.store(false, Ordering::SeqCst);
    indexer.run(true, shutdown).await.unwrap();
    assert!(store.status().unwrap().initial_sync.unwrap().complete);
    server.abort();
}

#[tokio::test]
async fn dogecoin_legacy_rpc_checks_historical_txindex_and_rejects_wrong_chain() {
    use ord_metaprotocols::{chain::decode_block_for_chain, config::Chain};
    let raw = include_str!("fixtures/dogecoin-genesis.hex").trim();
    let bytes = hex::decode(raw).unwrap();
    let genesis = Chain::Dogecoin.params(Network::Mainnet).genesis();
    let tx = decode_block_for_chain(&bytes, &genesis, Chain::Dogecoin)
        .unwrap()
        .block
        .txdata[0]
        .clone();
    let txid = tx.compute_txid().to_string();
    let raw_tx = hex::encode(bitcoin::consensus::serialize(&tx));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app=Router::new().route("/",post(move |Json(request):Json<Value>| {
        let genesis=genesis.clone();let txid=txid.clone();let raw_tx=raw_tx.clone();
        async move {
            let result=match request["method"].as_str().unwrap() {
                "getblockchaininfo" => json!({"chain":"main","blocks":1,"bestblockhash":genesis,"initialblockdownload":false,"pruned":false}),
                "getblockhash" => json!(genesis),
                "getblock" => {assert_eq!(request["params"][1],0);json!(raw)},
                "getrawtransaction" => {assert_eq!(request["params"],json!([txid,false]));json!(raw_tx)},
                other => panic!("Dogecoin 1.14 must not require unsupported RPC {other}"),
            };
            Json(json!({"id":request["id"],"error":null,"result":result}))
        }
    }));
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let args = Args::try_parse_from([
        "test",
        "--chain",
        "dogecoin",
        "--rpc-url",
        &format!("http://{address}"),
        "--transport",
        "rpc",
    ])
    .unwrap();
    let mut core = Core::new(&args).unwrap();
    core.initialize().await.unwrap();
    core.require_transaction_index().await.unwrap();
    // The network string "main" alone cannot distinguish these chains.
    let args = Args::try_parse_from([
        "test",
        "--chain",
        "bitcoin",
        "--rpc-url",
        &format!("http://{address}"),
        "--transport",
        "rpc",
    ])
    .unwrap();
    assert!(Core::new(&args).unwrap().initialize().await.is_err());
    server.abort();
}
