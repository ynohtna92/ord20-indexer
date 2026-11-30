//! The four OPI Blockscout explorer response contracts.
use super::super::protocol::read;
use super::query::{amount, like, parse_offset, Catalog, Parameters};
use anyhow::Result;
use serde_json::{json, Value};

impl Catalog<'_> {
    pub(super) fn explorer(&self, action: &str, evm: &str) -> Result<Value> {
        let btc = self.cache.mappings.get(&evm.to_ascii_lowercase());
        if action.starts_with("explorer/btc_address/") {
            return Ok(json!({"btc_address":btc}));
        }
        let mut balances = btc
            .map(|a| self.native_balances(a))
            .transpose()?
            .unwrap_or_default();
        // Explorer routes include the BRC2.0 module only if mapped; normal wallets
        // use the same positive Bitcoin balances as the upstream explorer.
        if action.starts_with("explorer/address_tabs_counters/") {
            return Ok(
                json!({"internal_transactions_count":0,"logs_count":0,"token_balances_count":balances.len(),"token_transfers_count":0,"transactions_count":0,"validations_count":0,"withdrawals_count":0}),
            );
        }
        let mut rows=balances.iter_mut().map(|(tick,row)| -> Result<Value> {
            let token=read(self.view,&format!("plugin/brc20/token/{tick}"))?;
            Ok(json!({"external_token_name":tick,"external_value":row["overall_balance"],"external_decimals":token.map(|t|t["decimals"].to_string()).unwrap_or("null".into())}))
        }).collect::<Result<Vec<_>>>()?;
        rows.sort_by(|a, b| {
            amount(b, "external_value")
                .expect("validated balance")
                .cmp(&amount(a, "external_value").expect("validated balance"))
        });
        Ok(json!({"items":rows}))
    }

    pub(super) fn explorer_tokens(&self, p: &Parameters) -> Result<Value> {
        let q = p.optional("q", 256)?.unwrap_or_default();
        let offset = parse_offset(p.optional("items_count", 256)?.unwrap_or("0"))?;
        let asc = p
            .optional("order", 256)?
            .is_some_and(|s| s.eq_ignore_ascii_case("asc"));
        let mut rows = self.all_tokens("")?;
        let pattern = format!("%{}%", self.normalize(q));
        let mut matches = Vec::new();
        for row in rows.drain(..) {
            if row.token.holders > 0 && like(&row.token.ticker, &pattern)? {
                matches.push(row)
            }
        }
        matches.sort_by(|a, b| {
            let order = a.token.holders.cmp(&b.token.holders);
            (if asc { order } else { order.reverse() })
                .then_with(|| a.token.ticker.cmp(&b.token.ticker))
        });
        let has_more = matches.len().saturating_sub(offset) > 50;
        let page = matches
            .into_iter()
            .skip(offset)
            .take(50)
            .collect::<Vec<_>>();
        let next=page.last().filter(|_|has_more).map(|row|json!({"holder_count":row.token.holders,"items_count":offset+50,"name":row.token.ticker,"market_cap":null}));
        let items=page.into_iter().map(|r|json!({"address":"","type":"ERC-20","symbol":r.token.ticker,"name":r.token.ticker,
            "decimals":r.token.decimals.to_string(),"holders":r.token.holders.to_string(),"exchange_rate":null,"total_supply":r.value["minted_supply"],"icon_url":null,"circulating_market_cap":null})).collect::<Vec<_>>();
        Ok(json!({"items":items,"next_page_params":next}))
    }
}
