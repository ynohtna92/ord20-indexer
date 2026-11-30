//! Block maps compose the name registry with a canonical decimal-height rule.
use super::{
    names::{NameProtocol, NameRule},
    text, Applied, PluginInfo, PluginKind, PluginState, ProtocolPlugin,
};
use crate::{
    config::{Chain, ProtocolProfile},
    types::{BlockRef, InscriptionEvent},
};
use anyhow::Result;
use serde_json::{json, Value};

pub struct BlockHeightRule;
impl NameRule for BlockHeightRule {
    fn kind(&self) -> PluginKind {
        PluginKind::Maps
    }
    fn version(&self) -> String {
        "numbered-claims-v1".into()
    }
    fn parameters(&self) -> Value {
        json!({"constraint":"canonical_block_height_lte_inscription_height"})
    }
    fn registration(
        &self,
        event: &InscriptionEvent,
        height: u32,
        suffix: &str,
    ) -> Option<(String, Option<u32>)> {
        let body = text(event)?;
        if event.content_type.as_deref()?.split(';').next()?.trim() != "text/plain" {
            return None;
        }
        parse_claim(body, height, suffix)
    }
}
fn parse_claim(body: &str, height: u32, suffix: &str) -> Option<(String, Option<u32>)> {
    let digits = body.strip_suffix(suffix)?;
    if digits.is_empty()
        || !digits.bytes().all(|b| b.is_ascii_digit())
        || (digits.len() > 1 && digits.starts_with('0'))
    {
        return None;
    }
    let claimed = digits.parse::<u32>().ok()?;
    (claimed <= height).then(|| (body.to_string(), Some(claimed)))
}

pub struct MapClaimRule;
impl NameRule for MapClaimRule {
    fn kind(&self) -> PluginKind {
        PluginKind::Maps
    }
    fn version(&self) -> String {
        "opi-numbered-claims-v1".into()
    }
    fn parameters(&self) -> Value {
        json!({"constraint":"canonical_block_height_lte_inscription_height","mime":"opi_text_plain_prefix"})
    }
    fn registration(
        &self,
        event: &InscriptionEvent,
        height: u32,
        suffix: &str,
    ) -> Option<(String, Option<u32>)> {
        if !event.content_type.as_deref()?.starts_with("text/plain") {
            return None;
        }
        parse_claim(
            std::str::from_utf8(event.body.as_deref()?).ok()?,
            height,
            suffix,
        )
    }
}

pub struct MapProtocol {
    names: NameProtocol,
}
impl MapProtocol {
    pub fn with_profile(chain: Chain, profile: ProtocolProfile) -> Self {
        if profile == ProtocolProfile::Legacy {
            return Self::new(chain);
        }
        let (id, suffix) = chain.map_profile();
        let mut names = NameProtocol::with_rule(chain, id, suffix, MapClaimRule)
            .expect("built-in map namespace");
        names.enable_standard_rules();
        Self { names }
    }
    pub fn new(chain: Chain) -> Self {
        let (id, suffix) = chain.map_profile();
        Self::with_namespace(chain, id, suffix).expect("built-in map namespace")
    }
    pub fn with_namespace(chain: Chain, id: &str, suffix: &str) -> Result<Self> {
        Ok(Self {
            names: NameProtocol::with_rule(chain, id, suffix, BlockHeightRule)?,
        })
    }
}
impl ProtocolPlugin for MapProtocol {
    fn standard(&self) -> bool {
        self.names.standard()
    }
    fn state_hash(
        &self,
        context: &crate::state_hash::HashContext,
        view: &dyn crate::state_hash::HashView,
    ) -> Result<crate::state_hash::StateDigest> {
        self.names.state_hash(context, view)
    }
    fn chain(&self) -> Chain {
        self.names.chain()
    }
    fn kind(&self) -> PluginKind {
        PluginKind::Maps
    }
    fn parameters(&self) -> Value {
        self.names.parameters()
    }
    fn info(&self) -> PluginInfo {
        self.names.info()
    }
    fn apply(
        &self,
        block: &BlockRef,
        event: &InscriptionEvent,
        state: &mut PluginState<'_, '_>,
    ) -> Result<Applied> {
        self.names.apply(block, event, state)
    }
}
