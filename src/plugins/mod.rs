pub mod brc20;
pub mod classic_unicode;
pub mod maps;
pub mod names;
pub mod sns;
pub mod tokens;

use crate::{
    config::Chain,
    store::State,
    types::{BlockRef, InscriptionEvent},
};
use anyhow::{bail, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginInfo {
    pub id: String,
    pub version: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginKind {
    Tokens,
    Names,
    Maps,
    Custom,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSetup {
    pub id: String,
    pub kind: PluginKind,
    /// Canonical JSON text avoids bincode's unsupported deserialize_any.
    pub parameters: String,
}

#[derive(Default)]
pub struct Applied {
    pub track: bool,
    pub events: u32,
}

pub trait ProtocolPlugin: Send + Sync {
    fn normalize_ticker(&self, value: &str) -> String {
        classic_unicode::lowercase(value)
    }
    fn prepare_block(&self, _store: &crate::store::Store, _block: &BlockRef) -> Result<()> {
        Ok(())
    }
    fn begin_block(&self, _block: &BlockRef, _state: &mut PluginState<'_, '_>) -> Result<Applied> {
        Ok(Applied::default())
    }
    fn end_block(&self, _block: &BlockRef, _state: &mut PluginState<'_, '_>) -> Result<()> {
        Ok(())
    }
    fn committed_block(&self, _store: &crate::store::Store, _block: &BlockRef) -> Result<()> {
        Ok(())
    }
    fn engine(&self) -> Option<&crate::plugins::brc20::execution::Engine> {
        None
    }
    fn standard(&self) -> bool {
        false
    }
    fn state_hash(
        &self,
        _context: &crate::state_hash::HashContext,
        _view: &dyn crate::state_hash::HashView,
    ) -> Result<crate::state_hash::StateDigest> {
        bail!(
            "plugin {} has no versioned logical state hash implementation",
            self.info().id
        )
    }
    fn kind(&self) -> PluginKind {
        PluginKind::Custom
    }
    fn parameters(&self) -> Value {
        json!({})
    }
    fn chain(&self) -> Chain {
        Chain::default()
    }
    fn info(&self) -> PluginInfo;
    fn apply(
        &self,
        block: &BlockRef,
        event: &InscriptionEvent,
        state: &mut PluginState<'_, '_>,
    ) -> Result<Applied>;
}

pub struct Registry {
    plugins: Vec<Box<dyn ProtocolPlugin>>,
    chain: Chain,
}
impl Registry {
    /// Complete native Bitcoin ledger with pinned execution, names and maps.
    pub fn with_bitcoin_native(
        engine: std::sync::Arc<crate::plugins::brc20::execution::Engine>,
    ) -> Result<Self> {
        Self::with_plugins(vec![
            Box::new(tokens::TokenProtocol::with_engine(engine)),
            Box::new(names::NameProtocol::with_native_sns()?),
            Box::new(maps::MapProtocol::with_profile(
                Chain::Bitcoin,
                crate::config::ProtocolProfile::Standard,
            )),
        ])
    }
    pub fn prepare_block(&self, store: &crate::store::Store, block: &BlockRef) -> Result<()> {
        for plugin in self.iter() {
            plugin.prepare_block(store, block)?;
        }
        Ok(())
    }
    pub fn begin_block(&self, block: &BlockRef, state: &mut State<'_>) -> Result<u32> {
        let mut events = 0;
        for plugin in self.iter() {
            events += plugin
                .begin_block(
                    block,
                    &mut PluginState {
                        state,
                        prefix: format!("plugin/{}/", plugin.info().id),
                        standard: plugin.standard(),
                    },
                )?
                .events;
        }
        Ok(events)
    }
    pub fn end_block(&self, block: &BlockRef, state: &mut State<'_>) -> Result<()> {
        for plugin in self.iter() {
            plugin.end_block(
                block,
                &mut PluginState {
                    state,
                    prefix: format!("plugin/{}/", plugin.info().id),
                    standard: plugin.standard(),
                },
            )?;
        }
        Ok(())
    }
    pub fn committed_block(&self, store: &crate::store::Store, block: &BlockRef) -> Result<()> {
        for plugin in self.iter() {
            plugin.committed_block(store, block)?;
        }
        Ok(())
    }
    pub fn reconcile_engines(&self, store: &crate::store::Store) -> Result<()> {
        for engine in self.iter().filter_map(|p| p.engine()) {
            engine.reconcile(store)?;
        }
        Ok(())
    }
    pub fn rollback_tip(&self, store: &crate::store::Store) -> Result<()> {
        if let Some(engine) = self.iter().find_map(|p| p.engine()) {
            engine.rollback(store)?;
        } else {
            store.rollback_tip()?;
        }
        Ok(())
    }
    pub fn new(ids: &[String]) -> Result<Self> {
        Self::for_chain(Chain::default(), ids)
    }
    pub fn for_chain(chain: Chain, ids: &[String]) -> Result<Self> {
        Self::with_profile(
            chain,
            crate::config::Network::Mainnet,
            ids,
            crate::config::ProtocolProfile::Legacy,
        )
    }
    pub fn with_profile(
        chain: Chain,
        network: crate::config::Network,
        ids: &[String],
        profile: crate::config::ProtocolProfile,
    ) -> Result<Self> {
        let defaults: Vec<String> = chain.plugins().iter().map(|id| (*id).into()).collect();
        let ids = if ids.is_empty() { &defaults } else { ids };
        let mut ids = ids.to_vec();
        ids.sort();
        if ids.windows(2).any(|pair| pair[0] == pair[1]) {
            bail!("duplicate plugin ID");
        }
        let mut plugins: Vec<Box<dyn ProtocolPlugin>> = Vec::new();
        for id in ids {
            ensure_chain(chain, &id)?;
            plugins.push(if id == chain.token_profile().0 {
                Box::new(tokens::TokenProtocol::with_profile(chain, network, profile))
            } else if id == chain.map_profile().0 {
                Box::new(maps::MapProtocol::with_profile(chain, profile))
            } else {
                Box::new(names::NameProtocol::with_profile(chain, profile)?)
            });
        }
        Self::with_chain_plugins(chain, plugins)
    }
    pub fn with_plugins(plugins: Vec<Box<dyn ProtocolPlugin>>) -> Result<Self> {
        Self::with_chain_plugins(Chain::default(), plugins)
    }
    pub fn with_chain_plugins(
        chain: Chain,
        mut plugins: Vec<Box<dyn ProtocolPlugin>>,
    ) -> Result<Self> {
        if plugins.iter().any(|plugin| plugin.chain() != chain) {
            bail!("plugin belongs to another chain");
        }
        plugins.sort_by_key(|plugin| plugin.info().id);
        let ids: Vec<_> = plugins.iter().map(|plugin| plugin.info().id).collect();
        for id in &ids {
            if id.is_empty()
                || !id
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
            {
                bail!("invalid plugin ID {id}");
            }
        }
        if ids.windows(2).any(|pair| pair[0] == pair[1]) {
            bail!("duplicate plugin ID");
        }
        Ok(Self { plugins, chain })
    }
    pub fn chain(&self) -> Chain {
        self.chain
    }
    pub fn info(&self) -> Vec<PluginInfo> {
        self.plugins.iter().map(|plugin| plugin.info()).collect()
    }
    pub fn setup(&self) -> Vec<PluginSetup> {
        self.plugins
            .iter()
            .map(|p| PluginSetup {
                id: p.info().id,
                kind: p.kind(),
                parameters: serde_json::to_string(&p.parameters()).expect("plugin JSON parameters"),
            })
            .collect()
    }
    pub fn plugin(&self, id: &str) -> Option<&dyn ProtocolPlugin> {
        self.plugins
            .iter()
            .find(|p| p.info().id == id)
            .map(|p| p.as_ref())
    }
    pub fn iter(&self) -> impl Iterator<Item = &dyn ProtocolPlugin> {
        self.plugins.iter().map(|p| p.as_ref())
    }
    pub fn apply(
        &self,
        block: &BlockRef,
        event: &InscriptionEvent,
        state: &mut State<'_>,
    ) -> Result<Applied> {
        let mut result = Applied::default();
        for plugin in &self.plugins {
            let prefix = format!("plugin/{}/", plugin.info().id);
            let applied = plugin.apply(
                block,
                event,
                &mut PluginState {
                    state,
                    prefix,
                    standard: plugin.standard(),
                },
            )?;
            result.track |= applied.track;
            result.events += applied.events;
        }
        Ok(result)
    }
    /// Order old fee-spent transfer notes at the spending transaction,
    /// before their ordinal unit reaches the block's coinbase transaction.
    pub fn apply_fee(
        &self,
        block: &BlockRef,
        event: &InscriptionEvent,
        state: &mut State<'_>,
    ) -> Result<Applied> {
        let mut result = Applied::default();
        for plugin in self
            .iter()
            .filter(|p| p.standard() && p.kind() == PluginKind::Tokens)
        {
            let applied = plugin.apply(
                block,
                event,
                &mut PluginState {
                    state,
                    prefix: format!("plugin/{}/", plugin.info().id),
                    standard: true,
                },
            )?;
            result.events += applied.events;
        }
        Ok(result)
    }
}

fn ensure_chain(chain: Chain, id: &str) -> Result<()> {
    if !chain.plugins().contains(&id) {
        bail!(
            "plugin {id} is unavailable for {chain:?}; available: {}",
            chain.plugins().join(", ")
        );
    }
    Ok(())
}

pub struct PluginState<'a, 'txn> {
    state: &'a mut State<'txn>,
    prefix: String,
    standard: bool,
}
impl PluginState<'_, '_> {
    pub fn keys(&self, prefix: &str) -> Result<Vec<String>> {
        self.state
            .logical_keys(format!("{}{prefix}", self.prefix).as_bytes())?
            .into_iter()
            .map(|k| {
                Ok(String::from_utf8(k)?
                    .strip_prefix(&self.prefix)
                    .expect("prefix")
                    .to_string())
            })
            .collect()
    }
    pub fn standard_rules(&self) -> bool {
        self.standard
    }
    pub fn height(&self) -> u32 {
        self.state.height
    }
    pub fn protocol_event(&mut self, row: &str, data: Value) -> Result<()> {
        let id = self
            .prefix
            .strip_prefix("plugin/")
            .expect("plugin prefix")
            .trim_end_matches('/');
        self.state.protocol_event(id, row, data)
    }
    pub fn protocol_put<T: Serialize>(&mut self, key: &str, value: &T) -> Result<()> {
        let id = self
            .prefix
            .strip_prefix("plugin/")
            .expect("plugin prefix")
            .trim_end_matches('/');
        self.state.put_bytes(
            format!("opi/{id}/{key}").as_bytes(),
            &serde_json::to_vec(value)?,
        )
    }
    pub fn protocol_remove(&mut self, key: &str) -> Result<()> {
        let id = self
            .prefix
            .strip_prefix("plugin/")
            .expect("plugin prefix")
            .trim_end_matches('/');
        self.state.remove(format!("opi/{id}/{key}").as_bytes())
    }
    pub fn protocol_get<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let id = self
            .prefix
            .strip_prefix("plugin/")
            .expect("plugin prefix")
            .trim_end_matches('/');
        self.state
            .bytes(format!("opi/{id}/{key}").as_bytes())?
            .map(|bytes| Ok(serde_json::from_slice(&bytes)?))
            .transpose()
    }
    pub fn get<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        self.state
            .bytes(format!("{}{key}", self.prefix).as_bytes())?
            .map(|bytes| Ok(serde_json::from_slice(&bytes)?))
            .transpose()
    }
    pub fn put<T: Serialize>(&mut self, key: &str, value: &T) -> Result<()> {
        self.state.put_bytes(
            format!("{}{key}", self.prefix).as_bytes(),
            &serde_json::to_vec(value)?,
        )
    }
    pub fn history(
        &mut self,
        block: &BlockRef,
        event: &InscriptionEvent,
        action: &str,
        data: Value,
    ) -> Result<()> {
        let count_key = format!("event_count/{:010}", block.height);
        let count = self.get::<u64>(&count_key)?.unwrap_or(0);
        self.put(&count_key, &(count + 1))?;
        let history = json!({"height":block.height,"block_hash":block.hash,"transaction":event.transaction,"inscription_id":event.inscription.id,"action":action,"data":data});
        self.put(
            &format!("history/{:010}/{count:010}", block.height),
            &history,
        )?;
        let plugin = self
            .prefix
            .strip_prefix("plugin/")
            .expect("plugin prefix")
            .trim_end_matches('/');
        let kind = if matches!(plugin, "brc20" | "ltc20" | "drc20") {
            PluginKind::Tokens
        } else if matches!(plugin, "bns" | "ltc_names") {
            PluginKind::Names
        } else if matches!(plugin, "bitmaps" | "litemaps" | "dogemaps") {
            PluginKind::Maps
        } else {
            PluginKind::Custom
        };
        self.state
            .activity_history(plugin, kind, self.standard, count, &history, event)?;
        log::debug!(
            "Block {}: staged {}{action} transaction={} inscription={}",
            block.height,
            self.prefix,
            event.transaction,
            event.inscription.id
        );
        Ok(())
    }
    pub fn audit_name_move(
        &mut self,
        event: &InscriptionEvent,
        previous: Option<&crate::types::Owner>,
        data: Value,
        namespace: bool,
    ) -> Result<()> {
        let plugin = self
            .prefix
            .strip_prefix("plugin/")
            .expect("plugin prefix")
            .trim_end_matches('/');
        self.state
            .activity_move(plugin, event, previous, data, namespace)
    }
}

pub fn text(event: &InscriptionEvent) -> Option<&str> {
    if event
        .content_encoding
        .as_ref()
        .is_some_and(|encoding| encoding.as_slice() != b"identity")
    {
        return None;
    }
    let mime = event.content_type.as_deref()?.split(';').next()?.trim();
    if !matches!(
        mime,
        "text/plain" | "application/json" | "application/json5"
    ) {
        return None;
    }
    std::str::from_utf8(event.body.as_deref()?).ok()
}

/// Reject ambiguous top-level duplicate fields in protocol messages.
pub fn object(body: &str, relaxed: bool) -> Option<Value> {
    struct Object(Value);
    impl<'de> Deserialize<'de> for Object {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct Visitor;
            impl<'de> serde::de::Visitor<'de> for Visitor {
                type Value = Object;
                fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    formatter.write_str("an object with unique fields")
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> Result<Self::Value, A::Error> {
                    let mut fields = serde_json::Map::new();
                    while let Some((key, value)) = map.next_entry::<String, Value>()? {
                        if fields.insert(key, value).is_some() {
                            return Err(serde::de::Error::custom("duplicate protocol field"));
                        }
                    }
                    Ok(Object(Value::Object(fields)))
                }
            }
            deserializer.deserialize_map(Visitor)
        }
    }
    if relaxed {
        json5::from_str::<Object>(body).ok().map(|value| value.0)
    } else {
        serde_json::from_str::<Object>(body)
            .ok()
            .map(|value| value.0)
    }
}
