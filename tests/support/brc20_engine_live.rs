//! Real embedded engine with synthetic local Core RPC.
use super::*;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    time::{Duration, Instant},
};

fn bitcoin_stub() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            serve_bitcoin(stream).unwrap();
        }
    });
    port
}
fn serve_bitcoin(mut stream: TcpStream) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let line = line.trim().to_ascii_lowercase();
        if line.is_empty() {
            break;
        }
        if let Some(value) = line.strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes)?;
    let request: Value = serde_json::from_slice(&bytes).unwrap();
    let result = match request["method"].as_str().unwrap() {
        "getblockchaininfo" => {
            json!({"chain":"main","blocks":0,"headers":0,"bestblockhash":"0".repeat(64),"difficulty":1.0,"mediantime":0,
            "verificationprogress":1.0,"initialblockdownload":false,"chainwork":"0".repeat(64),"size_on_disk":0,"pruned":false,"warnings":""})
        }
        "getnetworkinfo" => {
            json!({"version":290000,"subversion":"/test/","protocolversion":70016,"localservices":"0000000000000409","localrelay":true,"timeoffset":0,
            "networkactive":true,"connections":0,"connections_in":0,"connections_out":0,"networks":[],"relayfee":0.00001,"incrementalfee":0.00001,"localaddresses":[],"warnings":""})
        }
        method => panic!("unexpected synthetic Core method {method}"),
    };
    let body = json!({"id":request["id"],"result":result,"error":null}).to_string();
    write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body)
}

#[test]
#[cfg_attr(
    not(all(target_os = "linux", feature = "brc20-execution")),
    ignore = "requires bundled Linux BRC-20 execution"
)]
fn pinned_engine_executes_native_six_byte_deposit_withdrawal_and_reorg() {
    use clap::Parser;
    let dir = tempfile::tempdir().unwrap();
    let core = bitcoin_stub();
    let execution_runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let mut args = ord_metaprotocols::config::Args::try_parse_from(["test"]).unwrap();
    args.data_dir = dir.path().to_path_buf();
    args.rpc_url = Some(format!("http://127.0.0.1:{core}"));
    args.rpc_user = Some("test".into());
    args.rpc_password = Some("test".into());
    let rpc = {
        let _guard = execution_runtime.enter();
        ord_metaprotocols::plugins::brc20::runtime::open(&args).unwrap()
    };
    assert_eq!(
        rpc.call("eth_chainId", json!([])).unwrap(),
        json!("0x4252433230")
    );
    let registry = Registry::with_plugins(vec![
        Box::new(
            ord_metaprotocols::plugins::tokens::TokenProtocol::with_engine(Arc::new(Engine::new(
                rpc.clone(),
            ))),
        ),
        Box::new(ord_metaprotocols::plugins::names::NameProtocol::with_native_sns().unwrap()),
    ])
    .unwrap();
    let mut manifest = Manifest::new(Network::Mainnet, &registry);
    manifest.start_height = ACTIVATION - 3;
    let store =
        Store::open_packed(&dir.path().join("index.redb"), manifest, Some(106), 16).unwrap();
    store
        .set_anchor(Some(Anchor {
            height: ACTIVATION - 4,
            hash: "anchor".into(),
        }))
        .unwrap();
    let mut material = b"Ab-c12".to_vec();
    material.extend([0x12, 0x34]);
    material.extend(hex::decode(owner(1).script).unwrap());
    use bitcoin::hashes::{sha256d, Hash};
    let commitment = hex::encode(sha256d::Hash::hash(&material).to_byte_array());
    let predeploy = program(
        1,
        &json!({"p":"brc-20","op":"predeploy","hash":commitment}).to_string(),
    );
    let mut deploy = program(
        2,
        r#"{"p":"brc-20","op":"deploy","tick":"Ab-c12","salt":"1234","max":"100","dec":"0"}"#,
    );
    deploy.parent_id = Some(predeploy.inscription.id.clone());
    let mint = program(
        3,
        r#"{"p":"brc-20","op":"mint","tick":"ab-c12","amt":"100"}"#,
    );
    let transfer = program(
        4,
        r#"{"p":"brc-20","op":"transfer","tick":"ab-c12","amt":"40"}"#,
    );
    let withdrawal = program(
        5,
        r#"{"p":"brc20-module","module":"BRC20PROG","op":"withdraw","tick":"ab-c12","amt":"25"}"#,
    );
    let contract = program(
        6,
        r#"{"p":"brc20-prog","op":"deploy","d":"0x6001600c60003960016000f300"}"#,
    );
    let apply = |height, events: Vec<InscriptionEvent>| -> BlockRef {
        let previous = store
            .tip()
            .unwrap()
            .map(|t| t.hash)
            .unwrap_or_else(|| "anchor".into());
        let b = reference(height, &previous, 0);
        registry.prepare_block(&store, &b).unwrap();
        store
            .commit(b.clone(), |state| {
                registry.begin_block(&b, state)?;
                for event in &events {
                    registry.apply(&b, event, state)?;
                }
                registry.end_block(&b, state)?;
                Ok(BlockStats::default())
            })
            .unwrap();
        registry.committed_block(&store, &b).unwrap();
        b
    };
    apply(ACTIVATION - 3, vec![predeploy, program(100, "Alice.SATS")]);
    let sns_before = store
        .query_json(b"plugin/bns/name/alice.sats")
        .unwrap()
        .unwrap();
    apply(ACTIVATION - 2, vec![]);
    apply(ACTIVATION - 1, vec![]);
    apply(
        ACTIVATION,
        vec![deploy, mint, transfer.clone(), contract.clone()],
    );
    apply(
        ACTIVATION + 1,
        vec![
            spend(&transfer, module()),
            spend(&contract, module()),
            withdrawal.clone(),
        ],
    );
    let receipt = rpc
        .call(
            "brc20_getTxReceiptByInscriptionId",
            json!([contract.inscription.id]),
        )
        .unwrap();
    assert_eq!(receipt["status"], "0x1");
    let raw_address = receipt["contractAddress"]
        .as_str()
        .unwrap()
        .trim_start_matches("0x");
    assert_eq!(
        rpc.call("brc20_nativeContractAddress", json!([raw_address]))
            .unwrap(),
        json!(format!("0x{}", raw_address.to_ascii_lowercase()))
    );
    assert_eq!(
        rpc.call("brc20_nativeContractAddress", json!(["invalid"]))
            .unwrap(),
        Value::Null
    );
    let call = program(
        7,
        &json!({"p":"brc20-prog","op":"call","c":raw_address,"d":"0x"}).to_string(),
    );
    assert_eq!(
        rpc.call("brc20_balance", json!([owner(1).script, "ab-c12"]))
            .unwrap(),
        json!(format!("0x{:x}", 40u128 * 10u128.pow(18)))
    );
    let checkpoint = apply(
        ACTIVATION + 2,
        vec![spend(&withdrawal, owner(2)), call.clone()],
    );
    let target = format!("plugin/brc20/balance/ab-c12/{}", owner(2).script);
    assert_eq!(
        store.query_json(target.as_bytes()).unwrap().unwrap()["available"],
        "25"
    );
    let traces = store
        .query_json(format!("opi/brc20/trace/{:010}", ACTIVATION + 1).as_bytes())
        .unwrap()
        .unwrap();
    assert_ne!(
        traces["block_trace_hash"],
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    registry.rollback_tip(&store).unwrap();
    assert_eq!(
        apply(
            ACTIVATION + 2,
            vec![spend(&withdrawal, owner(2)), call.clone()]
        ),
        checkpoint
    );
    let committed = apply(ACTIVATION + 3, vec![spend(&call, module())]);
    assert_eq!(
        rpc.call(
            "brc20_getTxReceiptByInscriptionId",
            json!([call.inscription.id])
        )
        .unwrap()["status"],
        "0x1"
    );
    registry.reconcile_engines(&store).unwrap();
    // Simulate losing the native transaction after the engine durably committed.
    let interrupted = reference(ACTIVATION + 4, &committed.hash, 0);
    let interrupted_withdrawal = program(
        8,
        r#"{"p":"brc20-module","module":"BRC20PROG","op":"withdraw","tick":"ab-c12","amt":"5"}"#,
    );
    registry.prepare_block(&store, &interrupted).unwrap();
    assert!(store
        .commit(interrupted.clone(), |state| {
            registry.apply(&interrupted, &interrupted_withdrawal, state)?;
            registry.apply(
                &interrupted,
                &spend(&interrupted_withdrawal, owner(2)),
                state,
            )?;
            registry.end_block(&interrupted, state)?;
            bail!("injected failure after the real engine commit")
        })
        .is_err());
    rpc.call("brc20_clearCaches", json!([])).unwrap();
    registry.reconcile_engines(&store).unwrap();
    assert_eq!(store.tip().unwrap().unwrap(), committed);
    assert_eq!(
        store.query_json(target.as_bytes()).unwrap().unwrap()["available"],
        "25"
    );
    assert_eq!(
        rpc.call("brc20_balance", json!([owner(1).script, "ab-c12"]))
            .unwrap(),
        json!(format!("0x{:x}", 15u128 * 10u128.pow(18)))
    );
    store.configure_catchup(10, 256).unwrap();
    store.set_catchup(true);
    let started = Instant::now();
    for height in ACTIVATION + 4..=ACTIVATION + 113 {
        let note = program(
            (height - ACTIVATION + 97) as u8,
            &json!({"p":"brc20-prog","op":"call","c":raw_address,"d":"0x"}).to_string(),
        );
        apply(height, vec![note.clone(), spend(&note, module())]);
    }
    registry
        .plugin("brc20")
        .unwrap()
        .engine()
        .unwrap()
        .flush(&store)
        .unwrap();
    store.flush().unwrap();
    let elapsed = started.elapsed().as_secs_f64();
    println!(
        "NATIVE_PERF {}",
        json!({"mode":"embedded-batched","blocks":110,"seconds":elapsed,"blocks_per_second":110.0/elapsed,"hash":store.snapshot_hash().unwrap()})
    );
    store.set_catchup(false);
    for _ in 0..106 {
        registry.rollback_tip(&store).unwrap();
    }
    assert_eq!(store.tip().unwrap().unwrap().height, ACTIVATION + 7);
    assert!(registry.rollback_tip(&store).is_err());
    registry.reconcile_engines(&store).unwrap();
    // Rewind only the engine to the protocol's preactivation checkpoint, then
    // recover it using native event rows and their already committed trace hashes.
    let before = serde_json::to_value(
        store
            .state_hashes(&registry, Some("brc20"), None, None)
            .unwrap(),
    )
    .unwrap();
    rpc.call("brc20_reorg", json!([ACTIVATION - 1])).unwrap();
    let engine = registry.plugin("brc20").unwrap().engine().unwrap();
    assert_eq!(engine.rebuild_from_native(&store).unwrap(), 8);
    assert_eq!(
        serde_json::to_value(
            store
                .state_hashes(&registry, Some("brc20"), None, None)
                .unwrap()
        )
        .unwrap(),
        before
    );
    registry.reconcile_engines(&store).unwrap();
    assert_eq!(
        store
            .query_json(b"plugin/bns/name/alice.sats")
            .unwrap()
            .unwrap(),
        sns_before
    );
    // Exercise the REST adapter against the actual embedded engine,
    // after its history has been rebuilt from committed native events.
    let store = Arc::new(store);
    let before_queries = store.snapshot_hash().unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use tower::ServiceExt;
        let app = ord_metaprotocols::api::router(ord_metaprotocols::api::AppState {
            store: store.clone(),
            registry: Arc::new(registry),
            runtime: Arc::new(std::sync::RwLock::new(
                ord_metaprotocols::indexer::RuntimeStatus {
                    phase: "tip".into(),
                    ..Default::default()
                },
            )),
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/v1/brc20/ticker?ticker=AB-C12")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let code = response.status();
            let value: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap())
                    .unwrap();
            if code == 503
                && value["error"]
                    .as_str()
                    .is_some_and(|s| s.contains("preparing"))
            {
                assert!(
                    Instant::now() < deadline,
                    "real query preparation timed out"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
            assert_eq!(code, 200, "{value}");
            assert_eq!(value["result"]["original_tick"], "Ab-c12");
            assert_eq!(value["result"]["prog_holders"], 1);
            break;
        }
        let address = ord_metaprotocols::chain::address(
            &ord_metaprotocols::chain::script_from_hex(&owner(1).script).unwrap(),
            store.manifest.params(),
        )
        .unwrap();
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/v1/brc20/address/balances?address={address}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let value: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap())
                .unwrap();
        assert_eq!(
            value["result"]["balances"][0]["prog_balance"],
            "15000000000000000000"
        );
    });
    assert_eq!(store.snapshot_hash().unwrap(), before_queries);
}
