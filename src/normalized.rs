//! Frozen normalized-v1 physical representation. IDs never enter logical hashes.
use crate::{
    config::ChainParams,
    storage_codec::{Format, MAX_VALUE_BYTES},
};
use anyhow::{bail, ensure, Context, Result};
use redb::{ReadableTable, Table, TableDefinition};
use serde_json::Value;
use std::{borrow::Cow, collections::BTreeMap, sync::OnceLock};

pub(crate) const OWNERS: TableDefinition<u64, &[u8]> = TableDefinition::new("owners");
pub(crate) const OWNER_IDS: TableDefinition<&[u8], u64> = TableDefinition::new("owner_ids");
const JSON: u8 = 4;
const EVENT_REF: u8 = 5;
const REGISTRATION_REF: u8 = 6;
// These dictionaries, code assignments and key prefixes are frozen. Future
// additions require a new physical format; unknown strings remain lossless.
const FIELDS: &str = "action address amount asset available available_balance block_hash block_height burned claimed_height content_type cursed current_holder_pkscript current_holder_wallet data decimals deployer_pkScript deployer_wallet deployment destination envelope_index event_type genesis_height hash height holders id inscription inscription_id inscription_number is_self_mint limit_per_mint location lost maximum max_supply mint_limit minted minted_pkScript minted_wallet name namespace number offset original_tick outpoint overall_balance owner parent_id pkscript receiver reserved script self_mint sender sent_as_fee sequence settled source_pkScript source_wallet spent_pkScript spent_wallet tick ticker track transaction transaction_index transfer_id unattributed unbound using_tx_id value vindicated";
const STRINGS: &[&str] = &[
    "deploy-inscribe",
    "mint-inscribe",
    "transfer-inscribe",
    "transfer-transfer",
    "deploy",
    "mint",
    "transfer",
    "settle-transfer",
    "register",
    "move",
    "namespace",
    "duplicate-registration",
    "true",
    "false",
    "Output",
    "Burned",
    "Lost",
    "Unbound",
    "Untrackable",
];
const SPEC:&str="normalized-v1/json-tags-0..15/refs-5,6/owners-u16le-scriptlen-script-address-utf8/script-limit-10000";

pub(crate) fn fingerprint() -> String {
    use bitcoin::hashes::{sha256, Hash, HashEngine};
    let mut h = sha256::Hash::engine();
    for s in [SPEC.as_bytes(), FIELDS.as_bytes()]
        .into_iter()
        .chain(STRINGS.iter().map(|s| s.as_bytes()))
        .chain(prefixes().iter().map(Vec::as_slice))
    {
        h.input(&(s.len() as u64).to_le_bytes());
        h.input(s);
    }
    sha256::Hash::from_engine(h).to_string()
}

fn prefixes() -> &'static [Vec<u8>] {
    static PREFIXES: OnceLock<Vec<Vec<u8>>> = OnceLock::new();
    PREFIXES.get_or_init(|| {
        let mut p: Vec<Vec<u8>> = [
            b"counters".as_slice(),
            b"inscription/",
            b"opi_ordinal/",
            b"u",
        ]
        .into_iter()
        .map(Vec::from)
        .collect();
        for (ids, api, native) in [
            (
                "brc20 ltc20 drc20",
                "activity balance event hash holder ledger notes",
                "balance event_count history token transfer",
            ),
            (
                "bns ltc_names",
                "activity event hash ledger namespace registration",
                "asset event_count history name namespace",
            ),
            (
                "bitmaps litemaps dogemaps",
                "activity claim event hash ledger registration",
                "asset claim event_count history",
            ),
        ] {
            for id in ids.split_whitespace() {
                for group in api.split_whitespace() {
                    p.push(format!("opi/{id}/{group}/").into_bytes());
                }
                for group in native.split_whitespace() {
                    p.push(format!("plugin/{id}/{group}/").into_bytes());
                }
            }
        }
        p.sort();
        assert!(p.len() < 128);
        assert!(p.windows(2).all(|w| !w[1].starts_with(&w[0])));
        p
    })
}

/// Alphabetic prefix intervals preserve byte ordering for every possible key,
/// including unknown plugin keys and range bounds inside a known prefix.
pub(crate) fn key(logical: &[u8]) -> Vec<u8> {
    let p = prefixes();
    let after = p.partition_point(|p| p.as_slice() <= logical);
    let matched = after.checked_sub(1).filter(|&i| logical.starts_with(&p[i]));
    let (tag, tail) = if let Some(i) = matched {
        ((2 * i + 1) as u8, &logical[p[i].len()..])
    } else {
        ((2 * after) as u8, logical)
    };
    let mut out = Vec::with_capacity(tail.len() + 1);
    out.push(tag);
    out.extend(tail);
    out
}
pub(crate) fn logical_key(physical: &[u8]) -> Result<Cow<'_, [u8]>> {
    let (&tag, tail) = physical.split_first().context("empty normalized key")?;
    let index = usize::from(tag / 2);
    if tag & 1 == 0 {
        ensure!(index <= prefixes().len(), "invalid key interval");
        ensure!(key(tail) == physical, "noncanonical key interval");
        Ok(Cow::Borrowed(tail))
    } else {
        let prefix = prefixes().get(index).context("invalid key prefix")?;
        Ok(Cow::Owned([prefix.as_slice(), tail].concat()))
    }
}

pub(crate) struct Writer<'a> {
    owners: Option<Table<'a, u64, &'static [u8]>>,
    ids: Option<Table<'a, &'static [u8], u64>>,
    params: ChainParams,
}
#[derive(Clone, Debug)]
pub(crate) struct OwnerRecord {
    pub script: Vec<u8>,
    pub address: String,
}
impl OwnerRecord {
    fn new(script: &[u8], params: ChainParams) -> Self {
        Self {
            script: script.to_vec(),
            address: crate::chain::address(bitcoin::Script::from_bytes(script), params)
                .unwrap_or_default(),
        }
    }
    fn bytes(&self) -> Result<Vec<u8>> {
        ensure!(self.script.len() <= 10000, "owner script exceeds limit");
        let mut b = (self.script.len() as u16).to_le_bytes().to_vec();
        b.extend(&self.script);
        b.extend(self.address.as_bytes());
        Ok(b)
    }
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let n = u16::from_le_bytes(
            bytes
                .get(..2)
                .context("truncated owner record")?
                .try_into()?,
        ) as usize;
        ensure!(n <= 10000, "owner script exceeds limit");
        let script = bytes
            .get(2..2 + n)
            .context("truncated owner script")?
            .to_vec();
        let address = std::str::from_utf8(bytes.get(2 + n..).context("truncated owner address")?)?
            .to_string();
        ensure!(address.len() <= 1024, "owner address exceeds limit");
        Ok(Self { script, address })
    }
}
impl<'a> Writer<'a> {
    pub fn open(
        write: &'a redb::WriteTransaction,
        format: Format,
        params: ChainParams,
    ) -> Result<Self> {
        Ok(if format == Format::Normalized {
            Self {
                owners: Some(write.open_table(OWNERS)?),
                ids: Some(write.open_table(OWNER_IDS)?),
                params,
            }
        } else {
            Self {
                owners: None,
                ids: None,
                params,
            }
        })
    }
    pub fn intern(&mut self, script: &[u8]) -> Result<u64> {
        let ids = self.ids.as_mut().context("owner dictionary unavailable")?;
        if let Some(id) = ids.get(script)? {
            return Ok(id.value());
        }
        let owners = self
            .owners
            .as_mut()
            .context("owner dictionary unavailable")?;
        let id = owners
            .last()?
            .map(|(k, _)| k.value())
            .unwrap_or(0)
            .checked_add(1)
            .context("owner ID overflow")?;
        owners.insert(
            id,
            OwnerRecord::new(script, self.params).bytes()?.as_slice(),
        )?;
        ids.insert(script, id)?;
        Ok(id)
    }
    pub fn owner(&self, id: u64) -> Result<OwnerRecord> {
        OwnerRecord::parse(
            self.owners
                .as_ref()
                .context("owner dictionary unavailable")?
                .get(id)?
                .context("missing owner")?
                .value(),
        )
    }
    pub fn encode(
        &mut self,
        format: Format,
        params: ChainParams,
        k: &[u8],
        value: &[u8],
    ) -> Result<Vec<u8>> {
        if format != Format::Normalized {
            return Ok(format.encode(k, value)?.into_owned());
        }
        encode(k, value, params, &mut |s| {
            let id = self.intern(s)?;
            Ok((id, self.owner(id)?.address))
        })
    }
}

pub(crate) struct Reader {
    owners: Option<redb::ReadOnlyTable<u64, &'static [u8]>>,
    pub params: ChainParams,
    pub format: Format,
}
impl Reader {
    pub fn value<'a>(
        &self,
        table: &impl redb::ReadableTable<&'static [u8], &'static [u8]>,
        k: &[u8],
        value: &'a [u8],
    ) -> Result<Cow<'a, [u8]>> {
        self.decode(k, value, |target| {
            Ok(table
                .get(self.format.key(target).as_ref())?
                .map(|v| v.value().to_vec()))
        })
    }
    pub fn open(read: &redb::ReadTransaction, format: Format, params: ChainParams) -> Result<Self> {
        Ok(Self {
            owners: if format == Format::Normalized {
                Some(read.open_table(OWNERS)?)
            } else {
                None
            },
            params,
            format,
        })
    }
    pub fn decode<'a>(
        &self,
        k: &[u8],
        value: &'a [u8],
        mut lookup: impl FnMut(&[u8]) -> Result<Option<Vec<u8>>>,
    ) -> Result<Cow<'a, [u8]>> {
        decode(
            self.format,
            self.params,
            k,
            value,
            &mut |id| {
                OwnerRecord::parse(
                    self.owners
                        .as_ref()
                        .context("owner dictionary unavailable")?
                        .get(id)?
                        .context("missing owner")?
                        .value(),
                )
            },
            &mut lookup,
        )
    }
}

fn protocol_key(k: &[u8]) -> Option<(&str, &str)> {
    let rest = std::str::from_utf8(k).ok()?.strip_prefix("opi/")?;
    rest.split_once('/')
}
pub(crate) fn alias_target(k: &[u8], value: &[u8]) -> Option<Vec<u8>> {
    let (plugin, rest) = protocol_key(k)?;
    if let Some(event) = rest.strip_prefix("event/") {
        let (_, location) = event.split_once('/')?;
        let (height, index) = location.split_once('/')?;
        if height.len() == 10
            && index.len() == 10
            && height.bytes().all(|b| b.is_ascii_digit())
            && index.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(format!("opi/{plugin}/activity/{location}").into_bytes());
        }
    } else if rest.starts_with("activity/") || rest.starts_with("claim/") {
        let json: Value = serde_json::from_slice(value).ok()?;
        let name = json.get("name")?.as_str()?;
        return Some(format!("opi/{plugin}/registration/{name}").into_bytes());
    }
    None
}
pub(crate) fn alias(k: &[u8], target: &[u8]) -> Result<Vec<u8>> {
    let (_, rest) = protocol_key(k).context("invalid alias key")?;
    if rest.starts_with("event/") {
        return Ok(vec![EVENT_REF]);
    }
    let (_, target) = protocol_key(target).context("invalid alias target")?;
    let name = target
        .strip_prefix("registration/")
        .context("invalid registration target")?;
    let mut out = vec![REGISTRATION_REF];
    out.extend(name.as_bytes());
    Ok(out)
}
fn reference(k: &[u8], value: &[u8]) -> Result<Option<Vec<u8>>> {
    match value.first() {
        Some(&EVENT_REF) => {
            ensure!(value.len() == 1, "invalid event reference");
            Ok(Some(
                alias_target(k, b"").context("invalid event reference key")?,
            ))
        }
        Some(&REGISTRATION_REF) => {
            let (plugin, rest) = protocol_key(k).context("invalid registration reference key")?;
            ensure!(
                rest.starts_with("activity/") || rest.starts_with("claim/"),
                "invalid registration reference key"
            );
            let name = std::str::from_utf8(&value[1..])?;
            Ok(Some(
                format!("opi/{plugin}/registration/{name}").into_bytes(),
            ))
        }
        _ => Ok(None),
    }
}
pub(crate) fn decode<'a>(
    format: Format,
    _params: ChainParams,
    k: &[u8],
    value: &'a [u8],
    owner: &mut impl FnMut(u64) -> Result<OwnerRecord>,
    lookup: &mut impl FnMut(&[u8]) -> Result<Option<Vec<u8>>>,
) -> Result<Cow<'a, [u8]>> {
    if format != Format::Normalized {
        return format.decode(k, value);
    }
    let mut target = k.to_vec();
    let mut stored = Cow::Borrowed(value);
    for _ in 0..3 {
        if let Some(next) = reference(&target, &stored)? {
            stored = Cow::Owned(lookup(&next)?.context("dangling protocol reference")?);
            target = next;
            continue;
        }
        if stored.first() == Some(&JSON) {
            let binary = Format::Packed.decode(b"", &stored[1..])?;
            let mut decoder = Decoder {
                input: &binary,
                owner,
                cache: BTreeMap::new(),
                budget: MAX_VALUE_BYTES,
            };
            let json = decoder.value(0)?;
            ensure!(decoder.input.is_empty(), "trailing normalized JSON data");
            let out = serde_json::to_vec(&json)?;
            ensure!(out.len() <= MAX_VALUE_BYTES, "decoded value exceeds limit");
            return Ok(Cow::Owned(out));
        }
        return Ok(Cow::Owned(
            Format::Packed.decode(&target, &stored)?.into_owned(),
        ));
    }
    bail!("protocol reference chain exceeds limit")
}

fn fields() -> &'static [&'static str] {
    static F: OnceLock<Vec<&'static str>> = OnceLock::new();
    F.get_or_init(|| FIELDS.split_whitespace().collect())
}
fn script_field(k: &str) -> bool {
    matches!(k, "script" | "pkscript" | "sender_script")
        || k.ends_with("_pkScript")
        || k.ends_with("_pkscript")
}
fn script(value: &str) -> Option<Vec<u8>> {
    if value.len() > 20000
        || !value.len().is_multiple_of(2)
        || !value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    hex::decode(value).ok()
}
fn ledger(s: &str) -> Option<(Vec<u8>, &str, u128, u128)> {
    let mut parts = s.split(';');
    let script = script(parts.next()?)?;
    let token = parts.next()?;
    let overall = parts.next()?;
    let available = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let total = overall.parse::<u128>().ok()?;
    let spendable = available.parse::<u128>().ok()?;
    if total.to_string() != overall || spendable.to_string() != available {
        return None;
    }
    Some((script, token, total, spendable))
}
#[cfg(test)]
pub(crate) fn scripts(value: &Value, out: &mut std::collections::BTreeSet<Vec<u8>>) {
    match value {
        Value::Object(m) => {
            for (k, v) in m {
                if script_field(k) {
                    if let Some(s) = v.as_str().and_then(script) {
                        out.insert(s);
                    }
                }
                scripts(v, out);
            }
        }
        Value::Array(a) => {
            for v in a {
                scripts(v, out)
            }
        }
        Value::String(s) => {
            if let Some((script, _, _, _)) = ledger(s) {
                out.insert(script);
            }
        }
        _ => {}
    }
}
pub(crate) fn prepare(k: &[u8], raw: &[u8]) -> Option<Value> {
    if !(k.starts_with(b"opi/") || k.starts_with(b"plugin/")) {
        return None;
    }
    let v = serde_json::from_slice(raw).ok()?;
    if serde_json::to_vec(&v).ok()?.as_slice() == raw {
        Some(v)
    } else {
        None
    }
}
fn var(mut n: u128, out: &mut Vec<u8>) {
    while n >= 128 {
        out.push(n as u8 | 128);
        n >>= 7;
    }
    out.push(n as u8);
}
fn bytes(b: &[u8], out: &mut Vec<u8>) {
    var(b.len() as u128, out);
    out.extend(b);
}
pub(crate) fn encode(
    k: &[u8],
    raw: &[u8],
    params: ChainParams,
    intern: &mut impl FnMut(&[u8]) -> Result<(u64, String)>,
) -> Result<Vec<u8>> {
    ensure!(raw.len() <= MAX_VALUE_BYTES, "state value exceeds limit");
    let Some(v) = prepare(k, raw) else {
        return Ok(Format::Packed.encode(k, raw)?.into_owned());
    };
    encode_json(k, raw, &v, params, intern)
}
pub(crate) fn encode_json(
    k: &[u8],
    raw: &[u8],
    v: &Value,
    _params: ChainParams,
    intern: &mut impl FnMut(&[u8]) -> Result<(u64, String)>,
) -> Result<Vec<u8>> {
    let mut b = Vec::new();
    encode_value(v, None, intern, &mut b)?;
    let packed = Format::Packed.encode(b"", &b)?;
    let mut result = vec![JSON];
    result.extend(packed.as_ref());
    // Binary structure removes field names and encodes owners, IDs and amounts.
    // Keep the old codec for unusual records that do not become smaller.
    if result.len() > raw.len() {
        return Ok(Format::Packed.encode(k, raw)?.into_owned());
    }
    Ok(result)
}
fn encode_value(
    v: &Value,
    field: Option<&str>,
    intern: &mut impl FnMut(&[u8]) -> Result<(u64, String)>,
    out: &mut Vec<u8>,
) -> Result<()> {
    match v {
        Value::Null => out.push(0),
        Value::Bool(false) => out.push(1),
        Value::Bool(true) => out.push(2),
        Value::Number(n) => {
            if let Some(n) = n.as_u64() {
                out.push(3);
                var(n.into(), out);
            } else if let Some(n) = n.as_i64() {
                out.push(4);
                var(((n as u64) << 1 ^ ((n >> 63) as u64)).into(), out);
            } else {
                out.push(5);
                bytes(n.to_string().as_bytes(), out);
            }
        }
        Value::String(s) => {
            if field.is_some_and(script_field) {
                if let Some(script) = script(s) {
                    out.push(11);
                    var(intern(&script)?.0.into(), out);
                    return Ok(());
                }
            }
            if let Some((script, token, overall, available)) = ledger(s) {
                out.push(15);
                var(intern(&script)?.0.into(), out);
                bytes(token.as_bytes(), out);
                var(overall, out);
                var(available, out);
                return Ok(());
            }
            if let Some(i) = STRINGS.iter().position(|&x| x == s) {
                out.push(10);
                out.push(i as u8);
            } else if let Some((tx, index)) = s.split_once('i').filter(|(tx, _)| tx.len() == 64) {
                if let (Some(tx), Ok(index)) = (script(tx), index.parse::<u32>()) {
                    if format!("{}i{index}", hex::encode(&tx)) == *s {
                        out.push(8);
                        out.extend(tx);
                        var(index.into(), out);
                        return Ok(());
                    }
                }
                out.push(6);
                bytes(s.as_bytes(), out);
            } else if let Ok(n) = s.parse::<u128>() {
                if n.to_string() == *s {
                    out.push(9);
                    var(n, out);
                } else {
                    out.push(6);
                    bytes(s.as_bytes(), out);
                }
            } else if s.len() >= 16 {
                if let Some(b) = script(s) {
                    out.push(7);
                    bytes(&b, out);
                } else {
                    out.push(6);
                    bytes(s.as_bytes(), out);
                }
            } else {
                out.push(6);
                bytes(s.as_bytes(), out);
            }
        }
        Value::Array(a) => {
            out.push(13);
            var(a.len() as u128, out);
            for v in a {
                encode_value(v, None, intern, out)?;
            }
        }
        Value::Object(m) => {
            out.push(14);
            var(m.len() as u128, out);
            for (k, v) in m {
                if let Some(i) = fields().iter().position(|&f| f == k) {
                    out.push(i as u8 + 1);
                } else {
                    out.push(0);
                    bytes(k.as_bytes(), out);
                }
                let paired = if k == "address" {
                    Some("script".to_string())
                } else {
                    k.strip_suffix("_wallet").map(|p| format!("{p}_pkScript"))
                };
                if let (Some(pair), Some(address)) = (paired, v.as_str()) {
                    let s = m
                        .get(&pair)
                        .or_else(|| m.get(&pair.replace("pkScript", "pkscript")))
                        .and_then(Value::as_str)
                        .and_then(script);
                    if let Some(s) = s {
                        let (id, stored_address) = intern(&s)?;
                        if stored_address == address {
                            out.push(12);
                            var(id.into(), out);
                            continue;
                        }
                    }
                }
                encode_value(v, Some(k), intern, out)?;
            }
        }
    }
    Ok(())
}
struct Decoder<'a, F> {
    input: &'a [u8],
    owner: F,
    cache: BTreeMap<u64, OwnerRecord>,
    budget: usize,
}
impl<F: FnMut(u64) -> Result<OwnerRecord>> Decoder<'_, F> {
    fn byte(&mut self) -> Result<u8> {
        let (&b, rest) = self
            .input
            .split_first()
            .context("truncated normalized JSON")?;
        self.input = rest;
        Ok(b)
    }
    fn var(&mut self) -> Result<u128> {
        let mut n = 0;
        for shift in (0..=126).step_by(7) {
            let b = self.byte()?;
            ensure!(shift != 126 || b <= 3, "integer overflow");
            n |= u128::from(b & 127) << shift;
            if b & 128 == 0 {
                ensure!(shift == 0 || b != 0, "noncanonical integer");
                return Ok(n);
            }
        }
        bail!("integer overflow")
    }
    fn reserve(&mut self, n: usize) -> Result<()> {
        self.budget = self
            .budget
            .checked_sub(n)
            .context("decoded JSON exceeds limit")?;
        Ok(())
    }
    fn take(&mut self, n: usize) -> Result<Vec<u8>> {
        let b = self
            .input
            .get(..n)
            .context("truncated normalized bytes")?
            .to_vec();
        self.input = &self.input[n..];
        self.reserve(n)?;
        Ok(b)
    }
    fn bytes(&mut self) -> Result<Vec<u8>> {
        let n = usize::try_from(self.var()?)?;
        self.take(n)
    }
    fn text(&mut self) -> Result<String> {
        Ok(String::from_utf8(self.bytes()?)?)
    }
    fn value(&mut self, depth: usize) -> Result<Value> {
        ensure!(depth <= 128, "normalized JSON nesting exceeds limit");
        self.reserve(1)?;
        Ok(match self.byte()? {
            0 => Value::Null,
            1 => Value::Bool(false),
            2 => Value::Bool(true),
            3 => Value::from(u64::try_from(self.var()?)?),
            4 => {
                let n = u64::try_from(self.var()?)?;
                Value::from(((n >> 1) as i64) ^ -((n & 1) as i64))
            }
            5 => Value::Number(self.text()?.parse()?),
            6 => Value::String(self.text()?),
            7 => {
                let b = self.bytes()?;
                self.reserve(b.len())?;
                Value::String(hex::encode(b))
            }
            8 => {
                let tx = self.take(32)?;
                let i = u32::try_from(self.var()?)?;
                self.reserve(44)?;
                Value::String(format!("{}i{i}", hex::encode(tx)))
            }
            9 => {
                let s = self.var()?.to_string();
                self.reserve(s.len())?;
                Value::String(s)
            }
            10 => {
                let i = usize::from(self.byte()?);
                let s = STRINGS.get(i).context("unknown event/string code")?;
                self.reserve(s.len())?;
                Value::String((*s).into())
            }
            tag @ (11 | 12) => {
                let id = u64::try_from(self.var()?)?;
                if !self.cache.contains_key(&id) {
                    self.cache.insert(id, (self.owner)(id)?);
                }
                let owner = &self.cache[&id];
                ensure!(owner.script.len() <= 10000, "owner script exceeds limit");
                let s = if tag == 11 {
                    hex::encode(&owner.script)
                } else {
                    owner.address.clone()
                };
                self.reserve(s.len())?;
                Value::String(s)
            }
            13 => {
                let n = usize::try_from(self.var()?)?;
                ensure!(n <= self.input.len(), "invalid array length");
                let mut a = Vec::new();
                for _ in 0..n {
                    a.push(self.value(depth + 1)?);
                }
                Value::Array(a)
            }
            14 => {
                let n = usize::try_from(self.var()?)?;
                ensure!(n <= self.input.len() / 2, "invalid object length");
                let mut m = serde_json::Map::new();
                for _ in 0..n {
                    let code = self.byte()?;
                    let k = if code == 0 {
                        self.text()?
                    } else {
                        let s = *fields()
                            .get(usize::from(code - 1))
                            .context("unknown field code")?;
                        self.reserve(s.len())?;
                        s.into()
                    };
                    ensure!(!m.contains_key(&k), "duplicate normalized field");
                    m.insert(k, self.value(depth + 1)?);
                }
                Value::Object(m)
            }
            15 => {
                let id = u64::try_from(self.var()?)?;
                let token = self.text()?;
                let overall = self.var()?;
                let available = self.var()?;
                let owner = (self.owner)(id)?;
                ensure!(owner.script.len() <= 10000, "owner script exceeds limit");
                let row = format!(
                    "{};{token};{overall};{available}",
                    hex::encode(owner.script)
                );
                self.reserve(row.len())?;
                Value::String(row)
            }
            _ => bail!("unknown normalized JSON tag"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Chain, Network};
    #[test]
    fn key_intervals_preserve_order_and_roundtrip_arbitrary_bounds() {
        let mut keys = vec![
            vec![],
            vec![0],
            vec![255],
            b"opi/".to_vec(),
            b"opi/ltc20/".to_vec(),
            b"plugin/new/whatever".to_vec(),
        ];
        for prefix in prefixes() {
            for i in 0..=prefix.len() {
                keys.push(prefix[..i].to_vec());
            }
            for suffix in [b"".as_slice(), b"/", b"0", b"\0\xff", b"a/0014"] {
                keys.push([prefix.as_slice(), suffix].concat());
            }
        }
        let mut seed = 9u64;
        for _ in 0..10000 {
            let mut k = Vec::new();
            for _ in 0..(seed as usize % 80) {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                k.push((seed >> 32) as u8);
            }
            keys.push(k);
            seed = seed.wrapping_add(1);
        }
        keys.sort();
        keys.dedup();
        let encoded: Vec<_> = keys.iter().map(|k| key(k)).collect();
        assert!(encoded.windows(2).all(|w| w[0] < w[1]));
        for (raw, encoded) in keys.iter().zip(encoded) {
            assert_eq!(logical_key(&encoded).unwrap().as_ref(), raw);
        }
        assert!(logical_key(&[]).is_err());
        assert!(logical_key(&[255]).is_err());
    }
    #[test]
    fn typed_records_preserve_json_and_owner_identity_for_every_chain() {
        for chain in [Chain::Bitcoin, Chain::Litecoin, Chain::Dogecoin] {
            let params = chain.params(Network::Mainnet);
            let script = bitcoin::ScriptBuf::from_bytes([vec![0, 20], vec![7; 20]].concat());
            let owner = crate::chain::owner(&script, params);
            let value = serde_json::json!({"event_type":"mint-inscribe","amount":u128::MAX.to_string(),"minted_pkScript":owner.script,"minted_wallet":owner.address,"inscription_id":format!("{}i17","cd".repeat(32)),"data":{"owner":owner,"signed":-17,"float":1.25,"number":18446744073709551616u128,"literal":"000123","null":null,"array":[true,false,"🔑"],"original_tick":"TeSt"}});
            let raw = serde_json::to_vec(&value).unwrap();
            let mut ids = BTreeMap::new();
            let mut owners = BTreeMap::new();
            let encoded = encode(
                b"opi/test/activity/0000000001/0000000000",
                &raw,
                params,
                &mut |s| {
                    let next = ids.len() as u64 + 1;
                    let id = *ids.entry(s.to_vec()).or_insert(next);
                    let owner = OwnerRecord::new(s, params);
                    let address = owner.address.clone();
                    owners.insert(id, owner);
                    Ok((id, address))
                },
            )
            .unwrap();
            assert_eq!(owners.len(), 1);
            assert_eq!(encoded[0], JSON);
            assert!(encoded.len() < raw.len());
            let decoded = decode(
                Format::Normalized,
                params,
                b"opi/test/activity/0000000001/0000000000",
                &encoded,
                &mut |id| Ok(owners[&id].clone()),
                &mut |_| Ok(None),
            )
            .unwrap();
            assert_eq!(decoded.as_ref(), raw);
            let decoded_with_other_address_rules = decode(
                Format::Normalized,
                Chain::Dogecoin.params(Network::Testnet),
                b"opi/test/activity/0000000001/0000000000",
                &encoded,
                &mut |id| Ok(owners[&id].clone()),
                &mut |_| Ok(None),
            )
            .unwrap();
            assert_eq!(
                decoded_with_other_address_rules.as_ref(),
                raw,
                "stored address text must not depend on future address rendering rules"
            );
            assert!(decode(
                Format::Normalized,
                params,
                b"opi/test/activity/0000000001/0000000000",
                &encoded,
                &mut |_| bail!("missing owner"),
                &mut |_| Ok(None)
            )
            .is_err());
        }
    }
    #[test]
    fn corrupt_refs_unknown_codes_and_trailing_bytes_fail_closed() {
        let params = Chain::Bitcoin.params(Network::Mainnet);
        for bytes in [
            vec![4, 0, 255],
            vec![4, 0, 0, 1],
            vec![5],
            vec![6, b'a'],
            vec![4, 0, 9, 128],
            vec![4, 0, 14, 255],
        ] {
            assert!(decode(
                Format::Normalized,
                params,
                b"opi/brc20/activity/0000000001/0000000000",
                &bytes,
                &mut |_| Ok(OwnerRecord::new(&[], params)),
                &mut |_| Ok(None)
            )
            .is_err());
        }
        let key = b"opi/brc20/event/id/0000000001/0000000000";
        assert!(decode(
            Format::Normalized,
            params,
            key,
            &[5],
            &mut |_| Ok(OwnerRecord::new(&[], params)),
            &mut |_| Ok(Some(vec![5]))
        )
        .is_err());
    }
}
