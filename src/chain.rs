//! Decode the transparent block prefix. Core remains responsible for consensus validation.
use crate::{
    config::{Chain, ChainParams},
    types::{BlockRef, Owner},
};
use anyhow::{bail, ensure, Context, Result};
use bech32::{FromBase32, ToBase32, Variant};
use bitcoin::{
    block, consensus::Decodable, transaction, Block, OutPoint, Script, ScriptBuf, Transaction,
    TxIn, TxOut, VarInt, Witness,
};
use std::io::Cursor;

pub const MAX_RESPONSE_BYTES: usize = 128 * 1024 * 1024;

pub struct DecodedBlock {
    pub block: Block,
    pub omitted_bytes: usize,
}

pub fn decode_block(bytes: &[u8], expected_hash: &str) -> Result<DecodedBlock> {
    decode_block_for_chain(bytes, expected_hash, Chain::Litecoin)
}

pub fn decode_block_for_chain(
    bytes: &[u8],
    expected_hash: &str,
    chain: Chain,
) -> Result<DecodedBlock> {
    ensure!(
        bytes.len() <= MAX_RESPONSE_BYTES,
        "block response exceeds size limit"
    );
    let mut reader = Cursor::new(bytes);
    let header = block::Header::consensus_decode(&mut reader).context("block header")?;
    ensure!(
        header.block_hash().to_string() == expected_hash,
        "block hash mismatch"
    );
    let mut omitted_bytes = 0;
    if chain == Chain::Dogecoin && header.version.to_consensus() & 0x100 != 0 {
        let start = reader.position();
        // CMerkleTx: parent coinbase, hashBlock, merkle branch, index;
        // then chain branch/index and the parent's pure 80-byte header.
        let (parent, _) = decode_transaction_for_chain(&mut reader, Chain::Dogecoin)?;
        ensure!(
            parent.is_coinbase(),
            "AuxPoW parent transaction is not coinbase"
        );
        <[u8; 32]>::consensus_decode(&mut reader)?;
        skip_branch(&mut reader)?;
        u32::consensus_decode(&mut reader)?;
        skip_branch(&mut reader)?;
        u32::consensus_decode(&mut reader)?;
        block::Header::consensus_decode(&mut reader)?;
        omitted_bytes = (reader.position() - start) as usize;
    }
    let count = VarInt::consensus_decode(&mut reader)?.0;
    ensure!(
        count > 0 && count <= (bytes.len() / 10) as u64,
        "invalid transaction count"
    );
    let mut transactions = Vec::with_capacity(count as usize);
    let mut has_hogex = false;
    for index in 0..count {
        let (tx, hogex) = decode_transaction_for_chain(&mut reader, chain)?;
        ensure!(
            !hogex || (index + 1 == count && count >= 2),
            "unexpected extension transaction position"
        );
        has_hogex |= hogex;
        transactions.push(tx);
    }
    let consumed = reader.position() as usize;
    // Native Litecoin serialization appends an optional extension block after HogEx.
    // Its bytes are deliberately not interpreted or indexed. Never ignore arbitrary
    // trailing data on ordinary/stripped blocks (the old RPC fork did).
    if consumed != bytes.len() {
        ensure!(
            chain == Chain::Litecoin && has_hogex,
            "unexpected trailing block data"
        );
        match bytes[consumed] {
            0 => ensure!(
                consumed + 1 == bytes.len(),
                "trailing bytes after null extension"
            ),
            1 => ensure!(bytes.len() > consumed + 1, "truncated extension block"),
            _ => bail!("invalid extension presence marker"),
        }
    } else {
        ensure!(!has_hogex, "native extension block is missing");
    }
    let block = Block {
        header,
        txdata: transactions,
    };
    ensure!(
        block.txdata[0].is_coinbase(),
        "first transaction is not coinbase"
    );
    ensure!(
        block.check_merkle_root(),
        "transaction merkle root mismatch"
    );
    Ok(DecodedBlock {
        block,
        omitted_bytes: omitted_bytes + bytes.len() - consumed,
    })
}

#[cfg(test)]
fn decode_transaction(reader: &mut Cursor<&[u8]>) -> Result<(Transaction, bool)> {
    decode_transaction_for_chain(reader, Chain::Litecoin)
}

pub(crate) fn decode_transaction_for_chain(
    reader: &mut Cursor<&[u8]>,
    chain: Chain,
) -> Result<(Transaction, bool)> {
    let version = transaction::Version::consensus_decode(reader)?;
    let mut inputs = Vec::<TxIn>::consensus_decode(reader)?;
    let mut flags = 0u8;
    if inputs.is_empty() {
        flags = u8::consensus_decode(reader)?;
        ensure!(
            chain != Chain::Dogecoin
                && flags != 0
                && flags & !(if chain == Chain::Litecoin { 9 } else { 1 }) == 0,
            "unsupported transaction flags {flags}"
        );
        inputs = Vec::<TxIn>::consensus_decode(reader)?;
        ensure!(
            !inputs.is_empty(),
            "extension-only transaction in transparent block"
        );
    }
    let outputs = Vec::<TxOut>::consensus_decode(reader)?;
    if flags & 1 != 0 {
        for input in &mut inputs {
            input.witness = Witness::consensus_decode(reader)?;
        }
        ensure!(
            inputs.iter().any(|input| !input.witness.is_empty()),
            "superfluous witness flag"
        );
    }
    let hogex = flags & 8 != 0;
    if hogex {
        ensure!(
            u8::consensus_decode(reader)? == 0,
            "embedded private transaction is unsupported"
        );
        ensure!(!outputs.is_empty(), "HogEx has no outputs");
    }
    let lock_time = bitcoin::absolute::LockTime::consensus_decode(reader)?;
    Ok((
        Transaction {
            version,
            lock_time,
            input: inputs,
            output: outputs,
        },
        hogex,
    ))
}

fn skip_branch(reader: &mut Cursor<&[u8]>) -> Result<()> {
    let count = VarInt::consensus_decode(reader)?.0;
    ensure!(count <= 64, "AuxPoW merkle branch exceeds size limit");
    for _ in 0..count {
        <[u8; 32]>::consensus_decode(reader)?;
    }
    Ok(())
}

pub fn block_ref(height: u32, block: &Block) -> BlockRef {
    BlockRef {
        height,
        hash: block.block_hash().to_string(),
        previous_hash: block.header.prev_blockhash.to_string(),
        timestamp: block.header.time,
    }
}

pub fn owner(script: &Script, params: impl Into<ChainParams>) -> Owner {
    Owner {
        script: hex::encode(script.as_bytes()),
        address: address(script, params),
    }
}

pub fn unspendable(script: &Script) -> bool {
    script.is_op_return() || script.len() > 10_000
}

pub fn transparent_boundary(script: &Script) -> bool {
    let bytes = script.as_bytes();
    bytes.len() == 34 && matches!(bytes[0], 0x58 | 0x59) && bytes[1] == 32
}

pub fn address(script: &Script, params: impl Into<ChainParams>) -> Option<String> {
    let params = params.into();
    let bytes = script.as_bytes();
    let (pubkey_prefix, script_prefix) = params.address_prefixes();
    let (prefix, hash) = if script.is_p2pkh() {
        (pubkey_prefix, &bytes[3..23])
    } else if script.is_p2sh() {
        (script_prefix, &bytes[2..22])
    } else if script.is_witness_program()
        && !(params.chain == Chain::Litecoin && transparent_boundary(script))
    {
        let version = if bytes[0] == 0 { 0 } else { bytes[0] - 0x50 };
        let mut data = vec![bech32::u5::try_from_u8(version).ok()?];
        data.extend_from_slice(&(&bytes[2..]).to_base32());
        let hrp = params.hrp()?;
        return bech32::encode(
            hrp,
            data,
            if version == 0 {
                Variant::Bech32
            } else {
                Variant::Bech32m
            },
        )
        .ok();
    } else {
        return None;
    };
    let mut payload = vec![prefix];
    payload.extend_from_slice(hash);
    Some(bs58::encode(payload).with_check().into_string())
}

pub fn script_for_owner(value: &str, params: impl Into<ChainParams>) -> Result<String> {
    let params = params.into();
    if let Ok(bytes) = hex::decode(value) {
        ensure!(!bytes.is_empty(), "empty owner script");
        return Ok(hex::encode(bytes));
    }
    if let Ok(bytes) = bs58::decode(value).with_check(None).into_vec() {
        ensure!(bytes.len() == 21, "invalid address length");
        let (pubkey_prefix, script_prefix) = params.address_prefixes();
        let legacy_prefix = if params.network == crate::config::Network::Mainnet {
            5
        } else {
            196
        };
        let script = if bytes[0] == pubkey_prefix {
            [
                vec![0x76, 0xa9, 0x14],
                bytes[1..].to_vec(),
                vec![0x88, 0xac],
            ]
            .concat()
        } else if bytes[0] == script_prefix
            || (params.chain == Chain::Litecoin && bytes[0] == legacy_prefix)
        {
            [vec![0xa9, 0x14], bytes[1..].to_vec(), vec![0x87]].concat()
        } else {
            bail!("address belongs to another network");
        };
        return Ok(hex::encode(script));
    }
    let (hrp, data, variant) = bech32::decode(value).context("invalid address or script hex")?;
    let expected_hrp = params
        .hrp()
        .context("selected chain has no witness addresses")?;
    ensure!(
        hrp == expected_hrp && !data.is_empty(),
        "address belongs to another network"
    );
    let version = data[0].to_u8();
    let program = Vec::<u8>::from_base32(&data[1..])?;
    ensure!(
        version <= 16 && (2..=40).contains(&program.len()),
        "invalid witness program"
    );
    ensure!(
        (version == 0 && variant == Variant::Bech32 && matches!(program.len(), 20 | 32))
            || (version > 0 && variant == Variant::Bech32m),
        "invalid witness encoding"
    );
    let mut script = vec![
        if version == 0 { 0 } else { 0x50 + version },
        program.len() as u8,
    ];
    script.extend(program);
    Ok(hex::encode(script))
}

pub fn outpoint(tx: &Transaction, vout: usize) -> OutPoint {
    OutPoint {
        txid: tx.compute_txid(),
        vout: vout as u32,
    }
}

pub fn script_from_hex(value: &str) -> Result<ScriptBuf> {
    Ok(ScriptBuf::from_bytes(hex::decode(value)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Network;
    #[test]
    fn litecoin_address_roundtrip() {
        for script in [
            "76a914111111111111111111111111111111111111111188ac",
            "a914111111111111111111111111111111111111111187",
            "00141111111111111111111111111111111111111111",
            "51201111111111111111111111111111111111111111111111111111111111111111",
        ] {
            let script_buf = script_from_hex(script).unwrap();
            for network in [Network::Mainnet, Network::Testnet, Network::Regtest] {
                let addr = address(&script_buf, network).unwrap();
                assert_eq!(script_for_owner(&addr, network).unwrap(), script);
            }
        }
    }
    #[test]
    fn native_hogex_keeps_transaction_identity() {
        use bitcoin::{hashes::Hash, Txid};
        let tx = Transaction {
            version: transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint {
                    txid: Txid::all_zeros(),
                    vout: 0,
                },
                ..Default::default()
            }],
            output: vec![TxOut {
                value: bitcoin::Amount::from_sat(1),
                script_pubkey: ScriptBuf::new(),
            }],
        };
        let raw = bitcoin::consensus::serialize(&tx);
        let mut native = raw[..4].to_vec();
        native.extend([0, 8]);
        native.extend_from_slice(&raw[4..raw.len() - 4]);
        native.push(0);
        native.extend_from_slice(&raw[raw.len() - 4..]);
        let (decoded, hogex) = decode_transaction(&mut Cursor::new(native.as_slice())).unwrap();
        assert!(hogex);
        assert_eq!(decoded, tx);
        assert_eq!(decoded.compute_txid(), tx.compute_txid());
    }
}
