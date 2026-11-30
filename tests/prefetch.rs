mod common;

use axum::{extract::State, routing::post, Json, Router};
use bitcoin::{consensus::serialize, Block};
use clap::Parser;
use common::*;
use ord_metaprotocols::{
    config::{Args, Network},
    indexer::{Indexer, RuntimeStatus},
    source::Core,
};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, RwLock,
};
use tokio::sync::{watch, Notify, Semaphore};
use tokio::time::{timeout, Duration};

struct Node {
    blocks: Vec<Block>,
    started: Mutex<Vec<usize>>,
    finished: Mutex<Vec<usize>>,
    changed: Notify,
    gates: Vec<Semaphore>,
    fail: Option<usize>,
    replaced: Option<usize>,
    rejected: AtomicBool,
}

impl Node {
    fn reply(&self, request: &Value, batched: bool) -> Value {
        let result = match request["method"].as_str().unwrap() {
            "getblockchaininfo" => json!({
                "chain":"regtest", "blocks":self.blocks.len()-1,
                "bestblockhash":self.blocks.last().unwrap().block_hash().to_string(),
                "initialblockdownload":false, "pruned":false
            }),
            "getblockhash" => {
                let height = request["params"][0].as_u64().unwrap() as usize;
                if batched && self.rejected.load(Ordering::Relaxed) {
                    return json!({"id":request["id"],"result":null,"error":{"code":-1,"message":"test finished after canonical rejection"}});
                }
                if !batched && self.replaced == Some(height) {
                    self.rejected.store(true, Ordering::Relaxed);
                    json!("00".repeat(32))
                } else {
                    json!(self.blocks[height].block_hash().to_string())
                }
            }
            "getrawtransaction" => {
                let txid = request["params"][0].as_str().unwrap();
                let tx = self
                    .blocks
                    .iter()
                    .flat_map(|b| &b.txdata)
                    .find(|tx| tx.compute_txid().to_string() == txid)
                    .unwrap();
                json!(hex::encode(serialize(tx)))
            }
            other => panic!("unexpected RPC {other}"),
        };
        json!({"id":request["id"],"error":null,"result":result})
    }

    async fn wait_for(&self, finished: bool, height: usize) {
        timeout(Duration::from_secs(5), async {
            loop {
                let changed = self.changed.notified();
                let events = if finished {
                    &self.finished
                } else {
                    &self.started
                };
                if events.lock().unwrap().contains(&height) {
                    break;
                }
                changed.await;
            }
        })
        .await
        .expect("prefetch stopped making progress");
    }
}

async fn rpc(State(node): State<Arc<Node>>, Json(request): Json<Value>) -> Json<Value> {
    if let Some(batch) = request.as_array() {
        // Core may return batch replies in any order.
        return Json(Value::Array(
            batch.iter().rev().map(|r| node.reply(r, true)).collect(),
        ));
    }
    if request["method"] != "getblock" {
        return Json(node.reply(&request, false));
    }
    assert_eq!(request["params"][1], 0);
    let height = node
        .blocks
        .iter()
        .position(|b| b.block_hash().to_string() == request["params"][0].as_str().unwrap())
        .unwrap();
    node.started.lock().unwrap().push(height);
    node.changed.notify_waiters();
    node.gates[height].acquire().await.unwrap().forget();
    node.finished.lock().unwrap().push(height);
    node.changed.notify_waiters();
    Json(if node.fail == Some(height) {
        json!({"id":request["id"],"result":null,"error":{"code":-1,"message":"unavailable"}})
    } else {
        json!({"id":request["id"],"error":null,"result":hex::encode(serialize(&node.blocks[height]))})
    })
}

async fn source(
    held: bool,
    fail: Option<usize>,
    replaced: Option<usize>,
) -> (Core, Arc<Node>, tokio::task::JoinHandle<()>) {
    let mut blocks = vec![genesis(Network::Regtest)];
    for height in 1..=8 {
        let mut transactions = vec![coinbase(height, vec![output(50, 1)])];
        if height == 2 || height == 3 {
            let parent = if height == 2 {
                &blocks[1].txdata[0]
            } else {
                &blocks[2].txdata[1]
            };
            transactions.push(transaction(
                vec![(
                    bitcoin::OutPoint {
                        txid: parent.compute_txid(),
                        vout: 0,
                    },
                    if height == 2 { Some("alice.ltc") } else { None },
                )],
                vec![output(50, height as u8)],
            ));
        }
        blocks.push(block(
            blocks.last().unwrap().block_hash(),
            height,
            transactions,
        ));
    }
    let node = Arc::new(Node {
        gates: blocks
            .iter()
            .map(|_| Semaphore::new(if held { 0 } else { 1 }))
            .collect(),
        blocks,
        started: Mutex::new(Vec::new()),
        finished: Mutex::new(Vec::new()),
        changed: Notify::new(),
        fail,
        replaced,
        rejected: AtomicBool::new(false),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new().route("/", post(rpc)).with_state(node.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let args = Args::try_parse_from([
        "test",
        "--chain",
        "litecoin",
        "--network",
        "regtest",
        "--transport",
        "rpc",
        "--rpc-url",
        &format!("http://{address}"),
    ])
    .unwrap();
    (Core::new(&args).unwrap(), node, server)
}

#[tokio::test]
async fn serial_and_parallel_replays_have_identical_state_with_cross_block_inscription_spends() {
    let mut hashes = Vec::new();
    for width in [1, 4] {
        let (core, _, server) = source(false, None, None).await;
        let directory = tempfile::tempdir().unwrap();
        let store = store(&directory, Network::Regtest);
        let indexer = Indexer {
            core,
            store: store.clone(),
            registry: registry(),
            runtime: Arc::new(RwLock::new(RuntimeStatus::default())),
            prefetch: width,
        };
        let (_sender, shutdown) = watch::channel(false);
        timeout(Duration::from_secs(5), indexer.synchronize(&shutdown))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(store.tip().unwrap().unwrap().height, 8);
        let name = store
            .query_json(b"plugin/ltc_names/name/alice.ltc")
            .unwrap()
            .unwrap();
        assert_eq!(
            name["inscription"]["owner"]["script"],
            hex::encode(script(3))
        );
        hashes.push(store.snapshot_hash().unwrap());
        server.abort();
    }
    assert_eq!(hashes[0], hashes[1]);
}

#[tokio::test]
async fn bounded_recovery_stops_at_its_checkpoint_without_fetching_later_blocks_and_resumes() {
    let (mut core, node, server) = source(false, None, None).await;
    core.stop_height = Some(3);
    let directory = tempfile::tempdir().unwrap();
    let store = store(&directory, Network::Regtest);
    let runtime = Arc::new(RwLock::new(RuntimeStatus::default()));
    let mut indexer = Indexer {
        core,
        store: store.clone(),
        registry: registry(),
        runtime: runtime.clone(),
        prefetch: 4,
    };
    let (_sender, shutdown) = watch::channel(false);
    indexer.synchronize(&shutdown).await.unwrap();
    assert_eq!(store.tip().unwrap().unwrap().height, 3);
    assert!(node
        .started
        .lock()
        .unwrap()
        .iter()
        .all(|height| *height <= 3));
    assert_eq!(runtime.read().unwrap().phase, "stopped-at-height");
    indexer.core.stop_height = None;
    indexer.synchronize(&shutdown).await.unwrap();
    assert_eq!(store.tip().unwrap().unwrap().height, 8);
    server.abort();
}

#[tokio::test]
async fn downloads_continue_without_polling_consumer_and_deliver_in_order_with_bounded_window() {
    let (core, node, server) = source(true, None, None).await;
    let mut pipeline = core.prefetch(0, 8, 3);
    node.wait_for(false, 2).await;
    node.gates[2].add_permits(1);
    node.wait_for(true, 2).await;
    node.gates[1].add_permits(1);
    node.wait_for(true, 1).await;
    assert_eq!(node.started.lock().unwrap().len(), 3);
    node.gates[0].add_permits(1);
    let first = pipeline.next().await.unwrap().unwrap();
    assert_eq!(first.block.height, 0);
    // Holding the consumer's block holds its slot, even though HTTP completed.
    assert!(timeout(Duration::from_millis(100), node.wait_for(false, 3))
        .await
        .is_err());
    drop(first);
    node.wait_for(false, 3).await;
    // No subsequent next() call is needed to drive the background requests.
    node.gates[3].add_permits(1);
    node.wait_for(true, 3).await;
    for height in 1..=3 {
        let next = pipeline.next().await.unwrap().unwrap();
        assert_eq!(next.block.height, height);
    }
    drop(pipeline);
    server.abort();
}

#[tokio::test]
async fn failed_fetch_commits_only_the_contiguous_prefix_and_canonical_checks_reject_stale_blocks()
{
    for replaced in [None, Some(3)] {
        let (core, node, server) = source(
            false,
            if replaced.is_none() { Some(3) } else { None },
            replaced,
        )
        .await;
        let directory = tempfile::tempdir().unwrap();
        let store = store(&directory, Network::Regtest);
        let indexer = Indexer {
            core,
            store: store.clone(),
            registry: registry(),
            runtime: Arc::new(RwLock::new(RuntimeStatus::default())),
            prefetch: 4,
        };
        let (_sender, shutdown) = watch::channel(false);
        let result = timeout(Duration::from_secs(5), indexer.synchronize(&shutdown))
            .await
            .unwrap();
        assert!(result.is_err());
        assert_eq!(store.tip().unwrap().unwrap().height, 2);
        assert_eq!(store.status().unwrap().undo_blocks, 3);
        if replaced.is_some() {
            assert!(node.rejected.load(Ordering::Relaxed));
            assert!(node.finished.lock().unwrap().contains(&3));
        }
        server.abort();
    }
}

#[tokio::test]
async fn shutdown_cancels_waiting_prefetch_without_advancing_the_checkpoint() {
    let (core, node, server) = source(true, None, None).await;
    let directory = tempfile::tempdir().unwrap();
    let store = store(&directory, Network::Regtest);
    let indexer = Indexer {
        core,
        store: store.clone(),
        registry: registry(),
        runtime: Arc::new(RwLock::new(RuntimeStatus::default())),
        prefetch: 4,
    };
    let (sender, shutdown) = watch::channel(false);
    let run = tokio::spawn(async move { indexer.synchronize(&shutdown).await });
    node.wait_for(false, 0).await;
    sender.send(true).unwrap();
    timeout(Duration::from_secs(2), run)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(store.tip().unwrap().is_none());
    server.abort();
}
