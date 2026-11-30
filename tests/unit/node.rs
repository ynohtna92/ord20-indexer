//! Opt-in integration tests. Use only an authorized Linux test host and read-only RPC.
use clap::Parser;
use ord_metaprotocols::{
    config::Args,
    indexer::index_block,
    source::Core,
    store::{Manifest, Store},
    types::Anchor,
};
use serde_json::{json, Value};

#[tokio::test]
#[ignore = "requires an explicitly configured Linux Litecoin Core RPC endpoint"]
async fn parallel_rpc_prefetch_matches_serial_blocks() {
    use ord_metaprotocols::config::Transport;
    let args = Args::parse_from(["node-test", "--chain", "litecoin"]);
    let mut core = Core::new(&args).unwrap();
    let info = core.initialize().await.unwrap();
    let core = core.with_transport(Transport::Rpc);
    let start = 2_951_200u32;
    assert!(info.blocks >= start + 15);
    // Warm the same range before timing, then reverse the run order as well.
    let mut warmup = core.prefetch(start, start + 15, 4);
    while warmup.next().await.unwrap().is_some() {}
    let mut serial = Vec::new();
    for width in [1, 4, 4, 1] {
        let started = std::time::Instant::now();
        let received = core.received_bytes();
        let mut fetched = core.prefetch(start, start + 15, width);
        let mut blocks = Vec::new();
        while let Some(next) = fetched.next().await.unwrap() {
            blocks.push((
                next.block.height,
                next.block.hash,
                bitcoin::consensus::serialize(&next.block.decoded.block),
            ));
        }
        let seconds = started.elapsed().as_secs_f64();
        let received = core.received_bytes() - received;
        assert_eq!(blocks.len(), 16);
        for (offset, (height, hash, _)) in blocks.iter().enumerate() {
            assert_eq!(*height, start + offset as u32);
            assert_eq!(*hash, core.hash(*height).await.unwrap());
        }
        println!(
            "RPC prefetch width={width} blocks=16 seconds={seconds:.3} received_bytes={received}"
        );
        if serial.is_empty() {
            serial = blocks;
        } else {
            assert_eq!(blocks, serial);
        }
    }
}

#[tokio::test]
#[ignore = "requires an explicitly configured Linux Litecoin Core RPC endpoint"]
async fn core_decoder_matches_transactions_outputs_and_witnesses() {
    let args = Args::parse_from(["node-test", "--chain", "litecoin"]);
    let mut core = Core::new(&args).unwrap();
    let info = core.initialize().await.unwrap();
    for height in [
        0,
        1000,
        2_424_429,
        2_465_226,
        2_608_703,
        2_608_704,
        info.blocks,
    ]
    .into_iter()
    .filter(|height| *height <= info.blocks)
    {
        let hash = core.hash(height).await.unwrap();
        let fetched = core.fetch(height, hash.clone()).await.unwrap();
        let decoded: Value = core.call("getblock", json!([hash, 2])).await.unwrap();
        let transactions = decoded["tx"].as_array().unwrap();
        assert_eq!(fetched.decoded.block.txdata.len(), transactions.len());
        for (tx, reference) in fetched.decoded.block.txdata.iter().zip(transactions) {
            assert_eq!(
                tx.compute_txid().to_string(),
                reference["txid"].as_str().unwrap()
            );
            let outputs: Vec<_> = reference["vout"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|output| output["ismweb"] != true)
                .collect();
            assert_eq!(tx.output.len(), outputs.len());
            for (output, reference) in tx.output.iter().zip(outputs) {
                assert_eq!(output.value.to_sat(), core_litoshis(&reference["value"]));
                assert_eq!(
                    hex::encode(output.script_pubkey.as_bytes()),
                    reference["scriptPubKey"]["hex"].as_str().unwrap()
                );
            }
            let inputs: Vec<_> = reference["vin"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|input| input["ismweb"] != true)
                .collect();
            assert_eq!(tx.input.len(), inputs.len());
            for (input, reference) in tx.input.iter().zip(inputs) {
                let expected = reference["txinwitness"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .map(|item| item.as_str().unwrap().to_string())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                assert_eq!(
                    input.witness.iter().map(hex::encode).collect::<Vec<_>>(),
                    expected
                );
            }
        }
        println!(
            "validated height={height}, transactions={}, omitted_extension_bytes={}",
            transactions.len(),
            fetched.decoded.omitted_bytes
        );
        if height >= args.network.first_inscription() {
            let txids: std::collections::HashSet<_> = fetched
                .decoded
                .block
                .txdata
                .iter()
                .map(|tx| tx.compute_txid())
                .collect();
            if let Some(previous) = fetched
                .decoded
                .block
                .txdata
                .iter()
                .skip(1)
                .flat_map(|tx| tx.input.iter().map(|input| input.previous_output))
                .find(|outpoint| !outpoint.is_null() && !txids.contains(&outpoint.txid))
            {
                let mut values = ord_metaprotocols::prevouts::InputValues::new();
                core.resolve_inputs(&fetched.decoded.block, &mut values, &[previous], 4)
                    .await
                    .unwrap();
                let reference: Value = core
                    .call(
                        "getrawtransaction",
                        json!([previous.txid.to_string(), true]),
                    )
                    .await
                    .unwrap();
                let output = reference["vout"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|output| output["n"] == previous.vout && output["ismweb"] != true)
                    .unwrap();
                assert_eq!(values[&previous], core_litoshis(&output["value"]));
                println!(
                    "validated historical prevout={previous}, value={}",
                    values[&previous]
                );
            }
        }
    }
}

// JSON numeric values can be rendered with an exponent by serde_json. Interpret
// that representation exactly for reference comparisons, without binary floats.
fn core_litoshis(value: &Value) -> u64 {
    let text = value.to_string();
    let (coefficient, exponent) = text
        .split_once(['e', 'E'])
        .map(|(coefficient, exponent)| (coefficient, exponent.parse::<i32>().unwrap()))
        .unwrap_or((&text, 0));
    let (whole, fraction) = coefficient.split_once('.').unwrap_or((coefficient, ""));
    let digits = format!("{whole}{fraction}").parse::<u128>().unwrap();
    let power = 8 + exponent - fraction.len() as i32;
    let units = if power >= 0 {
        digits.checked_mul(10u128.pow(power as u32)).unwrap()
    } else {
        let divisor = 10u128.pow((-power) as u32);
        assert_eq!(digits % divisor, 0);
        digits / divisor
    };
    units.try_into().unwrap()
}

#[test]
fn core_amount_exponents_are_exact() {
    assert_eq!(
        core_litoshis(&serde_json::from_str("5.46e-6").unwrap()),
        546
    );
    assert_eq!(
        core_litoshis(&serde_json::from_str("0.00000001").unwrap()),
        1
    );
    assert_eq!(
        core_litoshis(&serde_json::from_str("50000000.00000001").unwrap()),
        5_000_000_000_000_001
    );
}

#[tokio::test]
#[ignore = "requires an explicitly configured Linux Litecoin Core RPC endpoint"]
async fn sparse_replay_rollback_and_replay_are_identical() {
    let blocks = std::env::var("LIVE_REPLAY_BLOCKS")
        .ok()
        .map(|v| v.parse::<u32>().unwrap())
        .unwrap_or(1000);
    assert!((11..=10_000).contains(&blocks));
    let args = Args::parse_from(["node-test", "--chain", "litecoin"]);
    let mut core = Core::new(&args).unwrap();
    core.initialize().await.unwrap();
    core.require_transaction_index().await.unwrap();
    let directory = tempfile::tempdir().unwrap();
    let registry = std::sync::Arc::new(
        ord_metaprotocols::plugins::Registry::with_profile(
            args.chain,
            args.network,
            &args.plugins,
            args.protocol_profile,
        )
        .unwrap(),
    );
    let mut store = std::sync::Arc::new(
        Store::open(
            &directory.path().join("index.redb"),
            Manifest::new(args.network, &registry),
        )
        .unwrap(),
    );
    let start = args.network.first_inscription();
    assert!(start > 0, "live sparse test is for mainnet/testnet");
    store
        .set_anchor(Some(Anchor {
            height: start - 1,
            hash: core.hash(start - 1).await.unwrap(),
        }))
        .unwrap();
    let started = std::time::Instant::now();
    let mut checkpoint = String::new();
    let mut end = String::new();
    let mut transactions = 0u64;
    let mut inscriptions = 0u64;
    for height in start..start + blocks {
        let fetched = core
            .fetch(height, core.hash(height).await.unwrap())
            .await
            .unwrap();
        let stats = index_block(&core, store.clone(), registry.clone(), fetched, 4)
            .await
            .unwrap();
        transactions += stats.transactions as u64;
        inscriptions += stats.inscriptions as u64;
        if height == start + blocks - 11 {
            checkpoint = store.snapshot_hash().unwrap();
        }
        if height == start + blocks - 1 {
            end = store.snapshot_hash().unwrap();
        }
    }
    let status = store.status().unwrap();
    println!("sparse replay: start={start} blocks={blocks} transactions={transactions} inscriptions={inscriptions} seconds={:.3} database_bytes={} undo_bytes={} lookups={:?}",started.elapsed().as_secs_f64(),status.database_bytes,status.undo_bytes,core.lookup_stats());
    assert!(
        transactions > u64::from(blocks) && inscriptions > 0,
        "live replay must exercise real non-coinbase inputs"
    );
    let packed = directory.path().join("packed.redb");
    let report = crate::tests::storage_copy::migrate(&store, &packed, 64).unwrap();
    println!(
        "live migration: {} -> {} bytes",
        report.source_bytes, report.destination_bytes
    );
    store =
        std::sync::Arc::new(Store::open(&packed, Manifest::new(args.network, &registry)).unwrap());
    assert_eq!(store.snapshot_hash().unwrap(), end);
    for _ in 0..10 {
        store.rollback_tip().unwrap();
    }
    assert_eq!(store.snapshot_hash().unwrap(), checkpoint);
    for height in start + blocks - 10..start + blocks {
        let fetched = core
            .fetch(height, core.hash(height).await.unwrap())
            .await
            .unwrap();
        index_block(&core, store.clone(), registry.clone(), fetched, 4)
            .await
            .unwrap();
    }
    assert_eq!(store.snapshot_hash().unwrap(), end);
    assert_eq!(store.status().unwrap().undo_blocks, u64::from(blocks));
}
