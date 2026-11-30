//! Disposable, query-only view of the engine's canonical ERC-20 logs.
//! Never writes the protocol database or calls a mutating engine method.
use super::super::protocol::read;
use super::query::{chain_address, deployment, first, Cache};
use crate::{
    api::AppState,
    plugins::brc20::execution::{Engine, ACTIVATION},
    plugins::tokens::Token,
    state_hash::HashView,
    types::BlockRef,
};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use sha3::{Digest, Keccak256};
use std::collections::BTreeMap;

pub(super) const CONTROLLER: &str = "0xc54dd4581af2dbf18e4d90840226756e9d2b3cdb";
const ZERO: &str = "0x0000000000000000000000000000000000000000";

pub(super) fn keccak(bytes: &[u8]) -> String {
    format!("0x{}", hex::encode(Keccak256::digest(bytes)))
}
pub(super) fn evm(script: &str) -> Result<String> {
    let hash = keccak(&hex::decode(script)?);
    Ok(format!("0x{}", &hash[26..]))
}

#[derive(Clone, Debug)]
pub(super) struct Contract {
    pub ticker: String,
    pub ticker_hash: String,
    pub height: u32,
}

#[derive(Default)]
pub(super) struct Program {
    pub tip: Option<BlockRef>,
    pub contracts: BTreeMap<String, Contract>,
    /// (ticker, EVM address), already summed across registered contracts.
    pub balances: BTreeMap<(String, String), u128>,
    pub holders: BTreeMap<String, u64>,
}

fn word(text: &str) -> Result<Vec<u8>> {
    let data = hex::decode(text.strip_prefix("0x").context("invalid engine hex")?)?;
    ensure!(data.len() >= 32, "short engine ABI word");
    Ok(data)
}
fn topic_address(value: &Value) -> Result<String> {
    let bytes = word(value.as_str().context("invalid log topic")?)?;
    ensure!(bytes.len() == 32, "invalid address topic length");
    Ok(format!("0x{}", hex::encode(&bytes[12..32])))
}
fn quantity(value: &Value) -> Result<u64> {
    Ok(u64::from_str_radix(
        value
            .as_str()
            .and_then(|s| s.strip_prefix("0x"))
            .context("invalid log quantity")?,
        16,
    )?)
}
fn abi_name(value: Value) -> Result<String> {
    let bytes = word(value.as_str().context("invalid contract name")?)?;
    let integer = |slice: &[u8]| -> Result<usize> {
        ensure!(
            slice.len() == 32 && slice[..24].iter().all(|b| *b == 0),
            "invalid name ABI offset"
        );
        Ok(usize::try_from(u64::from_be_bytes(
            slice[24..].try_into()?,
        ))?)
    };
    let offset = integer(&bytes[..32])?;
    let length = integer(
        bytes
            .get(offset..offset.checked_add(32).context("name offset overflow")?)
            .context("short name ABI")?,
    )?;
    ensure!(length <= 256, "engine ticker name exceeds API limit");
    let start = offset.checked_add(32).context("name offset overflow")?;
    Ok(String::from_utf8(
        bytes
            .get(start..start.checked_add(length).context("name length overflow")?)
            .context("short name ABI")?
            .to_vec(),
    )?)
}

impl Program {
    pub fn sync(&mut self, engine: Option<&Engine>, tip: &BlockRef) -> Result<()> {
        self.sync_while(engine, tip, &|| true)
    }
    pub fn sync_while(
        &mut self,
        engine: Option<&Engine>,
        tip: &BlockRef,
        keep_running: &dyn Fn() -> bool,
    ) -> Result<()> {
        let result = self.sync_inner(engine, tip, keep_running);
        if result.is_err() {
            *self = Self::default();
        }
        result
    }
    fn sync_inner(
        &mut self,
        engine: Option<&Engine>,
        tip: &BlockRef,
        keep_running: &dyn Fn() -> bool,
    ) -> Result<()> {
        let Some(engine) = engine.filter(|_| tip.height >= ACTIVATION) else {
            *self = Self::default();
            self.tip = Some(tip.clone());
            return Ok(());
        };
        engine.check_hash(tip).context("query checkpoint changed")?;
        if let Some(previous) = &self.tip {
            if previous.height > tip.height || engine.check_hash(previous).is_err() {
                *self = Self::default();
            }
        }
        let mut from = self
            .tip
            .as_ref()
            .map_or(ACTIVATION, |b| b.height.saturating_add(1))
            .max(ACTIVATION);
        let created = keccak(b"BRC20Created(bytes,address)");
        let transfer = keccak(b"Transfer(address,address,uint256)");
        if self.tip.is_none() {
            log::info!(
                "Preparing BRC-20 query balances from retained execution logs at {from}/{}",
                tip.height
            );
        }
        while from <= tip.height {
            ensure!(keep_running(), "query preparation cancelled");
            // The bundled upstream defaults to six blocks per getLogs request.
            // Keep scans short so queries do not hold its database lock for long.
            let to = from.saturating_add(5).min(tip.height);
            let logs = engine.query_rpc(
                "eth_getLogs",
                json!([{
                    "fromBlock":format!("0x{from:x}"),"toBlock":format!("0x{to:x}"),
                    "topics":[[created,transfer]]
                }]),
            )?;
            let mut logs = logs.as_array().context("invalid engine logs")?.clone();
            logs.sort_by_key(|log| {
                (
                    quantity(&log["blockNumber"]).unwrap_or(u64::MAX),
                    quantity(&log["transactionIndex"]).unwrap_or(u64::MAX),
                    quantity(&log["logIndex"]).unwrap_or(u64::MAX),
                )
            });
            for log in logs {
                let height = u32::try_from(quantity(&log["blockNumber"])?)?;
                ensure!(
                    (from..=to).contains(&height),
                    "engine returned logs outside requested range"
                );
                let address = log["address"]
                    .as_str()
                    .context("missing log address")?
                    .to_ascii_lowercase();
                let topics = log["topics"].as_array().context("missing log topics")?;
                let Some(first) = topics.first().and_then(Value::as_str) else {
                    continue;
                };
                if address == CONTROLLER {
                    if first != created {
                        continue;
                    }
                    ensure!(topics.len() >= 3, "malformed BRC20Created log");
                    let contract = topic_address(&topics[2])?;
                    if self.contracts.contains_key(&contract) {
                        continue;
                    }
                    let ticker = abi_name(engine.query_rpc("eth_call", json!([{"from":ZERO,"to":contract,"data":"0x06fdde03"},format!("0x{:x}",tip.height)]))?)?;
                    self.contracts.insert(
                        contract,
                        Contract {
                            ticker,
                            ticker_hash: topics[1]
                                .as_str()
                                .context("missing ticker hash")?
                                .to_ascii_lowercase(),
                            height,
                        },
                    );
                } else if first == transfer {
                    let Some(contract) = self.contracts.get(&address) else {
                        continue;
                    };
                    ensure!(topics.len() >= 3, "malformed registered token Transfer");
                    let data = word(log["data"].as_str().context("missing transfer data")?)?;
                    ensure!(
                        data[..16].iter().all(|b| *b == 0),
                        "programmable balance exceeds 128 bits"
                    );
                    let amount = u128::from_be_bytes(data[16..32].try_into()?);
                    if amount == 0 {
                        continue;
                    }
                    let ticker = contract.ticker.clone();
                    let from = topic_address(&topics[1])?;
                    let to = topic_address(&topics[2])?;
                    if from != ZERO {
                        let balance = self.balances.entry((ticker.clone(), from)).or_default();
                        *balance = balance
                            .checked_sub(amount)
                            .context("negative programmable balance")?;
                    }
                    if to != ZERO {
                        let balance = self.balances.entry((ticker, to)).or_default();
                        *balance = balance
                            .checked_add(amount)
                            .context("programmable balance overflow")?;
                    }
                }
            }
            from = to.checked_add(1).context("engine log height overflow")?;
            if (to - ACTIVATION) % 6000 == 5999 {
                log::info!("Preparing BRC-20 query balances: {to}/{}", tip.height);
            }
        }
        engine.check_hash(tip).context("query checkpoint changed")?;
        self.holders.clear();
        for ((ticker, _), amount) in &self.balances {
            if *amount > 0 {
                *self.holders.entry(ticker.clone()).or_default() += 1;
            }
        }
        self.tip = Some(tip.clone());
        Ok(())
    }
    pub fn first_contract(&self, ticker: &str) -> Option<&str> {
        self.contracts
            .iter()
            .filter(|(_, c)| c.ticker == ticker)
            .min_by(|a, b| a.1.height.cmp(&b.1.height).then_with(|| a.0.cmp(b.0)))
            .map(|(address, _)| address.as_str())
    }
}

pub(super) fn mappings(
    cache: &mut Cache,
    view: &dyn HashView,
    tip: &BlockRef,
    state: &AppState,
) -> Result<()> {
    let valid = cache
        .mapping_tip
        .as_ref()
        .map(|old| -> Result<bool> {
            Ok(old.height <= tip.height
                && read(view, &format!("opi/brc20/hash/{:010}", old.height))?
                    .is_some_and(|h| h["block_hash"] == old.hash))
        })
        .transpose()?
        .unwrap_or(false);
    let mut add = |script: &str| -> Result<()> {
        if let Some(address) = chain_address(state, script)? {
            cache.mappings.insert(evm(script)?, address);
        }
        Ok(())
    };
    if !valid {
        // Seek once per owner, skipping every ticker and historical descendant.
        // This reads existing current balances, not the inscription/UTXO archive.
        let prefix = "opi/brc20/balance/";
        let mut start = prefix.as_bytes().to_vec();
        let mut end = start.clone();
        end.push(255);
        loop {
            let Some((key, _)) = first(view, &start, &end)? else {
                break;
            };
            let script = std::str::from_utf8(&key)?
                .strip_prefix(prefix)
                .context("mapping escaped range")?
                .split('/')
                .next()
                .context("missing mapping script")?;
            add(script)?;
            start = format!("{prefix}{script}0").into_bytes();
        }
        view.scan(b"plugin/brc20/token/", &mut |_, bytes| {
            let token: Token = serde_json::from_slice(bytes)?;
            let (_, deploy) = deployment(view, "brc20", &token)?;
            add(deploy["deployer_pkScript"]
                .as_str()
                .context("missing deployer script")?)
        })?;
        view.scan(b"plugin/brc20/predeploy/", &mut |_, bytes| {
            let row: Value = serde_json::from_slice(bytes)?;
            add(row["predeployer"]["script"]
                .as_str()
                .context("missing predeployer script")?)
        })?;
        // Program/withdraw inscriptions can introduce a Bitcoin party that
        // has never held a Bitcoin-side token balance. Used notes are retained.
        for prefix in [
            b"plugin/brc20/program/".as_slice(),
            b"plugin/brc20/withdraw/",
        ] {
            view.scan(prefix, &mut |_, bytes| {
                let row: Value = serde_json::from_slice(bytes)?;
                add(row["owner"]["script"]
                    .as_str()
                    .context("missing program owner script")?)
            })?;
        }
    } else if let Some(old) = &cache.mapping_tip {
        let start = format!("opi/brc20/activity/{:010}/", old.height.saturating_add(1));
        let end = format!("opi/brc20/activity/{:010}/", tip.height.saturating_add(1));
        view.scan_range(start.as_bytes(), end.as_bytes(), None, &mut |_, bytes| {
            let row: Value = serde_json::from_slice(bytes)?;
            let kind = row["event_type"].as_str().unwrap_or_default();
            let field = match kind {
                "deploy-inscribe" => "deployer_pkScript",
                "mint-inscribe" => "minted_pkScript",
                "predeploy-inscribe" => "predeployer_pkScript",
                _ if kind.ends_with("-inscribe") => "source_pkScript",
                _ => "spent_pkScript",
            };
            if let Some(script) = row[field].as_str() {
                add(script)?;
            }
            Ok(true)
        })?;
    }
    cache.mapping_tip = Some(tip.clone());
    Ok(())
}
