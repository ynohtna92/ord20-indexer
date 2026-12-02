//! Repeatable storage microbenchmark; deliberately excluded from ordinary tests.
mod common;
use common::*;
use ord_metaprotocols::{config::Network, store::Store, types::BlockStats};
use serde_json::json;
use std::time::Instant;

#[test]
#[ignore = "local before/after benchmark"]
fn catchup_storage_performance() {
    for repeat in 0..3 {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_packed(
            &dir.path().join("index.redb"),
            manifest(Network::Mainnet),
            Some(106),
            128,
        )
        .unwrap();
        store.configure_catchup(10, 256).unwrap();
        store.set_catchup(true);
        let keys: Vec<_> = (0..256)
            .map(|i| format!("plugin/ltc20/balance/test/{i:040x}").into_bytes())
            .collect();
        let mut previous = String::new();
        let started = Instant::now();
        for height in 0..60 {
            let block = reference(height, &previous, 0);
            previous = block.hash.clone();
            store.commit(block, |state| {
                for update in 0..8 {
                    for (i, key) in keys.iter().enumerate() {
                        let _ = state.bytes(key)?;
                        let value = serde_json::to_vec(&json!({"available":(height * 8 + update).to_string(),"reserved":"0"}))?;
                        state.put_bytes(key, &value)?;
                        // Unique event rows must survive write coalescing.
                        state.put_bytes(format!("perf/event/{height:010}/{update:02}/{i:04}").as_bytes(), &value)?;
                    }
                }
                Ok(BlockStats::default())
            }).unwrap();
        }
        store.flush().unwrap();
        let elapsed = started.elapsed().as_secs_f64();
        println!(
            "PERF {}",
            json!({"repeat":repeat,"blocks":60,"seconds":elapsed,"blocks_per_second":60.0/elapsed,"hash":store.snapshot_hash().unwrap()})
        );
    }
}
