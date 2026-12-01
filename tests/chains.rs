mod common;
use bitcoin::{
    consensus::serialize,
    script::{Builder, PushBytesBuf},
    Block, OutPoint, ScriptBuf,
};
use common::*;
use ord_metaprotocols::{
    chain::{self, decode_block_for_chain},
    config::{Chain, Network},
    indexer::{apply_block, apply_block_with_values, required_inputs},
    plugins::{tokens::Balance, Registry},
    prevouts::InputValues,
    store::{Manifest, Store},
    types::{BlockRef, BlockStats},
};

#[test]
fn default_configuration_selects_bitcoin_rpc_replay_floor_and_plugins() {
    use clap::{CommandFactory, FromArgMatches};
    use ord_metaprotocols::config::Args;
    // Verify actual CLI defaults independently of the test host's environment.
    let mut command = Args::command();
    for id in ["chain", "network", "rpc_url", "plugins"] {
        command = command.mut_arg(id, |arg| arg.env(None::<&str>));
    }
    let args = Args::from_arg_matches(&command.try_get_matches_from(["test"]).unwrap()).unwrap();
    assert_eq!(Chain::default(), Chain::Bitcoin);
    assert_eq!(args.chain, Chain::Bitcoin);
    assert_eq!(args.network, Network::Mainnet);
    assert_eq!(args.rpc_url(), "http://127.0.0.1:8332");
    let registry = Registry::with_profile(
        args.chain,
        args.network,
        &args.plugins,
        args.protocol_profile,
    )
    .unwrap();
    assert_eq!(registry.chain(), Chain::Bitcoin);
    assert_eq!(
        registry
            .info()
            .iter()
            .map(|p| p.id.as_str())
            .collect::<Vec<_>>(),
        ["bitmaps", "bns", "brc20"]
    );
    let manifest = Manifest::new(args.network, &registry);
    assert_eq!(manifest.start_height, 767430);
    assert_eq!(manifest.ruleset, "bitcoin-ord/sparse-v1");
}

fn chain_genesis(chain: Chain) -> Block {
    match chain {
        Chain::Bitcoin => bitcoin::blockdata::constants::genesis_block(bitcoin::Network::Regtest),
        Chain::Litecoin => genesis(Network::Regtest),
        Chain::Dogecoin => {
            let bytes = hex::decode(include_str!("fixtures/dogecoin-genesis.hex").trim()).unwrap();
            let mut block =
                decode_block_for_chain(&bytes, &chain.params(Network::Mainnet).genesis(), chain)
                    .unwrap()
                    .block;
            block.header.time = 1_296_688_602;
            block.header.bits = bitcoin::CompactTarget::from_consensus(0x207fffff);
            block.header.nonce = 2;
            assert_eq!(
                block.block_hash().to_string(),
                chain.params(Network::Regtest).genesis()
            );
            block
        }
    }
}

#[test]
fn profiles_addresses_and_plugin_sets_cannot_cross_chains() {
    for chain in [Chain::Bitcoin, Chain::Litecoin, Chain::Dogecoin] {
        let registry = Registry::for_chain(chain, &[]).unwrap();
        assert_eq!(registry.info().len(), chain.plugins().len());
        for other in [Chain::Bitcoin, Chain::Litecoin, Chain::Dogecoin]
            .into_iter()
            .filter(|c| *c != chain)
        {
            assert!(Registry::for_chain(chain, &[other.plugins()[0].into()]).is_err());
        }
        for network in [Network::Mainnet, Network::Testnet, Network::Regtest] {
            let params = chain.params(network);
            for raw in [
                "76a914111111111111111111111111111111111111111188ac",
                "a914111111111111111111111111111111111111111187",
            ] {
                let script = chain::script_from_hex(raw).unwrap();
                let address = chain::address(&script, params).unwrap();
                assert_eq!(chain::script_for_owner(&address, params).unwrap(), raw);
            }
            assert_eq!(
                chain::address(&script(1), params).is_some(),
                chain != Chain::Dogecoin
            );
            let future_witness = chain::script_from_hex(
                "58201111111111111111111111111111111111111111111111111111111111111111",
            )
            .unwrap();
            assert_eq!(
                chain::address(&future_witness, params).is_some(),
                chain == Chain::Bitcoin
            );
        }
        let genesis = chain_genesis(chain);
        let decoded = decode_block_for_chain(
            &serialize(&genesis),
            &chain.params(Network::Regtest).genesis(),
            chain,
        )
        .unwrap();
        assert_eq!(decoded.block, genesis);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("index.redb");
        let store = Store::open(&path, Manifest::new(Network::Regtest, &registry)).unwrap();
        apply_block(&store, &registry, 0, &genesis, 0).unwrap();
        assert_eq!(
            store.status().unwrap().anchor.unwrap().hash,
            params_genesis(chain)
        );
        drop(store);
        let other = Registry::for_chain(
            if chain == Chain::Bitcoin {
                Chain::Dogecoin
            } else {
                Chain::Bitcoin
            },
            &[],
        )
        .unwrap();
        assert!(Store::open(&path, Manifest::new(Network::Regtest, &other)).is_err());
    }
    assert_eq!(
        Chain::Bitcoin.params(Network::Mainnet).first_inscription(),
        767_430
    );
    assert_eq!(
        Chain::Litecoin.params(Network::Mainnet).first_inscription(),
        2_424_429
    );
    assert_eq!(
        Chain::Dogecoin.params(Network::Mainnet).first_inscription(),
        4_600_000
    );
    assert_eq!(
        Chain::Bitcoin.params(Network::Mainnet).subsidy(840_000),
        312_500_000
    );
    assert_eq!(
        Chain::Dogecoin.params(Network::Mainnet).subsidy(4_600_000),
        1_000_000_000_000
    );
}

fn params_genesis(chain: Chain) -> String {
    chain.params(Network::Regtest).genesis()
}

#[test]
fn auxpow_proof_is_consumed_before_transactions_and_rejected_on_other_chains() {
    let mut block = chain_genesis(Chain::Dogecoin);
    block.header.version = bitcoin::block::Version::from_consensus((98 << 16) | 0x101);
    let serialized = serialize(&block);
    let mut proof = serialize(&coinbase(99, vec![output(10, 1)]));
    proof.extend([0; 32]); // hashBlock
    proof.push(0);
    proof.extend(0u32.to_le_bytes()); // parent branch + index
    proof.push(0);
    proof.extend(0u32.to_le_bytes()); // chain branch + index
    proof.extend(serialize(&genesis(Network::Regtest).header));
    let mut raw = serialized[..80].to_vec();
    raw.extend(&proof);
    raw.extend(&serialized[80..]);
    let hash = block.block_hash().to_string();
    let decoded = decode_block_for_chain(&raw, &hash, Chain::Dogecoin).unwrap();
    assert_eq!(decoded.block, block);
    assert_eq!(decoded.omitted_bytes, proof.len());
    for other in [Chain::Bitcoin, Chain::Litecoin] {
        assert!(decode_block_for_chain(&raw, &hash, other).is_err());
    }
    for length in [80, 81, 100, raw.len() - 1] {
        assert!(decode_block_for_chain(&raw[..length], &hash, Chain::Dogecoin).is_err());
    }
    let mut corrupt = raw.clone();
    *corrupt.last_mut().unwrap() ^= 1;
    assert!(decode_block_for_chain(&corrupt, &hash, Chain::Dogecoin).is_err());
    let mut extra = raw;
    extra.push(0);
    assert!(decode_block_for_chain(&extra, &hash, Chain::Dogecoin).is_err());
}

#[test]
fn chain_specific_token_tags_names_and_maps_share_atomic_undo() {
    for (chain, id, tag, maps, suffix, names) in [
        (
            Chain::Bitcoin,
            "brc20",
            "brc-20",
            "bitmaps",
            "bitmap",
            Some(("bns", "btc")),
        ),
        (
            Chain::Litecoin,
            "ltc20",
            "ltc-20",
            "litemaps",
            "litemap",
            Some(("ltc_names", "ltc")),
        ),
        (
            Chain::Dogecoin,
            "drc20",
            "drc-20",
            "dogemaps",
            "dogemap",
            None,
        ),
    ] {
        let registry = Registry::for_chain(chain, &[]).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(
            &directory.path().join("index.redb"),
            Manifest::new(Network::Regtest, &registry),
        )
        .unwrap();
        let block = chain::block_ref(0, &chain_genesis(chain));
        store
            .commit(block.clone(), |state| {
                let messages = [
                    format!(r#"{{"p":"{tag}","op":"deploy","tick":"TEST","max":"100","dec":"0"}}"#),
                    format!(r#"{{"p":"{tag}","op":"mint","tick":"TEST","amt":"60"}}"#),
                    format!(r#"{{"p":"{tag}","op":"transfer","tick":"TEST","amt":"40"}}"#),
                    format!("0.{suffix}"),
                ];
                for (index, body) in messages.iter().enumerate() {
                    registry.apply(
                        &block,
                        &event(index as u32, Some(body), Some(owner(1))),
                        state,
                    )?;
                }
                for (index, bad_tag) in ["brc-20", "ltc-20", "drc-20"]
                    .into_iter()
                    .filter(|p| *p != tag)
                    .enumerate()
                {
                    let body =
                        format!(r#"{{"p":"{bad_tag}","op":"deploy","tick":"FAIL","max":"1"}}"#);
                    registry.apply(
                        &block,
                        &event(20 + index as u32, Some(&body), Some(owner(1))),
                        state,
                    )?;
                }
                if let Some((_, suffix)) = names {
                    registry.apply(
                        &block,
                        &event(30, Some(&format!("Alice.{suffix}")), Some(owner(1))),
                        state,
                    )?;
                    registry.apply(
                        &block,
                        &event(
                            31,
                            Some(&format!("{{p:'sns',op:'reg',name:'alice.{suffix}'}}")),
                            Some(owner(2)),
                        ),
                        state,
                    )?;
                }
                for body in [
                    format!("00.{suffix}"),
                    format!("1.{suffix}"),
                    format!("0.{suffix}s"),
                ] {
                    registry.apply(&block, &event(40, Some(&body), Some(owner(2))), state)?;
                }
                Ok(BlockStats::default())
            })
            .unwrap();
        assert!(store
            .query_json(format!("plugin/{id}/token/fail").as_bytes())
            .unwrap()
            .is_none());
        let key = format!("plugin/{id}/balance/test/{}", owner(1).script);
        let balance: Balance =
            serde_json::from_value(store.query_json(key.as_bytes()).unwrap().unwrap()).unwrap();
        assert_eq!((balance.available.0, balance.reserved.0), (20, 40));
        assert_eq!(
            store
                .query_json(format!("plugin/{maps}/claim/0").as_bytes())
                .unwrap()
                .unwrap()["inscription"]["id"],
            event(3, None, None).inscription.id
        );
        if let Some((id, suffix)) = names {
            assert_eq!(
                store
                    .query_json(format!("plugin/{id}/name/alice.{suffix}").as_bytes())
                    .unwrap()
                    .unwrap()["inscription"]["id"],
                event(30, None, None).inscription.id
            );
        }
        let before = store.snapshot_hash().unwrap();
        let next = BlockRef {
            height: 1,
            hash: format!("{:064x}", 1),
            previous_hash: block.hash,
            timestamp: 1,
        };
        store
            .commit(next.clone(), |state| {
                let mut moved = event(2, None, Some(owner(2)));
                moved.inscription.id = event(2, None, None).inscription.id;
                registry.apply(&next, &moved, state)?;
                Ok(BlockStats::default())
            })
            .unwrap();
        let balance: Balance = serde_json::from_value(
            store
                .query_json(format!("plugin/{id}/balance/test/{}", owner(2).script).as_bytes())
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(balance.available.0, 40);
        store.rollback_tip().unwrap();
        assert_eq!(store.snapshot_hash().unwrap(), before);
    }
}

fn doginal_script(parts: u32, chunk: &[u8], remaining: u32) -> ScriptBuf {
    Builder::new()
        .push_slice(b"ord")
        .push_int(i64::from(parts))
        .push_slice(b"text/plain")
        .push_int(i64::from(remaining))
        .push_slice(PushBytesBuf::try_from(chunk.to_vec()).unwrap())
        .push_slice([42; 70])
        .push_slice([43; 35])
        .into_script()
}

#[test]
fn doginals_multipart_completion_transfer_restart_and_rollback() {
    let registry = Registry::for_chain(Chain::Dogecoin, &[]).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("index.redb");
    let manifest = Manifest::new(Network::Regtest, &registry);
    let mut store = Store::open(&path, manifest.clone()).unwrap();
    let genesis = chain_genesis(Chain::Dogecoin);
    apply_block(&store, &registry, 0, &genesis, 0).unwrap();
    let external = OutPoint {
        txid: genesis.txdata[0].compute_txid(),
        vout: 0,
    };
    let mut partial = transaction(vec![(external, None)], vec![output(100, 1)]);
    partial.input[0].script_sig = doginal_script(2, b"0.doge", 1);
    let block1 = block(
        genesis.block_hash(),
        1,
        vec![coinbase(1, vec![output(1000, 2)]), partial.clone()],
    );
    apply_block_with_values(
        &store,
        &registry,
        1,
        &block1,
        0,
        &InputValues::from([(external, 100)]),
    )
    .unwrap();
    assert!(store
        .query_json(b"plugin/dogemaps/claim/0")
        .unwrap()
        .is_none());
    let pending_hash = store.snapshot_hash().unwrap();
    let pending_proof = store
        .state_hashes(&registry, None, None, None)
        .unwrap()
        .state_hash;
    drop(store);
    store = Store::open(&path, manifest).unwrap();
    let mut completed = transaction(
        vec![(chain::outpoint(&partial, 0), None)],
        vec![output(100, 2)],
    );
    completed.input[0].script_sig = Builder::new()
        .push_int(0)
        .push_slice(b"map")
        .push_slice([42; 70])
        .push_slice([43; 35])
        .into_script();
    let block2 = block(
        block1.block_hash(),
        2,
        vec![coinbase(2, vec![output(1000, 2)]), completed.clone()],
    );
    let (requested, values) = required_inputs(&store, &block2, 2).unwrap();
    assert!(requested.contains(&completed.input[0].previous_output));
    assert_eq!(
        values[&completed.input[0].previous_output], 100,
        "partial outputs need no historical transaction download"
    );
    apply_block_with_values(
        &store,
        &registry,
        2,
        &block2,
        0,
        &InputValues::from([(completed.input[0].previous_output, 100)]),
    )
    .unwrap();
    let registration = store
        .query_json(b"plugin/dogemaps/claim/0")
        .unwrap()
        .unwrap();
    assert_eq!(
        registration["inscription"]["id"],
        format!("{}i0", partial.compute_txid())
    );
    assert_eq!(
        registration["inscription"]["owner"]["script"],
        hex::encode(script(2).as_bytes())
    );
    assert!(
        registration["inscription"]["owner"]["address"].is_null(),
        "Doge cannot invent a SegWit address"
    );
    let completed_hash = store.snapshot_hash().unwrap();
    let completed_proof = store
        .state_hashes(&registry, None, None, None)
        .unwrap()
        .state_hash;
    let moved = transaction(
        vec![(chain::outpoint(&completed, 0), None)],
        vec![output(100, 3)],
    );
    let block3 = block(
        block2.block_hash(),
        3,
        vec![coinbase(3, vec![output(1000, 3)]), moved],
    );
    apply_block(&store, &registry, 3, &block3, 0).unwrap();
    assert_eq!(
        store
            .query_json(b"plugin/dogemaps/claim/0")
            .unwrap()
            .unwrap()["inscription"]["owner"]["script"],
        hex::encode(script(3).as_bytes())
    );
    store.rollback_tip().unwrap();
    assert_eq!(store.snapshot_hash().unwrap(), completed_hash);
    store.rollback_tip().unwrap();
    assert_eq!(store.snapshot_hash().unwrap(), pending_hash);
    assert_eq!(
        store
            .state_hashes(&registry, None, None, None)
            .unwrap()
            .state_hash,
        pending_proof
    );
    apply_block_with_values(
        &store,
        &registry,
        2,
        &block2,
        0,
        &InputValues::from([(completed.input[0].previous_output, 100)]),
    )
    .unwrap();
    assert_eq!(store.snapshot_hash().unwrap(), completed_hash);
    assert_eq!(
        store
            .state_hashes(&registry, None, None, None)
            .unwrap()
            .state_hash,
        completed_proof
    );
    assert_eq!(store.status().unwrap().indexed_block_timestamp, Some(2));
}

#[test]
fn bitcoin_envelopes_create_bns_and_ignore_litecoin_namespace() {
    let registry = Registry::for_chain(Chain::Bitcoin, &[]).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(
        &directory.path().join("index.redb"),
        Manifest::new(Network::Regtest, &registry),
    )
    .unwrap();
    let genesis = chain_genesis(Chain::Bitcoin);
    apply_block(&store, &registry, 0, &genesis, 0).unwrap();
    let first = OutPoint {
        txid: genesis.txdata[0].compute_txid(),
        vout: 0,
    };
    let reveal = transaction(vec![(first, Some("alice.btc"))], vec![output(100, 1)]);
    let wrong = transaction(
        vec![(OutPoint { vout: 1, ..first }, Some("alice.ltc"))],
        vec![output(100, 1)],
    );
    let block = block(
        genesis.block_hash(),
        1,
        vec![coinbase(1, vec![output(1000, 1)]), reveal, wrong],
    );
    apply_block_with_values(
        &store,
        &registry,
        1,
        &block,
        0,
        &InputValues::from([(first, 100), (OutPoint { vout: 1, ..first }, 100)]),
    )
    .unwrap();
    let name = store
        .query_json(b"plugin/bns/name/alice.btc")
        .unwrap()
        .unwrap();
    assert!(name["inscription"]["owner"]["address"]
        .as_str()
        .unwrap()
        .starts_with("bcrt1"));
    assert!(store
        .query_json(b"plugin/ltc_names/name/alice.ltc")
        .unwrap()
        .is_none());
}

#[test]
fn doginal_media_partials_are_small_and_invalid_continuations_are_reversible() {
    use ord_metaprotocols::doginals;
    let registry = Registry::for_chain(Chain::Dogecoin, &[]).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(
        &directory.path().join("index.redb"),
        Manifest::new(Network::Regtest, &registry),
    )
    .unwrap();
    let mut block = chain::block_ref(0, &chain_genesis(Chain::Dogecoin));
    let external = OutPoint {
        txid: chain_genesis(Chain::Dogecoin).txdata[0].compute_txid(),
        vout: 0,
    };
    let mut partial = transaction(vec![(external, None)], vec![output(100, 1)]);
    // A large media chunk uses PUSHDATA2; its bytes should never be persisted.
    partial.input[0].script_sig = Builder::new()
        .push_slice(b"ord")
        .push_int(2)
        .push_slice(b"image/png")
        .push_int(1)
        .push_slice(PushBytesBuf::try_from(vec![77; 500]).unwrap())
        .into_script();
    store
        .commit(block.clone(), |state| {
            assert!(doginals::process(&partial, state, false)?.is_none());
            Ok(BlockStats::default())
        })
        .unwrap();
    let key = doginals::partial_key(chain::outpoint(&partial, 0));
    assert!(
        store.read_bytes_many(std::slice::from_ref(&key)).unwrap()[0]
            .as_ref()
            .unwrap()
            .len()
            < 256
    );
    let saved = store.snapshot_hash().unwrap();
    let mut continuation = transaction(
        vec![(chain::outpoint(&partial, 0), None)],
        vec![output(100, 2)],
    );
    continuation.input[0].script_sig = Builder::new()
        .push_int(7)
        .push_slice(b"invalid-countdown")
        .into_script();
    block = BlockRef {
        height: 1,
        hash: format!("{:064x}", 1),
        previous_hash: block.hash,
        timestamp: 1,
    };
    store
        .commit(block.clone(), |state| {
            assert!(doginals::process(&continuation, state, false)?.is_none());
            Ok(BlockStats::default())
        })
        .unwrap();
    assert!(store.read_bytes_many(std::slice::from_ref(&key)).unwrap()[0].is_none());
    store.rollback_tip().unwrap();
    assert_eq!(store.snapshot_hash().unwrap(), saved);
    continuation.input[0].script_sig = Builder::new()
        .push_int(0)
        .push_slice(b"complete")
        .into_script();
    store
        .commit(block, |state| {
            let completed = doginals::process(&continuation, state, false)?.unwrap();
            assert_eq!(completed.id, format!("{}i0", partial.compute_txid()));
            assert!(completed.payload.body.is_none());
            Ok(BlockStats::default())
        })
        .unwrap();
    assert!(store.read_bytes_many(&[key]).unwrap()[0].is_none());
}

#[test]
fn dogecoin_drc20_reveals_mint_reserve_and_move_once() {
    let registry = Registry::for_chain(Chain::Dogecoin, &[]).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(
        &directory.path().join("index.redb"),
        Manifest::new(Network::Regtest, &registry),
    )
    .unwrap();
    let genesis = chain_genesis(Chain::Dogecoin);
    apply_block(&store, &registry, 0, &genesis, 0).unwrap();
    let mut transactions = vec![coinbase(1, vec![output(1000, 1)])];
    let mut values = InputValues::new();
    for (index, body) in [
        r#"{"p":"drc-20","op":"deploy","tick":"DOGE","max":"100","dec":"0"}"#,
        r#"{"p":"drc-20","op":"mint","tick":"DOGE","amt":"70"}"#,
        r#"{"p":"drc-20","op":"transfer","tick":"DOGE","amt":"40"}"#,
    ]
    .into_iter()
    .enumerate()
    {
        let external = OutPoint {
            txid: genesis.txdata[0].compute_txid(),
            vout: index as u32,
        };
        let mut tx = transaction(vec![(external, None)], vec![output(100, 1)]);
        tx.input[0].script_sig = doginal_script(1, body.as_bytes(), 0);
        values.insert(external, 100);
        transactions.push(tx);
    }
    let transfer = transactions.last().unwrap().clone();
    let first = block(genesis.block_hash(), 1, transactions);
    apply_block_with_values(&store, &registry, 1, &first, 0, &values).unwrap();
    let moved = transaction(
        vec![(chain::outpoint(&transfer, 0), None)],
        vec![output(100, 2)],
    );
    let moved_again = transaction(
        vec![(chain::outpoint(&moved, 0), None)],
        vec![output(100, 3)],
    );
    let second = block(
        first.block_hash(),
        2,
        vec![coinbase(2, vec![output(1000, 1)]), moved, moved_again],
    );
    apply_block(&store, &registry, 2, &second, 0).unwrap();
    for (tag, expected) in [(1, Some(30)), (2, Some(40)), (3, None)] {
        let balance = store
            .query_json(format!("plugin/drc20/balance/doge/{}", owner(tag).script).as_bytes())
            .unwrap();
        assert_eq!(
            balance
                .as_ref()
                .and_then(|b| b["available"].as_str())
                .map(str::parse::<u128>)
                .transpose()
                .unwrap(),
            expected
        );
    }
}
