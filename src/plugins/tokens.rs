use super::{object, text, Applied, PluginInfo, PluginKind, PluginState, ProtocolPlugin};
use crate::{
    config::{Chain, Network, ProtocolProfile},
    types::{BlockRef, InscriptionEvent, Location, Owner},
};
use anyhow::{ensure, Context, Result};
use serde::{de::Error, Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Units(pub u128);
impl Serialize for Units {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0.to_string())
    }
}
impl<'de> Deserialize<'de> for Units {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map(Self)
            .map_err(D::Error::custom)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Token {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub self_mint: bool,
    pub ticker: String,
    pub deployment: String,
    pub decimals: u8,
    pub maximum: Units,
    pub mint_limit: Units,
    pub minted: Units,
    pub burned: Units,
    pub unattributed: Units,
    pub holders: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Balance {
    pub available: Units,
    pub reserved: Units,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Reservation {
    #[serde(default)]
    original_ticker: String,
    ticker: String,
    sender: Owner,
    amount: Units,
    settled: bool,
}

pub struct TokenProtocol {
    chain: Chain,
    id: String,
    tag: String,
    standard: bool,
    network: Network,
    predeploy: bool,
    engine: Option<std::sync::Arc<crate::plugins::brc20::execution::Engine>>,
}
impl TokenProtocol {
    pub fn with_profile(chain: Chain, network: Network, profile: ProtocolProfile) -> Self {
        let mut tokens = Self::new(chain);
        tokens.standard = profile == ProtocolProfile::Standard;
        tokens.network = network;
        tokens
    }
    pub fn new(chain: Chain) -> Self {
        let (id, tag) = chain.token_profile();
        Self {
            chain,
            id: id.into(),
            tag: tag.into(),
            standard: false,
            network: Network::Mainnet,
            predeploy: false,
            engine: None,
        }
    }
    pub fn with_protocol(chain: Chain, id: &str, tag: &str) -> Result<Self> {
        ensure!(
            !tag.is_empty() && tag.is_ascii(),
            "token protocol tag must be nonempty ASCII"
        );
        Ok(Self {
            chain,
            id: id.into(),
            tag: tag.into(),
            standard: false,
            network: Network::Mainnet,
            predeploy: false,
            engine: None,
        })
    }
    /// Staged Bitcoin rule extension for isolated replay and recovery validation.
    /// Its manifest differs from existing indexes; it must never be silently
    /// enabled on a database whose committed history omitted these operations.
    /// Programmable execution is a separate requirement for full OPI parity.
    pub fn with_predeploy(network: Network) -> Self {
        let mut protocol = Self::with_profile(Chain::Bitcoin, network, ProtocolProfile::Standard);
        protocol.predeploy = true;
        protocol
    }
    pub fn with_engine(engine: std::sync::Arc<crate::plugins::brc20::execution::Engine>) -> Self {
        let mut protocol = Self::with_predeploy(Network::Mainnet);
        protocol.engine = Some(engine);
        protocol
    }
    fn id(&self) -> &str {
        &self.id
    }
    fn tag(&self) -> &str {
        &self.tag
    }
}

/// Fixed point parsing without floats, exponents, signs, or precision rounding.
pub fn decimal(value: &str, decimals: u8) -> Option<Units> {
    if value.is_empty() || decimals > 18 {
        return None;
    }
    let (whole, fraction) = match value.split_once('.') {
        Some((whole, fraction)) if !fraction.is_empty() => (whole, fraction),
        Some(_) => return None,
        None => (value, ""),
    };
    if whole.is_empty()
        || !whole.bytes().all(|byte| byte.is_ascii_digit())
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
        || fraction.len() > decimals as usize
    {
        return None;
    }
    let scale = 10u128.pow(decimals as u32);
    let whole = whole.parse::<u128>().ok()?.checked_mul(scale)?;
    let fraction = if fraction.is_empty() {
        0
    } else {
        fraction
            .parse::<u128>()
            .ok()?
            .checked_mul(10u128.pow(decimals as u32 - fraction.len() as u32))?
    };
    Some(Units(whole.checked_add(fraction)?))
}

fn amount(value: &Value, key: &str, decimals: u8) -> Option<Units> {
    decimal(value.get(key)?.as_str()?, decimals).filter(|amount| amount.0 > 0)
}

/// The standard profile defaults absent/non-string decimals, but rejects malformed strings.
pub fn token_decimals(value: Option<&Value>) -> Option<u8> {
    match value.and_then(Value::as_str) {
        None => Some(18),
        Some(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse::<u8>().ok().filter(|d| *d <= 18)
        }
        Some(_) => None,
    }
}
pub fn token_amount(value: &str, decimals: u8, allow_zero: bool) -> Option<Units> {
    decimal(value, decimals).filter(|n| {
        (allow_zero || n.0 != 0) && n.0 <= (u64::MAX as u128) * 10u128.pow(decimals as u32)
    })
}

/// The inscription decoder gates is_json without arbitrary_precision, even though its token
/// indexer enables that feature. A candidate has to pass both parsing stages.
pub fn token_json(bytes: &[u8]) -> Option<Value> {
    fn finite(value: &Value) -> bool {
        match value {
            Value::Number(number) => number.as_f64().is_some_and(f64::is_finite),
            Value::Array(values) => values.iter().all(finite),
            Value::Object(fields) => fields.values().all(finite),
            _ => true,
        }
    }
    let value: Value = serde_json::from_slice(bytes).ok()?;
    finite(&value).then_some(value)
}

pub(crate) fn balance(state: &PluginState<'_, '_>, ticker: &str, script: &str) -> Result<Balance> {
    Ok(state
        .get(&format!("balance/{ticker}/{script}"))?
        .unwrap_or_default())
}

pub(crate) fn save_balance(
    state: &mut PluginState<'_, '_>,
    token: &mut Token,
    script: &str,
    previous: &Balance,
    next: &Balance,
) -> Result<()> {
    let was_holder = previous.available.0 > 0 || previous.reserved.0 > 0;
    let is_holder = next.available.0 > 0 || next.reserved.0 > 0;
    if !was_holder && is_holder {
        token.holders = token
            .holders
            .checked_add(1)
            .context("holder count overflow")?;
    }
    if was_holder && !is_holder {
        token.holders = token
            .holders
            .checked_sub(1)
            .context("holder count underflow")?;
    }
    state.put(&format!("balance/{}/{script}", token.ticker), next)?;
    if state.standard_rules() {
        let available = crate::event_hash::scaled(next.available.0, token.decimals)?;
        let overall = crate::event_hash::scaled(
            next.available
                .0
                .checked_add(next.reserved.0)
                .context("balance overflow")?,
            token.decimals,
        )?;
        let key = format!("balance/{script}/{}", hex::encode(token.ticker.as_bytes()));
        let data = json!({"overall_balance":overall.to_string(),"available_balance":available.to_string()});
        state.protocol_put(&key, &data)?;
        let mut holder = data.clone();
        holder["pkscript"] = json!(script);
        state.protocol_put(
            &format!("holder/{}/{script}", hex::encode(token.ticker.as_bytes())),
            &holder,
        )?;
        state.protocol_put(&format!("{key}/{:010}", state.height()), &data)?;
        state.protocol_put(
            &format!(
                "ledger/{}/{}",
                crate::event_hash::sort_key(script),
                crate::event_hash::sort_key(&token.ticker)
            ),
            &if overall == 0 {
                String::new()
            } else {
                format!("{script};{};{overall};{available}", token.ticker)
            },
        )?;
    }
    log::debug!(
        "Block {}: staged balance ticker={} script={script} available={} -> {} reserved={} -> {}",
        state.height(),
        token.ticker,
        previous.available.0,
        next.available.0,
        previous.reserved.0,
        next.reserved.0
    );
    Ok(())
}

impl ProtocolPlugin for TokenProtocol {
    fn normalize_ticker(&self, value: &str) -> String {
        if self.engine.is_some() {
            crate::plugins::brc20::unicode::lowercase(value)
        } else {
            super::classic_unicode::lowercase(value)
        }
    }
    fn engine(&self) -> Option<&crate::plugins::brc20::execution::Engine> {
        self.engine.as_deref()
    }
    fn prepare_block(&self, store: &crate::store::Store, block: &BlockRef) -> Result<()> {
        if let Some(engine) = &self.engine {
            engine.prepare(store, block)?;
        }
        Ok(())
    }
    fn begin_block(&self, block: &BlockRef, state: &mut PluginState<'_, '_>) -> Result<Applied> {
        if self.engine.is_some() {
            crate::plugins::brc20::programmable::refunds(block, state)
        } else {
            Ok(Applied::default())
        }
    }
    fn end_block(&self, block: &BlockRef, state: &mut PluginState<'_, '_>) -> Result<()> {
        if let Some(engine) = &self.engine {
            crate::plugins::brc20::programmable::trace(block, state, engine)?;
        }
        Ok(())
    }
    fn committed_block(&self, store: &crate::store::Store, block: &BlockRef) -> Result<()> {
        if let Some(engine) = &self.engine {
            engine.committed(store, block)?;
        }
        Ok(())
    }
    fn standard(&self) -> bool {
        self.standard
    }
    fn state_hash(
        &self,
        context: &crate::state_hash::HashContext,
        view: &dyn crate::state_hash::HashView,
    ) -> Result<crate::state_hash::StateDigest> {
        let schema = if self.engine.is_some() {
            "brc20-native-programmable-ledger-v1"
        } else if self.predeploy {
            "opi-predeploy-token-ledger-v1"
        } else if self.standard {
            "opi-classic-token-ledger-v1"
        } else {
            "token-ledger-v1"
        };
        let mut writer =
            crate::state_hash::HashWriter::new(context, self.id(), schema, self.parameters())?;
        if self.predeploy {
            view.scan(b"predeploy/", &mut |key, bytes| {
                let predeploy: crate::plugins::brc20::predeploy::Predeploy =
                    serde_json::from_slice(bytes)?;
                writer.record(
                    std::str::from_utf8(key)?,
                    json!({
                        "inscription_id":predeploy.inscription_id,
                        "predeployer_script":predeploy.predeployer.script,
                        "hash":predeploy.hash,
                        "height":predeploy.block_height,
                    }),
                )
            })?;
        }
        view.scan(b"token/",&mut |key,bytes| {
            let token:Token=serde_json::from_slice(bytes)?;
            let mut record=json!({"ticker":token.ticker,"deployment":token.deployment,"decimals":token.decimals,"maximum":token.maximum,"mint_limit":token.mint_limit,"minted":token.minted,"burned":token.burned,"unattributed":token.unattributed,"holders":token.holders});
            if self.standard {record["self_mint"]=json!(token.self_mint);}
            writer.record(std::str::from_utf8(key)?,record)
        })?;
        view.scan(b"balance/", &mut |key, bytes| {
            let balance: Balance = serde_json::from_slice(bytes)?;
            if balance.available.0 == 0 && balance.reserved.0 == 0 {
                return Ok(());
            }
            let (account, script) = std::str::from_utf8(key)?
                .rsplit_once('/')
                .context("invalid balance key")?;
            writer.record(
                &format!("{account}/{}", crate::state_hash::script(script)?),
                json!({"available":balance.available,"reserved":balance.reserved}),
            )
        })?;
        view.scan(b"transfer/",&mut |key,bytes| {
            let reservation:Reservation=serde_json::from_slice(bytes)?;
            if reservation.settled {return Ok(());}
            let key=std::str::from_utf8(key)?;
            let id=key.strip_prefix("transfer/").context("invalid reservation key")?;
            let inscription=view.inscription(id)?;
            let mut record=json!({"ticker":reservation.ticker,"sender_script":crate::state_hash::script(&reservation.sender.script)?,"amount":reservation.amount,"inscription":crate::state_hash::inscription(&inscription)?});
            if self.standard {record["original_ticker"]=json!(reservation.original_ticker);}
            writer.record(key,record)
        })?;
        if self.engine.is_some() {
            if let Some(bytes) = view.get(b"execution")? {
                writer.record("execution", serde_json::from_slice(&bytes)?)?;
            }
            for prefix in [b"program/".as_slice(), b"withdraw/", b"original/"] {
                view.scan(prefix, &mut |key, bytes| {
                    writer.record(std::str::from_utf8(key)?, serde_json::from_slice(bytes)?)
                })?;
            }
        }
        Ok(writer.finish(schema))
    }
    fn kind(&self) -> PluginKind {
        PluginKind::Tokens
    }
    fn parameters(&self) -> Value {
        let mut parameters = json!({"protocol_tag":self.tag,"ticker_bytes":4,"max_decimals":18,"rules":"fixed-point-v1"});
        if self.standard {
            parameters["profile"] = json!(crate::event_hash::PROFILE);
            parameters["opi_revision"] = json!(crate::event_hash::REVISION);
            parameters["network"] = json!(self.network);
            parameters["ticker_bytes"] = json!([4, 5]);
            if self.predeploy {
                parameters["predeploy_revision"] =
                    json!("c8482c023266624fcae53700faf51869169ad5d5");
                parameters["ticker_bytes"] = json!([4, 5, 6]);
            }
            if self.engine.is_some() {
                parameters["profile"] = json!(crate::plugins::brc20::execution::PROFILE);
                parameters["engine_version"] = json!("0.17.0");
                parameters["engine_reorg_history"] =
                    json!(crate::plugins::brc20::execution::HISTORY);
                parameters["trace_hashes"] = json!(true);
                parameters["unicode"] = json!("17.0.0");
            }
        }
        parameters
    }
    fn chain(&self) -> Chain {
        self.chain
    }
    fn info(&self) -> PluginInfo {
        let unicode = if self.engine.is_some() {
            crate::plugins::brc20::unicode::VERSION
        } else {
            super::classic_unicode::VERSION
        };
        PluginInfo {
            id: self.id().into(),
            version: format!(
                "{}-fixed-point-v1{}/unicode-{}.{}.{}",
                self.id(),
                if self.engine.is_some() {
                    "/native-programmable-v1"
                } else if self.predeploy {
                    "/predeploy-v1"
                } else {
                    ""
                },
                unicode.0,
                unicode.1,
                unicode.2
            ),
        }
    }
    fn apply(
        &self,
        block: &BlockRef,
        event: &InscriptionEvent,
        state: &mut PluginState<'_, '_>,
    ) -> Result<Applied> {
        if !event.created {
            if let Some(engine) = &self.engine {
                if let Some(applied) =
                    crate::plugins::brc20::programmable::spend(block, event, state, engine)?
                {
                    return Ok(applied);
                }
            }
            return settle(block, event, state, self.engine.as_deref());
        }
        if self.standard && event.sent_as_fee {
            return Ok(Applied::default());
        }
        let Some(body) = (if self.standard {
            super::names::protocol_text(event)
        } else {
            text(event)
        }) else {
            return Ok(Applied::default());
        };
        let Some(value) = (if self.standard {
            token_json(body.as_bytes()).filter(Value::is_object)
        } else {
            object(body, false)
        }) else {
            return Ok(Applied::default());
        };
        let protocol = value.get("p").and_then(Value::as_str);
        if protocol != Some(self.tag())
            && !(self.engine.is_some() && matches!(protocol, Some("brc20-prog" | "brc20-module")))
        {
            return Ok(Applied::default());
        }
        if !event.inscription.eligible() || (self.standard && event.inscription.vindicated) {
            return Ok(Applied::default());
        }
        let Some(owner) = event.inscription.owner.as_ref().or(if self.standard {
            event.destination.as_ref()
        } else {
            None
        }) else {
            return Ok(Applied::default());
        };
        let owner = owner.clone();
        if self.engine.is_some() {
            if protocol == Some("brc20-prog") {
                return crate::plugins::brc20::programmable::create_program(
                    block, event, &value, &owner, state,
                );
            }
            if protocol == Some("brc20-module") {
                return crate::plugins::brc20::programmable::create_withdrawal(
                    event, &value, &owner, state,
                );
            }
        }
        let op = value.get("op").and_then(Value::as_str).unwrap_or("");
        if self.predeploy && op == "predeploy" {
            let Some(predeploy) = crate::plugins::brc20::predeploy::Predeploy::parse(
                self.network,
                block.height,
                &event.inscription.id,
                &owner,
                &value,
            ) else {
                return Ok(Applied::default());
            };
            state.put(&format!("predeploy/{}", event.inscription.id), &predeploy)?;
            state.protocol_event(&predeploy.event_row(), predeploy.event())?;
            return Ok(Applied {
                track: false,
                events: 1,
            });
        }
        let Some(ticker) = value
            .get("tick")
            .and_then(Value::as_str)
            .filter(|ticker| {
                (ticker.len() == 4
                    || (self.standard && ticker.len() == 5)
                    || (self.predeploy
                        && crate::plugins::brc20::predeploy::valid_ticker(ticker)
                        && block.height
                            >= crate::plugins::brc20::predeploy::activation(self.network)))
                    && (!self.standard || !ticker.contains('\0'))
            })
            .map(|value| self.normalize_ticker(value))
        else {
            return Ok(Applied::default());
        };
        if self.standard
            && self.chain == Chain::Bitcoin
            && self.network == Network::Mainnet
            && block.height < 779_832
        {
            return Ok(Applied::default());
        }
        let original = value["tick"].as_str().expect("ticker string");
        let token_key = format!("token/{ticker}");
        let existing = state.get::<Token>(&token_key)?;
        let mut track = false;
        let valid = match op {
            "deploy" if existing.is_none() => {
                if self.predeploy && value["tick"].as_str().is_some_and(|tick| tick.len() == 6) {
                    let Some(parent) = event.parent_id.as_deref() else {
                        return Ok(Applied::default());
                    };
                    let Some(predeploy) = state
                        .get::<crate::plugins::brc20::predeploy::Predeploy>(&format!(
                            "predeploy/{parent}"
                        ))?
                    else {
                        return Ok(Applied::default());
                    };
                    if !value["salt"].as_str().is_some_and(|salt| {
                        predeploy.permits_deployment(self.network, block.height, original, salt)
                    }) {
                        return Ok(Applied::default());
                    }
                }
                let decimals = if self.standard {
                    token_decimals(value.get("dec"))
                } else {
                    match value.get("dec") {
                        None => Some(18),
                        Some(Value::String(value))
                            if !value.is_empty()
                                && value.bytes().all(|byte| byte.is_ascii_digit()) =>
                        {
                            value.parse::<u8>().ok().filter(|value| *value <= 18)
                        }
                        Some(value) => value
                            .as_u64()
                            .filter(|value| *value <= 18)
                            .map(|value| value as u8),
                    }
                };
                if let Some(decimals) = decimals {
                    let self_mint = self.standard
                        && (original.len() == 5
                            || (self.predeploy
                                && original.len() == 6
                                && value["self_mint"].as_str() == Some("true")));
                    if self_mint
                        && ((self.chain == Chain::Bitcoin
                            && self.network == Network::Mainnet
                            && block.height < 837_090)
                            || value["self_mint"].as_str() != Some("true"))
                    {
                        return Ok(Applied::default());
                    }
                    let maximum = value["max"]
                        .as_str()
                        .and_then(|s| {
                            if self.standard {
                                token_amount(s, decimals, true)
                            } else {
                                decimal(s, decimals)
                            }
                        })
                        .filter(|maximum| maximum.0 > 0 || self_mint)
                        .filter(|maximum| {
                            maximum.0 <= (u64::MAX as u128) * 10u128.pow(decimals as u32)
                        });
                    let limit = if value.get("lim").is_none() {
                        maximum
                    } else {
                        amount(&value, "lim", decimals).filter(|limit| {
                            !self.standard
                                || limit.0 <= (u64::MAX as u128) * 10u128.pow(decimals as u32)
                        })
                    };
                    if let (Some(mut maximum), Some(mut mint_limit)) = (maximum, limit) {
                        if self_mint && maximum.0 == 0 {
                            maximum = Units((u64::MAX as u128) * 10u128.pow(decimals as u32));
                            if mint_limit.0 == 0 {
                                mint_limit = maximum;
                            }
                        }
                        state.put(
                            &token_key,
                            &Token {
                                self_mint,
                                ticker: ticker.clone(),
                                deployment: event.inscription.id.clone(),
                                decimals,
                                maximum,
                                mint_limit,
                                minted: Units(0),
                                burned: Units(0),
                                unattributed: Units(0),
                                holders: 0,
                            },
                        )?;
                        if self.engine.is_some() {
                            state.put(&format!("original/{ticker}"), &original)?;
                        }
                        if self.standard {
                            let row = format!("deploy-inscribe;{};{};{ticker};{original};{};{decimals};{};{self_mint}",event.inscription.id,owner.script,crate::event_hash::decimal(maximum.0,decimals),crate::event_hash::decimal(mint_limit.0,decimals));
                            state.protocol_event(&row,json!({"event_type":"deploy-inscribe","inscription_id":event.inscription.id,"deployer_pkScript":owner.script,"deployer_wallet":owner.address.clone().unwrap_or_default(),"tick":ticker,"original_tick":original,"max_supply":crate::event_hash::scaled(maximum.0,decimals)?.to_string(),"decimals":decimals.to_string(),"limit_per_mint":crate::event_hash::scaled(mint_limit.0,decimals)?.to_string(),"is_self_mint":self_mint.to_string()}))?;
                        }
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
            "mint" => {
                if let Some(mut token) = existing {
                    if token.self_mint && event.parent_id.as_deref() != Some(&token.deployment) {
                        return Ok(Applied::default());
                    }
                    if let Some(amount) = amount(&value, "amt", token.decimals)
                        .filter(|amount| amount.0 <= token.mint_limit.0)
                    {
                        let minted = amount.0.min(
                            token
                                .maximum
                                .0
                                .checked_sub(token.minted.0)
                                .context("minted supply exceeds maximum")?,
                        );
                        if minted > 0 {
                            let previous = balance(state, &ticker, &owner.script)?;
                            let mut next = previous.clone();
                            next.available.0 = next
                                .available
                                .0
                                .checked_add(minted)
                                .context("balance overflow")?;
                            save_balance(state, &mut token, &owner.script, &previous, &next)?;
                            token.minted.0 += minted;
                            state.put(&token_key, &token)?;
                            if self.standard {
                                let parent = event.parent_id.as_deref().unwrap_or("");
                                state.protocol_event(&format!("mint-inscribe;{};{};{ticker};{original};{};{parent}",event.inscription.id,owner.script,crate::event_hash::decimal(minted,token.decimals)),json!({"event_type":"mint-inscribe","inscription_id":event.inscription.id,"minted_pkScript":owner.script,"minted_wallet":owner.address.clone().unwrap_or_default(),"tick":ticker,"original_tick":original,"amount":crate::event_hash::scaled(minted,token.decimals)?.to_string(),"parent_id":parent}))?;
                            }
                            state.history(
                                block,
                                event,
                                "mint",
                                json!({"ticker":ticker,"amount":minted.to_string(),"owner":owner}),
                            )?;
                            return Ok(Applied {
                                track: false,
                                events: 1,
                            });
                        }
                        false
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
            "transfer" => {
                if let Some(mut token) = existing {
                    if let Some(amount) = amount(&value, "amt", token.decimals) {
                        let previous = balance(state, &ticker, &owner.script)?;
                        if amount.0 <= previous.available.0 {
                            let next = Balance {
                                available: Units(previous.available.0 - amount.0),
                                reserved: Units(
                                    previous
                                        .reserved
                                        .0
                                        .checked_add(amount.0)
                                        .context("reservation overflow")?,
                                ),
                            };
                            save_balance(state, &mut token, &owner.script, &previous, &next)?;
                            state.put(&token_key, &token)?;
                            state.put(
                                &format!("transfer/{}", event.inscription.id),
                                &Reservation {
                                    original_ticker: original.to_string(),
                                    ticker: ticker.clone(),
                                    sender: owner.clone(),
                                    amount,
                                    settled: false,
                                },
                            )?;
                            if self.standard {
                                let note = json!({"tick":ticker,"inscription_id":event.inscription.id,"amount":crate::event_hash::scaled(amount.0,token.decimals)?.to_string(),"genesis_height":block.height,"current_holder_pkscript":owner.script,"current_holder_wallet":owner.address.clone().unwrap_or_default()});
                                state.protocol_put(
                                    &format!(
                                        "notes/wallet/{}/{}/{}",
                                        owner.script,
                                        hex::encode(ticker.as_bytes()),
                                        event.inscription.id
                                    ),
                                    &note,
                                )?;
                                state.protocol_put(
                                    &format!(
                                        "notes/ticker/{}/{}/{}",
                                        hex::encode(ticker.as_bytes()),
                                        owner.script,
                                        event.inscription.id
                                    ),
                                    &note,
                                )?;
                                state.protocol_event(&format!("transfer-inscribe;{};{};{ticker};{original};{}",event.inscription.id,owner.script,crate::event_hash::decimal(amount.0,token.decimals)),json!({"event_type":"transfer-inscribe","inscription_id":event.inscription.id,"source_pkScript":owner.script,"source_wallet":owner.address.clone().unwrap_or_default(),"tick":ticker,"original_tick":original,"amount":crate::event_hash::scaled(amount.0,token.decimals)?.to_string()}))?;
                            }
                            track = true;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
            _ => false,
        };
        let payload: serde_json::Map<String, Value> =
            ["p", "op", "tick", "max", "lim", "amt", "dec"]
                .into_iter()
                .filter_map(|key| value.get(key).map(|value| (key.to_string(), value.clone())))
                .collect();
        if !self.standard || valid {
            state.history(
                block,
                event,
                if valid { op } else { "invalid-operation" },
                json!({"operation":op,"ticker":ticker,"payload":payload,"valid":valid}),
            )?;
        }
        Ok(Applied {
            track,
            events: if self.standard { u32::from(valid) } else { 1 },
        })
    }
}

fn settle(
    block: &BlockRef,
    event: &InscriptionEvent,
    state: &mut PluginState<'_, '_>,
    engine: Option<&crate::plugins::brc20::execution::Engine>,
) -> Result<Applied> {
    let key = format!("transfer/{}", event.inscription.id);
    let Some(mut reservation) = state.get::<Reservation>(&key)? else {
        return Ok(Applied::default());
    };
    if reservation.settled {
        return Ok(Applied::default());
    }
    let token_key = format!("token/{}", reservation.ticker);
    let mut token = state
        .get::<Token>(&token_key)?
        .context("missing token for reservation")?;
    let previous = balance(state, &token.ticker, &reservation.sender.script)?;
    ensure!(
        previous.reserved.0 >= reservation.amount.0,
        "reserved balance invariant violated"
    );
    let mut sender = previous.clone();
    sender.reserved.0 -= reservation.amount.0;
    let spent_script = if event.sent_as_fee {
        None
    } else {
        event
            .destination
            .as_ref()
            .or(event.inscription.owner.as_ref())
            .map(|o| o.script.clone())
            .or_else(|| matches!(event.inscription.location, Location::Burned).then(|| "6a".into()))
    };
    // Fee-spent transfer inscriptions release their reservation to the originator.
    let programmable = engine.is_some()
        && spent_script.as_deref() == Some(crate::plugins::brc20::execution::DESTINATION);
    let deposit = programmable
        && block.height >= crate::plugins::brc20::execution::ACTIVATION
        && (reservation.original_ticker.len() == 6
            || block.height >= crate::plugins::brc20::execution::ALL_TICKERS);
    if deposit {
        engine.expect("programmable engine").execute(
            block,
            "brc20_deposit",
            vec![
                json!(reservation.sender.script),
                json!(token.ticker),
                json!(format!(
                    "0x{:x}",
                    crate::event_hash::scaled(reservation.amount.0, token.decimals)?
                )),
            ],
            &event.inscription.id,
            vec![],
        )?;
    }
    let receiver = if programmable && !deposit {
        None
    } else if event.sent_as_fee
        || (state.standard_rules() && spent_script.as_ref().is_none_or(String::is_empty))
    {
        Some(reservation.sender.clone())
    } else if state.standard_rules() && spent_script.as_deref() != Some("6a") {
        event
            .inscription
            .owner
            .clone()
            .or_else(|| event.destination.clone())
    } else if state.standard_rules() {
        None
    } else {
        event.inscription.owner.clone()
    };
    if let Some(receiver) = &receiver {
        if receiver.script == reservation.sender.script {
            sender.available.0 = sender
                .available
                .0
                .checked_add(reservation.amount.0)
                .context("balance overflow")?;
            save_balance(state, &mut token, &receiver.script, &previous, &sender)?;
        } else {
            save_balance(
                state,
                &mut token,
                &reservation.sender.script,
                &previous,
                &sender,
            )?;
            let previous_receiver = balance(state, &token.ticker, &receiver.script)?;
            let mut next = previous_receiver.clone();
            next.available.0 = next
                .available
                .0
                .checked_add(reservation.amount.0)
                .context("balance overflow")?;
            save_balance(
                state,
                &mut token,
                &receiver.script,
                &previous_receiver,
                &next,
            )?;
        }
    } else {
        save_balance(
            state,
            &mut token,
            &reservation.sender.script,
            &previous,
            &sender,
        )?;
        let total = if matches!(event.inscription.location, Location::Untrackable) {
            &mut token.unattributed.0
        } else {
            &mut token.burned.0
        };
        *total = total
            .checked_add(reservation.amount.0)
            .context("terminal balance overflow")?;
    }
    reservation.settled = true;
    if state.standard_rules() {
        state.protocol_remove(&format!(
            "notes/wallet/{}/{}/{}",
            reservation.sender.script,
            hex::encode(token.ticker.as_bytes()),
            event.inscription.id
        ))?;
        state.protocol_remove(&format!(
            "notes/ticker/{}/{}/{}",
            hex::encode(token.ticker.as_bytes()),
            reservation.sender.script,
            event.inscription.id
        ))?;
        let spent = spent_script;
        let spent_wallet = if event.sent_as_fee {
            None
        } else {
            Some(
                event
                    .destination
                    .as_ref()
                    .or(event.inscription.owner.as_ref())
                    .as_ref()
                    .and_then(|o| o.address.clone())
                    .unwrap_or_default(),
            )
        };
        let original = &reservation.original_ticker;
        state.protocol_event(&format!("transfer-transfer;{};{};{};{};{original};{}",event.inscription.id,reservation.sender.script,spent.as_deref().unwrap_or(""),token.ticker,crate::event_hash::decimal(reservation.amount.0,token.decimals)),json!({"event_type":"transfer-transfer","inscription_id":event.inscription.id,"source_pkScript":reservation.sender.script,"source_wallet":reservation.sender.address.clone().unwrap_or_default(),"spent_pkScript":spent,"spent_wallet":spent_wallet,"tick":token.ticker,"original_tick":original,"amount":crate::event_hash::scaled(reservation.amount.0,token.decimals)?.to_string(),"using_tx_id":event.transfer_id.as_ref().unwrap_or(&event.transaction)}))?;
    }
    state.put(&token_key, &token)?;
    state.put(&key, &reservation)?;
    state.history(block,event,"settle-transfer",json!({"ticker":token.ticker,"amount":reservation.amount,"sender":reservation.sender,"receiver":receiver,"sent_as_fee":event.sent_as_fee}))?;
    Ok(Applied {
        track: false,
        events: 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_decimal_validation() {
        assert_eq!(
            decimal("18446744073709551615", 18).unwrap().0,
            18_446_744_073_709_551_615_000_000_000_000_000_000
        );
        assert_eq!(decimal("0.000000000000000001", 18), Some(Units(1)));
        for invalid in ["-1", "+1", "1e2", "NaN", "1.", ".1", "1.001", "1 2"] {
            assert!(decimal(invalid, 2).is_none(), "{invalid}");
        }
    }
}
