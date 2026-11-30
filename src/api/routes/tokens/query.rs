//! OPI's current ticker, address balance and Blockscout query contracts.
use super::super::protocol::{failure, json_response};
use super::brc20_program::{self as program, Program};
use crate::{
    api::{AppState, HASH_JOBS},
    plugins::{tokens::Token, PluginKind},
    state_hash::HashView,
    types::BlockRef,
};
use anyhow::{bail, ensure, Context, Result};
use axum::{
    extract::{OriginalUri, Path, RawQuery, State},
    http::StatusCode,
    response::Response,
    routing::get,
    Extension, Router,
};
use serde_json::{json, Value};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BinaryHeap, HashMap},
    sync::{Arc, Mutex},
};

#[derive(Default)]
pub(super) struct Cache {
    pub(super) program: Program,
    pub(super) mappings: BTreeMap<String, String>,
    pub(super) mapping_tip: Option<BlockRef>,
}

pub(super) fn routes() -> Router<AppState> {
    let mut router = Router::new();
    for path in [
        "ticker",
        "ticker/by_contract",
        "tickers",
        "ticker/holders",
        "address/balances",
        "explorer/tokens",
    ] {
        router = router.route(&format!("/v1/{{plugin}}/{path}"), get(request));
    }
    for resource in ["btc_address", "balances", "address_tabs_counters"] {
        router = router.route(
            &format!("/v1/{{plugin}}/explorer/{resource}/{{evm_address}}"),
            get(request),
        );
    }
    router.layer(Extension(Arc::new(Mutex::new(Cache::default()))))
}

#[derive(Default)]
pub(super) struct Parameters(HashMap<String, String>);
impl Parameters {
    fn parse(raw: &str) -> Result<Self> {
        let mut url = reqwest::Url::parse("http://query.invalid/")?;
        url.set_query(Some(raw));
        let mut values = HashMap::new();
        for (key, value) in url.query_pairs() {
            let base = key.split('[').next().unwrap_or_default();
            if ![
                "ticker",
                "contract_address",
                "sort",
                "order",
                "search",
                "offset",
                "limit",
                "address",
                "q",
                "items_count",
            ]
            .contains(&base)
            {
                continue;
            }
            ensure!(
                base == key && !values.contains_key(base),
                "bad request: {base} must be a single value"
            );
            values.insert(key.into_owned(), value.into_owned());
        }
        Ok(Self(values))
    }
    pub(super) fn optional(&self, key: &str, max: usize) -> Result<Option<&str>> {
        let value = self.0.get(key).map(String::as_str);
        if let Some(value) = value {
            ensure!(
                value.len() <= max && !value.contains('\0'),
                "bad request: {key} must be at most {max} bytes without NUL"
            );
        }
        Ok(value)
    }
    pub(super) fn required(&self, key: &str, max: usize) -> Result<&str> {
        self.optional(key, max)?
            .filter(|v| !v.is_empty())
            .with_context(|| format!("bad request: {key} is required"))
    }
    fn integer(&self, key: &str, default: usize, min: usize, max: usize) -> Result<usize> {
        let Some(value) = self.0.get(key) else {
            return Ok(default);
        };
        let parsed =
            (!value.is_empty() && value.len() <= 18 && value.bytes().all(|b| b.is_ascii_digit()))
                .then(|| value.parse::<usize>().ok())
                .flatten();
        parsed
            .filter(|n| (min..=max).contains(n))
            .with_context(|| format!("bad request: {key} must be an integer from {min} to {max}"))
    }
    pub(super) fn page(&self) -> Result<Page> {
        Ok(Page {
            offset: self.integer("offset", 0, 0, 1_000_000_000)?,
            limit: self.integer("limit", 100, 1, 500)?,
        })
    }
}
pub(super) struct Page {
    pub(super) offset: usize,
    pub(super) limit: usize,
}
impl Page {
    pub(super) fn finish(&self, mut result: Value, rows: Vec<Value>, field: &str) -> Value {
        let has_more = rows.len().saturating_sub(self.offset) > self.limit;
        result[field] = json!(rows
            .into_iter()
            .skip(self.offset)
            .take(self.limit)
            .collect::<Vec<_>>());
        result["offset"] = json!(self.offset);
        result["limit"] = json!(self.limit);
        result["has_more"] = json!(has_more);
        result
    }
}

async fn request(
    State(state): State<AppState>,
    Path(path): Path<HashMap<String, String>>,
    OriginalUri(uri): OriginalUri,
    RawQuery(raw): RawQuery,
    Extension(cache): Extension<Arc<Mutex<Cache>>>,
) -> Response {
    let plugin = path.get("plugin").map(String::as_str).unwrap_or_default();
    let Some(implementation) = state.registry.plugin(plugin) else {
        return failure(StatusCode::NOT_FOUND, "plugin is disabled");
    };
    if implementation.kind() != PluginKind::Tokens {
        return failure(
            StatusCode::NOT_FOUND,
            "endpoint is unavailable for this plugin",
        );
    }
    if !implementation.standard() {
        return failure(
            StatusCode::CONFLICT,
            "Standard protocol rules are not enabled",
        );
    }
    if let Err(error) = crate::api::index_ready(&state) {
        return failure(error.0, error.1);
    }
    let params = match Parameters::parse(raw.as_deref().unwrap_or_default()) {
        Ok(params) => params,
        Err(error) => return failure(StatusCode::BAD_REQUEST, error),
    };
    let action = uri
        .path()
        .strip_prefix(&format!("/v1/{plugin}/"))
        .unwrap_or_default()
        .to_string();
    if plugin != "brc20" && (action == "ticker/by_contract" || action.starts_with("explorer/")) {
        return failure(
            StatusCode::NOT_FOUND,
            "programmable endpoint is unavailable for this plugin",
        );
    }
    if let Err(error) = validate(&params, &action) {
        return failure(StatusCode::BAD_REQUEST, error);
    }
    if implementation.engine().is_some() {
        let tip = match state.store.tip() {
            Ok(tip) => tip,
            Err(error) => return failure(StatusCode::INTERNAL_SERVER_ERROR, error),
        };
        if let Some(tip) =
            tip.filter(|tip| tip.height >= crate::plugins::brc20::execution::ACTIVATION)
        {
            let cold = match cache.try_lock() {
                Ok(cache) => cache.program.tip.is_none(),
                Err(_) => {
                    return failure(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "BRC-20 query cache is preparing; retry later",
                    )
                }
            };
            if cold {
                let plugin = plugin.to_owned();
                let state = state.clone();
                let cache = cache.clone();
                tokio::task::spawn_blocking(move || {
                    let Ok(mut data) = cache.try_lock() else {
                        return;
                    };
                    if data.program.tip.is_some() {
                        return;
                    }
                    let engine = state
                        .registry
                        .plugin(&plugin)
                        .and_then(|plugin| plugin.engine());
                    if let Err(error) = data
                        .program
                        .sync_while(engine, &tip, &|| Arc::strong_count(&cache) > 1)
                    {
                        log::warn!("BRC-20 query cache preparation failed: {error:#}");
                    }
                });
                return failure(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "BRC-20 query cache is preparing; retry later",
                );
            }
        }
    }
    let permit = match HASH_JOBS.try_acquire() {
        Ok(permit) => permit,
        Err(_) => {
            return failure(
                StatusCode::TOO_MANY_REQUESTS,
                "a snapshot query is running; retry later",
            )
        }
    };
    let plugin = plugin.to_owned();
    let result = tokio::task::spawn_blocking(move || -> Result<Response> {
        let _permit = permit;
        let mut cache = cache
            .lock()
            .map_err(|_| anyhow::anyhow!("query cache unavailable"))?;
        let implementation = state
            .registry
            .plugin(&plugin)
            .context("plugin is disabled")?;
        let engine = implementation.engine();
        let (_, value) = state.store.state_read(|view, tip| {
            let tip = tip.context("query unavailable: no indexed blocks")?;
            // Validate before warming the engine view, including for invalid requests.
            validate(&params, &action)?;
            cache.program.sync(engine, tip)?;
            let needs_mapping = action == "ticker/holders"
                || action == "address/balances"
                || (action.starts_with("explorer/") && action != "explorer/tokens");
            if needs_mapping && engine.is_some() {
                program::mappings(&mut cache, view, tip, &state)?;
            }
            let context = Catalog {
                plugin: &plugin,
                state: &state,
                view,
                tip,
                cache: &cache,
            };
            let result = context.query(
                &action,
                &params,
                path.get("evm_address").map(String::as_str),
            )?;
            if let Some(engine) =
                engine.filter(|_| tip.height >= crate::plugins::brc20::execution::ACTIVATION)
            {
                engine.check_hash(tip).context("query checkpoint changed")?;
            }
            Ok(result)
        })?;
        Ok(if action.starts_with("explorer/") {
            json_response(value)
        } else {
            json_response(json!({"error":null,"result":value}))
        })
    })
    .await;
    match result {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            let text = format!("{error:#}");
            let status = if text.starts_with("bad request:") {
                StatusCode::BAD_REQUEST
            } else if text.starts_with("not found:") {
                StatusCode::NOT_FOUND
            } else if text.starts_with("query unavailable:")
                || text.starts_with("query checkpoint changed")
                || text.contains("engine")
            {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            failure(status, text.strip_prefix("not found: ").unwrap_or(&text))
        }
        Err(error) => failure(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

fn validate(p: &Parameters, action: &str) -> Result<()> {
    match action {
        "ticker" | "ticker/holders" => {
            p.required("ticker", 256)?;
            if action.ends_with("holders") {
                p.page()?;
            }
        }
        "ticker/by_contract" => {
            let address = p.required("contract_address", 128)?;
            ensure!(
                is_evm(address),
                "bad request: contract_address must be an EVM address: 0x and 40 hex digits"
            );
        }
        "tickers" => {
            p.page()?;
            sort(p)?;
            p.optional("search", 256)?;
        }
        "address/balances" => {
            p.required("address", 128)?;
            p.page()?;
        }
        "explorer/tokens" => {
            p.optional("q", 256)?;
            p.optional("items_count", 256)?;
            p.optional("order", 256)?;
        }
        _ if action.starts_with("explorer/") => (),
        _ => bail!("bad request: unknown endpoint"),
    }
    Ok(())
}
fn sort(p: &Parameters) -> Result<(&str, bool)> {
    let sort = p.optional("sort", 256)?.unwrap_or("holders");
    ensure!(["holders","prog_holders","max_supply","mint_progress","deploy_height"].contains(&sort),"bad request: sort must be one of holders, prog_holders, max_supply, mint_progress, deploy_height");
    let order = p.optional("order", 256)?.unwrap_or("desc");
    ensure!(
        ["asc", "desc"].contains(&order),
        "bad request: order must be asc or desc"
    );
    Ok((sort, order == "asc"))
}
pub(super) fn is_evm(address: &str) -> bool {
    address.len() == 42
        && address.starts_with("0x")
        && address[2..].bytes().all(|b| b.is_ascii_hexdigit())
}
pub(super) fn amount(row: &Value, field: &str) -> Result<u128> {
    Ok(row[field]
        .as_str()
        .context("missing balance amount")?
        .parse()?)
}
pub(super) fn scaled(value: u128, decimals: u8) -> Result<String> {
    Ok(crate::event_hash::scaled(value, decimals)?.to_string())
}

pub(super) struct Catalog<'a> {
    pub(super) plugin: &'a str,
    pub(super) state: &'a AppState,
    pub(super) view: &'a dyn HashView,
    pub(super) tip: &'a BlockRef,
    pub(super) cache: &'a Cache,
}
pub(super) struct Ticker {
    pub(super) token: Token,
    pub(super) value: Value,
}
impl Catalog<'_> {
    pub(super) fn normalize(&self, value: &str) -> String {
        self.state
            .registry
            .plugin(self.plugin)
            .expect("enabled token plugin")
            .normalize_ticker(value)
    }

    fn query(&self, action: &str, p: &Parameters, evm: Option<&str>) -> Result<Value> {
        match action {
            "ticker" => {
                let tick = self.normalize(p.required("ticker", 256)?);
                let mut result = self.require_token(&tick)?.value;
                result["prog_contract_address"] = json!(self.cache.program.first_contract(&tick));
                result["block_height"] = json!(self.tip.height);
                Ok(result)
            }
            "ticker/by_contract" => {
                let address = p.required("contract_address", 128)?.to_ascii_lowercase();
                let contract = self
                    .cache
                    .program
                    .contracts
                    .get(&address)
                    .context("not found: contract not found")?;
                let mut result = self.require_token(&contract.ticker)?.value;
                result["prog_contract_address"] = json!(address);
                result["prog_ticker_hash"] = json!(contract.ticker_hash);
                result["block_height"] = json!(self.tip.height);
                Ok(result)
            }
            "tickers" => {
                let (sort, asc) = sort(p)?;
                let page = p.page()?;
                let search = p
                    .optional("search", 256)?
                    .map(|v| self.normalize(v))
                    .unwrap_or_default();
                let mut rows = self.all_tokens(&search)?;
                rows.retain(|row| row.token.ticker.starts_with(&search));
                rows.sort_by(|a, b| {
                    let order = match sort {
                        "max_supply" => {
                            crate::event_hash::scaled(a.token.maximum.0, a.token.decimals)
                                .expect("validated supply")
                                .cmp(
                                    &crate::event_hash::scaled(b.token.maximum.0, b.token.decimals)
                                        .expect("validated supply"),
                                )
                        }
                        "mint_progress" => fractions(
                            a.token.minted.0,
                            a.token.maximum.0,
                            b.token.minted.0,
                            b.token.maximum.0,
                        ),
                        _ => {
                            let field = if sort == "deploy_height" {
                                "deploy_block_height"
                            } else {
                                sort
                            };
                            a.value[field].as_u64().cmp(&b.value[field].as_u64())
                        }
                    };
                    (if asc { order } else { order.reverse() })
                        .then_with(|| a.token.ticker.cmp(&b.token.ticker))
                });
                Ok(page.finish(json!({"sort":sort,"order":if asc {"asc"} else {"desc"},"block_height":self.tip.height}),rows.into_iter().map(|r|r.value).collect(),"tickers"))
            }
            "ticker/holders" => {
                let ticker = self.normalize(p.required("ticker", 256)?);
                let token = self.require_token(&ticker)?;
                let page = p.page()?;
                let rows = self.holders(&ticker, page.offset + page.limit + 1)?;
                Ok(page.finish(json!({"ticker":ticker,"decimals":18,"ticker_decimals":token.token.decimals,"block_height":self.tip.height}),rows,"holders"))
            }
            "address/balances" => self.address_balances(p),
            "explorer/tokens" => self.explorer_tokens(p),
            _ if action.starts_with("explorer/") => self.explorer(action, evm.unwrap_or_default()),
            _ => bail!("bad request: unknown endpoint"),
        }
    }
}

pub(super) fn deployment(view: &dyn HashView, plugin: &str, token: &Token) -> Result<(u32, Value)> {
    let prefix = format!("opi/{plugin}/event/{}/", token.deployment);
    let mut found = None;
    view.scan(prefix.as_bytes(), &mut |key, bytes| {
        let row: Value = serde_json::from_slice(bytes)?;
        if row["event_type"] == "deploy-inscribe" {
            let height = std::str::from_utf8(key)?
                .strip_prefix(&prefix)
                .context("deployment escaped range")?
                .split('/')
                .next()
                .context("missing deploy height")?
                .parse()?;
            found = Some((height, row));
        }
        Ok(())
    })?;
    found.context("missing retained deployment event")
}
pub(super) fn first(
    view: &dyn HashView,
    start: &[u8],
    end: &[u8],
) -> Result<Option<(Vec<u8>, Value)>> {
    let mut result = None;
    view.scan_range(start, end, None, &mut |key, value| {
        result = Some((key.to_vec(), serde_json::from_slice(value)?));
        Ok(false)
    })?;
    Ok(result)
}
pub(super) fn chain_address(state: &AppState, script: &str) -> Result<Option<String>> {
    let script = crate::chain::script_from_hex(script)?;
    if !(script.is_p2pkh()
        || script.is_p2sh()
        || script.is_p2wpkh()
        || script.is_p2wsh()
        || script.is_p2tr())
    {
        return Ok(None);
    }
    Ok(crate::chain::address(
        &script,
        state.store.manifest.params(),
    ))
}
fn holder_key(row: &Value) -> &str {
    row["address"]
        .as_str()
        .or(row["pkscript"].as_str())
        .or(row["evm_address"].as_str())
        .expect("holder identity")
}
struct RankedHolder {
    amount: u128,
    identity: String,
    script: Option<String>,
    evm: Option<String>,
    row: Value,
}
impl PartialEq for RankedHolder {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for RankedHolder {}
impl Ord for RankedHolder {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .amount
            .cmp(&self.amount)
            .then_with(|| self.identity.cmp(&other.identity))
            .then_with(|| self.script.cmp(&other.script))
            .then_with(|| self.evm.cmp(&other.evm))
    }
}
impl PartialOrd for RankedHolder {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
pub(super) struct HolderPage {
    heap: BinaryHeap<RankedHolder>,
    capacity: usize,
}
impl HolderPage {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            heap: BinaryHeap::new(),
            capacity,
        }
    }
    pub(super) fn push(&mut self, row: Value) -> Result<()> {
        let rank = RankedHolder {
            amount: amount(&row, "total_balance")?,
            identity: holder_key(&row).into(),
            script: row["pkscript"].as_str().map(String::from),
            evm: row["evm_address"].as_str().map(String::from),
            row,
        };
        if self.heap.len() < self.capacity {
            self.heap.push(rank)
        } else if self.heap.peek().is_some_and(|worst| rank < *worst) {
            self.heap.pop();
            self.heap.push(rank);
        }
        Ok(())
    }
    pub(super) fn finish(self) -> Vec<Value> {
        self.heap
            .into_sorted_vec()
            .into_iter()
            .map(|r| r.row)
            .collect()
    }
}
// Compare nonnegative fractions exactly without multiplying two 128-bit amounts.
pub(super) fn fractions(mut a: u128, mut b: u128, mut c: u128, mut d: u128) -> Ordering {
    if b == 0 {
        a = 0;
        b = 1
    }
    if d == 0 {
        c = 0;
        d = 1
    }
    let mut reversed = false;
    loop {
        let order = (a / b).cmp(&(c / d));
        if order != Ordering::Equal {
            return if reversed { order.reverse() } else { order };
        }
        let (r, s) = (a % b, c % d);
        if r == 0 || s == 0 {
            let order = r.cmp(&s);
            return if reversed { order.reverse() } else { order };
        }
        (a, b, c, d) = (b, r, d, s);
        reversed = !reversed;
    }
}
pub(super) fn parse_offset(text: &str) -> Result<usize> {
    let text = text.trim_start();
    let negative = text.starts_with('-');
    let rest = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (rest, radix) = rest
        .strip_prefix("0x")
        .or_else(|| rest.strip_prefix("0X"))
        .map_or((rest, 10), |hex| (hex, 16));
    let digits = rest
        .chars()
        .take_while(|c| {
            if radix == 16 {
                c.is_ascii_hexdigit()
            } else {
                c.is_ascii_digit()
            }
        })
        .collect::<String>();
    if digits.is_empty() {
        return Ok(0);
    }
    let value = usize::from_str_radix(&digits, radix)?;
    ensure!(!negative || value == 0, "negative explorer offset");
    ensure!(value <= i64::MAX as usize, "explorer offset exceeds int8");
    Ok(value)
}
pub(super) fn like(text: &str, pattern: &str) -> Result<bool> {
    let text: Vec<_> = text.chars().collect();
    let mut matched = vec![false; text.len() + 1];
    matched[0] = true;
    let mut pattern = pattern.chars();
    while let Some(c) = pattern.next() {
        let literal = if c == '\\' {
            Some(pattern.next().context("LIKE pattern ends with escape")?)
        } else if c == '%' || c == '_' {
            None
        } else {
            Some(c)
        };
        let mut next = vec![false; text.len() + 1];
        for i in 0..=text.len() {
            if c == '%' && literal.is_none() {
                next[i] = matched[i] || (i > 0 && next[i - 1]);
            } else if i > 0 {
                next[i] = matched[i - 1] && literal.is_none_or(|c| c == text[i - 1]);
            }
        }
        matched = next;
    }
    Ok(matched[text.len()])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn holder_selection_is_bounded_and_preserves_exact_amount_and_identity_order() {
        let mut page = HolderPage::new(3);
        for (address, amount) in [
            ("z", u128::MAX),
            ("b", u128::MAX - 1),
            ("a", u128::MAX - 1),
            ("low", 1),
            ("c", u128::MAX - 1),
        ] {
            page.push(json!({"address":address,"pkscript":null,"evm_address":null,"total_balance":amount.to_string()})).unwrap();
            assert!(page.heap.len() <= 3);
        }
        assert_eq!(
            page.finish()
                .iter()
                .map(|r| r["address"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["z", "a", "b"]
        );
    }
    #[test]
    fn progress_comparison_never_rounds_or_overflows() {
        for (a, b, c, d) in [
            (1, 3, 2, 5),
            (1, 2, 2, 4),
            (2, 3, 1, 2),
            (0, 1, 1, 1),
            (1, 1, 0, 1),
        ] {
            assert_eq!(fractions(a, b, c, d), (a * d).cmp(&(c * b)));
        }
        assert_eq!(
            fractions(u128::MAX - 1, u128::MAX, u128::MAX - 2, u128::MAX - 1),
            Ordering::Greater
        );
    }
    #[test]
    fn explorer_filters_and_offsets_follow_the_reference_contract() {
        for (text, pattern, expected) in [
            ("test", "%te_t%", true),
            ("te_t", "%te\\_t%", true),
            ("test", "%te\\_t%", false),
            ("test", "%nomatch%", false),
        ] {
            assert_eq!(like(text, pattern).unwrap(), expected);
        }
        assert_eq!(parse_offset("  +12remaining").unwrap(), 12);
        assert_eq!(parse_offset("0x10tail").unwrap(), 16);
        assert_eq!(parse_offset("no digits").unwrap(), 0);
        assert!(parse_offset("-1").is_err());
    }
}
