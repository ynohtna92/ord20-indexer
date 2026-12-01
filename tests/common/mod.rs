#![allow(dead_code)]
use bitcoin::{
    absolute, block,
    hashes::{sha256d, Hash},
    transaction, Amount, Block, BlockHash, CompactTarget, OutPoint, ScriptBuf, Sequence,
    Transaction, TxIn, TxMerkleNode, TxOut, Witness,
};
use ord_metaprotocols::{
    chain,
    config::{Chain, Network},
    plugins::Registry,
    store::{Manifest, Store},
    types::{BlockRef, Inscription, InscriptionEvent, Location, Owner},
};
use std::sync::Arc;

pub fn registry() -> Arc<Registry> {
    Arc::new(
        Registry::for_chain(
            Chain::Litecoin,
            &["ltc20".into(), "ltc_names".into(), "litemaps".into()],
        )
        .unwrap(),
    )
}
pub fn store(directory: &tempfile::TempDir, network: Network) -> Arc<Store> {
    Arc::new(Store::open(&directory.path().join("index.redb"), manifest(network)).unwrap())
}
pub fn manifest(network: Network) -> Manifest {
    // Synthetic storage fixtures start at genesis; deployed indexes use the
    // network's fixed first-inscription height via Manifest::new.
    let mut manifest = Manifest::new(network, &registry());
    manifest.start_height = 0;
    manifest
}
pub fn genesis(network: Network) -> Block {
    let bytes = hex::decode(include_str!("../fixtures/genesis.hex").trim()).unwrap();
    let mut block =
        chain::decode_block_for_chain(&bytes, Network::Mainnet.genesis(), Chain::Litecoin)
            .unwrap()
            .block;
    match network {
        Network::Mainnet => {}
        Network::Testnet => {
            block.header.time = 1486949366;
            block.header.nonce = 293345;
        }
        Network::Regtest => {
            block.header.time = 1296688602;
            block.header.nonce = 0;
            block.header.bits = CompactTarget::from_consensus(0x207fffff);
        }
    }
    assert_eq!(block.block_hash().to_string(), network.genesis());
    block
}
pub fn reference(height: u32, previous: &str, branch: u8) -> BlockRef {
    BlockRef {
        height,
        hash: if height == 0 {
            Network::Mainnet.genesis().into()
        } else {
            sha256d::Hash::hash(format!("{branch}:{height}").as_bytes()).to_string()
        },
        previous_hash: previous.into(),
        timestamp: height,
    }
}
pub fn owner(tag: u8) -> Owner {
    chain::owner(&script(tag), Network::Mainnet)
}
pub fn script(tag: u8) -> ScriptBuf {
    let mut bytes = vec![0, 20];
    bytes.extend([tag; 20]);
    ScriptBuf::from_bytes(bytes)
}
pub fn output(value: u64, tag: u8) -> TxOut {
    TxOut {
        value: Amount::from_sat(value),
        script_pubkey: script(tag),
    }
}
pub fn coinbase(height: u32, outputs: Vec<TxOut>) -> Transaction {
    Transaction {
        version: transaction::Version::TWO,
        lock_time: absolute::LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::null(),
            script_sig: ScriptBuf::from_bytes(height.to_le_bytes().to_vec()),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: outputs,
    }
}
pub fn transaction(inputs: Vec<(OutPoint, Option<&str>)>, outputs: Vec<TxOut>) -> Transaction {
    Transaction {
        version: transaction::Version::TWO,
        lock_time: absolute::LockTime::ZERO,
        input: inputs
            .into_iter()
            .map(|(previous_output, body)| TxIn {
                previous_output,
                witness: body.map(witness).unwrap_or_default(),
                ..Default::default()
            })
            .collect(),
        output: outputs,
    }
}
pub fn witness(body: &str) -> Witness {
    use bitcoin::{
        opcodes::all::{OP_ENDIF, OP_IF},
        script::{Builder, PushBytesBuf},
    };
    let script = Builder::new()
        .push_int(0)
        .push_opcode(OP_IF)
        .push_slice(b"ord")
        .push_slice([1])
        .push_slice(b"text/plain")
        .push_int(0)
        .push_slice(PushBytesBuf::try_from(body.as_bytes().to_vec()).unwrap())
        .push_opcode(OP_ENDIF)
        .into_script();
    Witness::from_slice(&[vec![], script.into_bytes(), vec![0xc0; 33]])
}
pub fn block(previous: BlockHash, height: u32, transactions: Vec<Transaction>) -> Block {
    let mut block = Block {
        header: block::Header {
            version: block::Version::ONE,
            prev_blockhash: previous,
            merkle_root: TxMerkleNode::all_zeros(),
            time: height,
            bits: CompactTarget::from_consensus(0x207fffff),
            nonce: height,
        },
        txdata: transactions,
    };
    block.header.merkle_root = block.compute_merkle_root().unwrap();
    block
}
pub fn event(id: u32, body: Option<&str>, owner: Option<Owner>) -> InscriptionEvent {
    let created = body.is_some();
    InscriptionEvent {
        transfer_id: None,
        parent_id: None,
        destination: owner.clone(),
        inscription: Inscription {
            id: format!("{id:064x}i0"),
            sequence: id as u64,
            number: id as i64,
            height: 0,
            transaction_index: id,
            envelope_index: 0,
            cursed: false,
            vindicated: false,
            owner,
            location: Location::Output {
                outpoint: format!("{id:064x}:0"),
                offset: 0,
            },
        },
        transaction: format!("{:064x}", id + 1000),
        created,
        sent_as_fee: false,
        content_type: created.then(|| "text/plain".into()),
        content_encoding: None,
        body: body.map(|body| body.as_bytes().to_vec()),
    }
}
