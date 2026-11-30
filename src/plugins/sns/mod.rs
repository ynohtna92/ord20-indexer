//! Isolated SNS v3 rules, adapted from OPI c8482c023266624fcae53700faf51869169ad5d5.
//! Copyright 2023 Best in Slot LLC FZ; Apache-2.0, see THIRD_PARTY.md.
//! These pure rules use our native ordinal feed and redb; no OPI runtime or state.
pub mod json5;
pub mod unicode;
mod unicode_tables;

use json5::Value;
use unicode::{first_token, is_white_space, lowercase_cps};

pub const PROFILE: &str = "sns-native-repair-v1";
pub const REVISION: &str = "c8482c023266624fcae53700faf51869169ad5d5";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Registration {
    Name(String),
    Namespace(String),
}

pub fn parse(content: &[u8]) -> Option<Registration> {
    let text = std::str::from_utf8(content).ok()?;
    let value = json5::parse(text);
    name(text, value.as_ref()).or_else(|| namespace(value.as_ref()))
}

fn field<'a>(value: &'a Value, op: &str, key: &str) -> Option<&'a Value> {
    (value.get("p")?.is_str("sns") && value.get("op")?.is_str(op))
        .then(|| value.get(key))
        .flatten()
}

fn storable(cps: &[u32]) -> Option<String> {
    if cps.contains(&0) {
        return None;
    }
    let text: String = cps
        .iter()
        .map(|&cp| char::from_u32(cp))
        .collect::<Option<_>>()?;
    (text.len() <= 2048).then_some(text)
}

fn name(text: &str, value: Option<&Value>) -> Option<Registration> {
    let candidate = match value {
        Some(value) => match field(value, "reg", "name")? {
            Value::Str(name) => lowercase_cps(name),
            _ => return None,
        },
        None => lowercase_cps(&text.chars().map(u32::from).collect::<Vec<_>>()),
    };
    let token = first_token(&candidate);
    let dot = u32::from('.');
    if token.iter().filter(|&&cp| cp == dot).count() != 1 {
        return None;
    }
    let at = token.iter().position(|&cp| cp == dot)?;
    if at == 0 || at + 1 == token.len() {
        return None;
    }
    storable(token).map(Registration::Name)
}

fn namespace(value: Option<&Value>) -> Option<Registration> {
    let Value::Str(namespace) = field(value?, "ns", "ns")? else {
        return None;
    };
    let namespace = lowercase_cps(namespace);
    if namespace.is_empty()
        || namespace.contains(&u32::from('.'))
        || namespace.iter().any(|&cp| is_white_space(cp))
    {
        return None;
    }
    storable(&namespace).map(Registration::Namespace)
}
