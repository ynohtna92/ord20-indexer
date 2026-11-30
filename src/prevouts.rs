//! Immutable output-value cache. It contains no ownership or protocol state.
use crate::{
    chain::decode_transaction_for_chain,
    config::{Chain, PrevoutMode},
    source::Core,
};
use anyhow::{bail, ensure, Context, Result};
use bitcoin::{Block, OutPoint, Txid};
use futures::{stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::Ordering;

pub type InputValues = HashMap<OutPoint, u64>;

#[derive(Clone, Debug, Default, Serialize)]
pub struct LookupStats {
    /// Historical transaction RPC methods (not HTTP requests).
    pub rpc_requests: u64,
    pub http_requests: u64,
    pub block_requests: u64,
    pub block_inputs: u64,
    pub response_bytes: u64,
    pub cache_hits: u64,
    pub cache_entries: usize,
}

pub(crate) struct PrevoutCache {
    values: InputValues,
    order: VecDeque<OutPoint>,
    capacity: usize,
    pub(crate) stats: LookupStats,
}

#[derive(Deserialize)]
struct BlockInputs {
    hash: bitcoin::BlockHash,
    tx: Vec<TransactionInputs>,
}
#[derive(Deserialize)]
struct TransactionInputs {
    txid: Txid,
    vin: Vec<PreviousInput>,
}
#[derive(Deserialize)]
struct PreviousInput {
    txid: Option<Txid>,
    vout: Option<u32>,
    prevout: Option<PreviousOutput>,
}
#[derive(Deserialize)]
struct PreviousOutput {
    value: serde_json::Number,
}

/// Core amounts are JSON numbers; preserve decimal/exponent precision without f64.
fn native_units(number: &serde_json::Number) -> Result<u64> {
    let text = number.to_string();
    ensure!(!text.starts_with('-'), "negative Core output value");
    let (mantissa, exponent) =
        text.split_once(['e', 'E'])
            .map_or(Ok((text.as_str(), 0i32)), |(m, e)| {
                Ok::<_, anyhow::Error>((
                    m,
                    e.parse::<i32>().context("invalid Core value exponent")?,
                ))
            })?;
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    ensure!(
        !whole.is_empty()
            && whole
                .bytes()
                .chain(fraction.bytes())
                .all(|byte| byte.is_ascii_digit()),
        "invalid Core output value"
    );
    let digits = format!("{whole}{fraction}");
    let mut value: u128 = digits
        .parse()
        .context("Core output value exceeds precision limit")?;
    if value == 0 {
        return Ok(0);
    }
    let shift = i64::from(exponent) + 8 - fraction.len() as i64;
    ensure!(
        (-38..=38).contains(&shift),
        "Core output value exponent out of range"
    );
    let factor = 10u128
        .checked_pow(shift.unsigned_abs() as u32)
        .context("Core value overflow")?;
    if shift >= 0 {
        value = value
            .checked_mul(factor)
            .context("Core output value overflow")?;
    } else {
        ensure!(
            value.is_multiple_of(factor),
            "Core output value contains a fraction of a native unit"
        );
        value /= factor;
    }
    u64::try_from(value).context("Core output value exceeds u64")
}

impl PrevoutCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            values: HashMap::new(),
            order: VecDeque::new(),
            capacity,
            stats: LookupStats::default(),
        }
    }

    fn insert(&mut self, outpoint: OutPoint, value: u64) {
        if self.capacity == 0 || self.values.contains_key(&outpoint) {
            return;
        }
        while self.values.len() >= self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.values.remove(&oldest);
            }
        }
        self.order.push_back(outpoint);
        self.values.insert(outpoint, value);
    }
}

impl Core {
    async fn supports_block_inputs(&self) -> Result<bool> {
        if self.chain != Chain::Bitcoin || self.prevout_mode == PrevoutMode::Transactions {
            return Ok(false);
        }
        match self.block_prevout_support.load(Ordering::Relaxed) {
            1 => return Ok(true),
            2 => return Ok(false),
            _ => {}
        }
        // Litecoin/Dogecoin may accept verbosity=3 but silently return verbosity=2.
        // Probe the documented feature instead of trusting success or a version number.
        let help = match self.call::<String>("help", json!(["getblock"])).await {
            Ok(help) => help,
            Err(error) if self.prevout_mode == PrevoutMode::Auto => {
                log::debug!(
                    "Core block-input capability probe unavailable; using transactions: {error:#}"
                );
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        let supported = help.contains("prevout") && help.contains('3');
        self.block_prevout_support
            .store(if supported { 1 } else { 2 }, Ordering::Relaxed);
        log::info!("Bitcoin block-input RPC supported: {supported}");
        Ok(supported)
    }

    async fn read_block_inputs(&self, block: &Block, values: &mut InputValues) -> Result<()> {
        let response: BlockInputs = self
            .call("getblock", json!([block.block_hash().to_string(), 3]))
            .await?;
        ensure!(
            response.hash == block.block_hash(),
            "Core block-input hash mismatch"
        );
        ensure!(
            response.tx.len() == block.txdata.len(),
            "Core block-input transaction count mismatch"
        );
        let mut discovered = InputValues::new();
        for (reference, transaction) in response.tx.into_iter().zip(&block.txdata) {
            ensure!(
                reference.txid == transaction.compute_txid(),
                "Core block-input transaction ID/order mismatch"
            );
            ensure!(
                reference.vin.len() == transaction.input.len(),
                "Core block-input input count mismatch"
            );
            if transaction.is_coinbase() {
                continue;
            }
            for (reference, input) in reference.vin.into_iter().zip(&transaction.input) {
                let outpoint = input.previous_output;
                ensure!(
                    reference.txid == Some(outpoint.txid) && reference.vout == Some(outpoint.vout),
                    "Core block-input outpoint mismatch"
                );
                if let Some(previous) = reference.prevout {
                    let amount = native_units(&previous.value)?;
                    if let Some(existing) = values.get(&outpoint) {
                        ensure!(
                            *existing == amount,
                            "Core block-input value disagrees with known output"
                        );
                    }
                    if let Some(existing) = discovered.insert(outpoint, amount) {
                        ensure!(existing == amount, "conflicting Core block-input values");
                    }
                }
            }
        }
        // Missing undo fields are not zero-valued outputs: resolve them through txindex.
        let mut cache = self.prevouts.lock().expect("prevout cache poisoned");
        cache.stats.block_inputs += discovered.len() as u64;
        for (outpoint, amount) in discovered {
            values.insert(outpoint, amount);
            cache.insert(outpoint, amount);
        }
        Ok(())
    }

    pub fn lookup_stats(&self) -> LookupStats {
        let cache = self.prevouts.lock().expect("prevout cache poisoned");
        LookupStats {
            cache_entries: cache.values.len(),
            ..cache.stats.clone()
        }
    }

    pub async fn require_transaction_index(&self) -> Result<()> {
        if self.chain == Chain::Dogecoin {
            // Core 1.14 has no getindexinfo RPC. A historical, non-genesis
            // coinbase cannot be answered from the mempool, so probe txindex
            // without a blockhash hint. Lazy prevout reads remain fail-closed.
            let tip = self.info().await?.blocks;
            ensure!(
                tip > 0,
                "Dogecoin txindex cannot be checked until a non-genesis block exists"
            );
            let height = self
                .chain
                .params(self.network)
                .first_inscription()
                .max(1)
                .min(tip);
            let block = self.fetch(height, self.hash(height).await?).await?;
            let txid = block.decoded.block.txdata[0].compute_txid();
            let raw: String = self.call("getrawtransaction", json!([txid.to_string(), false])).await.context("Dogecoin sparse indexing requires txindex=1; historical transaction lookup failed")?;
            let bytes = hex::decode(raw)?;
            let mut reader = std::io::Cursor::new(bytes.as_slice());
            let (tx, _) = decode_transaction_for_chain(&mut reader, self.chain)?;
            ensure!(
                reader.position() == bytes.len() as u64 && tx.compute_txid() == txid,
                "Dogecoin txindex probe returned an invalid transaction"
            );
            return Ok(());
        }
        let indexes: Value = self
            .call("getindexinfo", json!(["txindex"]))
            .await
            .context("sparse indexing requires Core's synchronized txindex")?;
        ensure!(indexes["txindex"]["synced"] == true,
            "sparse indexing requires txindex=1 and a synchronized transaction index; node configuration was not changed");
        Ok(())
    }

    /// Values from this block and the bounded cache precede any historical RPC.
    /// A transaction is fetched once for all requested outputs, with its txid verified.
    pub async fn resolve_inputs(
        &self,
        block: &Block,
        values: &mut InputValues,
        requested: &[OutPoint],
        concurrency: usize,
    ) -> Result<()> {
        let local: HashMap<_, _> = block
            .txdata
            .iter()
            .map(|tx| (tx.compute_txid(), tx))
            .collect();
        let mut pending: BTreeMap<Txid, Vec<OutPoint>> = BTreeMap::new();
        {
            let mut cache = self.prevouts.lock().expect("prevout cache poisoned");
            for outpoint in requested {
                if values.contains_key(outpoint) {
                    continue;
                }
                if let Some(tx) = local.get(&outpoint.txid) {
                    let output = tx
                        .output
                        .get(outpoint.vout as usize)
                        .context("same-block prevout index is invalid")?;
                    values.insert(*outpoint, output.value.to_sat());
                } else if let Some(value) = cache.values.get(outpoint).copied() {
                    values.insert(*outpoint, value);
                    cache.stats.cache_hits += 1;
                } else {
                    pending.entry(outpoint.txid).or_default().push(*outpoint);
                }
            }
        }
        let missing_inputs: usize = pending.values().map(Vec::len).sum();
        let block_inputs: usize = block
            .txdata
            .iter()
            .skip(1)
            .map(|transaction| transaction.input.len())
            .sum();
        // Full-block JSON is wasteful when only a few inscriptions need values.
        let use_block = self.prevout_mode == PrevoutMode::Block
            || (pending.len() >= 32 && missing_inputs.saturating_mul(4) >= block_inputs);
        if use_block && !pending.is_empty() && self.supports_block_inputs().await? {
            if let Err(error) = self.read_block_inputs(block, values).await {
                if self.prevout_mode != PrevoutMode::Auto
                    || !error.is::<crate::source::ResponseTooLarge>()
                {
                    return Err(error);
                }
                log::warn!("Bitcoin block-input response exceeded the size limit; using bounded transaction batches");
            }
            pending.retain(|_, outputs| {
                outputs.retain(|outpoint| !values.contains_key(outpoint));
                !outputs.is_empty()
            });
        } else if self.prevout_mode == PrevoutMode::Block && !pending.is_empty() {
            bail!("PREVOUT_MODE=block requires Bitcoin Core getblock verbosity 3 with prevout support");
        }
        let pending: Vec<_> = pending.into_iter().collect();
        let batches: Vec<_> = pending
            .chunks(self.prevout_batch_size)
            .map(|batch| batch.to_vec())
            .collect();
        let mut results = stream::iter(batches)
            .map(|batch| async move {
                let params = batch
                    .iter()
                    .map(|(txid, _)| json!([txid.to_string(), false]))
                    .collect();
                let raw: Vec<String> = self
                    .call_many("getrawtransaction", params)
                    .await
                    .context("resolve historical transactions; txindex must remain available")?;
                let mut decoded = Vec::with_capacity(batch.len());
                for ((txid, requested), raw) in batch.into_iter().zip(raw) {
                    let bytes = hex::decode(raw).context("invalid previous transaction hex")?;
                    let mut reader = std::io::Cursor::new(bytes.as_slice());
                    let (transaction, _) = decode_transaction_for_chain(&mut reader, self.chain)?;
                    ensure!(
                        reader.position() == bytes.len() as u64,
                        "trailing previous transaction bytes"
                    );
                    ensure!(
                        transaction.compute_txid() == txid,
                        "previous transaction ID mismatch"
                    );
                    decoded.push((txid, requested, transaction.output));
                }
                Ok::<_, anyhow::Error>(decoded)
            })
            .buffer_unordered(concurrency.clamp(1, 16));
        while let Some(result) = results.next().await {
            for (txid, requested, outputs) in result? {
                for outpoint in requested {
                    let output = outputs
                        .get(outpoint.vout as usize)
                        .context("previous output index is invalid")?;
                    values.insert(outpoint, output.value.to_sat());
                }
                let mut cache = self.prevouts.lock().expect("prevout cache poisoned");
                for (vout, output) in outputs.iter().enumerate() {
                    cache.insert(
                        OutPoint {
                            txid,
                            vout: u32::try_from(vout)?,
                        },
                        output.value.to_sat(),
                    );
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::hashes::Hash;
    #[test]
    fn core_amounts_are_exact_native_units() {
        for (text, expected) in [
            ("0", 0),
            ("1e-8", 1),
            ("0.00000001", 1),
            ("1.23456789", 123456789),
            ("5e1", 5000000000),
            ("184467440737.09551615", u64::MAX),
        ] {
            let number = serde_json::from_str(text).unwrap();
            assert_eq!(native_units(&number).unwrap(), expected, "{text}");
        }
        for text in ["-1", "0.000000001", "1e-9", "1e40", "184467440737.09551616"] {
            assert!(
                native_units(&serde_json::from_str(text).unwrap()).is_err(),
                "{text}"
            );
        }
    }
    #[test]
    fn cache_evicts_old_values_without_growing() {
        let mut cache = PrevoutCache::new(2);
        for vout in 0..100 {
            cache.insert(
                OutPoint {
                    txid: Txid::all_zeros(),
                    vout,
                },
                vout as u64,
            );
        }
        assert_eq!(cache.values.len(), 2);
        assert_eq!(cache.order.len(), 2);
        assert!(cache.values.contains_key(&OutPoint {
            txid: Txid::all_zeros(),
            vout: 99
        }));
        assert!(!cache.values.contains_key(&OutPoint {
            txid: Txid::all_zeros(),
            vout: 0
        }));
    }
}
