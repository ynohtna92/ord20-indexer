use axum::{routing::get, Json, Router};
use ord_metaprotocols::progress::{ProgressState, ProgressTracker};
use serde_json::json;
use std::{process::Command, time::Instant};

#[tokio::test]
async fn monitor_reads_live_api_without_opening_database_or_requiring_rpc_configuration() {
    let directory = tempfile::tempdir().unwrap();
    let forbidden_database = directory.path().join("must-not-be-created");
    let mut tracker = ProgressTracker::default();
    tracker.sample(Instant::now(), Some(149), Some(199));
    let mut progress = tracker.snapshot(ProgressState {
        indexed_block_timestamp: Some(1_704_340_143),
        start_height: 100,
        indexed_height: Some(149),
        source_tip: Some(199),
        phase: "indexing",
        source_online: true,
    });
    progress.initial_sync = Some(ord_metaprotocols::sync_time::InitialSync {
        started_at_unix_seconds: 1_700_000_000,
        completed_at_unix_seconds: None,
        elapsed_seconds: 90_061,
        complete: false,
        full_history: false,
        observed_from_height: 100,
        completion_checkpoint: None,
    });
    let response = json!({"runtime":{"phase":"indexing","last_error":null},"progress":progress});
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/status",
        get(move || {
            let response = response.clone();
            async move { Json(response) }
        }),
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let working = directory.path().to_path_buf();
    let database = forbidden_database.clone();
    let result = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_ord-metaprotocols"))
            .args(["monitor", "--url", &format!("http://{address}"), "--once"])
            .current_dir(working)
            .env("DATA_DIR", database)
            .env("RPC_USER", "unused-invalid-rpc-configuration")
            .env_remove("RPC_PASSWORD")
            .env_remove("RPC_COOKIE_FILE")
            .env("PLUGINS", "unused-invalid-plugin")
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let output = String::from_utf8(result.stdout).unwrap();
    assert!(output.contains("Height: 149/199"));
    assert!(output.contains("Replay: 50.00%"));
    assert!(output.contains("Download:"));
    assert!(output.contains("Elapsed:"));
    assert!(output.contains("ETA:"));
    assert!(output.contains("Initial sync: 1d 01:01:01 (in progress; observed from height 100)"));
    assert!(
        output.contains("Last block: 2024-01-04T03:49:03Z"),
        "{output}"
    );
    assert!(!forbidden_database.exists());
    server.abort();
}

#[test]
fn local_status_and_query_never_create_an_empty_database_at_the_wrong_path() {
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("missing-index");
    for command in [
        vec!["status"],
        vec!["query", "brc20", "token/test"],
        vec!["state-hashes"],
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_ord-metaprotocols"))
            .args(command)
            .arg("--data-dir")
            .arg(&missing)
            .current_dir(directory.path())
            .env_remove("RPC_USER")
            .env_remove("RPC_PASSWORD")
            .env_remove("RPC_COOKIE_FILE")
            .env_remove("PLUGINS")
            .env_remove("CHAIN")
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("never create an index"));
        assert!(!missing.exists());
    }
}
