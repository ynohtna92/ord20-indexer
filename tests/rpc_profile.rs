//! Opt-in Linux profiling against a stopped index's explicitly marked copy.
//! This is never invoked by normal tests and cannot open the production DB path.
use clap::Parser;
use ord_metaprotocols::{
    config::{Args, PrevoutMode},
    indexer::index_block_profiled,
    plugins::Registry,
    prevouts::InputValues,
    source::Core,
    store::{Manifest, Store},
};
use serde_json::json;
use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Instant};

#[tokio::test]
#[ignore = "requires Linux, read-only Core RPC and an explicitly marked offline database copy"]
#[allow(clippy::assertions_on_constants)] // Keep an opt-in runtime guard on non-Linux builds.
async fn compare_rpc_paths_on_existing_state() {
    assert!(
        cfg!(target_os = "linux"),
        "live chain profiling must run on Linux"
    );
    let path = PathBuf::from(std::env::var("RPC_PROFILE_DB").expect("RPC_PROFILE_DB"));
    let parent = path.parent().unwrap();
    assert!(parent
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("rpc-profile-"));
    assert!(parent.join(".ord-rpc-profile-copy").is_file());
    assert_eq!(path.file_name().unwrap(), "index.redb");
    let blocks: u32 = std::env::var("RPC_PROFILE_BLOCKS")
        .unwrap_or_else(|_| "4".into())
        .parse()
        .unwrap();
    assert!((1..=16).contains(&blocks));
    let args = Args::parse_from(["profile"]);
    let registry = Arc::new(
        Registry::with_profile(
            args.chain,
            args.network,
            &args.plugins,
            args.protocol_profile,
        )
        .unwrap(),
    );
    let store = Arc::new(
        Store::open_packed(
            &path,
            Manifest::new(args.network, &registry),
            None,
            args.database_cache_mib,
        )
        .unwrap(),
    );
    let original = store.tip().unwrap().unwrap();
    let start = original.height + 1;
    let mut reference = BTreeMap::new();
    // Each method starts with a cold process-local prevout cache. Reverse order
    // on the second pass to reduce warm-Core-cache/order bias without cache drops.
    for (run, (mode, batch)) in [
        (PrevoutMode::Transactions, 8), // unmeasured cache warm-up
        (PrevoutMode::Transactions, 1),
        (PrevoutMode::Transactions, 8),
        (PrevoutMode::Block, 8),
        (PrevoutMode::Auto, 8),
        (PrevoutMode::Block, 8),
        (PrevoutMode::Transactions, 8),
        (PrevoutMode::Transactions, 1),
    ]
    .into_iter()
    .enumerate()
    {
        if mode == PrevoutMode::Block && args.chain != ord_metaprotocols::config::Chain::Bitcoin {
            continue;
        }
        assert_eq!(store.tip().unwrap().unwrap().hash, original.hash);
        let mut configured = Args::parse_from(["profile"]);
        configured.prevout_mode = mode;
        configured.prevout_batch_size = batch;
        let mut core = Core::new(&configured).unwrap();
        core.initialize().await.unwrap();
        core.require_transaction_index().await.unwrap();
        let started = Instant::now();
        let mut profiles = Vec::new();
        let bytes = core.received_bytes();
        for height in start..start + blocks {
            let block = core
                .fetch(height, core.hash(height).await.unwrap())
                .await
                .unwrap();
            let (stats, profile) = index_block_profiled(
                &core,
                store.clone(),
                registry.clone(),
                block,
                configured.prevout_concurrency as usize,
            )
            .await
            .unwrap();
            let hashes: Vec<_> = registry
                .iter()
                .map(|plugin| {
                    let key = format!("opi/{}/hash/{height:010}", plugin.info().id);
                    store.query_json(key.as_bytes()).unwrap()
                })
                .collect();
            let fingerprint = json!({"inscriptions":stats.inscriptions,"events":stats.protocol_events,"hashes":hashes});
            if let Some(expected) = reference.get(&height) {
                assert_eq!(&fingerprint, expected);
            } else {
                reference.insert(height, fingerprint);
            }
            println!("PROFILE_BLOCK {}", serde_json::to_string(&profile).unwrap());
            profiles.push(profile);
        }
        println!(
            "PROFILE_RUN {}",
            json!({"warmup":run==0,"mode":format!("{mode:?}"),"batch":batch,"blocks":blocks,"seconds":started.elapsed().as_secs_f64(),"received_bytes":core.received_bytes()-bytes,"lookups":core.lookup_stats(),"profiles":profiles})
        );
        for _ in 0..blocks {
            store.rollback_tip().unwrap();
        }
        assert_eq!(store.tip().unwrap().unwrap().hash, original.hash);
    }
}

#[tokio::test]
#[ignore = "requires Linux and an explicitly configured read-only Core RPC endpoint"]
#[allow(clippy::assertions_on_constants)] // Keep an opt-in runtime guard on non-Linux builds.
async fn compare_live_input_values() {
    assert!(cfg!(target_os = "linux"));
    let start: u32 = std::env::var("RPC_PROFILE_START")
        .expect("RPC_PROFILE_START")
        .parse()
        .unwrap();
    let count: u32 = std::env::var("RPC_PROFILE_BLOCKS")
        .unwrap_or_else(|_| "2".into())
        .parse()
        .unwrap();
    assert!((1..=16).contains(&count));
    let mut expected = BTreeMap::new();
    for (mode, batch) in [
        (PrevoutMode::Transactions, 1),
        (PrevoutMode::Transactions, 8),
        (PrevoutMode::Auto, 8),
        (PrevoutMode::Auto, 8),
        (PrevoutMode::Transactions, 8),
        (PrevoutMode::Transactions, 1),
    ] {
        let mut args = Args::parse_from(["profile"]);
        args.prevout_mode = mode;
        args.prevout_batch_size = batch;
        let mut core = Core::new(&args).unwrap();
        core.initialize().await.unwrap();
        let started = Instant::now();
        for height in start..start + count {
            let block = core
                .fetch(height, core.hash(height).await.unwrap())
                .await
                .unwrap();
            let requested: Vec<_> = block
                .decoded
                .block
                .txdata
                .iter()
                .skip(1)
                .flat_map(|tx| tx.input.iter().map(|input| input.previous_output))
                .collect();
            let mut values = InputValues::new();
            core.resolve_inputs(
                &block.decoded.block,
                &mut values,
                &requested,
                args.prevout_concurrency as usize,
            )
            .await
            .unwrap();
            let checked: BTreeMap<_, _> = requested
                .iter()
                .map(|outpoint| (outpoint.to_string(), values[outpoint]))
                .collect();
            if let Some(reference) = expected.get(&height) {
                assert_eq!(&checked, reference);
            } else {
                expected.insert(height, checked);
            }
        }
        println!(
            "PROFILE_INPUTS {}",
            json!({"chain":format!("{:?}",args.chain),"mode":format!("{mode:?}"),"batch":batch,"blocks":count,"seconds":started.elapsed().as_secs_f64(),"lookups":core.lookup_stats()})
        );
    }
}
