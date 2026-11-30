use super::{object, text, Applied, PluginInfo, PluginKind, PluginState, ProtocolPlugin};
use crate::{
    config::{Chain, ProtocolProfile},
    types::{BlockRef, Inscription, InscriptionEvent, Location},
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;

pub struct NameProtocol {
    rule: Box<dyn NameRule>,
    chain: Chain,
    id: String,
    suffix: String,
    standard: bool,
}

/// Extensible registration policy; ownership, uniqueness, history and undo are
/// implemented once by NameProtocol. Policies never write state themselves.
pub trait NameRule: Send + Sync {
    fn kind(&self) -> PluginKind;
    fn version(&self) -> String;
    fn parameters(&self) -> serde_json::Value;
    fn eligible(&self, event: &InscriptionEvent) -> bool {
        event.inscription.eligible()
    }
    fn namespace(&self, body: &str) -> Option<String> {
        sns_namespace(body)
    }
    fn registration(
        &self,
        event: &InscriptionEvent,
        height: u32,
        suffix: &str,
    ) -> Option<(String, Option<u32>)>;
}

pub struct SnsRule;

/// Current SNS semantics are opt-in and have a distinct database identity.
pub struct SnsV3Rule;
impl NameRule for SnsV3Rule {
    fn kind(&self) -> PluginKind {
        PluginKind::Names
    }
    fn version(&self) -> String {
        "opi-sns-v3/unicode-17.0.0".into()
    }
    fn parameters(&self) -> serde_json::Value {
        json!({"constraint":"opi_sns_v3","all_domains":true,"unicode":"17.0.0","json5":"python-0.12.0","nesting_limit":128})
    }
    fn eligible(&self, event: &InscriptionEvent) -> bool {
        event.inscription.number >= 0
    }
    fn namespace(&self, body: &str) -> Option<String> {
        match super::sns::parse(body.as_bytes())? {
            super::sns::Registration::Namespace(namespace) => Some(namespace),
            _ => None,
        }
    }
    fn registration(
        &self,
        event: &InscriptionEvent,
        _height: u32,
        _suffix: &str,
    ) -> Option<(String, Option<u32>)> {
        match super::sns::parse(protocol_text(event)?.as_bytes())? {
            super::sns::Registration::Name(name) => Some((name, None)),
            _ => None,
        }
    }
}

/// The protocol's first whitespace-delimited name, including empty labels/domains.
pub struct SnsRegistrationRule {
    all_domains: bool,
}
impl NameRule for SnsRegistrationRule {
    fn kind(&self) -> PluginKind {
        PluginKind::Names
    }
    fn version(&self) -> String {
        format!("opi-sns-v2/unicode-{:?}", super::classic_unicode::VERSION)
    }
    fn parameters(&self) -> serde_json::Value {
        json!({"constraint":"opi_sns","all_domains":self.all_domains})
    }
    fn registration(
        &self,
        event: &InscriptionEvent,
        _height: u32,
        suffix: &str,
    ) -> Option<(String, Option<u32>)> {
        let name = sns_name(protocol_text(event)?)?;
        if !self.all_domains && !name.ends_with(suffix) {
            return None;
        }
        Some((name, None))
    }
}
pub fn sns_name(body: &str) -> Option<String> {
    let candidate = match json5::from_str::<serde_json::Value>(body) {
        Ok(value @ serde_json::Value::Object(_)) => {
            if value.get("p")?.as_str()? != "sns" || value.get("op")?.as_str()? != "reg" {
                return None;
            }
            value.get("name")?.as_str()?.to_string()
        }
        Ok(serde_json::Value::String(value)) => {
            if !["p", "op", "name"].iter().all(|key| value.contains(key)) {
                return None;
            }
            body.to_string()
        }
        Ok(serde_json::Value::Array(values)) => {
            if !["p", "op", "name"]
                .iter()
                .all(|key| values.iter().any(|v| v.as_str() == Some(key)))
            {
                return None;
            }
            body.to_string()
        }
        // Python raises TypeError for membership on scalar JSON5 values;
        // upstream catches that and falls back to the original plain text.
        Ok(_) | Err(_) => body.to_string(),
    };
    let name = first_word(&candidate)?;
    if name.matches('.').count() != 1 {
        return None;
    }
    Some(name)
}
pub fn sns_namespace(body: &str) -> Option<String> {
    let value: serde_json::Value = json5::from_str(body).ok()?;
    if value.get("p")?.as_str()? != "sns" || value.get("op")?.as_str()? != "ns" {
        return None;
    }
    first_word(value.get("ns")?.as_str()?).filter(|n| !n.contains('.'))
}
pub fn protocol_text(event: &InscriptionEvent) -> Option<&str> {
    let mime = event.content_type.as_deref()?.split(';').next()?;
    if !matches!(mime, "text/plain" | "application/json") {
        return None;
    }
    std::str::from_utf8(event.body.as_deref()?).ok()
}
fn first_word(value: &str) -> Option<String> {
    // Python str.split additionally recognizes ASCII file/group/record/unit separators.
    let lower = super::classic_unicode::lowercase(value);
    let word = lower
        .split(|c: char| {
            super::classic_unicode::is_whitespace(c) || ('\u{1c}'..='\u{1f}').contains(&c)
        })
        .find(|s| !s.is_empty())?;
    (word.len() <= 2048 && !word.contains('\0')).then(|| word.to_string())
}
impl NameRule for SnsRule {
    fn kind(&self) -> PluginKind {
        PluginKind::Names
    }
    fn version(&self) -> String {
        let unicode = super::classic_unicode::VERSION;
        format!(
            "sns-registration-v1/unicode-{}.{}.{}",
            unicode.0, unicode.1, unicode.2
        )
    }
    fn parameters(&self) -> serde_json::Value {
        json!({"constraint":"single_label_sns"})
    }
    fn registration(
        &self,
        event: &InscriptionEvent,
        _height: u32,
        suffix: &str,
    ) -> Option<(String, Option<u32>)> {
        let body = text(event)?;
        let candidate = if let Some(name) = normalize_suffix(body, suffix) {
            name
        } else {
            let value = object(body, true)?;
            if value.get("p")?.as_str()? != "sns" || value.get("op")?.as_str()? != "reg" {
                return None;
            }
            value.get("name")?.as_str()?.to_string()
        };
        normalize_suffix(&candidate, suffix).map(|name| (name, None))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Registration {
    pub name: String,
    pub claimed_height: Option<u32>,
    pub inscription: Inscription,
}

impl NameProtocol {
    pub fn with_native_sns() -> Result<Self> {
        let mut names = Self::with_rule(Chain::Bitcoin, "bns", ".btc", SnsV3Rule)?;
        names.standard = true;
        Ok(names)
    }
    pub fn with_profile(chain: Chain, profile: ProtocolProfile) -> Result<Self> {
        if profile == ProtocolProfile::Legacy {
            return Self::new(chain);
        }
        let (id, suffix) = chain.name_profile().context("chain has no default names")?;
        let mut names = Self::with_rule(
            chain,
            id,
            suffix,
            SnsRegistrationRule {
                all_domains: chain == Chain::Bitcoin,
            },
        )?;
        names.standard = true;
        Ok(names)
    }
    pub(crate) fn enable_standard_rules(&mut self) {
        self.standard = true;
    }
    pub fn new(chain: Chain) -> Result<Self> {
        let (id, suffix) = chain
            .name_profile()
            .context("chain has no default name namespace; use NameProtocol::with_namespace")?;
        Self::with_namespace(chain, id, suffix)
    }
    pub fn with_namespace(chain: Chain, id: &str, suffix: &str) -> Result<Self> {
        Self::with_rule(chain, id, suffix, SnsRule)
    }
    pub fn with_rule(
        chain: Chain,
        id: &str,
        suffix: &str,
        rule: impl NameRule + 'static,
    ) -> Result<Self> {
        ensure!(
            suffix.starts_with('.')
                && suffix.len() > 1
                && suffix[1..]
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()),
            "namespace suffix must be a lowercase dot-prefixed label"
        );
        ensure!(
            matches!(rule.kind(), PluginKind::Names | PluginKind::Maps),
            "name rules must declare names or maps kind"
        );
        let parameters = rule.parameters();
        ensure!(
            parameters.is_object() && parameters.get("suffix").is_none(),
            "name rule parameters must be an object without a suffix override"
        );
        Ok(Self {
            chain,
            id: id.into(),
            suffix: suffix.into(),
            rule: Box::new(rule),
            standard: false,
        })
    }
    pub fn suffix(&self) -> &str {
        &self.suffix
    }
    fn registration(&self, event: &InscriptionEvent, height: u32) -> Option<(String, Option<u32>)> {
        self.rule.registration(event, height, &self.suffix)
    }
}

pub fn normalize(name: &str) -> Option<String> {
    normalize_suffix(name, ".ltc")
}

pub fn normalize_suffix(name: &str, suffix: &str) -> Option<String> {
    if name.chars().any(|character| {
        super::classic_unicode::is_whitespace(character)
            || super::classic_unicode::is_control(character)
    }) {
        return None;
    }
    let normalized = super::classic_unicode::lowercase(name);
    let label = normalized.strip_suffix(suffix)?;
    if label.is_empty() || label.contains('.') {
        return None;
    }
    Some(normalized)
}

impl ProtocolPlugin for NameProtocol {
    fn standard(&self) -> bool {
        self.standard
    }
    fn state_hash(
        &self,
        context: &crate::state_hash::HashContext,
        view: &dyn crate::state_hash::HashView,
    ) -> Result<crate::state_hash::StateDigest> {
        let maps = self.kind() == PluginKind::Maps;
        let schema = if self.standard && !maps {
            "opi-sns-ledger-v1"
        } else if maps {
            "map-ledger-v1"
        } else {
            "name-ledger-v1"
        };
        let mut writer =
            crate::state_hash::HashWriter::new(context, &self.id, schema, self.parameters())?;
        view.scan(if maps {b"claim/"} else {b"name/"},&mut |key,bytes| {
            let registration:Registration=serde_json::from_slice(bytes)?;
            writer.record(std::str::from_utf8(key)?,json!({"name":registration.name,"claimed_height":registration.claimed_height,"inscription":crate::state_hash::inscription(&registration.inscription)?}))
        })?;
        view.scan(b"asset/", &mut |key, bytes| {
            let target: String = serde_json::from_slice(bytes)?;
            writer.record(std::str::from_utf8(key)?, json!(target))
        })?;
        if self.standard && !maps {
            view.scan(b"namespace/", &mut |key, bytes| {
                writer.record(std::str::from_utf8(key)?, serde_json::from_slice(bytes)?)
            })?;
        }
        Ok(writer.finish(schema))
    }
    fn kind(&self) -> PluginKind {
        self.rule.kind()
    }
    fn parameters(&self) -> serde_json::Value {
        let mut parameters = self.rule.parameters();
        parameters
            .as_object_mut()
            .expect("validated name rule parameters")
            .insert("suffix".into(), json!(self.suffix));
        if self.standard {
            parameters["profile"] = json!(crate::event_hash::PROFILE);
            parameters["opi_revision"] = json!(crate::event_hash::REVISION);
            if self.rule.version() == "opi-sns-v3/unicode-17.0.0" {
                parameters["profile"] = json!(super::sns::PROFILE);
                parameters["opi_revision"] = json!(super::sns::REVISION);
            }
        }
        parameters
    }
    fn chain(&self) -> Chain {
        self.chain
    }
    fn info(&self) -> PluginInfo {
        PluginInfo {
            id: self.id.clone(),
            version: self.rule.version(),
        }
    }
    fn apply(
        &self,
        block: &BlockRef,
        event: &InscriptionEvent,
        state: &mut PluginState<'_, '_>,
    ) -> Result<Applied> {
        if event.created {
            if self.standard && self.kind() == PluginKind::Names && protocol_text(event).is_none() {
                return Ok(Applied::default());
            }
            if !self.rule.eligible(event)
                || (!self.standard
                    && !matches!(event.inscription.location, Location::Output { .. }))
            {
                return Ok(Applied::default());
            }
            let Some((name, claimed_height)) = self.registration(event, block.height) else {
                if self.standard && self.kind() == PluginKind::Names {
                    if let Some(body) = protocol_text(event) {
                        if let Some(namespace) = self.rule.namespace(body) {
                            let key = format!("namespace/{namespace}");
                            if state.protocol_get::<serde_json::Value>(&key)?.is_none() {
                                let record = json!({"namespace":namespace,"inscription_id":event.inscription.id,"inscription_number":event.inscription.number});
                                state.protocol_put(&key, &record)?;
                                state.put(&key, &record)?;
                                state.protocol_event(
                                    &format!("ns_register;{};{namespace}", event.inscription.id),
                                    record.clone(),
                                )?;
                                state.audit_name_move(event, None, record, true)?;
                                return Ok(Applied {
                                    track: false,
                                    events: 1,
                                });
                            }
                        }
                    }
                }
                return Ok(Applied::default());
            };
            ensure!(
                claimed_height.is_some() == (self.kind() == PluginKind::Maps),
                "name rule returned an incompatible claim type"
            );
            let key = if let Some(height) = claimed_height {
                format!("claim/{height}")
            } else {
                format!("name/{name}")
            };
            if state.get::<Registration>(&key)?.is_some() {
                if !self.standard {
                    state.history(block, event, "duplicate-registration", json!({"name":name}))?;
                }
                return Ok(Applied {
                    track: false,
                    events: if self.standard { 0 } else { 1 },
                });
            }
            let registration = Registration {
                name,
                claimed_height,
                inscription: event.inscription.clone(),
            };
            if self.standard {
                let id = &event.inscription.id;
                let (row, ledger_key, ledger_row) = if let Some(height) = claimed_height {
                    (
                        format!("inscribe;{id};{height}"),
                        format!("ledger/{height:010}"),
                        format!("{height};{id}"),
                    )
                } else {
                    let domain = registration.name.split_once('.').expect("name domain").1;
                    (
                        format!("register;{id};{};{domain}", registration.name),
                        format!("ledger/{:020}", event.inscription.number),
                        format!(
                            "{};{domain};{id};{}",
                            registration.name, event.inscription.number
                        ),
                    )
                };
                state.protocol_put(&ledger_key, &ledger_row)?;
                let record = json!({"inscription_id":id,"inscription_number":event.inscription.number,"name":registration.name,"claimed_height":claimed_height});
                state.protocol_put(&format!("registration/{}", registration.name), &record)?;
                if let Some(height) = claimed_height {
                    state.protocol_put(&format!("claim/{height}"), &record)?;
                }
                state.protocol_event(&row, record)?;
            }
            state.put(&key, &registration)?;
            state.put(&format!("asset/{}", event.inscription.id), &key)?;
            state.history(
                block,
                event,
                "register",
                serde_json::to_value(registration)?,
            )?;
            return Ok(Applied {
                track: true,
                events: 1,
            });
        }
        let Some(key) = state.get::<String>(&format!("asset/{}", event.inscription.id))? else {
            return Ok(Applied::default());
        };
        let Some(mut registration) = state.get::<Registration>(&key)? else {
            anyhow::bail!("missing registration for tracked name");
        };
        let previous_owner = registration.inscription.owner.clone();
        registration.inscription = event.inscription.clone();
        state.put(&key, &registration)?;
        state.audit_name_move(
            event,
            previous_owner.as_ref(),
            serde_json::to_value(&registration)?,
            false,
        )?;
        if !self.standard {
            state.history(block, event, "move", serde_json::to_value(registration)?)?;
        }
        Ok(Applied {
            track: true,
            events: 1,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn namespace_normalization() {
        assert_eq!(normalize("Alice.LTC").as_deref(), Some("alice.ltc"));
        assert_eq!(normalize("名.ltc").as_deref(), Some("名.ltc"));
        for invalid in [".ltc", "alice.btc", "a.b.ltc", "alice.ltc\n", "a b.ltc"] {
            assert!(normalize(invalid).is_none(), "{invalid}");
        }
    }
}
