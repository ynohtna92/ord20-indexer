//! OPI ticker metadata, catalog ordering and merged holder pages.
use super::super::protocol::read;
use super::{
    brc20_program as program,
    query::{amount, chain_address, deployment, scaled, Catalog, HolderPage, Ticker},
};
use crate::plugins::{brc20::execution::DESTINATION, tokens::Token};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::collections::HashSet;

impl Catalog<'_> {
    pub(super) fn token(&self, tick: &str) -> Result<Option<Ticker>> {
        let Some(value) = read(self.view, &format!("plugin/{}/token/{tick}", self.plugin))? else {
            return Ok(None);
        };
        let t: Token = serde_json::from_value(value)?;
        let (height, deploy) = deployment(self.view, self.plugin, &t)?;
        let original = deploy["original_tick"]
            .as_str()
            .context("missing original deploy ticker")?;
        let module = self.plugin == "brc20"
            && read(
                self.view,
                &format!(
                    "opi/brc20/balance/{DESTINATION}/{}",
                    hex::encode(tick.as_bytes())
                ),
            )?
            .map(|row| amount(&row, "overall_balance"))
            .transpose()?
            .unwrap_or(0)
                > 0;
        let value = json!({"tick":t.ticker,"original_tick":original,"decimals":18,"ticker_decimals":t.decimals,
            "max_supply":scaled(t.maximum.0,t.decimals)?,"minted_supply":scaled(t.minted.0,t.decimals)?,
            "remaining_supply":scaled(t.maximum.0.checked_sub(t.minted.0).context("invalid minted supply")?,t.decimals)?,
            "burned_supply":scaled(t.burned.0,t.decimals)?,"limit_per_mint":scaled(t.mint_limit.0,t.decimals)?,
            "is_self_mint":t.self_mint,"deploy_inscription_id":t.deployment,"deploy_block_height":height,
            "holders":t.holders.checked_sub(u64::from(module)).context("invalid module holder count")?,
            "prog_holders":self.cache.program.holders.get(tick).copied().unwrap_or(0)});
        Ok(Some(Ticker { token: t, value }))
    }

    pub(super) fn require_token(&self, ticker: &str) -> Result<Ticker> {
        self.token(ticker)?.context("not found: ticker not found")
    }

    pub(super) fn all_tokens(&self, prefix: &str) -> Result<Vec<Ticker>> {
        let mut rows = Vec::new();
        self.view.scan(
            format!("plugin/{}/token/{prefix}", self.plugin).as_bytes(),
            &mut |_, value| {
                let token: Token = serde_json::from_slice(value)?;
                rows.push(self.require_token(&token.ticker)?);
                Ok(())
            },
        )?;
        Ok(rows)
    }

    pub(super) fn holders(&self, ticker: &str, capacity: usize) -> Result<Vec<Value>> {
        ensure!(
            capacity <= 100_000,
            "query unavailable: holder page exceeds query memory budget; use a smaller offset"
        );
        let mut rows = HolderPage::new(capacity);
        let mut seen = HashSet::new();
        self.view.scan(format!("opi/{}/holder/{}/",self.plugin,hex::encode(ticker.as_bytes())).as_bytes(),&mut |_,bytes| {
            let row:Value=serde_json::from_slice(bytes)?;
            let script=row["pkscript"].as_str().context("missing holder script")?;
            let total=amount(&row,"overall_balance")?;
            if (self.plugin=="brc20" && script==DESTINATION) || total==0 {return Ok(())}
            let address=chain_address(self.state,script)?;
            let evm=program::evm(script)?;
            // Only positive programmable wallets participate in OPI's FULL JOIN.
            let prog=self.cache.program.balances.get(&(ticker.to_string(),evm.clone())).copied().unwrap_or(0);
            let mapped=prog>0 && address.is_some() && self.cache.mappings.get(&evm)==address.as_ref();
            if mapped {seen.insert(evm.clone());}
            rows.push(json!({"address":address,"pkscript":script,"evm_address":if mapped {Some(&evm)}else{None},"balance":total.to_string(),
                "available_balance":amount(&row,"available_balance")?.to_string(),"prog_balance":if mapped {prog.to_string()} else {"0".into()},
                "total_balance":total.checked_add(if mapped {prog}else{0}).context("holder balance overflow")?.to_string()}))?; Ok(())
        })?;
        for ((tick, evm), prog) in &self.cache.program.balances {
            if tick != ticker || *prog == 0 {
                continue;
            }
            let address = self.cache.mappings.get(evm);
            if seen.contains(evm) {
                continue;
            }
            rows.push(json!({"address":address,"pkscript":null,"evm_address":evm,"balance":"0","available_balance":"0","prog_balance":prog.to_string(),"total_balance":prog.to_string()}))?;
        }
        Ok(rows.finish())
    }
}
