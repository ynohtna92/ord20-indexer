use crate::{
    chain,
    config::{Chain, ChainParams, Network},
    envelope::{self, Payload},
    plugins::Registry,
    prevouts::{InputValues, LookupStats},
    progress::{ProgressState, ProgressTracker},
    source::{Core, FetchedBlock},
    store::{State, Store},
    types::*,
};
use anyhow::{ensure, Context, Result};
use bitcoin::{Block, OutPoint, Transaction};
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashSet},
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};
use tokio::sync::watch;

struct Floating {
    transfer_index: Option<u32>,
    parent_id: Option<String>,
    destination: Option<Owner>,
    inscription: Inscription,
    offset: u64,
    tracked: bool,
    payload: Option<Payload>,
    unbound: bool,
    sent_as_fee: bool,
    transaction: String,
}

struct Engine<'a, 'txn> {
    standard: bool,
    transfer_index: u32,
    state: &'a mut State<'txn>,
    registry: &'a Registry,
    block: BlockRef,
    params: ChainParams,
    counters: Counters,
    fees: Vec<Floating>,
    values: &'a InputValues,
    transactions: &'a [Transaction],
    stats: BlockStats,
}

pub fn apply_block(
    store: &Store,
    registry: &Registry,
    height: u32,
    block: &Block,
    wire_bytes: u64,
) -> Result<BlockStats> {
    apply_block_with_values(
        store,
        registry,
        height,
        block,
        wire_bytes,
        &InputValues::new(),
    )
}

pub fn apply_block_with_values(
    store: &Store,
    registry: &Registry,
    height: u32,
    block: &Block,
    wire_bytes: u64,
    values: &InputValues,
) -> Result<BlockStats> {
    ensure!(
        store.manifest.chain == registry.chain()
            && store.manifest.plugins == registry.info()
            && store.manifest.plugin_setup == registry.setup(),
        "plugin registry does not match database manifest"
    );
    let reference = chain::block_ref(height, block);
    ensure!(
        !block.txdata.is_empty() && block.txdata[0].is_coinbase(),
        "missing coinbase"
    );
    store.check_free_space()?;
    registry.prepare_block(store, &reference)?;
    let stats = store.commit(reference.clone(), |state| {
        let begin_events = registry.begin_block(&reference, state)?;
        let counters = state.get(b"counters")?.unwrap_or_default();
        let mut engine = Engine {
            standard: registry.iter().any(|plugin| plugin.standard()),
            transfer_index: 0,
            state,
            registry,
            block: reference.clone(),
            params: store.manifest.params(),
            counters,
            fees: Vec::new(),
            values,
            transactions: &block.txdata,
            stats: BlockStats {
                transactions: block.txdata.len() as u32,
                wire_bytes,
                protocol_events: begin_events,
                ..Default::default()
            },
        };
        if height != 0 {
            for (index, transaction) in block.txdata.iter().enumerate().skip(1) {
                ensure!(!transaction.is_coinbase(), "multiple coinbase transactions");
                engine.transaction(transaction, index as u32, false)?;
            }
            engine.transaction(&block.txdata[0], 0, true)?;
        }
        engine.state.put(b"counters", &engine.counters)?;
        registry.end_block(&engine.block, engine.state)?;
        Ok(engine.stats)
    })?;
    registry.committed_block(store, &reference)?;
    Ok(stats)
}

impl Engine<'_, '_> {
    fn transaction(
        &mut self,
        tx: &Transaction,
        transaction_index: u32,
        coinbase: bool,
    ) -> Result<()> {
        let transaction_id = tx.compute_txid();
        let txid = transaction_id.to_string();
        log::debug!(
            "Block {}: processing transaction {transaction_index} {txid}: {} inputs, {} outputs, coinbase={coinbase}",
            self.block.height,
            tx.input.len(),
            tx.output.len()
        );
        let mut envelopes = if coinbase
            || self.params.chain == Chain::Dogecoin
            || self.block.height < self.params.first_inscription()
        {
            Vec::new()
        } else {
            envelope::from_transaction(tx)
        };
        let mut coins = if coinbase {
            Vec::new()
        } else {
            tx.input
                .iter()
                .map(|input| read_coin(self.state, &coin_key(input.previous_output)))
                .collect::<Result<Vec<_>>>()?
        };
        if !coinbase
            && self.params.chain == Chain::Dogecoin
            && self.block.height >= self.params.first_inscription()
        {
            let occupied = coins
                .first()
                .and_then(Option::as_ref)
                .is_some_and(|coin| coin.inscriptions.iter().any(|mark| mark.offset == 0));
            if let Some(complete) = crate::doginals::process(tx, self.state, occupied)? {
                envelopes.push(envelope::Envelope {
                    origin: Some(complete.id),
                    input: 0,
                    offset: 0,
                    pushnum: false,
                    stutter: false,
                    payload: complete.payload,
                });
            }
        }
        if (coinbase && self.fees.is_empty())
            || (!coinbase && envelopes.is_empty() && coins.iter().all(Option::is_none))
        {
            return Ok(());
        }
        let output_total = tx.output.iter().try_fold(0u64, |sum, output| {
            sum.checked_add(output.value.to_sat())
                .context("output sum overflow")
        })?;
        let parents: HashSet<_> = coins
            .iter()
            .flatten()
            .flat_map(|coin| coin.inscriptions.iter().map(|mark| mark.id.clone()))
            .collect();
        let mut floating = Vec::new();
        let mut occupied: BTreeMap<u64, Vec<(bool, bool)>> = BTreeMap::new();
        let mut envelopes = envelopes.into_iter().peekable();
        let mut input_total = 0u64;
        let mut id_counter = 0u32;
        for (input_index, input) in tx.input.iter().enumerate() {
            if coinbase {
                break;
            }
            let key = coin_key(input.previous_output);
            let coin = if let Some(coin) = coins[input_index].take() {
                self.state.remove(&key)?;
                coin
            } else {
                Coin {
                    value: *self.values.get(&input.previous_output).with_context(|| {
                        format!(
                            "unresolved input value {} at height {}",
                            input.previous_output, self.block.height
                        )
                    })?,
                    inscriptions: Vec::new(),
                }
            };
            let input_start = input_total;
            for mark in coin.inscriptions {
                ensure!(
                    mark.offset < coin.value,
                    "stored inscription offset exceeds its output value"
                );
                let absolute = input_start
                    .checked_add(mark.offset)
                    .context("inscription offset overflow")?;
                occupied
                    .entry(absolute)
                    .or_default()
                    .push((mark.cursed, mark.vindicated));
                let inscription = if mark.tracked {
                    self.state
                        .get(&inscription_key(&mark.id))?
                        .context("missing tracked inscription")?
                } else {
                    Inscription {
                        id: mark.id,
                        sequence: mark.sequence,
                        number: mark.number,
                        height: 0,
                        transaction_index: 0,
                        envelope_index: 0,
                        cursed: mark.cursed,
                        vindicated: mark.vindicated,
                        owner: None,
                        location: Location::Output {
                            outpoint: input.previous_output.to_string(),
                            offset: mark.offset,
                        },
                    }
                };
                floating.push(Floating {
                    transfer_index: None,
                    parent_id: None,
                    destination: None,
                    inscription,
                    offset: absolute,
                    tracked: mark.tracked,
                    payload: None,
                    unbound: false,
                    sent_as_fee: false,
                    transaction: txid.clone(),
                });
            }
            input_total = input_total
                .checked_add(coin.value)
                .context("input sum overflow")?;
            while envelopes
                .peek()
                .is_some_and(|envelope| envelope.input == input_index as u32)
            {
                let envelope = envelopes.next().expect("peeked envelope");
                let rein = occupied.get(&input_start);
                let reinscription = rein.is_some_and(|marks| {
                    marks.len() > 1
                        || marks
                            .first()
                            .is_some_and(|(cursed, vindicated)| !cursed && !vindicated)
                });
                let cursed = self.params.chain != Chain::Dogecoin
                    && (envelope.payload.unknown_even
                        || envelope.payload.duplicate
                        || envelope.payload.incomplete
                        || envelope.input != 0
                        || envelope.offset != 0
                        || envelope.payload.pointer.is_some()
                        || envelope.pushnum
                        || envelope.stutter
                        || reinscription);
                let vindicated = cursed && self.block.height >= self.params.jubilee();
                let offset = envelope
                    .payload
                    .pointer()
                    .filter(|pointer| *pointer < output_total)
                    .unwrap_or(input_start);
                occupied
                    .entry(offset)
                    .or_default()
                    .push((cursed && !vindicated, vindicated));
                let unbound = coin.value == 0 || envelope.payload.unknown_even;
                let inscription = Inscription {
                    id: envelope
                        .origin
                        .unwrap_or_else(|| format!("{txid}i{id_counter}")),
                    sequence: 0,
                    number: 0,
                    height: self.block.height,
                    transaction_index,
                    envelope_index: id_counter,
                    cursed: cursed && !vindicated,
                    vindicated,
                    owner: None,
                    location: Location::Unbound,
                };
                floating.push(Floating {
                    transfer_index: None,
                    parent_id: (if self.standard {
                        envelope.payload.protocol_parent()
                    } else {
                        envelope.payload.parent()
                    })
                    .filter(|id| parents.contains(id)),
                    destination: None,
                    inscription,
                    offset,
                    tracked: false,
                    payload: Some(envelope.payload),
                    unbound,
                    sent_as_fee: false,
                    transaction: txid.clone(),
                });
                self.stats.inscriptions += 1;
                id_counter = id_counter
                    .checked_add(1)
                    .context("too many inscription envelopes")?;
            }
        }
        if coinbase {
            floating.append(&mut self.fees);
        } else {
            ensure!(
                output_total <= input_total,
                "outputs exceed resolved inputs"
            );
        }
        floating.sort_by_key(|item| item.offset);
        let mut floating = floating.into_iter().peekable();
        let mut output_start = 0u64;
        for (vout, output) in tx.output.iter().enumerate() {
            let output_end = output_start
                .checked_add(output.value.to_sat())
                .context("output offset overflow")?;
            let outpoint = OutPoint {
                txid: transaction_id,
                vout: vout as u32,
            };
            let mut marks = Vec::new();
            let mut destination = None;
            while floating.peek().is_some_and(|item| item.offset < output_end) {
                let mut item = floating.next().expect("peeked floating inscription");
                let offset = item.offset - output_start;
                let destination = destination
                    .get_or_insert_with(|| chain::owner(&output.script_pubkey, self.params));
                item.destination = Some(destination.clone());
                let (location, owner) = if item.unbound {
                    (Location::Unbound, None)
                } else if chain::unspendable(&output.script_pubkey) {
                    (Location::Burned, None)
                } else if self.params.chain == Chain::Litecoin
                    && chain::transparent_boundary(&output.script_pubkey)
                {
                    (Location::Untrackable, None)
                } else {
                    (
                        Location::Output {
                            outpoint: outpoint.to_string(),
                            offset,
                        },
                        Some(destination.clone()),
                    )
                };
                self.locate(&mut item, location, owner)?;
                if matches!(item.inscription.location, Location::Output { .. }) {
                    marks.push(Mark {
                        id: item.inscription.id,
                        number: item.inscription.number,
                        sequence: item.inscription.sequence,
                        cursed: item.inscription.cursed,
                        vindicated: item.inscription.vindicated,
                        offset,
                        tracked: item.tracked,
                    });
                }
            }
            if !marks.is_empty() && !chain::unspendable(&output.script_pubkey) {
                marks.sort_by_key(|mark| mark.sequence);
                write_coin(
                    self.state,
                    &coin_key(outpoint),
                    &Coin {
                        value: output.value.to_sat(),
                        inscriptions: marks,
                    },
                )?;
            }
            output_start = output_end;
        }
        if coinbase {
            for mut item in floating {
                self.locate(&mut item, Location::Lost, None)?;
            }
        } else if floating.peek().is_some() {
            let fee_base = self.fee_base(transaction_index as usize)?;
            for mut item in floating {
                item.offset = fee_base
                    .checked_add(item.offset - output_total)
                    .context("fee inscription offset overflow")?;
                item.sent_as_fee = true;
                if self.standard {
                    self.transfer_index = self
                        .transfer_index
                        .checked_add(1)
                        .context("transfer index overflow")?;
                    item.transfer_index = Some(self.transfer_index);
                }
                if item.payload.is_none() && item.tracked {
                    let event = InscriptionEvent {
                        transfer_id: item
                            .transfer_index
                            .map(|index| format!("{}:{index}", self.block.height)),
                        inscription: item.inscription.clone(),
                        parent_id: None,
                        destination: None,
                        transaction: item.transaction.clone(),
                        created: false,
                        sent_as_fee: true,
                        content_type: None,
                        content_encoding: None,
                        body: None,
                    };
                    self.stats.protocol_events += self
                        .registry
                        .apply_fee(&self.block, &event, self.state)?
                        .events;
                }
                self.fees.push(item);
            }
        }
        Ok(())
    }

    fn fee_base(&self, transaction_index: usize) -> Result<u64> {
        let mut base = self.params.subsidy(self.block.height);
        for tx in &self.transactions[1..transaction_index] {
            let inputs = tx.input.iter().try_fold(0u64, |sum, input| {
                sum.checked_add(
                    *self
                        .values
                        .get(&input.previous_output)
                        .ok_or(FeeInputsNeeded)?,
                )
                .context("fee input sum overflow")
            })?;
            let outputs = tx.output.iter().try_fold(0u64, |sum, output| {
                sum.checked_add(output.value.to_sat())
                    .context("fee output sum overflow")
            })?;
            base = base
                .checked_add(
                    inputs
                        .checked_sub(outputs)
                        .context("negative preceding transaction fee")?,
                )
                .context("coinbase fee offset overflow")?;
        }
        Ok(base)
    }

    fn locate(
        &mut self,
        item: &mut Floating,
        location: Location,
        owner: Option<Owner>,
    ) -> Result<()> {
        let (location, owner) = if item.unbound {
            (Location::Unbound, None)
        } else {
            (location, owner)
        };
        let created = item.payload.is_some();
        if created {
            item.inscription.sequence = self.counters.sequence;
            self.counters.sequence = self
                .counters
                .sequence
                .checked_add(1)
                .context("inscription sequence overflow")?;
            if item.inscription.cursed {
                self.counters.cursed += 1;
                item.inscription.number = -i64::try_from(self.counters.cursed)?;
            } else {
                item.inscription.number = i64::try_from(self.counters.blessed)?;
                self.counters.blessed += 1;
            }
        }
        item.inscription.location = location;
        item.inscription.owner = owner;
        if self.standard {
            let key = format!("opi_ordinal/{}", item.inscription.id);
            let textual = if let Some(payload) = item.payload.as_ref() {
                let mime = payload
                    .content_type
                    .as_deref()
                    .and_then(|bytes| std::str::from_utf8(bytes).ok());
                let is_text = mime.is_some_and(|mime| {
                    matches!(
                        mime.split(';').next(),
                        Some("text/plain" | "application/json")
                    )
                });
                let is_json = payload
                    .body
                    .as_deref()
                    .is_some_and(|bytes| crate::plugins::tokens::token_json(bytes).is_some());
                let textual = !item.unbound && (is_text || is_json);
                if textual {
                    self.state.put(key.as_bytes(), &true)?;
                }
                textual
            } else {
                let textual = self.state.bytes(key.as_bytes())?.is_some();
                if textual {
                    self.state.remove(key.as_bytes())?;
                }
                textual
            };
            if textual && item.transfer_index.is_none() {
                self.transfer_index = self
                    .transfer_index
                    .checked_add(1)
                    .context("transfer index overflow")?;
                item.transfer_index = Some(self.transfer_index);
            }
        }
        if created || item.tracked {
            let payload = item.payload.take();
            let event = InscriptionEvent {
                transfer_id: item
                    .transfer_index
                    .map(|index| format!("{}:{index}", self.block.height)),
                parent_id: item.parent_id.clone(),
                destination: item.destination.clone(),
                inscription: item.inscription.clone(),
                transaction: item.transaction.clone(),
                created,
                sent_as_fee: item.sent_as_fee,
                content_type: payload
                    .as_ref()
                    .and_then(|payload| payload.content_type.as_ref())
                    .and_then(|bytes| String::from_utf8(bytes.clone()).ok()),
                content_encoding: payload
                    .as_ref()
                    .and_then(|payload| payload.content_encoding.clone()),
                body: payload.and_then(|payload| payload.body),
            };
            let applied = self.registry.apply(&self.block, &event, self.state)?;
            item.tracked |= applied.track;
            self.stats.protocol_events += applied.events;
            if item.tracked {
                self.state
                    .put(&inscription_key(&item.inscription.id), &item.inscription)?;
            }
        }
        Ok(())
    }
}

fn read_coin(state: &State<'_>, key: &[u8]) -> Result<Option<Coin>> {
    state.coin(key)
}
fn write_coin(state: &mut State<'_>, key: &[u8], coin: &Coin) -> Result<()> {
    let mut bytes = coin.value.to_le_bytes().to_vec();
    if !coin.inscriptions.is_empty() {
        bytes.extend(bincode::serialize(&coin.inscriptions)?);
    }
    state.put_bytes(key, &bytes)
}

#[derive(Debug)]
struct FeeInputsNeeded;
impl std::fmt::Display for FeeInputsNeeded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("preceding transaction input values are needed for a fee inscription")
    }
}
impl std::error::Error for FeeInputsNeeded {}

/// Tainting all outputs of a candidate is conservative and handles same-block
/// spends without retaining ordinary outputs in the database.
pub fn required_inputs(
    store: &Store,
    block: &Block,
    height: u32,
) -> Result<(Vec<OutPoint>, InputValues)> {
    let inputs: Vec<_> = block
        .txdata
        .iter()
        .skip(1)
        .flat_map(|tx| tx.input.iter().map(|input| input.previous_output))
        .collect();
    let keys: Vec<_> = inputs.iter().map(|input| coin_key(*input)).collect();
    let stored = store.read_native_values(&keys)?;
    let mut potential = HashSet::new();
    let mut values = InputValues::new();
    for (input, value) in inputs.iter().zip(stored) {
        if let Some(value) = value {
            values.insert(*input, value);
            potential.insert(*input);
        }
    }
    let mut requested = Vec::new();
    if store.manifest.chain == Chain::Dogecoin {
        let keys: Vec<_> = inputs
            .iter()
            .map(|input| crate::doginals::partial_key(*input))
            .collect();
        for (input, value) in inputs.iter().zip(store.read_native_values(&keys)?) {
            if let Some(value) = value {
                values.insert(*input, value);
                potential.insert(*input);
            }
        }
    }
    for tx in block.txdata.iter().skip(1) {
        if tx
            .input
            .iter()
            .any(|input| potential.contains(&input.previous_output))
            || (height >= store.manifest.params().first_inscription()
                && if store.manifest.chain == Chain::Dogecoin {
                    crate::doginals::starts(tx)
                } else {
                    !envelope::from_transaction(tx).is_empty()
                })
        {
            requested.extend(tx.input.iter().map(|input| input.previous_output));
            for vout in 0..tx.output.len() {
                potential.insert(chain::outpoint(tx, vout));
            }
        }
    }
    Ok((requested, values))
}

pub async fn index_block(
    core: &Core,
    store: Arc<Store>,
    registry: Arc<Registry>,
    block: FetchedBlock,
    concurrency: usize,
) -> Result<BlockStats> {
    Ok(
        index_block_profiled(core, store, registry, block, concurrency)
            .await?
            .0,
    )
}

/// Runtime-only diagnostics. Never persisted in the consensus database layout.
#[derive(Clone, Debug, Serialize)]
pub struct BlockProfile {
    pub height: u32,
    pub planning_ms: f64,
    pub input_resolution_ms: f64,
    pub apply_commit_ms: f64,
    pub total_ms: f64,
    pub transaction_rpc_requests: u64,
    pub lookup_http_requests: u64,
    pub block_prevout_requests: u64,
    pub lookup_response_bytes: u64,
    pub fee_retry: bool,
}

pub async fn index_block_profiled(
    core: &Core,
    store: Arc<Store>,
    registry: Arc<Registry>,
    block: FetchedBlock,
    concurrency: usize,
) -> Result<(BlockStats, BlockProfile)> {
    let started = Instant::now();
    let before = core.lookup_stats();
    let height = block.height;
    ensure!(
        core.chain == store.manifest.chain && core.network == store.manifest.network,
        "Core and database belong to different chains or networks"
    );
    let block = Arc::new(block);
    let planned_block = block.clone();
    let planned_store = store.clone();
    let (requested, mut values) = tokio::task::spawn_blocking(move || {
        required_inputs(
            &planned_store,
            &planned_block.decoded.block,
            planned_block.height,
        )
    })
    .await??;
    let planning_ms = started.elapsed().as_secs_f64() * 1000.0;
    let resolving = Instant::now();
    core.resolve_inputs(&block.decoded.block, &mut values, &requested, concurrency)
        .await?;
    let mut input_resolution_ms = resolving.elapsed().as_secs_f64() * 1000.0;
    let applied_block = block.clone();
    let applied_store = store.clone();
    let applied_registry = registry.clone();
    let applying = Instant::now();
    let (result, mut values) = tokio::task::spawn_blocking(move || {
        let result = apply_block_with_values(
            &applied_store,
            &applied_registry,
            applied_block.height,
            &applied_block.decoded.block,
            applied_block.wire_bytes,
            &values,
        );
        (result, values)
    })
    .await?;
    let mut apply_commit_ms = applying.elapsed().as_secs_f64() * 1000.0;
    let fee_retry = result
        .as_ref()
        .err()
        .is_some_and(|error| error.is::<FeeInputsNeeded>());
    let result = match result {
        Err(error) if error.is::<FeeInputsNeeded>() => {
            // The first transaction aborted completely. Resolve the remaining
            // block inputs once, then retry the same atomic block.
            let all: Vec<_> = block
                .decoded
                .block
                .txdata
                .iter()
                .skip(1)
                .flat_map(|tx| tx.input.iter().map(|input| input.previous_output))
                .collect();
            let resolving = Instant::now();
            core.resolve_inputs(&block.decoded.block, &mut values, &all, concurrency)
                .await?;
            input_resolution_ms += resolving.elapsed().as_secs_f64() * 1000.0;
            let applying = Instant::now();
            let result = tokio::task::spawn_blocking(move || {
                apply_block_with_values(
                    &store,
                    &registry,
                    block.height,
                    &block.decoded.block,
                    block.wire_bytes,
                    &values,
                )
            })
            .await?;
            apply_commit_ms += applying.elapsed().as_secs_f64() * 1000.0;
            result
        }
        result => result,
    }?;
    let after = core.lookup_stats();
    Ok((
        result,
        BlockProfile {
            height,
            planning_ms,
            input_resolution_ms,
            apply_commit_ms,
            total_ms: started.elapsed().as_secs_f64() * 1000.0,
            transaction_rpc_requests: after.rpc_requests.saturating_sub(before.rpc_requests),
            lookup_http_requests: after.http_requests.saturating_sub(before.http_requests),
            block_prevout_requests: after.block_requests.saturating_sub(before.block_requests),
            lookup_response_bytes: after.response_bytes.saturating_sub(before.response_bytes),
            fee_retry,
        },
    ))
}

#[derive(Clone, Debug, Serialize)]
pub struct RuntimeStatus {
    pub phase: String,
    pub source_tip: Option<u32>,
    pub source_online: bool,
    pub last_error: Option<String>,
    pub last_reorg_depth: u32,
    pub prevout_lookups: LookupStats,
    pub last_block: Option<BlockProfile>,
    #[serde(skip)]
    pub progress: ProgressTracker,
}
impl Default for RuntimeStatus {
    fn default() -> Self {
        Self {
            phase: "starting".into(),
            source_tip: None,
            source_online: false,
            last_error: None,
            last_reorg_depth: 0,
            prevout_lookups: LookupStats::default(),
            last_block: None,
            progress: ProgressTracker::default(),
        }
    }
}
pub type SharedRuntime = Arc<RwLock<RuntimeStatus>>;

pub struct Indexer {
    pub core: Core,
    pub store: Arc<Store>,
    pub registry: Arc<Registry>,
    pub runtime: SharedRuntime,
    pub prefetch: usize,
}

impl Indexer {
    fn update(&self, change: impl FnOnce(&mut RuntimeStatus)) {
        if let Ok(mut status) = self.runtime.write() {
            let previous_phase = status.phase.clone();
            change(&mut status);
            if previous_phase != status.phase {
                status.progress.reset_window();
            }
        }
    }

    pub async fn synchronize(&self, shutdown: &watch::Receiver<bool>) -> Result<()> {
        let result = self.synchronize_inner(shutdown).await;
        if result.is_ok() {
            let registry = self.registry.clone();
            let store = self.store.clone();
            tokio::task::spawn_blocking(move || {
                for engine in registry.iter().filter_map(|p| p.engine()) {
                    engine.flush(&store)?;
                }
                store.flush()
            })
            .await??;
        }
        result
    }
    async fn synchronize_inner(&self, shutdown: &watch::Receiver<bool>) -> Result<()> {
        let info = self.core.info().await?;
        self.update(|status| {
            status.source_online = true;
            status.source_tip = Some(info.blocks);
            status.last_error = None;
        });
        if info.initialblockdownload
            && self
                .store
                .tip()?
                .is_some_and(|tip| tip.height > info.blocks)
        {
            self.update(|status| status.phase = "waiting-for-core".into());
            return Ok(());
        }
        self.reconcile().await?;
        self.update(|status| status.phase = "indexing".into());
        if info.blocks < self.store.manifest.start_height {
            self.update(|status| status.phase = "waiting-for-core".into());
            return Ok(());
        }
        let mut heap_reclaimer = crate::memory::HeapReclaimer::default();
        loop {
            if *shutdown.borrow() {
                return Ok(());
            }
            let current = self.core.info().await?;
            let start = self
                .store
                .tip()?
                .map(|tip| tip.height + 1)
                .unwrap_or(self.store.manifest.start_height);
            self.update(|status| status.source_tip = Some(current.blocks));
            if current.initialblockdownload && start > current.blocks.saturating_add(1) {
                self.update(|status| status.phase = "waiting-for-core".into());
                return Ok(());
            }
            if start > current.blocks {
                self.reconcile().await?;
                if self
                    .store
                    .tip()?
                    .is_some_and(|tip| tip.hash == current.bestblockhash)
                {
                    if !current.initialblockdownload {
                        self.store
                            .complete_initial_sync(current.blocks, &current.bestblockhash)?;
                    }
                    self.update(|status| status.phase = "tip".into());
                    return Ok(());
                }
                continue;
            }
            if self.core.stop_height.is_some_and(|limit| start > limit) {
                self.update(|status| status.phase = "stopped-at-height".into());
                return Ok(());
            }
            let end = self
                .core
                .stop_height
                .map_or(current.blocks, |limit| limit.min(current.blocks));
            let mut fetched = self.core.prefetch(start, end, self.prefetch);
            let mut changed = false;
            let mut last_tip_refresh = Instant::now();
            while let Some(prefetched) = tokio::select! {
                result = fetched.next() => result?,
                _ = wait_for_shutdown(shutdown.clone()) => return Ok(()),
            } {
                if *shutdown.borrow() {
                    return Ok(());
                }
                // Keep the window slot until the atomic commit has completed.
                let (block, _slot) = prefetched.into_parts();
                let expected = self.store.tip()?;
                if expected.as_ref().is_some_and(|tip| {
                    block.decoded.block.header.prev_blockhash.to_string() != tip.hash
                }) || self.core.hash(block.height).await? != block.hash
                {
                    changed = true;
                    break;
                }
                let started = Instant::now();
                let height = block.height;
                // Keep the last ten blocks durable individually, including an
                // explicit stop-height. This also flushes a partial engine batch.
                self.store.set_catchup(end.saturating_sub(height) >= 10);
                let (stats, profile) = index_block_profiled(
                    &self.core,
                    self.store.clone(),
                    self.registry.clone(),
                    block,
                    self.core.prevout_concurrency(),
                )
                .await?;
                self.update(|status| {
                    status.prevout_lookups = self.core.lookup_stats();
                    status.progress.block_committed();
                    status.last_block = Some(profile.clone());
                });
                log::info!(
                    "Indexed {height}/{}: {} txs, {} inscriptions, {} protocol events, {:?}; inputs {:.1}ms, apply/commit {:.1}ms, {} lookup HTTP requests ({} historical txs, {} block undo)",
                    current.blocks,
                    stats.transactions,
                    stats.inscriptions,
                    stats.protocol_events,
                    started.elapsed(),
                    profile.input_resolution_ms,
                    profile.apply_commit_ms,
                    profile.lookup_http_requests,
                    profile.transaction_rpc_requests,
                    profile.block_prevout_requests
                );
                heap_reclaimer.after_commit().await;
                if last_tip_refresh.elapsed() >= Duration::from_secs(5) {
                    let source_tip = self.core.info().await?.blocks;
                    self.update(|status| status.source_tip = Some(source_tip));
                    last_tip_refresh = Instant::now();
                }
            }
            drop(fetched);
            if changed {
                self.reconcile().await?;
                self.update(|status| status.phase = "indexing".into());
            }
        }
    }

    pub async fn reconcile(&self) -> Result<()> {
        let registry = self.registry.clone();
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || registry.reconcile_engines(&store)).await??;
        loop {
            let remote = self.core.info().await?;
            let Some(local) = self.store.tip()? else {
                if self.store.manifest.start_height > 0 {
                    let height = self.store.manifest.start_height - 1;
                    let desired = if remote.blocks >= height {
                        Some(Anchor {
                            height,
                            hash: self.core.hash(height).await?,
                        })
                    } else {
                        None
                    };
                    if self.store.anchor()? != desired {
                        self.store.set_anchor(desired)?;
                    }
                }
                return Ok(());
            };
            if remote.initialblockdownload && remote.blocks < local.height {
                return Ok(());
            }
            let floor = self.store.manifest.start_height.saturating_sub(1);
            let upper = local.height.min(remote.blocks);
            if upper == local.height && self.core.hash(upper).await? == local.hash {
                return Ok(());
            }
            self.update(|status| status.phase = "recovering".into());
            let ancestor = if upper < floor {
                None
            } else if self.core.hash(floor).await? != self.local_hash(floor)? {
                ensure!(
                    self.store.manifest.start_height > 0,
                    "Core genesis changed; refusing rollback across networks"
                );
                None
            } else if self.core.hash(upper).await? == self.local_hash(upper)? {
                Some(upper)
            } else {
                let mut high = upper;
                let mut distance = 1u32;
                let mut low = loop {
                    let candidate = upper.saturating_sub(distance).max(floor);
                    if self.core.hash(candidate).await? == self.local_hash(candidate)?
                        || candidate == floor
                    {
                        break candidate;
                    }
                    high = candidate;
                    distance = distance.saturating_mul(2);
                };
                while high > low + 1 {
                    let middle = low + (high - low) / 2;
                    if self.core.hash(middle).await? == self.local_hash(middle)? {
                        low = middle;
                    } else {
                        high = middle;
                    }
                }
                Some(low)
            };
            let after = self.core.info().await?;
            if after.bestblockhash != remote.bestblockhash {
                continue;
            }
            let depth = ancestor
                .map(|height| local.height - height)
                .unwrap_or(local.height - self.store.manifest.start_height + 1);
            log::warn!("Reorg: rolling back {depth} indexed blocks to {ancestor:?}");
            self.store.ensure_rollback_to(ancestor)?;
            let store = self.store.clone();
            let registry = self.registry.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                while store
                    .tip()?
                    .is_some_and(|tip| ancestor.is_none_or(|height| tip.height > height))
                {
                    registry.rollback_tip(&store)?;
                }
                Ok(())
            })
            .await??;
            self.update(|status| {
                status.last_reorg_depth = depth;
                status.last_block = None;
            });
            // Recheck in case Core changed again while undo transactions were committing.
        }
    }

    fn local_hash(&self, height: u32) -> Result<String> {
        if let Some(anchor) = self.store.anchor()? {
            if height == anchor.height {
                return Ok(anchor.hash);
            }
        }
        Ok(self
            .store
            .block(height)?
            .context("missing local block ancestry")?
            .block
            .hash)
    }

    pub async fn run(&self, once: bool, shutdown: watch::Receiver<bool>) -> Result<()> {
        self.store.start_initial_sync_session()?;
        let result = self.run_session(once, shutdown).await;
        self.store.stop_initial_sync_session()?;
        result
    }

    async fn run_session(&self, once: bool, shutdown: watch::Receiver<bool>) -> Result<()> {
        self.update(|status| status.phase = "backfilling-activity".into());
        let source = self.core.info().await?;
        self.update(|status| {
            status.source_online = true;
            status.source_tip = Some(source.blocks);
        });
        loop {
            if *shutdown.borrow() {
                return Ok(());
            }
            let store = self.store.clone();
            if tokio::task::spawn_blocking(move || store.backfill_activity_batch(1000)).await?? {
                break;
            }
        }
        let height = self.store.tip()?.map(|tip| tip.height);
        self.update(|status| {
            status.progress = ProgressTracker::new(
                self.core.received_bytes.clone(),
                if self.store.manifest.network == Network::Regtest {
                    0.0
                } else {
                    1.0 / self.store.manifest.params().block_interval()
                },
            );
            status
                .progress
                .sample(Instant::now(), height, status.source_tip);
        });
        let sampler = tokio::spawn(sample_progress(
            self.store.clone(),
            self.runtime.clone(),
            shutdown.clone(),
        ));
        let result = self.run_loop(once, shutdown).await;
        sampler.abort();
        let _ = sampler.await;
        result
    }

    async fn run_loop(&self, once: bool, mut shutdown: watch::Receiver<bool>) -> Result<()> {
        let mut backoff = 1u64;
        loop {
            if *shutdown.borrow() {
                break;
            }
            match self.synchronize(&shutdown).await {
                Ok(()) => {
                    backoff = 1;
                    if once
                        || self.core.stop_height.is_some_and(|height| {
                            self.store
                                .tip()
                                .ok()
                                .flatten()
                                .is_some_and(|tip| tip.height >= height)
                        })
                    {
                        break;
                    }
                    tokio::select! { _=self.core.wait_for_tip()=>{}, _=shutdown.changed()=>{} }
                }
                Err(error) => {
                    let message = format!("{error:#}");
                    self.update(|status| {
                        status.phase = "error".into();
                        status.source_online = false;
                        status.last_error = Some(message.clone());
                    });
                    if self.registry.iter().any(|p| p.engine().is_some()) {
                        return Err(error.context("native indexing halted; restart the indexer to reopen execution state and reconcile its recovery checkpoint before resuming"));
                    }
                    if once {
                        return Err(error);
                    }
                    log::error!("Indexing stopped at the last committed block: {message}; retry in {backoff}s");
                    tokio::select! {_=tokio::time::sleep(Duration::from_secs(backoff))=>{},_=shutdown.changed()=>{}}
                    backoff = (backoff * 2).min(30);
                }
            }
        }
        Ok(())
    }
}

async fn wait_for_shutdown(mut shutdown: watch::Receiver<bool>) {
    while !*shutdown.borrow_and_update() {
        if shutdown.changed().await.is_err() {
            // A dropped sender is not an explicit shutdown request.
            std::future::pending::<()>().await;
        }
    }
}

async fn sample_progress(
    store: Arc<Store>,
    runtime: SharedRuntime,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_log = Instant::now();
    let mut last_phase = String::new();
    let mut last_height = None;
    loop {
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            result=shutdown.changed()=>{if result.is_err() || *shutdown.borrow() {break;}},
            _=interval.tick()=>{
                let Ok(tip) = store.tip() else { continue; };
                let height = tip.as_ref().map(|tip| tip.height);
                let timestamp = tip.as_ref().map(|tip| tip.timestamp);
                let now = Instant::now();
                let message = {
                    let Ok(mut status) = runtime.write() else { break; };
                    let source_tip = status.source_tip;
                    status.progress.sample(now,height,source_tip);
                    let should_log = status.phase!=last_phase || (status.phase=="indexing" && now.duration_since(last_log)>=Duration::from_secs(10)) || (status.phase=="tip" && height!=last_height);
                    if should_log {
                        let progress = status.progress.snapshot(ProgressState { start_height:store.manifest.start_height,indexed_height:height,indexed_block_timestamp:timestamp,source_tip,phase:&status.phase,source_online:status.source_online });
                        last_phase=status.phase.clone();
                        last_height=height;
                        last_log=now;
                        Some(progress.summary(&status.phase))
                    } else { None }
                };
                if let Some(message) = message { log::info!(target:"ord_metaprotocols::progress","{message}"); }
            }
        }
    }
}
