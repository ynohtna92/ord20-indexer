mod common;
use common::*;
use ord_metaprotocols::{
    config::Network,
    plugins::{
        names::Registration,
        tokens::{Balance, Token},
    },
    types::{BlockStats, InscriptionEvent, Location},
};
use serde::de::DeserializeOwned;

fn read<T: DeserializeOwned>(store: &ord_metaprotocols::store::Store, key: &str) -> T {
    serde_json::from_value(store.query_json(key.as_bytes()).unwrap().unwrap()).unwrap()
}

#[test]
fn text_and_json_names_share_first_write_ownership_and_undo() {
    let directory = tempfile::tempdir().unwrap();
    let store = store(&directory, Network::Mainnet);
    let registry = registry();
    let first = event(1, Some("Alice.LTC"), Some(owner(1)));
    let duplicate = event(
        2,
        Some("{p:'sns',op:'reg',name:'alice.ltc',}"),
        Some(owner(2)),
    );
    let genesis = reference(0, "", 0);
    let hash = genesis.hash.clone();
    store
        .commit(genesis.clone(), |state| {
            registry.apply(&genesis, &first, state)?;
            registry.apply(&genesis, &duplicate, state)?;
            Ok(BlockStats::default())
        })
        .unwrap();
    let registered: Registration = read(&store, "plugin/ltc_names/name/alice.ltc");
    assert_eq!(registered.inscription.id, first.inscription.id);
    let mut moved = first.clone();
    moved.created = false;
    moved.body = None;
    moved.inscription.owner = Some(owner(3));
    let next = reference(1, &hash, 0);
    store
        .commit(next.clone(), |state| {
            registry.apply(&next, &moved, state)?;
            Ok(BlockStats::default())
        })
        .unwrap();
    let moved: Registration = read(&store, "plugin/ltc_names/name/alice.ltc");
    assert_eq!(moved.inscription.owner.unwrap().script, owner(3).script);
    store.rollback_tip().unwrap();
    let restored: Registration = read(&store, "plugin/ltc_names/name/alice.ltc");
    assert_eq!(restored.inscription.owner.unwrap().script, owner(1).script);
}

#[test]
fn maps_reject_future_and_noncanonical_claims_permanently() {
    let directory = tempfile::tempdir().unwrap();
    let store = store(&directory, Network::Mainnet);
    let registry = registry();
    let genesis = reference(0, "", 0);
    store
        .commit(genesis.clone(), |state| {
            for (index, body) in ["0.litemap", "00.litemap", "1.litemap", "0.litemap\n"]
                .into_iter()
                .enumerate()
            {
                registry.apply(
                    &genesis,
                    &event(index as u32, Some(body), Some(owner(index as u8))),
                    state,
                )?;
            }
            Ok(BlockStats::default())
        })
        .unwrap();
    assert!(store
        .query_json(b"plugin/litemaps/claim/0")
        .unwrap()
        .is_some());
    assert!(store
        .query_json(b"plugin/litemaps/claim/1")
        .unwrap()
        .is_none());
    let next = reference(1, &genesis.hash, 0);
    store.commit(next, |_| Ok(BlockStats::default())).unwrap();
    assert!(store
        .query_json(b"plugin/litemaps/claim/1")
        .unwrap()
        .is_none());
}

#[test]
fn token_caps_self_transfers_and_double_spends_conserve_supply() {
    let directory = tempfile::tempdir().unwrap();
    let store = store(&directory, Network::Mainnet);
    let registry = registry();
    let deploy = event(
        1,
        Some(r#"{"p":"ltc-20","op":"deploy","tick":"TEST","max":"100","lim":"80","dec":"2"}"#),
        Some(owner(1)),
    );
    let mint = event(
        2,
        Some(r#"{"p":"ltc-20","op":"mint","tick":"test","amt":"80"}"#),
        Some(owner(1)),
    );
    let capped_mint = event(
        3,
        Some(r#"{"p":"ltc-20","op":"mint","tick":"test","amt":"80"}"#),
        Some(owner(1)),
    );
    let transfer = event(
        4,
        Some(r#"{"p":"ltc-20","op":"transfer","tick":"test","amt":"60"}"#),
        Some(owner(1)),
    );
    let genesis = reference(0, "", 0);
    store
        .commit(genesis.clone(), |state| {
            for event in [&deploy, &mint, &capped_mint, &transfer] {
                registry.apply(&genesis, event, state)?;
            }
            Ok(BlockStats::default())
        })
        .unwrap();
    let key = format!("plugin/ltc20/balance/test/{}", owner(1).script);
    let reserved: Balance = read(&store, &key);
    assert_eq!((reserved.available.0, reserved.reserved.0), (4000, 6000));
    let mut sent = transfer.clone();
    sent.created = false;
    sent.body = None;
    let next = reference(1, &genesis.hash, 0);
    store
        .commit(next.clone(), |state| {
            registry.apply(&next, &sent, state)?;
            registry.apply(&next, &sent, state)?;
            Ok(BlockStats::default())
        })
        .unwrap();
    let balance: Balance = read(&store, &key);
    assert_eq!((balance.available.0, balance.reserved.0), (10000, 0));
    let token: Token = read(&store, "plugin/ltc20/token/test");
    assert_eq!(token.minted.0, 10000);
    assert_eq!(token.holders, 1);
    store.rollback_tip().unwrap();
    let balance: Balance = read(&store, &key);
    assert_eq!((balance.available.0, balance.reserved.0), (4000, 6000));
    let mut receiver = sent.clone();
    receiver.inscription.owner = Some(owner(2));
    store
        .commit(next.clone(), |state| {
            registry.apply(&next, &receiver, state)?;
            Ok(BlockStats::default())
        })
        .unwrap();
    let sender: Balance = read(&store, &key);
    let receiver: Balance = read(
        &store,
        &format!("plugin/ltc20/balance/test/{}", owner(2).script),
    );
    assert_eq!(
        sender.available.0 + sender.reserved.0 + receiver.available.0 + receiver.reserved.0,
        10000
    );
}

#[test]
fn fees_release_reservations_and_protocol_matching_is_exact() {
    let directory = tempfile::tempdir().unwrap();
    let store = store(&directory, Network::Mainnet);
    let registry = registry();
    let genesis = reference(0, "", 0);
    let events: Vec<InscriptionEvent> = [
        r#"{"p":"fake-ltc-20","op":"deploy","tick":"fake","max":"10"}"#,
        r#"{"p":"ltc-20","op":"deploy","tick":"test","max":"10","dec":0}"#,
        r#"{"p":"ltc-20","op":"mint","tick":"test","amt":"10"}"#,
        r#"{"p":"ltc-20","op":"transfer","tick":"test","amt":"10"}"#,
    ]
    .iter()
    .enumerate()
    .map(|(index, body)| event(index as u32, Some(body), Some(owner(1))))
    .collect();
    store
        .commit(genesis.clone(), |state| {
            for event in &events {
                registry.apply(&genesis, event, state)?;
            }
            Ok(BlockStats::default())
        })
        .unwrap();
    assert!(store
        .query_json(b"plugin/ltc20/token/fake")
        .unwrap()
        .is_none());
    let mut fee = events[3].clone();
    fee.created = false;
    fee.sent_as_fee = true;
    fee.inscription.owner = Some(owner(2));
    fee.inscription.location = Location::Lost;
    let next = reference(1, &genesis.hash, 0);
    store
        .commit(next.clone(), |state| {
            registry.apply(&next, &fee, state)?;
            Ok(BlockStats::default())
        })
        .unwrap();
    let balance: Balance = read(
        &store,
        &format!("plugin/ltc20/balance/test/{}", owner(1).script),
    );
    assert_eq!((balance.available.0, balance.reserved.0), (10, 0));
}

#[test]
fn ambiguous_fields_and_encoded_messages_do_not_claim_names_or_tokens() {
    let directory = tempfile::tempdir().unwrap();
    let store = store(&directory, Network::Mainnet);
    let registry = registry();
    let genesis = reference(0, "", 0);
    let mut encoded = event(4, Some("hidden.ltc"), Some(owner(1)));
    encoded.content_encoding = Some(b"br".to_vec());
    let mut wrong_mime = event(5, Some("0.litemap"), Some(owner(1)));
    wrong_mime.content_type = Some("application/json".into());
    let messages = [
        event(
            1,
            Some(r#"{"p":"ltc-20","p":"ltc-20","op":"deploy","tick":"test","max":"10"}"#),
            Some(owner(1)),
        ),
        event(
            2,
            Some("{p:'sns',op:'reg',name:'alice.ltc',name:'other.ltc'}"),
            Some(owner(1)),
        ),
        encoded,
        wrong_mime,
    ];
    store
        .commit(genesis.clone(), |state| {
            for event in &messages {
                registry.apply(&genesis, event, state)?;
            }
            Ok(BlockStats::default())
        })
        .unwrap();
    for key in [
        "plugin/ltc20/token/test",
        "plugin/ltc_names/name/alice.ltc",
        "plugin/ltc_names/name/other.ltc",
        "plugin/ltc_names/name/hidden.ltc",
        "plugin/litemaps/claim/0",
    ] {
        assert!(store.query_json(key.as_bytes()).unwrap().is_none(), "{key}");
    }
}
