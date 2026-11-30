//! Live token queries. Only small per-token counters are derived;
//! balances, reservations and history stay in their authoritative native indexes.
use super::*;
use crate::plugins::tokens::Token;
use crate::types::Inscription;
use redb::{ReadOnlyTable, ReadTransaction};

pub(super) const METRICS: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("token_query_metrics_v1");
const READY: &str = "token_query_metrics_v1";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct Metrics {
    transactions: u64,
    mint_start: Option<Vec<u8>>,
    mint_end: Option<Vec<u8>>,
}
fn metric_key(code: u8, ticker: &str) -> Vec<u8> {
    [vec![code], ticker.as_bytes().to_vec()].concat()
}
fn accumulate(m: &mut Metrics, key: &[u8], record: &Record) -> Result<()> {
    m.transactions = m
        .transactions
        .checked_add(1)
        .context("token transaction count overflow")?;
    if matches!(record.action, Action::Mint) {
        if m.mint_start.as_deref().is_none_or(|p| key < p) {
            m.mint_start = Some(key.to_vec());
        }
        if m.mint_end.as_deref().is_none_or(|p| key > p) {
            m.mint_end = Some(key.to_vec());
        }
    }
    Ok(())
}
pub(super) fn insert(table: &mut Table<&[u8], &[u8]>, key: &[u8], record: &Record) -> Result<()> {
    let Some(ticker) = &record.ticker else {
        return Ok(());
    };
    let mk = metric_key(key[0], ticker);
    let mut value = table
        .get(mk.as_slice())?
        .map(|v| bincode::deserialize(v.value()))
        .transpose()?
        .unwrap_or_default();
    accumulate(&mut value, key, record)?;
    table.insert(mk.as_slice(), bincode::serialize(&value)?.as_slice())?;
    Ok(())
}
pub(super) fn remove(
    table: &mut Table<&[u8], &[u8]>,
    events: &Table<&[u8], &[u8]>,
    lookups: &Table<&[u8], u8>,
    key: &[u8],
    record: &Record,
) -> Result<()> {
    let Some(ticker) = &record.ticker else {
        return Ok(());
    };
    let mk = metric_key(key[0], ticker);
    let Some(mut value) = table
        .get(mk.as_slice())?
        .map(|v| bincode::deserialize::<Metrics>(v.value()))
        .transpose()?
    else {
        return Ok(());
    };
    value.transactions = value
        .transactions
        .checked_sub(1)
        .context("token count underflow")?;
    let prefix = lookup_prefix(key[0], None, Some(ticker));
    let mut upper = prefix.clone();
    upper.extend([255; 12]);
    for first in [true, false] {
        let edge = if first {
            &mut value.mint_start
        } else {
            &mut value.mint_end
        };
        if edge.as_deref() != Some(key) {
            continue;
        }
        *edge = None;
        let range = lookups.range(prefix.as_slice()..=upper.as_slice())?;
        let rows: Box<dyn Iterator<Item = Result<Vec<u8>>> + '_> = if first {
            Box::new(range.map(|r| Ok(r?.0.value().to_vec())))
        } else {
            Box::new(range.rev().map(|r| Ok(r?.0.value().to_vec())))
        };
        for row in rows {
            let k = row?;
            let tail = &k[k.len() - 12..];
            let event = [vec![key[0]], tail.to_vec()].concat();
            let r: Record = bincode::deserialize(
                events
                    .get(event.as_slice())?
                    .context("missing token activity")?
                    .value(),
            )?;
            if matches!(r.action, Action::Mint) {
                *edge = Some(event);
                break;
            }
        }
    }
    if value.transactions == 0 {
        table.remove(mk.as_slice())?;
    } else {
        table.insert(mk.as_slice(), bincode::serialize(&value)?.as_slice())?;
    }
    Ok(())
}
/// One-time native counter upgrade, serialized with block commits. Streams the
/// existing compact event index; does not replay protocol rules or copy events.
pub(super) fn initialize(write: &redb::WriteTransaction) -> Result<()> {
    let tip = write
        .open_table(BLOCKS)?
        .last()?
        .map(|(_, v)| bincode::deserialize::<StoredBlock>(v.value()).map(|b| b.block.hash))
        .transpose()?;
    if write.open_table(META)?.get(READY)?.is_some_and(|v| {
        serde_json::from_slice::<Option<String>>(v.value()).is_ok_and(|old| old == tip)
    }) {
        return Ok(());
    }
    log::info!("Initializing native token query counters from the existing activity index");
    let mut values = BTreeMap::<Vec<u8>, Metrics>::new();
    let events = write.open_table(EVENTS)?;
    for row in events.iter()? {
        let (key, bytes) = row?;
        let key = key.value();
        let record: Record = bincode::deserialize(bytes.value())?;
        if let Some(ticker) = &record.ticker {
            accumulate(
                values.entry(metric_key(key[0], ticker)).or_default(),
                key,
                &record,
            )?;
        }
    }
    let mut table = write.open_table(METRICS)?;
    let old = table
        .iter()?
        .map(|r| r.map(|(k, _)| k.value().to_vec()))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for key in old {
        table.remove(key.as_slice())?;
    }
    for (key, value) in &values {
        table.insert(key.as_slice(), bincode::serialize(value)?.as_slice())?;
    }
    write
        .open_table(META)?
        .insert(READY, serde_json::to_vec(&tip)?.as_slice())?;
    log::info!("Native token counters ready for {} tokens", values.len());
    Ok(())
}

/// Keep the upgrade checkpoint in the same transaction as every block/reorg.
/// A temporary rollback to an older binary is detected at the next startup.
pub(crate) fn checkpoint(write: &redb::WriteTransaction) -> Result<()> {
    let mut metadata = write.open_table(META)?;
    if metadata.get(READY)?.is_none() {
        return Ok(());
    }
    let tip = write
        .open_table(BLOCKS)?
        .last()?
        .map(|(_, v)| bincode::deserialize::<StoredBlock>(v.value()).map(|b| b.block.hash))
        .transpose()?;
    metadata.insert(READY, serde_json::to_vec(&tip)?.as_slice())?;
    Ok(())
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenQuery {
    pub ticker: Option<String>,
    pub address: Option<String>,
    pub transaction: Option<String>,
    pub sort: Option<String>,
    pub page: Option<usize>,
    pub limit: Option<usize>,
}

type Rows = ReadOnlyTable<&'static [u8], &'static [u8]>;
struct View<'a> {
    store: &'a Store,
    read: ReadTransaction,
    table: Rows,
    reader: Reader,
}
impl View<'_> {
    fn bytes(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.table
            .get(self.store.format.key(key).as_ref())?
            .map(|v| Ok(self.reader.value(&self.table, key, v.value())?.into_owned()))
            .transpose()
    }
    fn get(&self, key: &str) -> Result<Option<Value>> {
        self.bytes(key.as_bytes())?
            .map(|v| Ok(serde_json::from_slice(&v)?))
            .transpose()
    }
    fn rows(&self, prefix: &str) -> Result<Vec<(String, Value)>> {
        let mut values = Vec::new();
        for row in self
            .table
            .range(self.store.format.key(prefix.as_bytes()).as_ref()..)?
        {
            let (k, v) = row?;
            let key = self.store.format.logical_key(k.value())?;
            if !key.starts_with(prefix.as_bytes()) {
                break;
            }
            values.push((
                String::from_utf8(key.to_vec())?,
                serde_json::from_slice(&self.reader.value(&self.table, &key, v.value())?)?,
            ));
        }
        Ok(values)
    }
    fn inscription(&self, id: &str) -> Result<Inscription> {
        Ok(bincode::deserialize(
            &self
                .bytes(&crate::types::inscription_key(id))?
                .context("missing inscription")?,
        )?)
    }
    fn mint_id(&self, plugin: &str, key: Option<&[u8]>) -> Result<Option<String>> {
        let Some(key) = key else { return Ok(None) };
        let record: Record = bincode::deserialize(
            self.read
                .open_table(EVENTS)?
                .get(key)?
                .context("missing mint event")?
                .value(),
        )?;
        let id = match record.source {
            Source::History(index) => {
                let height = u32::from_be_bytes(key[1..5].try_into()?);
                self.get(&format!("plugin/{plugin}/history/{height:010}/{index:010}"))?
                    .context("missing mint history")?["inscription_id"]
                    .as_str()
                    .context("missing mint inscription")?
                    .to_owned()
            }
            Source::Inline { inscription_id, .. } => inscription_id,
        };
        Ok(Some(id))
    }
    fn deployment_order(&self, plugin: &str, id: &str) -> Result<String> {
        for (key, row) in self.rows(&format!("opi/{plugin}/event/{id}/"))? {
            if row["event_type"] == "deploy-inscribe" {
                let parts = key.rsplit('/').take(2).collect::<Vec<_>>();
                ensure!(parts.len() == 2, "missing deployment order");
                return Ok(format!("{}/{}", parts[1], parts[0]));
            }
        }
        bail!("missing deployment event")
    }
    fn token(&self, plugin: &str, ticker: &str) -> Result<Option<Value>> {
        let Some(raw) = self.get(&format!("plugin/{plugin}/token/{ticker}"))? else {
            return Ok(None);
        };
        let t: Token = serde_json::from_value(raw)?;
        let metrics = self
            .read
            .open_table(METRICS)?
            .get(metric_key(plugin_code(plugin)?, ticker).as_slice())?
            .map(|v| bincode::deserialize::<Metrics>(v.value()))
            .transpose()?
            .context("token query counters missing")?;
        Ok(Some(
            json!({"ticker":t.ticker,"deploy_inscription":t.deployment,"deploy_inscription_num":null,"deployment_order":self.deployment_order(plugin,&t.deployment)?,
            "supply":decimal(t.maximum.0,t.decimals),"supply_minted":decimal(t.minted.0,t.decimals),"limit_mint":decimal(t.mint_limit.0,t.decimals),
            "decimals":t.decimals,"holders":t.holders,"transactions":metrics.transactions,
            "mint_start_id":self.mint_id(plugin,metrics.mint_start.as_deref())?,"mint_end_id":self.mint_id(plugin,metrics.mint_end.as_deref())?,"inscription_mint_start":null,"inscription_mint_end":null}),
        ))
    }
}
fn decimal(units: u128, precision: u8) -> String {
    if precision == 0 {
        return units.to_string();
    }
    let scale = 10u128.pow(precision.into());
    let fraction = format!("{:0width$}", units % scale, width = precision.into());
    let fraction = fraction.trim_end_matches('0');
    if fraction.is_empty() {
        (units / scale).to_string()
    } else {
        format!("{}.{fraction}", units / scale)
    }
}
fn amount(row: &Value, field: &str) -> Result<u128> {
    Ok(row[field].as_str().context("missing amount")?.parse()?)
}

impl Store {
    pub fn token_query(&self, plugin: &str, kind: &str, q: TokenQuery) -> Result<Value> {
        ensure!(
            self.manifest
                .plugin_setup
                .iter()
                .any(|s| s.id == plugin && s.kind == PluginKind::Tokens),
            "bad request: token plugin is disabled"
        );
        let limit = q.limit.unwrap_or(24);
        let page = q.page.unwrap_or(1);
        ensure!(
            (1..=200).contains(&limit) && (1..=100_000).contains(&page),
            "bad request: invalid page or limit"
        );
        let ticker = crate::plugins::classic_unicode::lowercase(q.ticker.as_deref().unwrap_or(""));
        ensure!(
            ticker.len() <= 16 && !ticker.contains('\0'),
            "bad request: invalid ticker"
        );
        let read = self.db.begin_read()?;
        ensure!(
            read.open_table(META)?.get(READY)?.is_some(),
            "activity index token counters are initializing"
        );
        let tip = read
            .open_table(BLOCKS)?
            .last()?
            .map(|(_, v)| bincode::deserialize::<StoredBlock>(v.value()).map(|b| b.block))
            .transpose()?;
        let counters_tip = read
            .open_table(META)?
            .get(READY)?
            .map(|v| serde_json::from_slice::<Option<String>>(v.value()))
            .transpose()?
            .context("activity index token counters are initializing")?;
        ensure!(
            counters_tip == tip.as_ref().map(|t| t.hash.clone()),
            "activity index token counters do not match committed tip"
        );
        let view = View {
            table: read.open_table(STATE)?,
            reader: Reader::open(&read, self.format, self.manifest.params())?,
            store: self,
            read,
        };
        let mut rows = Vec::new();
        let mut total_override = None;
        let mut already_paged = false;
        let data = match kind {
            "token" => view.token(plugin, &ticker)?.unwrap_or(Value::Null),
            "tokens" => {
                let metrics = view.read.open_table(METRICS)?;
                for (_, token) in view.rows(&format!("plugin/{plugin}/token/"))? {
                    let ticker = token["ticker"].as_str().context("missing token ticker")?;
                    let deployment = token["deployment"].as_str().context("missing deployment")?;
                    let stats: Metrics = bincode::deserialize(
                        metrics
                            .get(metric_key(plugin_code(plugin)?, ticker).as_slice())?
                            .context("missing token counters")?
                            .value(),
                    )?;
                    rows.push(json!({"ticker":ticker,"holders":token["holders"],"transactions":stats.transactions,"deployment_order":view.deployment_order(plugin,deployment)?}));
                }
                let sort = q.sort.as_deref().unwrap_or("id");
                ensure!(
                    ["id", "holders", "transactions"].contains(&sort),
                    "bad request: invalid token sort"
                );
                rows.sort_by(|a, b| {
                    let ordering = match sort {
                        "holders" | "transactions" => b[sort].as_u64().cmp(&a[sort].as_u64()),
                        _ => a["deployment_order"]
                            .as_str()
                            .cmp(&b["deployment_order"].as_str()),
                    };
                    ordering.then_with(|| a["ticker"].as_str().cmp(&b["ticker"].as_str()))
                });
                total_override = Some(rows.len());
                already_paged = true;
                rows = rows
                    .into_iter()
                    .skip((page - 1) * limit)
                    .take(limit)
                    .map(|t| {
                        view.token(plugin, t["ticker"].as_str().unwrap())?
                            .context("missing token")
                    })
                    .collect::<Result<Vec<_>>>()?;
                Value::Null
            }
            "notes" => {
                let address = q
                    .address
                    .as_deref()
                    .context("bad request: address required")?;
                let script = crate::chain::script_for_owner(address, self.manifest.params())
                    .context("bad request: invalid address")?;
                ensure!(!ticker.is_empty(), "bad request: ticker required");
                for (_, row) in view.rows(&format!(
                    "opi/{plugin}/notes/wallet/{script}/{}/",
                    hex::encode(ticker.as_bytes())
                ))? {
                    let id = row["inscription_id"]
                        .as_str()
                        .context("missing note inscription")?;
                    let inscription = view.inscription(id)?;
                    let block: StoredBlock = bincode::deserialize(
                        view.read
                            .open_table(BLOCKS)?
                            .get(inscription.height)?
                            .context("missing note block")?
                            .value(),
                    )?;
                    rows.push(json!({"inscription_id":id,"ticker":ticker,"amount":decimal(amount(&row,"amount")?,18),"genesis_address":address,"height":inscription.height,"timestamp":block.block.timestamp,
                        "inscription_num":inscription.number,"inscription_number":inscription.number,"sequence":inscription.sequence,"action":"transfer","valid":true,"spent":false}));
                }
                rows.sort_by(|a, b| {
                    a["sequence"]
                        .as_u64()
                        .cmp(&b["sequence"].as_u64())
                        .then_with(|| {
                            a["inscription_id"]
                                .as_str()
                                .cmp(&b["inscription_id"].as_str())
                        })
                });
                for row in &mut rows {
                    row.as_object_mut().unwrap().remove("sequence");
                }
                Value::Null
            }
            "transaction" => {
                let tx = q
                    .transaction
                    .as_deref()
                    .context("bad request: transaction required")?;
                ensure!(
                    tx.len() == 64 && hex::decode(tx).is_ok(),
                    "bad request: invalid transaction"
                );
                let prefix = format!("opi/{plugin}/event/{tx}i");
                let mut id = None;
                for (_, row) in view.rows(&prefix)? {
                    if row["event_type"] != "transfer-transfer" {
                        id = row["inscription_id"].as_str().map(str::to_owned);
                        if id.is_some() {
                            break;
                        }
                    }
                }
                json!(id)
            }
            _ => bail!("bad request: unknown token query"),
        };
        let total = total_override.unwrap_or(rows.len());
        let data = if ["token", "transaction"].contains(&kind) {
            data
        } else if already_paged {
            json!(rows)
        } else {
            json!(rows
                .into_iter()
                .skip((page - 1) * limit)
                .take(limit)
                .collect::<Vec<_>>())
        };
        let result = json!({"indexed_tip":tip,"data":data,"total":total,"page":page,"limit":limit,"next_cursor":null});
        ensure!(
            serde_json::to_vec(&result)?.len() <= 8 * 1024 * 1024,
            "activity response exceeds 8 MiB; reduce limit"
        );
        Ok(result)
    }
}
