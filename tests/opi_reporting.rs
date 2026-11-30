use clap::Parser;
use ord_metaprotocols::config::{Args, Chain};

fn native() -> Args {
    Args::try_parse_from([
        "test",
        "--bitcoin-native",
        "--protocol-profile",
        "standard",
        "--brc20-engine-url",
        "http://127.0.0.1:18546",
        "--brc20-engine-user",
        "test",
        "--brc20-engine-password",
        "test-only",
    ])
    .unwrap()
}

#[test]
fn reporting_is_explicit_opt_in_and_requires_the_native_run_profile() {
    assert!(!Args::try_parse_from(["test"]).unwrap().opi_reporting);
    assert!(
        !Args::try_parse_from(["test", "--opi-reporting=false"])
            .unwrap()
            .opi_reporting
    );
    assert!(
        Args::try_parse_from(["test", "--opi-reporting"])
            .unwrap()
            .opi_reporting
    );
    assert!(
        Args::try_parse_from(["test", "--opi-reporting", "run"])
            .unwrap()
            .opi_reporting
    );
    let mut args = native();
    args.opi_reporting = true;
    assert!(args.validate().is_ok());
    args.bitcoin_native = false;
    assert!(args.validate().is_err());
    args = native();
    args.opi_reporting = true;
    args.chain = Chain::Litecoin;
    assert!(args.validate().is_err());
    args = native();
    args.opi_reporting = true;
    args.opi_report_name = " ".into();
    assert!(args.validate().is_err());
    args = native();
    args.opi_reporting = true;
    args.opi_report_url = "https://user:secret@example.com/report".into();
    assert!(args.validate().is_err());
    args = native();
    args.opi_reporting = true;
    args.command = Some(ord_metaprotocols::config::Command::Status);
    assert!(args.validate().is_err());
}

mod reports {
    use axum::{extract::State, http::StatusCode, routing::post, Json, Router};
    use ord_metaprotocols::{
        config::Network,
        indexer::RuntimeStatus,
        opi_report::Reporter,
        plugins::brc20::execution::{Engine, Rpc},
        plugins::Registry,
        store::{Manifest, Store},
        types::{Anchor, BlockRef},
    };
    use serde_json::{json, Value};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, RwLock,
    };
    struct NoRpc;
    impl Rpc for NoRpc {
        fn call(&self, _: &str, _: Value) -> anyhow::Result<Value> {
            anyhow::bail!("test must not contact Core or engine")
        }
    }
    #[derive(Clone, Default)]
    struct Receiver {
        fail: Arc<AtomicBool>,
        bodies: Arc<Mutex<Vec<Value>>>,
        user_agents: Arc<Mutex<Vec<String>>>,
    }
    async fn receive(
        State(state): State<Receiver>,
        headers: axum::http::HeaderMap,
        Json(body): Json<Value>,
    ) -> StatusCode {
        state
            .user_agents
            .lock()
            .unwrap()
            .push(headers["user-agent"].to_str().unwrap().into());
        state.bodies.lock().unwrap().push(body);
        if state.fail.load(Ordering::SeqCst) {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::OK
        }
    }
    fn store(dir: &tempfile::TempDir) -> Arc<Store> {
        let registry =
            Registry::with_bitcoin_native(Arc::new(Engine::new(Arc::new(NoRpc)))).unwrap();
        let store = Store::open_packed(
            &dir.path().join("index.redb"),
            Manifest::new(Network::Mainnet, &registry),
            Some(106),
            16,
        )
        .unwrap();
        store
            .set_anchor(Some(Anchor {
                height: 767429,
                hash: "00".repeat(32),
            }))
            .unwrap();
        Arc::new(store)
    }
    fn commit(store: &Store, hash: &str) {
        let block = BlockRef {
            height: 767430,
            hash: hash.into(),
            previous_hash: "00".repeat(32),
            timestamp: 123456,
        };
        store.commit(block, |state| {
            state.put_bytes(b"opi/brc20/trace/0000767430", &serde_json::to_vec(&json!({"block_trace_hash":"33".repeat(32),"cumulative_trace_hash":"44".repeat(32)}))?)?;
            Ok(Default::default())
        }).unwrap();
    }
    #[tokio::test]
    async fn reports_match_committed_snapshots_retry_failures_and_replace_reorged_checkpoints() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let receiver = Receiver::default();
        let app = Router::new()
            .route("/report", post(receive))
            .with_state(receiver.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        commit(&store, &"aa".repeat(32));
        let runtime = Arc::new(RwLock::new(RuntimeStatus::default()));
        let mut reporter = Reporter::new(&format!("http://{address}/report"), "test node").unwrap();
        assert_eq!(
            reporter
                .report_once(store.clone(), runtime.clone())
                .await
                .unwrap(),
            0
        );
        {
            let mut r = runtime.write().unwrap();
            r.phase = "tip".into();
            r.source_online = true;
            r.source_tip = Some(767431);
        }
        assert_eq!(
            reporter
                .report_once(store.clone(), runtime.clone())
                .await
                .unwrap(),
            0
        );
        runtime.write().unwrap().source_tip = Some(767430);
        let before = store.snapshot_hash().unwrap();
        receiver.fail.store(true, Ordering::SeqCst);
        assert!(reporter
            .report_once(store.clone(), runtime.clone())
            .await
            .is_err());
        assert_eq!(receiver.bodies.lock().unwrap().len(), 3);
        receiver.fail.store(false, Ordering::SeqCst);
        assert_eq!(
            reporter
                .report_once(store.clone(), runtime.clone())
                .await
                .unwrap(),
            3
        );
        assert_eq!(
            reporter
                .report_once(store.clone(), runtime.clone())
                .await
                .unwrap(),
            0
        );
        assert_eq!(store.snapshot_hash().unwrap(), before);
        {
            let bodies = receiver.bodies.lock().unwrap();
            for (body, kind, version) in [
                (&bodies[3], "brc20", 7),
                (&bodies[4], "sns", 5),
                (&bodies[5], "bitmap", 4),
            ] {
                assert_eq!(body["name"], "test node");
                assert_eq!(body["type"], kind);
                assert_eq!(body["db_version"], version);
                assert_eq!(body["block_height"], 767430);
                assert_eq!(body["block_hash"], "aa".repeat(32));
                assert_eq!(
                    body["block_event_hash"],
                    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
                );
                assert_eq!(
                    body["cumulative_event_hash"],
                    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
                );
                assert_eq!(
                    body["version"],
                    format!("ord-metaprotocols-{kind} v{}", env!("CARGO_PKG_VERSION"))
                );
            }
            assert_eq!(bodies[3]["event_hash_version"], 3);
            assert_eq!(bodies[3]["block_trace_hash"], "33".repeat(32));
            assert_eq!(bodies[3]["cumulative_trace_hash"], "44".repeat(32));
            assert!(bodies[4].get("block_trace_hash").is_none());
            for (body, agent) in bodies
                .iter()
                .zip(receiver.user_agents.lock().unwrap().iter())
            {
                assert_eq!(body["version"].as_str().unwrap(), agent);
            }
        }
        store.rollback_tip().unwrap();
        commit(&store, &"bb".repeat(32));
        assert_eq!(
            reporter
                .report_once(store.clone(), runtime.clone())
                .await
                .unwrap(),
            3
        );
        assert_eq!(
            receiver.bodies.lock().unwrap()[6]["block_hash"],
            "bb".repeat(32)
        );
        runtime.write().unwrap().last_error = Some("paused".into());
        assert_eq!(reporter.report_once(store, runtime).await.unwrap(), 0);
        server.abort();
    }
}
