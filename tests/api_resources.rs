use axum::{body::Body, http::Request};
use ord_metaprotocols::{
    api::{self, AppState},
    config::{Chain, Network, ProtocolProfile},
    indexer::RuntimeStatus,
    plugins::Registry,
    store::{Manifest, Store},
};
use std::sync::{Arc, RwLock};
use tower::ServiceExt;

#[tokio::test]
async fn removed_application_routes_have_no_compatibility_aliases() {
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
    let store = Arc::new(
        Store::open_packed(
            &directory.path().join("index.redb"),
            Manifest::new(Network::Regtest, &registry),
            None,
            16,
        )
        .unwrap(),
    );
    let app = api::router(AppState {
        store,
        registry,
        runtime: Arc::new(RwLock::new(RuntimeStatus {
            phase: "tip".into(),
            ..Default::default()
        })),
    });
    for suffix in [
        "market/tokens",
        "market/token",
        "market/holders",
        "market/balances",
        "market/notes",
        "market/transaction",
        "ticker/holder_balances",
        "wallet/token_balances",
        "wallet/transfer_notes",
        "wallet/balances",
        "inscription/by_transaction",
        "tokens",
        "tokens/test",
        "balances/test/owner",
        "history",
        "activity",
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/v1/brc20/{suffix}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 404, "removed route: {suffix}");
    }
}
