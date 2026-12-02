mod common;

use axum::{extract::State, routing::post, Json, Router};
use bitcoin::{consensus::serialize, Block, OutPoint};
use common::*;
use ord_metaprotocols::{
    config::{Chain, Network, ProtocolProfile},
    plugins::Registry,
    store::{Manifest, Store},
};
use serde_json::{json, Value};
use std::{process::Command, sync::Arc};

fn reply(blocks: &[Block], request: &Value) -> Value {
    let result = match request["method"].as_str().unwrap() {
        "getblockchaininfo" => json!({
            "chain":"regtest", "blocks":blocks.len()-1,
            "bestblockhash":blocks.last().unwrap().block_hash().to_string(),
            "initialblockdownload":false, "pruned":false
        }),
        "getindexinfo" => json!({"txindex":{"synced":true}}),
        "getblockhash" => json!(blocks[request["params"][0].as_u64().unwrap() as usize]
            .block_hash()
            .to_string()),
        "getblock" => json!(hex::encode(serialize(
            blocks
                .iter()
                .find(|b| b.block_hash().to_string() == request["params"][0])
                .unwrap()
        ))),
        "getrawtransaction" => json!(hex::encode(serialize(
            blocks
                .iter()
                .flat_map(|b| &b.txdata)
                .find(|tx| tx.compute_txid().to_string() == request["params"][0])
                .unwrap()
        ))),
        other => panic!("unexpected RPC {other}"),
    };
    json!({"id":request["id"],"error":null,"result":result})
}

async fn rpc(State(blocks): State<Arc<Vec<Block>>>, Json(request): Json<Value>) -> Json<Value> {
    Json(if let Some(batch) = request.as_array() {
        Value::Array(
            batch
                .iter()
                .map(|request| reply(&blocks, request))
                .collect(),
        )
    } else {
        reply(&blocks, &request)
    })
}

#[tokio::test]
async fn committed_blocks_log_at_info_and_transaction_changes_require_debug() {
    let mut blocks = vec![bitcoin::blockdata::constants::genesis_block(
        bitcoin::Network::Regtest,
    )];
    for height in 1..=3 {
        let mut transactions = vec![coinbase(height, vec![output(100, 1)])];
        if height >= 2 {
            transactions.push(transaction(
                vec![(
                    OutPoint {
                        txid: blocks[height as usize - 1].txdata[0].compute_txid(),
                        vout: 0,
                    },
                    Some(if height == 2 {
                        r#"{"p":"brc-20","op":"deploy","tick":"TEST","max":"100","dec":"0"}"#
                    } else {
                        r#"{"p":"brc-20","op":"mint","tick":"TEST","amt":"10"}"#
                    }),
                )],
                vec![output(100, 1)],
            ));
        }
        blocks.push(block(
            blocks.last().unwrap().block_hash(),
            height,
            transactions,
        ));
    }
    let deploy_txid = blocks[2].txdata[1].compute_txid().to_string();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .route("/", post(rpc))
                .with_state(Arc::new(blocks)),
        )
        .await
        .unwrap();
    });
    let mut state_roots = Vec::new();
    for level in [
        None,
        Some("warn,ord_metaprotocols=info"),
        Some("warn,ord_metaprotocols=debug"),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().to_path_buf();
        let result = tokio::task::spawn_blocking(move || {
            let mut command = Command::new(env!("CARGO_BIN_EXE_ord-metaprotocols"));
            command
                .args([
                    "--chain",
                    "bitcoin",
                    "--network",
                    "regtest",
                    "--protocol-profile",
                    "standard",
                    "--transport",
                    "rpc",
                    "--rpc-url",
                    &format!("http://{address}"),
                    "--data-dir",
                    "index",
                    "index",
                    "--once",
                ])
                .current_dir(path)
                .env_remove("RPC_USER")
                .env_remove("RPC_PASSWORD")
                .env_remove("RPC_COOKIE_FILE")
                .env_remove("PLUGINS")
                .env_remove("RUST_LOG");
            if let Some(level) = level {
                command.env("RUST_LOG", level);
            }
            command.output().unwrap()
        })
        .await
        .unwrap();
        let logs = String::from_utf8(result.stderr).unwrap();
        assert!(result.status.success(), "{logs}");
        for height in 0..=3 {
            let line = logs
                .lines()
                .find(|line| line.contains(&format!("Indexed {height}/3:")))
                .unwrap_or_else(|| panic!("missing block {height}: {logs}"));
            assert!(line.contains("INFO"), "{line}");
            assert!(
                line.contains("txs,")
                    && line.contains("inscriptions,")
                    && line.contains("protocol events,")
                    && line.contains("apply/commit")
                    && line.contains("lookup HTTP requests"),
                "{line}"
            );
        }
        if level.is_some_and(|level| level.ends_with("debug")) {
            assert!(
                logs.contains(&format!("processing transaction 1 {deploy_txid}")),
                "{logs}"
            );
            assert!(
                logs.contains("staged put key=\"plugin/brc20/token/test\""),
                "{logs}"
            );
            assert!(
                logs.contains("staged balance ticker=test") && logs.contains("available=0 -> 10"),
                "{logs}"
            );
            assert!(logs.contains("staged plugin/brc20/deploy"), "{logs}");
        } else {
            assert!(
                !logs.contains("DEBUG")
                    && !logs.contains("processing transaction")
                    && !logs.contains("staged put"),
                "{logs}"
            );
        }
        let registry = Registry::with_profile(
            Chain::Bitcoin,
            Network::Regtest,
            &[],
            ProtocolProfile::Standard,
        )
        .unwrap();
        let store = Store::open(
            &directory.path().join("index/index.redb"),
            Manifest::new(Network::Regtest, &registry),
        )
        .unwrap();
        state_roots.push(
            store
                .state_hashes(&registry, None, None, None)
                .unwrap()
                .state_hash,
        );
    }
    assert!(state_roots.windows(2).all(|pair| pair[0] == pair[1]));
    server.abort();
}

#[test]
fn cli_exposes_runtime_query_and_explicit_execution_recovery_commands() {
    use clap::CommandFactory;
    let command = ord_metaprotocols::config::Args::command();
    let mut names = command
        .get_subcommands()
        .map(|command| command.get_name())
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(
        names,
        [
            "index",
            "monitor",
            "query",
            "rebuild-brc20-engine",
            "run",
            "state-hashes",
            "status"
        ]
    );
    let directory = tempfile::tempdir().unwrap();
    for removed in [
        "migrate-storage",
        "benchmark",
        "reindex",
        "merge-bitmaps",
        "brc20-execution",
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_ord-metaprotocols"))
            .arg(removed)
            .current_dir(directory.path())
            .env("DATA_DIR", directory.path().join("must-not-create"))
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("unrecognized subcommand"));
    }
    assert!(!directory.path().join("must-not-create").exists());
}
