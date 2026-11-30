//! Doginals scriptSig push-data/countdown format. See docs/chain-profiles.md.
//! Partial text is compressed; media bodies and complete transaction copies are
//! never retained. Assembly changes share the host's atomic block/undo journal.
use crate::{envelope::Payload, store::State};
use anyhow::{ensure, Context, Result};
use bitcoin::{script::Instruction, OutPoint, Script, Transaction};
use serde::{Deserialize, Serialize};
use std::io::Read;

pub(crate) fn hash_partial(bytes: &[u8]) -> Result<serde_json::Value> {
    use bitcoin::hashes::{sha256, Hash};
    ensure!(bytes.len() >= 8, "truncated Doginal partial value");
    let mut data = Vec::new();
    zstd::stream::read::Decoder::new(&bytes[8..])?
        .take((MAX_ASSEMBLY_BYTES + 4097) as u64)
        .read_to_end(&mut data)?;
    ensure!(
        data.len() <= MAX_ASSEMBLY_BYTES + 4096,
        "Doginal partial exceeds hash assembly budget"
    );
    let partial: Partial = bincode::deserialize(&data)?;
    Ok(
        serde_json::json!({"value":u64::from_le_bytes(bytes[..8].try_into()?).to_string(),"id":partial.id,"remaining":partial.remaining,"content_type_hex":hex::encode(partial.content_type),"body_bytes":partial.body.as_ref().map(Vec::len),"body_sha256":partial.body.as_ref().map(|b|sha256::Hash::hash(b).to_string())}),
    )
}

const MAX_ASSEMBLY_BYTES: usize = 128 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Partial {
    id: String,
    remaining: u32,
    content_type: Vec<u8>,
    body: Option<Vec<u8>>,
}

pub struct Complete {
    pub id: String,
    pub payload: Payload,
}

pub fn partial_key(outpoint: OutPoint) -> Vec<u8> {
    format!("doginals/partial/{outpoint}").into_bytes()
}

pub fn starts(tx: &Transaction) -> bool {
    tx.input.first().is_some_and(|input| {
        matches!(input.script_sig.instructions().next(), Some(Ok(Instruction::PushBytes(bytes))) if bytes.as_bytes() == b"ord")
    })
}

fn pushes(script: &Script) -> Option<Vec<Vec<u8>>> {
    script
        .instructions()
        .map(|instruction| match instruction.ok()? {
            Instruction::PushBytes(bytes) => Some(bytes.as_bytes().to_vec()),
            Instruction::Op(op) if (0x51..=0x60).contains(&op.to_u8()) => {
                Some(vec![op.to_u8() - 0x50])
            }
            _ => None,
        })
        .collect()
}

fn number(bytes: &[u8]) -> Option<u32> {
    if bytes.len() > 4 {
        return None;
    }
    let mut value = [0; 4];
    value[..bytes.len()].copy_from_slice(bytes);
    Some(u32::from_le_bytes(value))
}

pub fn process(
    tx: &Transaction,
    state: &mut State<'_>,
    occupied: bool,
) -> Result<Option<Complete>> {
    let Some(input) = tx.input.first() else {
        return Ok(None);
    };
    let previous = state.bytes(&partial_key(input.previous_output))?;
    // A partial can only be continued in input zero. Spending it elsewhere
    // invalidates the assembly and releases its storage, with exact undo.
    for (index, input) in tx.input.iter().enumerate() {
        let key = partial_key(input.previous_output);
        if (index == 0 && previous.is_some()) || (index != 0 && state.bytes(&key)?.is_some()) {
            state.remove(&key)?;
        }
    }
    if occupied {
        return Ok(None);
    }
    let Some(pushes) = pushes(&input.script_sig) else {
        return Ok(None);
    };
    let (mut partial, fields) = if let Some(previous) = previous {
        ensure!(
            previous.len() >= 8,
            "truncated Doginal partial output value"
        );
        let mut bytes = Vec::new();
        zstd::stream::read::Decoder::new(&previous[8..])?
            .take((MAX_ASSEMBLY_BYTES + 4097) as u64)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= MAX_ASSEMBLY_BYTES + 4096,
            "Doginal partial exceeds assembly budget"
        );
        let partial: Partial = bincode::deserialize(&bytes).context("invalid Doginal partial")?;
        if pushes.len() < 2 || number(&pushes[0]) != partial.remaining.checked_sub(1) {
            return Ok(None);
        }
        (partial, pushes.as_slice())
    } else {
        if pushes.len() < 3 || pushes[0] != b"ord" {
            return Ok(None);
        }
        let Some(remaining) = number(&pushes[1]).filter(|n| *n > 0) else {
            return Ok(None);
        };
        let content_type = pushes[2].clone();
        let text = std::str::from_utf8(&content_type).ok().is_some_and(|mime| {
            matches!(
                mime.split(';').next().unwrap_or("").trim(),
                "text/plain" | "application/json" | "application/json5"
            )
        });
        (
            Partial {
                id: format!("{}i0", tx.compute_txid()),
                remaining,
                content_type,
                body: text.then(Vec::new),
            },
            &pushes[3..],
        )
    };
    for pair in fields.chunks_exact(2) {
        if partial.remaining == 0 {
            break;
        }
        if number(&pair[0]) != partial.remaining.checked_sub(1) {
            break;
        }
        if let Some(body) = &mut partial.body {
            ensure!(
                body.len().saturating_add(pair[1].len()) <= MAX_ASSEMBLY_BYTES,
                "Doginal text body exceeds 128 MiB assembly budget; block was not committed"
            );
            body.extend_from_slice(&pair[1]);
        }
        partial.remaining -= 1;
    }
    if partial.remaining == 0 {
        return Ok(Some(Complete {
            id: partial.id,
            payload: Payload {
                body: partial.body,
                content_type: Some(partial.content_type),
                ..Default::default()
            },
        }));
    }
    // The canonical multipart minter continues by spending output zero.
    if tx.output.first().is_some_and(|output| {
        output.value.to_sat() > 0 && !crate::chain::unspendable(&output.script_pubkey)
    }) {
        // Value prefix lets the planner resolve a completion's parent without
        // downloading its transaction again or decompressing its partial body.
        let mut bytes = tx.output[0].value.to_sat().to_le_bytes().to_vec();
        bytes.extend(zstd::stream::encode_all(
            bincode::serialize(&partial)?.as_slice(),
            1,
        )?);
        state.put_bytes(&partial_key(crate::chain::outpoint(tx, 0)), &bytes)?;
    }
    Ok(None)
}
