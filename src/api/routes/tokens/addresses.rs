//! Chain-native address balances, with optional Bitcoin programmable holdings.
use super::super::protocol::read;
use super::{
    brc20_program as program,
    query::{amount, first, is_evm, Catalog, Parameters},
};
use crate::plugins::brc20::execution::DESTINATION;
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;

impl Catalog<'_> {
    pub(super) fn native_balances(&self, address: &str) -> Result<BTreeMap<String, Value>> {
        let Ok(script) =
            crate::chain::script_for_owner(address, self.state.store.manifest.params())
        else {
            return Ok(BTreeMap::new());
        };
        // OPI selects its wallet column by the supplied chain address. The
        // native owner parser also accepts raw scripts, which this route must
        // not treat as addresses.
        if super::query::chain_address(self.state, &script)?.as_deref() != Some(address) {
            return Ok(BTreeMap::new());
        }
        let prefix = format!("opi/{}/balance/{script}/", self.plugin);
        let mut start = prefix.clone().into_bytes();
        let mut end = prefix.clone().into_bytes();
        end.push(255);
        let mut rows = BTreeMap::new();
        loop {
            let Some((key, row)) = first(self.view, &start, &end)? else {
                break;
            };
            let rest = std::str::from_utf8(&key)?
                .strip_prefix(&prefix)
                .context("balance escaped range")?;
            let ticker_hex = rest.split('/').next().context("missing balance ticker")?;
            let tick = String::from_utf8(hex::decode(ticker_hex)?)?;
            if (self.plugin != "brc20" || script != DESTINATION)
                && !rest.contains('/')
                && amount(&row, "overall_balance")? > 0
            {
                rows.insert(tick, row);
            }
            start = format!("{prefix}{ticker_hex}0").into_bytes();
        }
        Ok(rows)
    }

    pub(super) fn address_balances(&self, p: &Parameters) -> Result<Value> {
        let asked = p.required("address", 128)?;
        let (address, evm) = if is_evm(asked) {
            let evm = asked.to_ascii_lowercase();
            (self.cache.mappings.get(&evm).cloned(), Some(evm))
        } else {
            let evm = crate::chain::script_for_owner(asked, self.state.store.manifest.params())
                .ok()
                .and_then(|s| program::evm(&s).ok())
                .filter(|evm| self.cache.mappings.get(evm).is_some_and(|a| a == asked));
            (Some(asked.to_string()), evm)
        };
        let native = address
            .as_deref()
            .map(|address| self.native_balances(address))
            .transpose()?
            .unwrap_or_default();
        let mut balances: BTreeMap<String, (u128, u128, u128)> = BTreeMap::new();
        for (tick, row) in native {
            balances.insert(
                tick,
                (
                    amount(&row, "overall_balance")?,
                    amount(&row, "available_balance")?,
                    0,
                ),
            );
        }
        if let Some(evm) = &evm {
            for ((tick, wallet), amount) in &self.cache.program.balances {
                if wallet == evm && *amount > 0 {
                    balances.entry(tick.clone()).or_default().2 = *amount;
                }
            }
        }
        let rows=balances.into_iter().map(|(tick,(balance,available,prog))| -> Result<Value> {
            let token=read(self.view,&format!("plugin/{}/token/{tick}",self.plugin))?;
            Ok(json!({"tick":tick,"decimals":18,"ticker_decimals":token.as_ref().map(|t|t["decimals"].clone()),"balance":balance.to_string(),"available_balance":available.to_string(),"prog_balance":prog.to_string(),"total_balance":balance.checked_add(prog).context("wallet balance overflow")?.to_string()}))
        }).collect::<Result<Vec<_>>>()?;
        Ok(p.page()?.finish(
            json!({"address":address,"evm_address":evm,"block_height":self.tip.height}),
            rows,
            "balances",
        ))
    }
}
