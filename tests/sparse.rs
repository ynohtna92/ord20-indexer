mod common;
use axum::{extract::State, routing::post, Json, Router};
use bitcoin::{consensus::serialize, Block, OutPoint, Transaction};
use clap::Parser;
use common::*;
use ord_metaprotocols::{
    chain::DecodedBlock,
    config::{Args, Network},
    indexer::index_block,
    plugins::names::Registration,
    source::{Core, FetchedBlock},
    store::{Manifest, Store},
    types::{coin_key, Anchor, Location},
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

#[derive(Default)]
struct Node {
    parents: Mutex<HashMap<String, String>>,
    requests: Mutex<Vec<String>>,
}

async fn rpc(State(node): State<Arc<Node>>, Json(request): Json<Value>) -> Json<Value> {
    if let Some(requests) = request.as_array() {
        return Json(Value::Array(
            requests
                .iter()
                .rev()
                .map(|request| reply(&node, request))
                .collect(),
        ));
    }
    Json(reply(&node, &request))
}

fn reply(node: &Node, request: &Value) -> Value {
    let mut error = Value::Null;
    let result = match request["method"].as_str().unwrap() {
        "getindexinfo" => json!({"txindex":{"synced":true}}),
        "getrawtransaction" => {
            let txid = request["params"][0].as_str().unwrap().to_string();
            node.requests.lock().unwrap().push(txid.clone());
            match node.parents.lock().unwrap().get(&txid) {
                Some(raw) => json!(raw),
                None => {
                    error = json!({"code":-5,"message":"transaction not found"});
                    Value::Null
                }
            }
        }
        _ => panic!("unexpected RPC request: {request}"),
    };
    json!({"id":request["id"],"error":error,"result":result})
}

async fn source(parents: &[Transaction]) -> (Core, Arc<Node>, tokio::task::JoinHandle<()>) {
    let node = Arc::new(Node::default());
    for parent in parents {
        node.parents.lock().unwrap().insert(
            parent.compute_txid().to_string(),
            hex::encode(serialize(parent)),
        );
    }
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
        "--rpc-url",
        &format!("http://{address}"),
        "--transport",
        "rpc",
    ])
    .unwrap();
    let core = Core::new(&args).unwrap();
    core.require_transaction_index().await.unwrap();
    (core, node, server)
}

fn fresh(directory: &tempfile::TempDir) -> Arc<Store> {
    let store = Arc::new(
        Store::open(
            &directory.path().join("index.redb"),
            Manifest::new(Network::Mainnet, &registry()),
        )
        .unwrap(),
    );
    store
        .set_anchor(Some(Anchor {
            height: Network::Mainnet.first_inscription() - 1,
            hash: genesis(Network::Mainnet).block_hash().to_string(),
        }))
        .unwrap();
    store
}

fn fetched(height: u32, block: Block) -> FetchedBlock {
    FetchedBlock {
        height,
        hash: block.block_hash().to_string(),
        wire_bytes: serialize(&block).len() as u64,
        decoded: DecodedBlock {
            block,
            omitted_bytes: 0,
        },
    }
}

fn prevout(tx: &Transaction, vout: u32) -> OutPoint {
    OutPoint {
        txid: tx.compute_txid(),
        vout,
    }
}

fn registration(store: &Store, name: &str) -> Registration {
    serde_json::from_value(
        store
            .query_json(format!("plugin/ltc_names/name/{name}").as_bytes())
            .unwrap()
            .unwrap(),
    )
    .unwrap()
}

#[tokio::test]
async fn starts_at_inscription_height_and_ignores_plain_outputs_with_same_block_spends() {
    let directory = tempfile::tempdir().unwrap();
    let store = fresh(&directory);
    let empty = store.snapshot_hash().unwrap();
    let funding = coinbase(1, vec![output(100, 1), output(200, 2)]);
    let unrelated_funding = coinbase(2, vec![output(1000, 3)]);
    let unrelated = transaction(
        vec![(prevout(&unrelated_funding, 0), None)],
        vec![output(999, 4)],
    );
    let reveal = transaction(
        vec![(prevout(&funding, 0), Some("alice.ltc"))],
        vec![output(100, 5)],
    );
    let moved = transaction(
        vec![(prevout(&funding, 1), None), (prevout(&reveal, 0), None)],
        vec![output(200, 6), output(100, 7)],
    );
    let height = Network::Mainnet.first_inscription();
    let block = block(
        genesis(Network::Mainnet).block_hash(),
        height,
        vec![
            coinbase(
                height,
                vec![output(Network::Mainnet.subsidy(height) + 1, 8)],
            ),
            unrelated.clone(),
            reveal.clone(),
            moved.clone(),
        ],
    );
    let (core, node, server) = source(std::slice::from_ref(&funding)).await;
    let traffic_before = core.received_bytes();
    let stats = index_block(
        &core,
        store.clone(),
        registry(),
        fetched(height, block.clone()),
        4,
    )
    .await
    .unwrap();
    assert_eq!(stats.inscriptions, 1);
    assert!(
        core.received_bytes() > traffic_before,
        "historical transaction RPC traffic must contribute to the download counter"
    );
    assert_eq!(
        node.requests.lock().unwrap().as_slice(),
        &[funding.compute_txid().to_string()]
    );
    let record = registration(&store, "alice.ltc");
    assert_eq!(
        record.inscription.owner.unwrap().script,
        hex::encode(script(7))
    );
    assert!(matches!(
        record.inscription.location,
        Location::Output { offset: 0, .. }
    ));
    let keys = [
        prevout(&funding, 0),
        prevout(&funding, 1),
        prevout(&unrelated, 0),
        prevout(&reveal, 0),
        prevout(&moved, 0),
        prevout(&moved, 1),
    ]
    .map(coin_key);
    let stored = store.read_bytes_many(&keys).unwrap();
    assert!(stored[..5].iter().all(Option::is_none));
    assert!(stored[5].is_some());
    assert_eq!(store.status().unwrap().undo_blocks, 1);
    let expected = store.snapshot_hash().unwrap();
    store.rollback_tip().unwrap();
    assert_eq!(store.snapshot_hash().unwrap(), empty);
    assert!(store.tip().unwrap().is_none());
    assert!(store.anchor().unwrap().is_some());
    index_block(&core, store.clone(), registry(), fetched(height, block), 4)
        .await
        .unwrap();
    assert_eq!(store.snapshot_hash().unwrap(), expected);
    assert_eq!(core.lookup_stats().rpc_requests, 1);
    assert!(core.lookup_stats().cache_hits >= 2);
    server.abort();
}

#[tokio::test]
async fn fee_inscription_resolves_preceding_plain_transaction_fee_and_commits_once() {
    let directory = tempfile::tempdir().unwrap();
    let store = fresh(&directory);
    let funding = coinbase(1, vec![output(100, 1)]);
    let unrelated_funding = coinbase(2, vec![output(200, 2)]);
    let plain = transaction(
        vec![(prevout(&unrelated_funding, 0), None)],
        vec![output(150, 3)],
    );
    let reveal = transaction(
        vec![(prevout(&funding, 0), Some("fees.ltc"))],
        vec![output(0, 4)],
    );
    let height = Network::Mainnet.first_inscription();
    let block = block(
        genesis(Network::Mainnet).block_hash(),
        height,
        vec![
            coinbase(
                height,
                vec![
                    output(Network::Mainnet.subsidy(height) + 50, 5),
                    output(100, 6),
                ],
            ),
            plain,
            reveal,
        ],
    );
    let before = store.snapshot_hash().unwrap();
    let (core, node, server) = source(&[funding]).await;
    assert!(index_block(
        &core,
        store.clone(),
        registry(),
        fetched(height, block.clone()),
        4
    )
    .await
    .is_err());
    assert!(store.tip().unwrap().is_none());
    assert_eq!(store.snapshot_hash().unwrap(), before);
    assert_eq!(store.status().unwrap().undo_blocks, 0);
    node.parents.lock().unwrap().insert(
        unrelated_funding.compute_txid().to_string(),
        hex::encode(serialize(&unrelated_funding)),
    );
    index_block(&core, store.clone(), registry(), fetched(height, block), 4)
        .await
        .unwrap();
    assert_eq!(node.requests.lock().unwrap().len(), 3);
    let record = registration(&store, "fees.ltc");
    assert_eq!(
        record.inscription.owner.unwrap().script,
        hex::encode(script(6))
    );
    assert_eq!(record.inscription.sequence, 0);
    assert!(matches!(
        record.inscription.location,
        Location::Output { offset: 0, .. }
    ));
    assert_eq!(store.status().unwrap().undo_blocks, 1);
    server.abort();
}

#[tokio::test]
async fn unrelated_inscriptions_keep_occupancy_for_reinscription_validity() {
    let directory = tempfile::tempdir().unwrap();
    let store = fresh(&directory);
    let funding = coinbase(1, vec![output(100, 1)]);
    let first = transaction(
        vec![(prevout(&funding, 0), Some("unrelated content"))],
        vec![output(100, 2)],
    );
    let height = Network::Mainnet.first_inscription();
    let first_block = block(
        genesis(Network::Mainnet).block_hash(),
        height,
        vec![
            coinbase(height, vec![output(Network::Mainnet.subsidy(height), 3)]),
            first.clone(),
        ],
    );
    let (core, node, server) = source(&[funding]).await;
    index_block(
        &core,
        store.clone(),
        registry(),
        fetched(height, first_block.clone()),
        4,
    )
    .await
    .unwrap();
    let second = transaction(
        vec![(prevout(&first, 0), Some("alice.ltc"))],
        vec![output(100, 4)],
    );
    let second_block = block(
        first_block.block_hash(),
        height + 1,
        vec![
            coinbase(
                height + 1,
                vec![output(Network::Mainnet.subsidy(height + 1), 5)],
            ),
            second,
        ],
    );
    index_block(
        &core,
        store.clone(),
        registry(),
        fetched(height + 1, second_block),
        4,
    )
    .await
    .unwrap();
    assert!(store
        .query_json(b"plugin/ltc_names/name/alice.ltc")
        .unwrap()
        .is_none());
    assert_eq!(node.requests.lock().unwrap().len(), 1);
    server.abort();
}

#[tokio::test]
async fn incorrect_historical_transaction_cannot_advance_state() {
    let directory = tempfile::tempdir().unwrap();
    let store = fresh(&directory);
    let before = store.snapshot_hash().unwrap();
    let funding = coinbase(1, vec![output(100, 1)]);
    let reveal = transaction(
        vec![(prevout(&funding, 0), Some("alice.ltc"))],
        vec![output(100, 2)],
    );
    let height = Network::Mainnet.first_inscription();
    let block = block(
        genesis(Network::Mainnet).block_hash(),
        height,
        vec![
            coinbase(height, vec![output(Network::Mainnet.subsidy(height), 3)]),
            reveal,
        ],
    );
    let (core, node, server) = source(std::slice::from_ref(&funding)).await;
    node.parents.lock().unwrap().insert(
        funding.compute_txid().to_string(),
        hex::encode(serialize(&coinbase(2, vec![output(999, 9)]))),
    );
    let error = index_block(&core, store.clone(), registry(), fetched(height, block), 4)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("transaction ID mismatch"));
    assert!(store.tip().unwrap().is_none());
    assert_eq!(store.snapshot_hash().unwrap(), before);
    assert_eq!(store.status().unwrap().undo_blocks, 0);
    server.abort();
}

#[tokio::test]
async fn ltc20_starts_empty_and_settles_only_the_first_sparse_transfer() {
    let directory = tempfile::tempdir().unwrap();
    let store = fresh(&directory);
    let funding = coinbase(1, vec![output(100, 1), output(100, 1), output(100, 1)]);
    let deploy = transaction(
        vec![(
            prevout(&funding, 0),
            Some(r#"{"p":"ltc-20","op":"deploy","tick":"coin","max":"100","dec":"0"}"#),
        )],
        vec![output(100, 1)],
    );
    let mint = transaction(
        vec![(
            prevout(&funding, 1),
            Some(r#"{"p":"ltc-20","op":"mint","tick":"coin","amt":"100"}"#),
        )],
        vec![output(100, 1)],
    );
    let transfer = transaction(
        vec![(
            prevout(&funding, 2),
            Some(r#"{"p":"ltc-20","op":"transfer","tick":"coin","amt":"40"}"#),
        )],
        vec![output(100, 1)],
    );
    let moved = transaction(vec![(prevout(&transfer, 0), None)], vec![output(100, 2)]);
    let again = transaction(vec![(prevout(&moved, 0), None)], vec![output(100, 1)]);
    let height = Network::Mainnet.first_inscription();
    let block = block(
        genesis(Network::Mainnet).block_hash(),
        height,
        vec![
            coinbase(height, vec![output(Network::Mainnet.subsidy(height), 3)]),
            deploy,
            mint,
            transfer,
            moved,
            again,
        ],
    );
    let (core, node, server) = source(&[funding]).await;
    assert!(store
        .query_json(b"plugin/ltc20/token/coin")
        .unwrap()
        .is_none());
    index_block(
        &core,
        store.clone(),
        registry(),
        fetched(height, block.clone()),
        4,
    )
    .await
    .unwrap();
    for (owner, amount) in [(1, "60"), (2, "40")] {
        let key = format!("plugin/ltc20/balance/coin/{}", hex::encode(script(owner)));
        let balance = store.query_json(key.as_bytes()).unwrap().unwrap();
        assert_eq!(balance["available"], amount);
        assert_eq!(balance["reserved"], "0");
    }
    assert_eq!(node.requests.lock().unwrap().len(), 1);
    let expected = store.snapshot_hash().unwrap();
    store.rollback_tip().unwrap();
    assert!(store
        .query_json(b"plugin/ltc20/token/coin")
        .unwrap()
        .is_none());
    index_block(&core, store.clone(), registry(), fetched(height, block), 4)
        .await
        .unwrap();
    assert_eq!(store.snapshot_hash().unwrap(), expected);
    server.abort();
}
