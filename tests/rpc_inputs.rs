mod common;

use axum::{extract::State, routing::post, Json, Router};
use bitcoin::{consensus::serialize, hashes::Hash, Block, OutPoint, Transaction, Txid};
use clap::Parser;
use common::*;
use ord_metaprotocols::{
    chain::DecodedBlock,
    config::{Args, Chain, Network, ProtocolProfile},
    indexer::index_block_profiled,
    plugins::Registry,
    prevouts::InputValues,
    source::{Core, FetchedBlock},
    store::{Manifest, Store},
    types::Anchor,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU8, AtomicUsize, Ordering},
        Arc,
    },
};

struct Node {
    block: Block,
    parents: HashMap<Txid, Transaction>,
    fault: AtomicU8,
    help_calls: AtomicUsize,
    block_calls: AtomicUsize,
    transaction_calls: AtomicUsize,
}

impl Node {
    fn reply(&self, request: &Value) -> Value {
        let fault = self.fault.load(Ordering::Relaxed);
        let mut error = Value::Null;
        let result = match request["method"].as_str().unwrap() {
            "help" => {
                self.help_calls.fetch_add(1, Ordering::Relaxed);
                json!(if fault == 6 {
                    "getblock verbosity 0, 1, 2"
                } else {
                    "getblock verbosity 3 includes prevout"
                })
            }
            "getblock" => {
                assert_eq!(request["params"][1], 3);
                self.block_calls.fetch_add(1, Ordering::Relaxed);
                let mut transactions: Vec<_> = self.block.txdata.iter().map(|transaction| {
                    let inputs: Vec<_> = transaction.input.iter().map(|input| {
                        if input.previous_output.is_null() { return json!({"coinbase":"00"}); }
                        let parent = &self.parents[&input.previous_output.txid];
                        let amount = parent.output[input.previous_output.vout as usize].value.to_sat();
                        let value: Value = serde_json::from_str(&format!("{}.{:08}", amount / 100_000_000, amount % 100_000_000)).unwrap();
                        json!({"txid":input.previous_output.txid,"vout":input.previous_output.vout,"prevout":{"value":value}})
                    }).collect();
                    json!({"txid":transaction.compute_txid(),"vin":inputs})
                }).collect();
                match fault {
                    2 => transactions[1]["txid"] = json!(Txid::all_zeros()),
                    3 => transactions[1]["vin"][0]["vout"] = json!(1),
                    4 => {
                        transactions[1]["vin"][0]["prevout"]["value"] =
                            serde_json::from_str("0.000000001").unwrap()
                    }
                    5 => {
                        transactions[1]["vin"][0]
                            .as_object_mut()
                            .unwrap()
                            .remove("prevout");
                    }
                    _ => {}
                }
                json!({"hash":if fault == 1 { "00".repeat(32) } else { self.block.block_hash().to_string() },"tx":transactions})
            }
            "getrawtransaction" => {
                self.transaction_calls.fetch_add(1, Ordering::Relaxed);
                let txid: Txid = request["params"][0].as_str().unwrap().parse().unwrap();
                if fault == 9 {
                    error = json!({"code":-5,"message":"transaction unavailable"});
                    Value::Null
                } else {
                    let transaction = if fault == 11 {
                        self.parents
                            .values()
                            .find(|tx| tx.compute_txid() != txid)
                            .unwrap()
                    } else {
                        &self.parents[&txid]
                    };
                    json!(hex::encode(serialize(transaction)))
                }
            }
            other => panic!("unexpected RPC {other}"),
        };
        json!({"id":request["id"],"result":result,"error":error})
    }
}

async fn rpc(State(node): State<Arc<Node>>, Json(request): Json<Value>) -> Json<Value> {
    if let Some(batch) = request.as_array() {
        let mut replies: Vec<_> = batch
            .iter()
            .rev()
            .map(|request| node.reply(request))
            .collect();
        match node.fault.load(Ordering::Relaxed) {
            7 => replies[0]["id"] = json!(u64::MAX),
            8 => replies[0]["id"] = replies[1]["id"].clone(),
            _ => {}
        }
        Json(Value::Array(replies))
    } else {
        Json(node.reply(&request))
    }
}

async fn source(
    chain: Chain,
    mode: &str,
    batch: u8,
    fault: u8,
) -> (Core, Arc<Node>, tokio::task::JoinHandle<()>) {
    let mut parents = HashMap::new();
    let mut transactions = vec![coinbase(
        1,
        vec![output(chain.params(Network::Regtest).subsidy(1), 1)],
    )];
    for i in 0..40 {
        let parent = coinbase(100 + i, vec![output(1000 + u64::from(i), i as u8)]);
        let outpoint = OutPoint {
            txid: parent.compute_txid(),
            vout: 0,
        };
        let name = format!("name{i}.btc");
        transactions.push(transaction(
            vec![(
                outpoint,
                if chain == Chain::Bitcoin {
                    Some(name.as_str())
                } else {
                    None
                },
            )],
            vec![output(1000 + u64::from(i), (i + 1) as u8)],
        ));
        parents.insert(parent.compute_txid(), parent);
    }
    let block = block("11".repeat(32).parse().unwrap(), 1, transactions);
    let node = Arc::new(Node {
        block,
        parents,
        fault: AtomicU8::new(fault),
        help_calls: AtomicUsize::new(0),
        block_calls: AtomicUsize::new(0),
        transaction_calls: AtomicUsize::new(0),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new().route("/", post(rpc)).with_state(node.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let chain_name = match chain {
        Chain::Bitcoin => "bitcoin",
        Chain::Litecoin => "litecoin",
        Chain::Dogecoin => "dogecoin",
    };
    let args = Args::parse_from([
        "test",
        "--chain",
        chain_name,
        "--network",
        "regtest",
        "--rpc-url",
        &format!("http://{address}"),
        "--prevout-mode",
        mode,
        "--prevout-batch-size",
        &batch.to_string(),
    ]);
    args.validate().unwrap();
    (Core::new(&args).unwrap(), node, server)
}

fn inputs(node: &Node) -> Vec<OutPoint> {
    node.block
        .txdata
        .iter()
        .skip(1)
        .flat_map(|tx| tx.input.iter().map(|input| input.previous_output))
        .collect()
}

#[tokio::test]
async fn batched_inputs_match_serial_on_all_chains_and_bitcoin_bulk_matches_both() {
    for chain in [Chain::Bitcoin, Chain::Litecoin, Chain::Dogecoin] {
        let modes = if chain == Chain::Bitcoin {
            vec![("transactions", 1), ("transactions", 8), ("auto", 8)]
        } else {
            vec![("transactions", 1), ("auto", 8)]
        };
        let mut expected = None;
        for (mode, batch) in modes {
            let (core, node, server) = source(chain, mode, batch, 0).await;
            let requested = inputs(&node);
            let mut values = InputValues::new();
            core.resolve_inputs(&node.block, &mut values, &requested, 4)
                .await
                .unwrap();
            assert_eq!(values.len(), requested.len());
            for outpoint in &requested {
                assert_eq!(
                    values[outpoint],
                    node.parents[&outpoint.txid].output[0].value.to_sat()
                );
            }
            if let Some(expected) = &expected {
                assert_eq!(&values, expected);
            } else {
                expected = Some(values.clone());
            }
            let stats = core.lookup_stats();
            if chain == Chain::Bitcoin && mode == "auto" {
                assert_eq!(stats.block_requests, 1);
                assert_eq!(stats.rpc_requests, 0);
                assert_eq!(stats.http_requests, 1);
            } else {
                assert_eq!(stats.block_requests, 0);
                assert_eq!(stats.rpc_requests, 40);
                assert_eq!(stats.http_requests, 40 / u64::from(batch));
            }
            assert!(stats.response_bytes > 0);
            // Immutable cached values remain useful without creating ordinary UTXO rows.
            values.clear();
            core.resolve_inputs(&node.block, &mut values, &requested, 4)
                .await
                .unwrap();
            assert_eq!(core.lookup_stats().http_requests, stats.http_requests);
            if chain != Chain::Bitcoin {
                assert_eq!(node.help_calls.load(Ordering::Relaxed), 0);
            }
            server.abort();
        }
    }
}

#[tokio::test]
async fn sparse_bitcoin_lookups_do_not_fetch_a_full_json_block() {
    let (core, node, server) = source(Chain::Bitcoin, "auto", 8, 0).await;
    let requested = inputs(&node);
    let mut values = InputValues::new();
    core.resolve_inputs(&node.block, &mut values, &requested[..1], 4)
        .await
        .unwrap();
    assert_eq!(core.lookup_stats().rpc_requests, 1);
    assert_eq!(node.help_calls.load(Ordering::Relaxed), 0);
    assert_eq!(node.block_calls.load(Ordering::Relaxed), 0);
    server.abort();
}

#[tokio::test]
async fn unsupported_bitcoin_and_missing_undo_fall_back_without_inventing_values() {
    for fault in [5, 6] {
        let (core, node, server) = source(Chain::Bitcoin, "auto", 8, fault).await;
        let mut values = InputValues::new();
        core.resolve_inputs(&node.block, &mut values, &inputs(&node), 4)
            .await
            .unwrap();
        assert_eq!(values.len(), 40);
        assert_eq!(
            core.lookup_stats().rpc_requests,
            if fault == 5 { 1 } else { 40 }
        );
        assert_eq!(
            core.lookup_stats().block_requests,
            if fault == 5 { 1 } else { 0 }
        );
        server.abort();
    }
    for chain in ["litecoin", "dogecoin"] {
        assert!(
            Args::parse_from(["test", "--chain", chain, "--prevout-mode", "block"])
                .validate()
                .is_err()
        );
    }
    let (core, node, server) = source(Chain::Bitcoin, "block", 8, 6).await;
    assert!(core
        .resolve_inputs(&node.block, &mut InputValues::new(), &inputs(&node), 4)
        .await
        .is_err());
    server.abort();
}

#[tokio::test]
async fn corrupt_bulk_and_batch_replies_fail_closed() {
    for fault in [1, 2, 3, 4, 7, 8, 9, 11] {
        let mode = if fault < 5 { "auto" } else { "transactions" };
        let (core, node, server) = source(Chain::Bitcoin, mode, 8, fault).await;
        let result = core
            .resolve_inputs(&node.block, &mut InputValues::new(), &inputs(&node), 4)
            .await;
        assert!(result.is_err(), "fault {fault} was accepted");
        server.abort();
    }
}

#[tokio::test]
async fn lookup_optimizations_preserve_state_hashes_and_rollback() {
    let mut roots = Vec::new();
    for (mode, batch) in [("transactions", 1), ("transactions", 8), ("auto", 8)] {
        let (core, node, server) = source(Chain::Bitcoin, mode, batch, 0).await;
        let directory = tempfile::tempdir().unwrap();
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
        manifest.start_height = 1;
        let store = Arc::new(Store::open(&directory.path().join("index.redb"), manifest).unwrap());
        store
            .set_anchor(Some(Anchor {
                height: 0,
                hash: node.block.header.prev_blockhash.to_string(),
            }))
            .unwrap();
        let before = store.snapshot_hash().unwrap();
        let fetched = FetchedBlock {
            height: 1,
            hash: node.block.block_hash().to_string(),
            wire_bytes: serialize(&node.block).len() as u64,
            decoded: DecodedBlock {
                block: node.block.clone(),
                omitted_bytes: 0,
            },
        };
        let (stats, profile) =
            index_block_profiled(&core, store.clone(), registry.clone(), fetched, 4)
                .await
                .unwrap();
        assert_eq!(stats.inscriptions, 40);
        assert!(profile.total_ms >= profile.input_resolution_ms);
        roots.push((
            store.snapshot_hash().unwrap(),
            store
                .state_hashes(&registry, None, None, None)
                .unwrap()
                .state_hash,
        ));
        store.rollback_tip().unwrap();
        assert_eq!(store.snapshot_hash().unwrap(), before);
        server.abort();
    }
    assert!(roots.windows(2).all(|pair| pair[0] == pair[1]));
}
