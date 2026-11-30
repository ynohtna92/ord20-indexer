use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use ord_metaprotocols::{
    config::{Chain, Network, ProtocolProfile},
    indexer::RuntimeStatus,
    plugins::brc20::execution::{Engine, Rpc},
    plugins::Registry,
    store::{Manifest, Store},
};
use serde_json::Value;
use std::sync::{Arc, RwLock};
use tower::ServiceExt;
struct NoRpc;
impl Rpc for NoRpc {
    fn call(&self, _: &str, _: Value) -> anyhow::Result<Value> {
        anyhow::bail!("metadata must not contact Core or engine")
    }
}

#[tokio::test]
async fn wire_version_matches_native_opi_and_does_not_claim_classic_compatibility() {
    for native in [true, false] {
        let directory = tempfile::tempdir().unwrap();
        let registry = Arc::new(if native {
            Registry::with_bitcoin_native(Arc::new(Engine::new(Arc::new(NoRpc)))).unwrap()
        } else {
            Registry::with_profile(
                Chain::Bitcoin,
                Network::Mainnet,
                &[],
                ProtocolProfile::Standard,
            )
            .unwrap()
        });
        let store = Arc::new(
            Store::open_packed(
                &directory.path().join("index.redb"),
                Manifest::new(Network::Mainnet, &registry),
                Some(106),
                16,
            )
            .unwrap(),
        );
        let before = store.snapshot_hash().unwrap();
        let app = ord_metaprotocols::api::router(ord_metaprotocols::api::AppState {
            store: store.clone(),
            registry,
            runtime: Arc::new(RwLock::new(RuntimeStatus {
                phase: "indexing".into(),
                ..Default::default()
            })),
        });
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/brc20/db_version")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), if native { 200 } else { 501 });
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        if native {
            assert_eq!(bytes.as_ref(), b"7");
        } else {
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(body["result"].is_null());
            assert!(body["error"].as_str().unwrap().contains("not declared"));
        }
        assert_eq!(store.snapshot_hash().unwrap(), before);
    }
}
