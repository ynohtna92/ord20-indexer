mod common;
use common::{event, owner, reference};
use ord_metaprotocols::{
    config::{Chain, Network, ProtocolProfile},
    plugins::brc20::execution::{Engine, Rpc},
    plugins::{
        names::{NameProtocol, NameRule, SnsV3Rule},
        sns::{self, Registration},
        Registry,
    },
    store::{Manifest, Store},
    types::{BlockStats, Location},
};
use serde_json::{json, Value};
use std::sync::Arc;

fn spec() -> Value {
    serde_json::from_str(include_str!("fixtures/sns-v3-spec-vectors.json")).unwrap()
}
fn canonical(value: &sns::json5::Value) -> Value {
    use sns::json5::Value as J;
    fn text(cps: &[u32]) -> Value {
        cps.iter()
            .map(|&cp| char::from_u32(cp))
            .collect::<Option<String>>()
            .map(Value::String)
            .unwrap_or_else(|| json!({"cps":cps}))
    }
    match value {
        J::Null => Value::Null,
        J::Bool(b) => json!(b),
        J::Number => json!({"num":true}),
        J::Str(cps) => text(cps),
        J::List(values) => json!(values.iter().map(canonical).collect::<Vec<_>>()),
        J::Object(pairs) => {
            json!({"dict":pairs.iter().map(|(k,v)|json!([text(k),canonical(v)])).collect::<Vec<_>>()})
        }
    }
}
fn depth(value: &sns::json5::Value) -> usize {
    use sns::json5::Value as J;
    match value {
        J::List(items) => 1 + items.iter().map(depth).max().unwrap_or(0),
        J::Object(items) => 1 + items.iter().map(|(_, v)| depth(v)).max().unwrap_or(0),
        _ => 0,
    }
}

#[test]
fn all_675_pinned_oracle_cases_match_parsing_and_registration() {
    let spec = spec();
    assert_eq!(spec["unicode"], "17.0.0");
    assert_eq!(spec["json5"], "0.12.0");
    assert_eq!(spec["nesting_limit"], sns::json5::NESTING_LIMIT);
    let vectors = spec["vectors"].as_array().unwrap();
    assert_eq!(vectors.len(), 675);
    for (index, vector) in vectors.iter().enumerate() {
        let bytes = hex::decode(vector["content_hex"].as_str().unwrap()).unwrap();
        let expected = &vector["outcome"];
        let expected = if expected.is_null() {
            None
        } else if let Some(name) = expected["name"].as_str() {
            Some(Registration::Name(name.into()))
        } else {
            Some(Registration::Namespace(
                expected["namespace"].as_str().unwrap().into(),
            ))
        };
        assert_eq!(sns::parse(&bytes), expected, "registration vector {index}");
        let Ok(text) = std::str::from_utf8(&bytes) else {
            assert_eq!(vector["json5"], "not utf-8");
            continue;
        };
        let parsed = sns::json5::parse(text);
        match vector["json5"].as_str() {
            Some("error") => assert!(parsed.is_none(), "JSON5 vector {index}"),
            Some("deep") => assert!(depth(&parsed.unwrap()) > 20),
            _ => assert_eq!(
                canonical(&parsed.unwrap()),
                vector["json5"],
                "JSON5 vector {index}"
            ),
        }
    }
}

#[test]
fn unicode_17_and_blessed_mime_selection_match_the_pinned_oracle() {
    let spec = spec();
    for row in spec["lower"].as_array().unwrap() {
        assert_eq!(
            sns::unicode::to_lowercase(row["s"].as_str().unwrap()),
            row["lower"].as_str().unwrap()
        );
    }
    let whitespace: Vec<u32> = spec["white_space"]
        .as_array()
        .unwrap()
        .iter()
        .map(|cp| cp.as_u64().unwrap() as u32)
        .collect();
    for cp in 0..=0x10ffff {
        assert_eq!(
            sns::unicode::is_white_space(cp),
            whitespace.contains(&cp),
            "U+{cp:X}"
        );
    }
    for row in spec["inscriptions"].as_array().unwrap() {
        let mut e = event(1, Some("alice.sats"), Some(owner(1)));
        e.inscription.number = row["number"].as_i64().unwrap();
        e.content_type = Some(
            String::from_utf8(hex::decode(row["content_type_hex"].as_str().unwrap()).unwrap())
                .unwrap(),
        );
        let accepted = SnsV3Rule.eligible(&e) && SnsV3Rule.registration(&e, 0, ".btc").is_some();
        assert_eq!(accepted, row["accepted"].as_bool().unwrap(), "{row}");
    }
}

struct NoRpc;
impl Rpc for NoRpc {
    fn call(&self, method: &str, _params: Value) -> anyhow::Result<Value> {
        anyhow::bail!("unexpected RPC {method}")
    }
}
fn native(sns: bool) -> Registry {
    let mut plugins: Vec<Box<dyn ord_metaprotocols::plugins::ProtocolPlugin>> = vec![Box::new(
        ord_metaprotocols::plugins::tokens::TokenProtocol::with_engine(Arc::new(Engine::new(
            Arc::new(NoRpc),
        ))),
    )];
    if sns {
        plugins.push(Box::new(NameProtocol::with_native_sns().unwrap()));
    }
    Registry::with_plugins(plugins).unwrap()
}
fn database(dir: &tempfile::TempDir, registry: &Registry) -> Store {
    let mut manifest = Manifest::new(Network::Mainnet, registry);
    manifest.start_height = 0;
    Store::open_packed(&dir.path().join("index.redb"), manifest, Some(4), 16).unwrap()
}
fn hash(store: &Store, plugin: &str, height: u32) -> Value {
    store
        .query_json(format!("opi/{plugin}/hash/{height:010}").as_bytes())
        .unwrap()
        .unwrap()
}

#[test]
fn shared_replay_preserves_brc_hashes_and_isolates_sns_undo_and_duplicates() {
    let only = native(false);
    let shared = native(true);
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let sa = database(&a, &only);
    let sb = database(&b, &shared);
    let mut b0 = reference(0, "", 0);
    b0.hash = Chain::Bitcoin.params(Network::Mainnet).genesis();
    let mut events = vec![
        event(
            1,
            Some(r#"{"p":"brc-20","op":"deploy","tick":"TEST","max":"100","dec":"0"}"#),
            Some(owner(1)),
        ),
        event(2, Some("ALICE.SATS"), Some(owner(1))),
        event(3, Some("alice.sats"), Some(owner(2))),
        event(4, Some(".sats"), Some(owner(1))),
        event(5, Some("1.5"), Some(owner(1))),
        event(6, Some("{p:'sns',op:'ns',ns:' sats'}"), Some(owner(1))),
        event(7, Some("{p:'sns',op:'ns',ns:'DEMO'}"), Some(owner(1))),
        event(8, Some("unbound.sats"), None),
    ];
    events.last_mut().unwrap().inscription.location = Location::Unbound;
    for (store, registry) in [(&sa, &only), (&sb, &shared)] {
        store
            .commit(b0.clone(), |state| {
                for event in &events {
                    registry.apply(&b0, event, state)?;
                }
                Ok(BlockStats::default())
            })
            .unwrap();
    }
    assert_eq!(hash(&sa, "brc20", 0), hash(&sb, "brc20", 0));
    assert_eq!(hash(&sb, "bns", 0)["event_count"], 3);
    let alice = sb
        .query_json(b"plugin/bns/name/alice.sats")
        .unwrap()
        .unwrap();
    assert_eq!(alice["inscription"]["id"], events[1].inscription.id);
    for key in [
        b"plugin/bns/name/.sats".as_slice(),
        b"plugin/bns/name/1.5",
        b"opi/bns/namespace/ sats",
    ] {
        assert!(sb.query_json(key).unwrap().is_none());
    }
    let before = sb
        .state_hashes(&shared, None, None, None)
        .unwrap()
        .state_hash;
    let b1 = reference(1, &b0.hash, 0);
    let mut moved = event(2, None, Some(owner(2)));
    moved.inscription.number = 2;
    sb.commit(b1.clone(), |state| {
        shared.apply(&b1, &moved, state)?;
        shared.apply(&b1, &event(9, Some("fresh.sats"), Some(owner(1))), state)?;
        Ok(BlockStats::default())
    })
    .unwrap();
    assert_eq!(
        hash(&sb, "bns", 1)["event_count"],
        1,
        "ownership movements are not registration events"
    );
    sb.rollback_tip().unwrap();
    assert_eq!(
        sb.query_json(b"plugin/bns/name/alice.sats")
            .unwrap()
            .unwrap(),
        alice
    );
    assert!(sb
        .query_json(b"plugin/bns/name/fresh.sats")
        .unwrap()
        .is_none());
    assert_eq!(
        sb.state_hashes(&shared, None, None, None)
            .unwrap()
            .state_hash,
        before
    );
    drop(sb);
    let mut wrong = Manifest::new(Network::Mainnet, &only);
    wrong.start_height = 0;
    assert!(Store::open_packed(&b.path().join("index.redb"), wrong, Some(4), 16).is_err());
}

#[test]
fn corrected_sns_cannot_open_classic_manifest_and_classic_rules_are_unchanged() {
    let classic = Registry::with_profile(
        Chain::Bitcoin,
        Network::Mainnet,
        &["bns".into()],
        ProtocolProfile::Standard,
    )
    .unwrap();
    let corrected =
        Registry::with_plugins(vec![Box::new(NameProtocol::with_native_sns().unwrap())]).unwrap();
    let dir = tempfile::tempdir().unwrap();
    drop(database(&dir, &classic));
    let mut manifest = Manifest::new(Network::Mainnet, &corrected);
    manifest.start_height = 0;
    assert!(Store::open_packed(&dir.path().join("index.redb"), manifest, Some(4), 16).is_err());
    assert_eq!(
        ord_metaprotocols::plugins::names::sns_name(".sats").as_deref(),
        Some(".sats")
    );
    assert_eq!(
        ord_metaprotocols::plugins::names::sns_name("1.5").as_deref(),
        Some("1.5")
    );
    assert_eq!(sns::parse(b".sats"), None);
    assert_eq!(sns::parse(b"1.5"), None);
}
