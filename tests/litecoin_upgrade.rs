use ord_metaprotocols::{
    config::{Chain, Network, ProtocolProfile},
    plugins::Registry,
    store::{Manifest, Store},
};
#[test]
fn current_litecoin_rules_match_the_existing_production_manifest_without_replay() {
    let registry = Registry::with_profile(
        Chain::Litecoin,
        Network::Mainnet,
        &[],
        ProtocolProfile::Standard,
    )
    .unwrap();
    let expected: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/litecoin-production-manifest.json")).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("index.redb");
    let store = Store::open_packed(
        &path,
        Manifest::new(Network::Mainnet, &registry),
        Some(26),
        16,
    )
    .unwrap();
    assert_eq!(serde_json::to_value(&store.manifest).unwrap(), expected);
    drop(store);
    let reopened = Store::open_packed(
        &path,
        Manifest::new(Network::Mainnet, &registry),
        Some(26),
        16,
    )
    .unwrap();
    assert_eq!(serde_json::to_value(&reopened.manifest).unwrap(), expected);
}
