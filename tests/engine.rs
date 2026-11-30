mod common;
use bitcoin::OutPoint;
use common::*;
use ord_metaprotocols::{
    chain,
    config::Network,
    indexer::{apply_block, apply_block_with_values},
    plugins::names::Registration,
    prevouts::InputValues,
};

#[test]
fn nonzero_output_zero_value_boundary_and_fee_to_coinbase() {
    let directory = tempfile::tempdir().unwrap();
    let store = store(&directory, Network::Regtest);
    let registry = registry();
    let genesis = genesis(Network::Regtest);
    apply_block(&store, &registry, 0, &genesis, 0).unwrap();
    let funding = coinbase(
        1,
        vec![output(100, 1), output(200, 2), output(4_999_999_700, 3)],
    );
    let first = block(genesis.block_hash(), 1, vec![funding.clone()]);
    apply_block(&store, &registry, 1, &first, 0).unwrap();
    let reveal = transaction(
        vec![(
            OutPoint {
                txid: funding.compute_txid(),
                vout: 0,
            },
            Some("alice.ltc"),
        )],
        vec![output(0, 7), output(100, 1)],
    );
    let second = block(
        first.block_hash(),
        2,
        vec![coinbase(2, vec![output(5_000_000_000, 4)]), reveal.clone()],
    );
    apply_block_with_values(
        &store,
        &registry,
        2,
        &second,
        0,
        &InputValues::from([(reveal.input[0].previous_output, 100)]),
    )
    .unwrap();
    let registration: Registration = serde_json::from_value(
        store
            .query_json(b"plugin/ltc_names/name/alice.ltc")
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        registration.inscription.owner.as_ref().unwrap().script,
        chain::owner(&script(1), Network::Mainnet).script
    );
    assert!(
        matches!(&registration.inscription.location,ord_metaprotocols::types::Location::Output {outpoint,..} if outpoint==&format!("{}:1",reveal.compute_txid()))
    );
    let moved = transaction(
        vec![
            (
                OutPoint {
                    txid: funding.compute_txid(),
                    vout: 1,
                },
                None,
            ),
            (
                OutPoint {
                    txid: reveal.compute_txid(),
                    vout: 1,
                },
                None,
            ),
        ],
        vec![output(200, 5), output(100, 6)],
    );
    let third = block(
        second.block_hash(),
        3,
        vec![coinbase(3, vec![output(5_000_000_000, 4)]), moved.clone()],
    );
    apply_block_with_values(
        &store,
        &registry,
        3,
        &third,
        0,
        &InputValues::from([(moved.input[0].previous_output, 200)]),
    )
    .unwrap();
    let checkpoint = store.snapshot_hash().unwrap();
    let registration: Registration = serde_json::from_value(
        store
            .query_json(b"plugin/ltc_names/name/alice.ltc")
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        registration.inscription.owner.as_ref().unwrap().script,
        chain::owner(&script(6), Network::Mainnet).script
    );
    let fee = transaction(
        vec![(
            OutPoint {
                txid: moved.compute_txid(),
                vout: 1,
            },
            None,
        )],
        vec![output(0, 8)],
    );
    let fourth = block(
        third.block_hash(),
        4,
        vec![
            coinbase(4, vec![output(5_000_000_000, 9), output(100, 10)]),
            fee,
        ],
    );
    apply_block(&store, &registry, 4, &fourth, 0).unwrap();
    let registration: Registration = serde_json::from_value(
        store
            .query_json(b"plugin/ltc_names/name/alice.ltc")
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        registration.inscription.owner.as_ref().unwrap().script,
        chain::owner(&script(10), Network::Mainnet).script
    );
    store.rollback_tip().unwrap();
    assert_eq!(store.snapshot_hash().unwrap(), checkpoint);
    apply_block(&store, &registry, 4, &fourth, 0).unwrap();
}

#[test]
fn pointer_and_multiple_envelopes_share_an_output_after_jubilee() {
    use bitcoin::{
        opcodes::all::{OP_ENDIF, OP_IF},
        script::Builder,
        Witness,
    };
    let directory = tempfile::tempdir().unwrap();
    let store = store(&directory, Network::Regtest);
    let registry = registry();
    let mut previous = genesis(Network::Regtest);
    apply_block(&store, &registry, 0, &previous, 0).unwrap();
    let mut funding = None;
    for height in 1..=110 {
        let coin = coinbase(height, vec![output(Network::Regtest.subsidy(height), 1)]);
        if height == 1 {
            funding = Some(coin.clone());
        }
        let block = block(previous.block_hash(), height, vec![coin]);
        apply_block(&store, &registry, height, &block, 0).unwrap();
        previous = block;
    }
    let mut reveal = transaction(
        vec![(
            OutPoint {
                txid: funding.unwrap().compute_txid(),
                vout: 0,
            },
            None,
        )],
        vec![output(10, 2), output(4_999_999_990, 3)],
    );
    let mut builder = Builder::new();
    for body in [b"alice.ltc", b"bobby.ltc"] {
        builder = builder
            .push_int(0)
            .push_opcode(OP_IF)
            .push_slice(b"ord")
            .push_slice([1])
            .push_slice(b"text/plain")
            .push_slice([2])
            .push_slice([15])
            .push_int(0)
            .push_slice(body)
            .push_opcode(OP_ENDIF);
    }
    reveal.input[0].witness =
        Witness::from_slice(&[vec![], builder.into_script().into_bytes(), vec![0xc0; 33]]);
    let next = block(
        previous.block_hash(),
        111,
        vec![
            coinbase(111, vec![output(Network::Regtest.subsidy(111), 4)]),
            reveal.clone(),
        ],
    );
    let stats = apply_block_with_values(
        &store,
        &registry,
        111,
        &next,
        0,
        &InputValues::from([(reveal.input[0].previous_output, 5_000_000_000)]),
    )
    .unwrap();
    assert_eq!(stats.inscriptions, 2);
    for name in ["alice.ltc", "bobby.ltc"] {
        let record: Registration = serde_json::from_value(
            store
                .query_json(format!("plugin/ltc_names/name/{name}").as_bytes())
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert!(record.inscription.vindicated);
        assert!(matches!(
            record.inscription.location,
            ord_metaprotocols::types::Location::Output { offset: 5, .. }
        ));
    }
}
