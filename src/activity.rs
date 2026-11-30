//! Derived audit indexes. These records never enter protocol/state hashes.
pub mod tokens;
use crate::{
    normalized::{OwnerRecord, Reader, Writer, OWNERS, OWNER_IDS},
    plugins::PluginKind,
    storage_codec::Format,
    store::{State, Store, StoredBlock, BLOCKS, META, STATE},
    types::{BlockRef, InscriptionEvent},
};
use anyhow::{bail, ensure, Context, Result};
use bitcoin::hashes::{sha256, Hash};
use redb::{ReadableTable, Table, TableDefinition};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const EVENTS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("activity_events");
pub(crate) const LOOKUPS: TableDefinition<&[u8], u8> = TableDefinition::new("activity_lookups");
const META_KEY: &str = "activity_v1";
const ACTOR: u8 = 1;
const SENDER: u8 = 2;
const RECEIVER: u8 = 4;

fn plugin_code(id: &str) -> Result<u8> {
    Ok(match id {
        "brc20" => 1,
        "ltc20" => 2,
        "drc20" => 3,
        "bns" => 4,
        "ltc_names" => 5,
        "bitmaps" => 6,
        "litemaps" => 7,
        "dogemaps" => 8,
        _ => bail!("bad request: activity is unavailable for this plugin"),
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Progress {
    version: u32,
    live_from: u32,
    cursors: BTreeMap<String, Option<String>>,
    complete: BTreeSet<String>,
    #[serde(default)]
    coverage_from: BTreeMap<String, u32>,
}

fn progress(
    metadata: &impl ReadableTable<&'static str, &'static [u8]>,
) -> Result<Option<Progress>> {
    let result = metadata
        .get(META_KEY)?
        .map(|v| serde_json::from_slice::<Progress>(v.value()))
        .transpose()?;
    ensure!(
        result.as_ref().is_none_or(|p| p.version == 1),
        "unsupported activity index version"
    );
    Ok(result)
}

pub(crate) fn enabled(write: &redb::WriteTransaction) -> Result<bool> {
    Ok(progress(&write.open_table(META)?)?.is_some())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Source {
    History(u64),
    Inline {
        transaction: String,
        inscription_id: String,
        data: String,
    },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
enum Action {
    Deploy,
    Mint,
    Reserve,
    Settle,
    Register,
    Move,
    Namespace,
}
impl Action {
    fn name(self) -> &'static str {
        match self {
            Self::Deploy => "deploy",
            Self::Mint => "mint",
            Self::Reserve => "transfer-inscribe",
            Self::Settle => "transfer-settle",
            Self::Register => "register",
            Self::Move => "move",
            Self::Namespace => "namespace-register",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Record {
    source: Source,
    action: Action,
    ticker: Option<String>,
    amount: Option<String>,
    decimals: Option<u8>,
    fee_refund: bool,
    // One dictionary ID per distinct participant; self-transfers combine roles.
    participants: Vec<(u64, u8)>,
}

struct Pending {
    record: Record,
    participants: Vec<(String, u8)>,
}

fn script(value: &Value) -> Option<String> {
    value
        .get("script")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn token_record(
    history: &Value,
    index: u64,
    protocol_index: u64,
    standard: bool,
    fallback_owner: Option<String>,
    mut read: impl FnMut(&str) -> Result<Option<Value>>,
) -> Result<Option<Pending>> {
    let data = &history["data"];
    if data["valid"] == false || history["action"] == "invalid-operation" {
        return Ok(None);
    }
    let action = match history["action"].as_str() {
        Some("deploy") => Action::Deploy,
        Some("mint") => Action::Mint,
        Some("transfer") => Action::Reserve,
        Some("settle-transfer") => Action::Settle,
        _ => bail!("unsupported token history action; refusing incomplete activity backfill"),
    };
    let ticker = data["ticker"]
        .as_str()
        .context("token history has no ticker")?
        .to_owned();
    let token = read(&format!("token/{ticker}"))?.context("activity token is missing")?;
    let decimals = token["decimals"]
        .as_u64()
        .filter(|d| *d <= 18)
        .context("invalid token precision")? as u8;
    let protocol = if standard {
        let row = read(&format!(
            "@activity/{:010}/{protocol_index:010}",
            history["height"].as_u64().context("missing height")?
        ))?
        .context("token activity/history mismatch; refusing incomplete backfill")?;
        ensure!(
            row["inscription_id"] == history["inscription_id"],
            "token activity/history inscription mismatch"
        );
        let expected = match action {
            Action::Deploy => "deploy-inscribe",
            Action::Mint => "mint-inscribe",
            Action::Reserve => "transfer-inscribe",
            _ => "transfer-transfer",
        };
        ensure!(
            row["event_type"] == expected && row["tick"] == ticker,
            "token activity/history operation mismatch"
        );
        Some(row)
    } else {
        None
    };
    let mut participants = Vec::new();
    let amount = match action {
        Action::Deploy => {
            let owner = protocol.as_ref().and_then(|p| p["deployer_pkScript"].as_str()).map(str::to_owned).or(fallback_owner)
                .context("historical token deployment has no owner; a protocol replay is required for complete address activity")?;
            participants.push((owner, ACTOR));
            None
        }
        Action::Mint => {
            participants.push((
                script(&data["owner"]).context("mint history has no owner")?,
                RECEIVER,
            ));
            Some(
                data["amount"]
                    .as_str()
                    .context("mint history has no amount")?
                    .to_owned(),
            )
        }
        Action::Reserve => {
            let id = history["inscription_id"]
                .as_str()
                .context("missing transfer inscription")?;
            let reservation =
                read(&format!("transfer/{id}"))?.context("transfer reservation history missing")?;
            participants.push((
                script(&reservation["sender"]).context("transfer history has no sender")?,
                ACTOR,
            ));
            Some(
                reservation["amount"]
                    .as_str()
                    .context("transfer history has no amount")?
                    .to_owned(),
            )
        }
        Action::Settle => {
            participants.push((
                script(&data["sender"]).context("settlement history has no sender")?,
                SENDER,
            ));
            if let Some(receiver) = script(&data["receiver"]) {
                participants.push((receiver, RECEIVER));
            }
            Some(
                data["amount"]
                    .as_str()
                    .context("settlement history has no amount")?
                    .to_owned(),
            )
        }
        _ => unreachable!(),
    };
    if let Some(amount) = &amount {
        amount.parse::<u128>().context("invalid activity amount")?;
    }
    Ok(Some(Pending {
        record: Record {
            source: Source::History(index),
            action,
            ticker: Some(ticker),
            amount,
            decimals: Some(decimals),
            fee_refund: data["sent_as_fee"] == true,
            participants: Vec::new(),
        },
        participants,
    }))
}

fn verify_event_count(
    table: &impl ReadableTable<&'static [u8], &'static [u8]>,
    reader: &Reader,
    format: Format,
    plugin: &str,
    height: u32,
    count: u64,
) -> Result<()> {
    let key = format!("opi/{plugin}/hash/{height:010}");
    let value = table
        .get(format.key(key.as_bytes()).as_ref())?
        .context("missing token block activity hash")?;
    let hashes: crate::event_hash::BlockHashes =
        serde_json::from_slice(&reader.value(table, key.as_bytes(), value.value())?)?;
    ensure!(
        hashes.event_count == count,
        "token activity count differs from block hash record; refusing incomplete backfill"
    );
    Ok(())
}

fn verify_empty_blocks(
    table: &impl ReadableTable<&'static [u8], &'static [u8]>,
    reader: &Reader,
    format: Format,
    plugin: &str,
    from: u32,
    to: u32,
) -> Result<()> {
    if from >= to {
        return Ok(());
    }
    let start = format!("opi/{plugin}/hash/{from:010}");
    let end = format!("opi/{plugin}/hash/{to:010}");
    let mut expected = from;
    for row in
        table.range(format.key(start.as_bytes()).as_ref()..format.key(end.as_bytes()).as_ref())?
    {
        let (key, value) = row?;
        let key = format.logical_key(key.value())?;
        let hashes: crate::event_hash::BlockHashes =
            serde_json::from_slice(&reader.value(table, &key, value.value())?)?;
        ensure!(
            hashes.block_height == expected && hashes.event_count == 0,
            "missing accepted token activity; refusing incomplete backfill"
        );
        expected = expected
            .checked_add(1)
            .context("activity height overflow")?;
    }
    ensure!(
        expected == to,
        "missing token block activity hash; refusing incomplete backfill"
    );
    Ok(())
}

pub(crate) struct ActivityWriter<'a> {
    events: Table<'a, &'static [u8], &'static [u8]>,
    lookups: Table<'a, &'static [u8], u8>,
    counts: BTreeMap<String, u64>,
    metrics: Table<'a, &'static [u8], &'static [u8]>,
}

fn position(code: u8, height: u32, index: u64) -> Vec<u8> {
    [
        vec![code],
        height.to_be_bytes().to_vec(),
        index.to_be_bytes().to_vec(),
    ]
    .concat()
}

fn lookup_prefix(code: u8, owner: Option<u64>, ticker: Option<&str>) -> Vec<u8> {
    let mut key = vec![
        code,
        match (owner, ticker) {
            (Some(_), Some(_)) => 3,
            (Some(_), None) => 1,
            (None, Some(_)) => 2,
            _ => 0,
        },
    ];
    if let Some(id) = owner {
        key.extend(id.to_be_bytes());
    }
    if let Some(ticker) = ticker {
        key.push(ticker.len() as u8);
        key.extend(ticker.as_bytes());
    }
    key
}

fn lookup_keys(code: u8, height: u32, index: u64, record: &Record) -> Vec<Vec<u8>> {
    let mut prefixes = Vec::new();
    if let Some(ticker) = &record.ticker {
        prefixes.push(lookup_prefix(code, None, Some(ticker)));
    }
    for (owner, _) in &record.participants {
        prefixes.push(lookup_prefix(code, Some(*owner), None));
        if let Some(ticker) = &record.ticker {
            prefixes.push(lookup_prefix(code, Some(*owner), Some(ticker)));
        }
    }
    prefixes
        .into_iter()
        .map(|mut p| {
            p.extend(height.to_be_bytes());
            p.extend(index.to_be_bytes());
            p
        })
        .collect()
}

impl<'a> ActivityWriter<'a> {
    pub(crate) fn open(write: &'a redb::WriteTransaction) -> Result<Option<Self>> {
        if !enabled(write)? {
            return Ok(None);
        }
        Ok(Some(Self {
            events: write.open_table(EVENTS)?,
            lookups: write.open_table(LOOKUPS)?,
            metrics: write.open_table(tokens::METRICS)?,
            counts: BTreeMap::new(),
        }))
    }
    fn insert(
        &mut self,
        dictionary: &mut Writer<'_>,
        plugin: &str,
        height: u32,
        explicit_index: Option<u64>,
        mut pending: Pending,
    ) -> Result<()> {
        let code = plugin_code(plugin)?;
        let count = self.counts.entry(plugin.into()).or_default();
        let index = explicit_index.unwrap_or(*count);
        *count = index
            .checked_add(1)
            .context("activity event index overflow")?;
        let mut owners = BTreeMap::new();
        for (script, roles) in pending.participants {
            let bytes = hex::decode(&script).context("invalid activity owner script")?;
            let id = dictionary.intern(&bytes)?;
            *owners.entry(id).or_insert(0) |= roles;
        }
        pending.record.participants = owners.into_iter().collect();
        let key = position(code, height, index);
        let bytes = bincode::serialize(&pending.record)?;
        if let Some(previous) = self.events.get(key.as_slice())? {
            ensure!(
                previous.value() == bytes,
                "conflicting activity event; refusing overwrite"
            );
            return Ok(());
        }
        for lookup in lookup_keys(code, height, index, &pending.record) {
            self.lookups.insert(lookup.as_slice(), 0)?;
        }
        tokens::insert(&mut self.metrics, &key, &pending.record)?;
        self.events.insert(key.as_slice(), bytes.as_slice())?;
        Ok(())
    }
}

impl State<'_> {
    pub(crate) fn activity_history(
        &mut self,
        plugin: &str,
        kind: PluginKind,
        standard: bool,
        index: u64,
        history: &Value,
        event: &InscriptionEvent,
    ) -> Result<()> {
        if self.activity.is_none() {
            return Ok(());
        }
        let pending = if kind == PluginKind::Tokens {
            let owner = event
                .inscription
                .owner
                .as_ref()
                .or(event.destination.as_ref())
                .map(|o| o.script.clone());
            // Native protocol-only events (predeploys, execution receipts)
            // advance the protocol stream without creating token history.
            // The history source/derived position must keep its own index.
            let protocol_index = if standard {
                self.latest_protocol_event_index(plugin)?
            } else {
                index
            };
            token_record(history, index, protocol_index, standard, owner, |key| {
                let full = if let Some(key) = key.strip_prefix('@') {
                    format!("opi/{plugin}/{key}")
                } else {
                    format!("plugin/{plugin}/{key}")
                };
                self.bytes(full.as_bytes())?
                    .map(|b| serde_json::from_slice(&b).map_err(Into::into))
                    .transpose()
            })?
        } else if matches!(kind, PluginKind::Names | PluginKind::Maps)
            && history["action"] == "register"
        {
            Some(Pending {
                record: Record {
                    source: Source::History(index),
                    action: Action::Register,
                    ticker: None,
                    amount: None,
                    decimals: None,
                    fee_refund: false,
                    participants: Vec::new(),
                },
                participants: event
                    .inscription
                    .owner
                    .as_ref()
                    .map(|o| vec![(o.script.clone(), RECEIVER)])
                    .unwrap_or_default(),
            })
        } else {
            None
        };
        if let Some(pending) = pending {
            self.activity.as_mut().expect("activity enabled").insert(
                &mut self.dictionary,
                plugin,
                self.height,
                (kind == PluginKind::Tokens).then_some(index),
                pending,
            )?;
        }
        Ok(())
    }

    pub(crate) fn activity_move(
        &mut self,
        plugin: &str,
        event: &InscriptionEvent,
        previous: Option<&crate::types::Owner>,
        data: Value,
        namespace: bool,
    ) -> Result<()> {
        if plugin_code(plugin).is_err() {
            return Ok(());
        }
        let Some(writer) = &mut self.activity else {
            return Ok(());
        };
        let mut participants = Vec::new();
        if let Some(owner) = previous {
            participants.push((owner.script.clone(), SENDER));
        }
        if let Some(owner) = event
            .inscription
            .owner
            .as_ref()
            .or(namespace.then_some(event.destination.as_ref()).flatten())
        {
            participants.push((
                owner.script.clone(),
                if namespace { ACTOR } else { RECEIVER },
            ));
        }
        writer.insert(
            &mut self.dictionary,
            plugin,
            self.height,
            None,
            Pending {
                record: Record {
                    source: Source::Inline {
                        transaction: event.transaction.clone(),
                        inscription_id: event.inscription.id.clone(),
                        data: serde_json::to_string(&data)?,
                    },
                    action: if namespace {
                        Action::Namespace
                    } else {
                        Action::Move
                    },
                    ticker: None,
                    amount: None,
                    decimals: None,
                    fee_refund: false,
                    participants: Vec::new(),
                },
                participants,
            },
        )
    }
}

impl Store {
    /// Startup-only, bounded and resumable. No blocks are downloaded or rewritten.
    pub fn backfill_activity_batch(&self, limit: usize) -> Result<bool> {
        ensure!(
            (1..=2000).contains(&limit),
            "invalid activity backfill batch size"
        );
        let mut write = self.db.begin_write()?;
        write.set_quick_repair(true);
        let mut metadata = write.open_table(META)?;
        let mut p = match progress(&metadata)? {
            Some(p) => p,
            None => {
                let tip = write.open_table(BLOCKS)?.last()?.map(|(h, _)| h.value());
                let p = Progress {
                    version: 1,
                    live_from: tip
                        .map(|h| h.saturating_add(1))
                        .unwrap_or(self.manifest.start_height),
                    cursors: self
                        .manifest
                        .plugin_setup
                        .iter()
                        .filter(|p| p.kind == PluginKind::Tokens)
                        .map(|p| (p.id.clone(), None))
                        .collect(),
                    complete: BTreeSet::new(),
                    coverage_from: BTreeMap::new(),
                };
                write.open_table(OWNERS)?;
                write.open_table(OWNER_IDS)?;
                write.open_table(EVENTS)?;
                write.open_table(LOOKUPS)?;
                p
            }
        };
        let job = p
            .cursors
            .keys()
            .find(|id| !p.complete.contains(*id))
            .cloned();
        if let Some(plugin) = job {
            let standard = self
                .manifest
                .plugin_setup
                .iter()
                .find(|s| s.id == plugin)
                .is_some_and(|s| {
                    serde_json::from_str::<Value>(&s.parameters)
                        .is_ok_and(|v| v["profile"] == crate::event_hash::PROFILE)
                });
            // Walk the authoritative accepted-event stream. A missing history
            // record must fail rather than silently disappear from an audit.
            let prefix = if standard {
                format!("opi/{plugin}/activity/")
            } else {
                format!("plugin/{plugin}/history/")
            };
            let after = p.cursors[&plugin].clone();
            let start = self
                .format
                .key(after.as_deref().unwrap_or(&prefix).as_bytes())
                .into_owned();
            let read = self.db.begin_read()?;
            let table = read.open_table(STATE)?;
            let reader = Reader::open(&read, self.format, self.manifest.params())?;
            // Persist initialization before opening the writer in this transaction.
            metadata.insert(META_KEY, serde_json::to_vec(&p)?.as_slice())?;
            let mut writer = ActivityWriter {
                events: write.open_table(EVENTS)?,
                lookups: write.open_table(LOOKUPS)?,
                metrics: write.open_table(tokens::METRICS)?,
                counts: BTreeMap::new(),
            };
            let mut dictionary = Writer::open(&write, Format::Normalized, self.manifest.params())?;
            let mut count = 0;
            let mut exhausted = true;
            let mut previous = after
                .as_deref()
                .map(|key| -> Result<(u32, u64)> {
                    let (h, i) = key
                        .strip_prefix(&prefix)
                        .context("invalid activity backfill cursor")?
                        .split_once('/')
                        .context("invalid activity backfill cursor")?;
                    Ok((h.parse()?, i.parse()?))
                })
                .transpose()?;
            for row in table.range(start.as_slice()..)? {
                let (key, value) = row?;
                let key = self.format.logical_key(key.value())?;
                if !key.starts_with(prefix.as_bytes()) {
                    break;
                }
                let key = std::str::from_utf8(&key)?;
                if after.as_deref().is_some_and(|after| key <= after) {
                    continue;
                }
                if count == limit {
                    exhausted = false;
                    break;
                }
                let tail = key.strip_prefix(&prefix).context("invalid history key")?;
                let (height, index) = tail.split_once('/').context("invalid history position")?;
                let height = height.parse::<u32>()?;
                let index = index.parse::<u64>()?;
                if standard {
                    ensure!(
                        height >= self.manifest.start_height && height < p.live_from,
                        "token activity outside indexed range"
                    );
                    if let Some((previous_height, previous_index)) = previous {
                        if previous_height == height {
                            ensure!(
                                previous_index.checked_add(1) == Some(index),
                                "missing accepted token activity; refusing incomplete backfill"
                            );
                        } else {
                            verify_event_count(
                                &table,
                                &reader,
                                self.format,
                                &plugin,
                                previous_height,
                                previous_index
                                    .checked_add(1)
                                    .context("activity index overflow")?,
                            )?;
                            verify_empty_blocks(
                                &table,
                                &reader,
                                self.format,
                                &plugin,
                                previous_height.saturating_add(1),
                                height,
                            )?;
                            ensure!(index == 0, "missing first accepted token activity");
                        }
                    } else {
                        verify_empty_blocks(
                            &table,
                            &reader,
                            self.format,
                            &plugin,
                            self.manifest.start_height,
                            height,
                        )?;
                        ensure!(index == 0, "missing first accepted token activity");
                    }
                    previous = Some((height, index));
                }
                let history: Value = if standard {
                    let full = format!("plugin/{plugin}/history/{height:010}/{index:010}");
                    let value = table
                        .get(self.format.key(full.as_bytes()).as_ref())?
                        .context(
                        "token activity source history is missing; refusing incomplete backfill",
                    )?;
                    serde_json::from_slice(&reader.value(
                        &table,
                        full.as_bytes(),
                        value.value(),
                    )?)?
                } else {
                    serde_json::from_slice(&reader.value(&table, key.as_bytes(), value.value())?)?
                };
                ensure!(history["height"] == height, "token history height mismatch");
                if let Some(pending) =
                    token_record(&history, index, index, standard, None, |key| {
                        let full = if let Some(key) = key.strip_prefix('@') {
                            format!("opi/{plugin}/{key}")
                        } else {
                            format!("plugin/{plugin}/{key}")
                        };
                        table
                            .get(self.format.key(full.as_bytes()).as_ref())?
                            .map(|v| {
                                Ok(serde_json::from_slice(&reader.value(
                                    &table,
                                    full.as_bytes(),
                                    v.value(),
                                )?)?)
                            })
                            .transpose()
                    })?
                {
                    writer.insert(&mut dictionary, &plugin, height, Some(index), pending)?;
                }
                p.cursors.insert(plugin.clone(), Some(key.into()));
                count += 1;
            }
            if exhausted {
                if standard {
                    let from = if let Some((height, index)) = previous {
                        verify_event_count(
                            &table,
                            &reader,
                            self.format,
                            &plugin,
                            height,
                            index.checked_add(1).context("activity index overflow")?,
                        )?;
                        height.saturating_add(1)
                    } else {
                        self.manifest.start_height
                    };
                    verify_empty_blocks(&table, &reader, self.format, &plugin, from, p.live_from)?;
                }
                p.complete.insert(plugin.clone());
            }
            log::info!("Activity backfill {plugin}: {count} history records, complete={exhausted}");
        }
        let complete = p.complete.len() == p.cursors.len();
        metadata.insert(META_KEY, serde_json::to_vec(&p)?.as_slice())?;
        self.checkpoint_initial_sync(&mut metadata)?;
        drop(metadata);
        if complete {
            tokens::initialize(&write)?;
        }
        write.commit()?;
        Ok(complete)
    }
}

pub(crate) fn rollback(write: &redb::WriteTransaction, height: u32) -> Result<()> {
    let mut metadata = write.open_table(META)?;
    let Some(mut p) = progress(&metadata)? else {
        return Ok(());
    };
    let mut events = write.open_table(EVENTS)?;
    let mut lookups = write.open_table(LOOKUPS)?;
    let mut metrics = write.open_table(tokens::METRICS)?;
    // An immutable event's height identifies its complete rollback footprint.
    for code in 1..=8 {
        let lower = position(code, height, 0);
        let upper = position(code, height, u64::MAX);
        let keys = events
            .range(lower.as_slice()..=upper.as_slice())?
            .map(|r| r.map(|(k, _)| k.value().to_vec()))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for key in keys {
            let record: Record = bincode::deserialize(
                events
                    .get(key.as_slice())?
                    .context("missing activity rollback row")?
                    .value(),
            )?;
            let index = u64::from_be_bytes(key[5..].try_into()?);
            for lookup in lookup_keys(code, height, index, &record) {
                lookups.remove(lookup.as_slice())?;
            }
            events.remove(key.as_slice())?;
            tokens::remove(&mut metrics, &events, &lookups, &key, &record)?;
        }
    }
    p.live_from = p.live_from.min(height);
    metadata.insert(META_KEY, serde_json::to_vec(&p)?.as_slice())?;
    Ok(())
}

pub(crate) fn status(
    metadata: &impl ReadableTable<&'static str, &'static [u8]>,
) -> Result<Option<Value>> {
    Ok(progress(metadata)?.map(|p| json!({"version":p.version,"live_from_height":p.live_from,"token_backfill_complete":p.cursors.len()==p.complete.len(),"completed_token_plugins":p.complete})))
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivityQuery {
    pub address: Option<String>,
    pub pkscript: Option<String>,
    pub ticker: Option<String>,
    pub from_height: Option<u32>,
    pub to_height: Option<u32>,
    pub order: Option<Order>,
    pub limit: Option<usize>,
    pub cursor: Option<String>,
    pub action: Option<String>,
    pub page: Option<u32>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Order {
    #[default]
    Asc,
    Desc,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Filter {
    plugin: String,
    script: Option<String>,
    ticker: Option<String>,
    from: u32,
    to: Option<u32>,
    order: Order,
    #[serde(default)]
    action: Option<String>,
}
#[derive(Serialize, Deserialize)]
struct Cursor {
    version: u32,
    filter: Filter,
    checkpoint: BlockRef,
    last: Vec<u8>,
}

struct ResponseBudget(usize);
impl std::io::Write for ResponseBudget {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(bytes.len())
            .ok_or_else(|| std::io::Error::other("response exceeds budget"))?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn negative(amount: &str) -> String {
    if amount == "0" {
        "0".into()
    } else {
        format!("-{amount}")
    }
}

impl Store {
    pub fn address_activity(&self, plugin: &str, query: ActivityQuery) -> Result<Value> {
        let code = plugin_code(plugin)?;
        let setup = self
            .manifest
            .plugin_setup
            .iter()
            .find(|s| s.id == plugin)
            .context("bad request: plugin is disabled")?;
        ensure!(
            !(query.address.is_some() && query.pkscript.is_some()),
            "bad request: provide address or pkscript, not both"
        );
        let owner_script = match (query.address.as_deref(), query.pkscript.as_deref()) {
            (Some(address), _) => Some(hex::decode(
                crate::chain::script_for_owner(address, self.manifest.params())
                    .context("bad request: invalid address")?,
            )?),
            (_, Some(script)) => {
                Some(hex::decode(script).context("bad request: invalid pkscript")?)
            }
            _ => None,
        };
        ensure!(
            owner_script.as_ref().is_none_or(|s| s.len() <= 10000),
            "bad request: pkscript exceeds limit"
        );
        ensure!(
            query.ticker.is_none() || setup.kind == PluginKind::Tokens,
            "bad request: ticker requires a token plugin"
        );
        let ticker = query
            .ticker
            .map(|t| crate::plugins::classic_unicode::lowercase(&t));
        ensure!(
            ticker
                .as_ref()
                .is_none_or(|t| !t.is_empty() && t.len() <= 16 && !t.contains('\0')),
            "bad request: invalid ticker"
        );
        let limit = query.limit.unwrap_or(50);
        ensure!(
            (1..=200).contains(&limit),
            "bad request: limit must be between 1 and 200"
        );
        ensure!(
            query.action.as_deref().is_none_or(|a| [
                "deploy",
                "mint",
                "transfer-inscribe",
                "transfer-settle"
            ]
            .contains(&a)),
            "bad request: invalid activity action"
        );
        let page = query.page.unwrap_or(1);
        ensure!(
            (1..=100_000).contains(&page) && (query.cursor.is_none() || page == 1),
            "bad request: invalid activity page"
        );
        let mut skip = (page as usize - 1) * limit;
        let filter = Filter {
            plugin: plugin.into(),
            script: owner_script
                .as_ref()
                .map(|s| sha256::Hash::hash(s).to_string()),
            ticker,
            from: query.from_height.unwrap_or(self.manifest.start_height),
            to: query.to_height,
            order: query.order.unwrap_or_default(),
            action: query.action,
        };
        ensure!(
            filter.to.is_none_or(|h| h >= filter.from),
            "bad request: invalid height range"
        );
        let cursor = query
            .cursor
            .as_deref()
            .map(|s| -> Result<Cursor> {
                ensure!(s.len() <= 8192, "bad request: cursor too long");
                let cursor: Cursor =
                    serde_json::from_slice(&hex::decode(s).context("bad request: invalid cursor")?)
                        .context("bad request: invalid cursor")?;
                ensure!(
                    cursor.version == 1 && cursor.filter == filter,
                    "bad request: cursor belongs to another query"
                );
                Ok(cursor)
            })
            .transpose()?;
        let read = self.db.begin_read()?;
        let metadata = read.open_table(META)?;
        let p = progress(&metadata)?.context("activity index is not initialized")?;
        ensure!(
            p.cursors.len() == p.complete.len(),
            "activity index backfill is incomplete"
        );
        let blocks = read.open_table(BLOCKS)?;
        let indexed_tip = blocks
            .last()?
            .map(|(_, v)| bincode::deserialize::<StoredBlock>(v.value()).map(|s| s.block))
            .transpose()?;
        let checkpoint = if let Some(cursor) = &cursor {
            let canonical = blocks
                .get(cursor.checkpoint.height)?
                .map(|v| bincode::deserialize::<StoredBlock>(v.value()).map(|s| s.block))
                .transpose()?;
            ensure!(
                canonical
                    .as_ref()
                    .is_some_and(|b| b.hash == cursor.checkpoint.hash),
                "checkpoint changed: activity cursor was invalidated by a reorg"
            );
            canonical
        } else {
            let height = indexed_tip
                .as_ref()
                .map(|t| filter.to.unwrap_or(t.height).min(t.height));
            height
                .map(|h| -> Result<Option<BlockRef>> {
                    Ok(blocks
                        .get(h)?
                        .map(|v| bincode::deserialize::<StoredBlock>(v.value()).map(|s| s.block))
                        .transpose()?)
                })
                .transpose()?
                .flatten()
        };
        let coverage_from = if setup.kind == PluginKind::Tokens {
            self.manifest.start_height
        } else {
            p.coverage_from.get(plugin).copied().unwrap_or(p.live_from)
        };
        let coverage = json!({"from_height":coverage_from,"through_height":checkpoint.as_ref().map(|b|b.height),"complete_for_requested_range":filter.from>=coverage_from,"accepted_activity_only":true});
        let mut data = Vec::new();
        let mut response_budget = ResponseBudget(8 * 1024 * 1024);
        let mut next_cursor = None;
        if let Some(checkpoint) = &checkpoint {
            let owner_id = owner_script
                .as_ref()
                .map(|s| -> Result<Option<u64>> {
                    Ok(read
                        .open_table(OWNER_IDS)?
                        .get(s.as_slice())?
                        .map(|v| v.value()))
                })
                .transpose()?;
            // A missing address is an empty result, never a protocol-wide scan.
            if !matches!(owner_id, Some(None)) {
                let owner_id = owner_id.flatten();
                let lookup = owner_id.is_some() || filter.ticker.is_some();
                let prefix = if lookup {
                    lookup_prefix(code, owner_id, filter.ticker.as_deref())
                } else {
                    vec![code]
                };
                let from = filter.from.max(coverage_from);
                if from <= checkpoint.height {
                    let mut lower = prefix.clone();
                    lower.extend(from.to_be_bytes());
                    lower.extend(0u64.to_be_bytes());
                    let mut upper = prefix.clone();
                    upper.extend(checkpoint.height.to_be_bytes());
                    upper.extend(u64::MAX.to_be_bytes());
                    if let Some(cursor) = &cursor {
                        ensure!(
                            cursor.last.len() == prefix.len() + 12
                                && cursor.last.starts_with(&prefix)
                                && cursor.last >= lower
                                && cursor.last <= upper,
                            "bad request: invalid cursor position"
                        );
                        if filter.order == Order::Asc {
                            lower = cursor.last.clone();
                        } else {
                            upper = cursor.last.clone();
                        }
                    }
                    let events = read.open_table(EVENTS)?;
                    let lookups = read.open_table(LOOKUPS)?;
                    let state = read.open_table(STATE)?;
                    let reader = Reader::open(&read, self.format, self.manifest.params())?;
                    let owners = read.open_table(OWNERS)?;
                    let keys: Box<dyn Iterator<Item = Result<Vec<u8>>> + '_> = if lookup {
                        let range = lookups.range(lower.as_slice()..=upper.as_slice())?;
                        if filter.order == Order::Desc {
                            Box::new(range.rev().map(|r| Ok(r?.0.value().to_vec())))
                        } else {
                            Box::new(range.map(|r| Ok(r?.0.value().to_vec())))
                        }
                    } else {
                        let range = events.range(lower.as_slice()..=upper.as_slice())?;
                        if filter.order == Order::Desc {
                            Box::new(range.rev().map(|r| Ok(r?.0.value().to_vec())))
                        } else {
                            Box::new(range.map(|r| Ok(r?.0.value().to_vec())))
                        }
                    };
                    let mut last = None;
                    for key in keys {
                        let key = key?;
                        if cursor.as_ref().is_some_and(|c| c.last == key) {
                            continue;
                        }
                        let tail = &key[key.len() - 12..];
                        let height = u32::from_be_bytes(tail[..4].try_into()?);
                        let index = u64::from_be_bytes(tail[4..].try_into()?);
                        let event_key = position(code, height, index);
                        let record: Record = bincode::deserialize(
                            events
                                .get(event_key.as_slice())?
                                .context("activity reference is missing")?
                                .value(),
                        )?;
                        if filter
                            .action
                            .as_deref()
                            .is_some_and(|a| a != record.action.name())
                        {
                            continue;
                        }
                        if skip > 0 {
                            skip -= 1;
                            continue;
                        }
                        if data.len() == limit {
                            next_cursor = Some(hex::encode(serde_json::to_vec(&Cursor {
                                version: 1,
                                filter: filter.clone(),
                                checkpoint: checkpoint.clone(),
                                last: last.context("missing activity cursor position")?,
                            })?));
                            break;
                        }
                        let block: StoredBlock = bincode::deserialize(
                            blocks
                                .get(height)?
                                .context("activity block is missing")?
                                .value(),
                        )?;
                        let history = match &record.source {
                            Source::History(source_index) => {
                                let key = format!(
                                    "plugin/{plugin}/history/{height:010}/{source_index:010}"
                                );
                                let value = state
                                    .get(self.format.key(key.as_bytes()).as_ref())?
                                    .context("activity source history is missing")?;
                                serde_json::from_slice::<Value>(&reader.value(
                                    &state,
                                    key.as_bytes(),
                                    value.value(),
                                )?)?
                            }
                            Source::Inline {
                                transaction,
                                inscription_id,
                                data,
                            } => {
                                json!({"transaction":transaction,"inscription_id":inscription_id,"data":serde_json::from_str::<Value>(data)?})
                            }
                        };
                        let mut participants = Vec::new();
                        for (id, roles) in &record.participants {
                            let owner = OwnerRecord::parse(
                                owners
                                    .get(*id)?
                                    .context("activity owner is missing")?
                                    .value(),
                            )?;
                            let mut names = Vec::new();
                            if roles & ACTOR != 0 {
                                names.push("actor");
                            }
                            if roles & SENDER != 0 {
                                names.push("sender");
                            }
                            if roles & RECEIVER != 0 {
                                names.push("receiver");
                            }
                            let mut available = "0".to_owned();
                            let mut reserved = "0".to_owned();
                            if let Some(amount) = &record.amount {
                                match record.action {
                                    Action::Mint => {
                                        available = amount.clone();
                                    }
                                    Action::Reserve => {
                                        available = negative(amount);
                                        reserved = amount.clone();
                                    }
                                    Action::Settle => {
                                        if roles & SENDER != 0 {
                                            reserved = negative(amount);
                                        }
                                        if roles & RECEIVER != 0 {
                                            available = amount.clone();
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            participants.push(json!({"pkscript":hex::encode(owner.script),"address":owner.address,"roles":names,"available_delta":available,"reserved_delta":reserved}));
                        }
                        participants
                            .sort_by(|a, b| a["pkscript"].as_str().cmp(&b["pkscript"].as_str()));
                        let row = json!({"event_id":format!("{plugin}:{height}:{index}"),"protocol":plugin,"height":height,"block_hash":block.block.hash,"timestamp":block.block.timestamp,
                            "transaction":history["transaction"],"inscription_id":history["inscription_id"],"action":record.action.name(),"ticker":record.ticker,"amount":record.amount,"decimals":record.decimals,
                            "fee_refund":record.fee_refund,"participants":participants,"data":history["data"]});
                        serde_json::to_writer(&mut response_budget, &row)
                            .context("activity response exceeds 8 MiB; reduce limit")?;
                        data.push(row);
                        last = Some(key);
                    }
                }
            }
        }
        Ok(
            json!({"indexed_tip":indexed_tip,"checkpoint":checkpoint,"coverage":coverage,"data":data,"next_cursor":next_cursor}),
        )
    }
}
