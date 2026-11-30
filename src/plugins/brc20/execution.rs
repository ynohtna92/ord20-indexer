//! Serialized local execution, with an engine-first durable commit protocol.
//! The engine is a separate, checksum-pinned component (see vendor/brc20-prog/).
use crate::{store::Store, types::BlockRef};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

pub const ACTIVATION: u32 = 912690;
pub const PRAGUE: u32 = 923369;
pub const ALL_TICKERS: u32 = 934888;
pub const REFUND: u32 = 932888;
pub const DESTINATION: &str = "6a09425243323050524f47";
pub const HISTORY: u32 = 128;
/// The chain ID pinned by brc20-prog 0.17.0 for Bitcoin mainnet.
pub const EVM_CHAIN_ID: u64 = 0x4252433230;
pub const PROFILE: &str = "brc20-native-repair-v1";
const INTENT: &str = "brc20_engine_intent_v1";

pub trait Rpc: Send + Sync {
    /// An error may follow a remote write. Callers must stop and reconcile,
    /// never retry a mutating call on transport/error-response ambiguity.
    fn call(&self, method: &str, params: Value) -> Result<Value>;
}

pub struct HttpRpc {
    client: reqwest::blocking::Client,
    url: reqwest::Url,
    auth: Option<(String, String)>,
}
impl HttpRpc {
    pub fn new(url: &str, auth: Option<(String, String)>) -> Result<Self> {
        let url = reqwest::Url::parse(url).context("invalid engine URL")?;
        ensure!(
            url.scheme() == "http"
                && matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "::1"))
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.path() == "/",
            "engine URL must be a loopback HTTP origin without credentials"
        );
        Ok(Self {
            client: reqwest::blocking::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(std::time::Duration::from_secs(5))
                .timeout(std::time::Duration::from_secs(300))
                .build()?,
            url,
            auth,
        })
    }
}
impl Rpc for HttpRpc {
    fn call(&self, method: &str, params: Value) -> Result<Value> {
        let mut request = self.client.post(self.url.clone()).json(&json!({
            "jsonrpc":"2.0", "id":1, "method":method, "params":params,
        }));
        if let Some((user, password)) = &self.auth {
            request = request.basic_auth(user, Some(password));
        }
        // Do not include reqwest's URL-bearing error or private RPC response in diagnostics.
        let response = request.send().map_err(|_| {
            anyhow::anyhow!("engine transport failed for {method}; reconcile before retry")
        })?;
        ensure!(
            response.status().is_success(),
            "engine HTTP failure for {method}; reconcile before retry"
        );
        let value: Value = response.json().context("invalid engine JSON response")?;
        ensure!(
            value["id"] == json!(1) && value["jsonrpc"] == "2.0",
            "invalid engine RPC envelope"
        );
        ensure!(
            value.get("error").is_none_or(Value::is_null),
            "engine rejected {method}; reconcile before retry"
        );
        value
            .get("result")
            .cloned()
            .context("missing engine result")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Intent {
    previous: BlockRef,
    target: BlockRef,
    #[serde(default)]
    rollback: bool,
}
#[derive(Default)]
struct ContextState {
    block: Option<BlockRef>,
    transactions: u64,
}

pub struct Engine {
    rpc: Arc<dyn Rpc>,
    context: Mutex<ContextState>,
}
impl Engine {
    /// Address parsing is part of the pinned engine ABI; do not substitute a
    /// stricter local rule (e.g. rejecting otherwise valid unprefixed hex).
    pub fn contract_address(&self, value: &str) -> Result<Value> {
        let result = self.call("brc20_nativeContractAddress", json!([value]))?;
        ensure!(
            result.is_null()
                || result
                    .as_str()
                    .is_some_and(|s| s.starts_with("0x") && s.len() == 42),
            "invalid normalized contract address"
        );
        Ok(result)
    }
    pub fn new(rpc: Arc<dyn Rpc>) -> Self {
        Self {
            rpc,
            context: Mutex::new(ContextState::default()),
        }
    }
    fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.rpc.call(method, params)
    }
    fn height(&self) -> Result<u32> {
        let value = self.call("eth_blockNumber", json!([]))?;
        let value = value.as_str().context("invalid engine height")?;
        Ok(u32::from_str_radix(
            value
                .strip_prefix("0x")
                .context("invalid engine height encoding")?,
            16,
        )?)
    }
    pub(crate) fn check_hash(&self, checkpoint: &BlockRef) -> Result<()> {
        let value = self.call(
            "eth_getBlockByNumber",
            json!([format!("0x{:x}", checkpoint.height), false]),
        )?;
        ensure!(
            value["hash"]
                .as_str()
                .is_some_and(|s| s.trim_start_matches("0x") == checkpoint.hash),
            "engine Bitcoin checkpoint hash mismatch"
        );
        Ok(())
    }
    /// Query-only access for the REST read model. Never exposes a mutating RPC.
    pub(crate) fn query_rpc(&self, method: &str, params: Value) -> Result<Value> {
        ensure!(
            matches!(method, "eth_getLogs" | "eth_call"),
            "unsupported query RPC"
        );
        self.call(method, params)
    }
    /// Called before accepting/serving a repaired index and after each interrupted block.
    pub fn reconcile(&self, store: &Store) -> Result<()> {
        let mut context = self
            .context
            .lock()
            .map_err(|_| anyhow::anyhow!("engine context poisoned"))?;
        let tip = store.tip()?;
        let intent: Option<Intent> = store.external_metadata(INTENT)?;
        if tip.as_ref().is_none_or(|t| t.height < ACTIVATION) && intent.is_none() {
            *context = ContextState::default();
            return Ok(());
        }
        self.call("brc20_clearCaches", json!([]))?;
        let height = self.height()?;
        let tip = tip.context("missing native checkpoint for engine recovery")?;
        if let Some(intent) = intent.as_ref().filter(|i| i.rollback) {
            ensure!(
                intent.previous.height == intent.target.height + 1
                    && intent.previous.previous_hash == intent.target.hash,
                "invalid engine rollback intent"
            );
            let target = intent.target.height.max(ACTIVATION - 1);
            ensure!(
                tip == intent.previous || tip == intent.target,
                "native checkpoint outside rollback intent"
            );
            if tip == intent.previous {
                ensure!(
                    height == intent.previous.height || height == target,
                    "engine checkpoint outside rollback intent"
                );
                if height != target {
                    self.call("brc20_reorg", json!([target]))?;
                }
                if intent.target.height >= ACTIVATION {
                    self.check_hash(&intent.target)?;
                }
                store.ensure_rollback_to(Some(intent.target.height))?;
                store.rollback_tip()?;
            } else {
                ensure!(height == target, "engine ahead after native rollback");
            }
            ensure!(self.height()? == target, "engine rollback height mismatch");
            if intent.target.height >= ACTIVATION {
                self.check_hash(&intent.target)?;
            }
            store.set_external_metadata::<Intent>(INTENT, None)?;
            *context = ContextState::default();
            return Ok(());
        }
        let expected = tip.height.max(ACTIVATION - 1);
        if height != expected {
            let intent = intent
                .as_ref()
                .context("engine checkpoint differs without a recovery intent")?;
            ensure!(
                intent.previous == tip
                    && height == intent.target.height
                    && intent.target.height == tip.height + 1
                    && intent.target.previous_hash == tip.hash,
                "engine checkpoint outside recorded recovery intent; explicit recovery required"
            );
            self.check_hash(&intent.target)?;
            self.call("brc20_reorg", json!([expected]))?;
        }
        ensure!(
            self.height()? == expected,
            "engine recovery did not restore shared height"
        );
        if tip.height >= ACTIVATION {
            self.check_hash(&tip)?;
        }
        if intent.is_some() {
            store.set_external_metadata::<Intent>(INTENT, None)?;
        }
        *context = ContextState::default();
        Ok(())
    }
    pub fn prepare(&self, store: &Store, block: &BlockRef) -> Result<()> {
        if block.height < ACTIVATION {
            return Ok(());
        }
        self.reconcile(store)?;
        let version = self.call("brc20_version", json!([]))?;
        ensure!(
            version.as_str() == Some("0.17.0"),
            "expected local brc20-prog 0.17.0"
        );
        let capabilities = self.call("brc20_nativeRepairInfo", json!([]))?;
        ensure!(capabilities["version"] == "0.17.0" && capabilities["native_bridge_version"]==1 && capabilities["reorg_history"] == HISTORY
            && capabilities["record_traces"] == true
            && matches!(capabilities["network"].as_str(), Some("mainnet" | "bitcoin")),
            "engine requires the pinned native build, 128-block history, mainnet and traces enabled");
        let previous = store
            .tip()?
            .context("programmable replay requires its native prefix")?;
        ensure!(
            previous.height + 1 == block.height && previous.hash == block.previous_hash,
            "engine target does not extend native prefix"
        );
        if previous.height == ACTIVATION - 1 {
            let height = self.height()?;
            ensure!(
                height < ACTIVATION,
                "engine has unexpected activation state"
            );
            self.call("brc20_initialise", json!(["0".repeat(64), 0, 0]))?;
            let mut height = self.height()?;
            while height < ACTIVATION - 1 {
                store.check_free_space()?;
                let count = (ACTIVATION - 1 - height).min(10000);
                self.call("brc20_mine", json!([count, 0]))?;
                self.call("brc20_commitToDatabase", json!([]))?;
                height += count;
            }
        }
        ensure!(
            self.height()? == previous.height,
            "engine is behind native state; explicit engine recovery required"
        );
        if previous.height >= ACTIVATION {
            self.check_hash(&previous)?;
        }
        store.set_external_metadata(
            INTENT,
            Some(&Intent {
                previous,
                target: block.clone(),
                rollback: false,
            }),
        )?;
        *self
            .context
            .lock()
            .map_err(|_| anyhow::anyhow!("engine context poisoned"))? = ContextState {
            block: Some(block.clone()),
            transactions: 0,
        };
        Ok(())
    }
    /// Issue one transaction, appending the block context after operation-specific parameters.
    pub fn execute(
        &self,
        block: &BlockRef,
        method: &str,
        mut prefix: Vec<Value>,
        id: &str,
        extra: Vec<Value>,
    ) -> Result<Value> {
        let mut context = self
            .context
            .lock()
            .map_err(|_| anyhow::anyhow!("engine context poisoned"))?;
        ensure!(
            context.block.as_ref() == Some(block),
            "engine call outside prepared block"
        );
        prefix.extend([
            json!(block.timestamp),
            json!(block.hash),
            json!(context.transactions),
            json!(id),
        ]);
        prefix.extend(extra);
        let result = self.call(method, json!(prefix))?;
        let count = if method == "brc20_transact" {
            result
                .as_array()
                .context("invalid transact receipts")?
                .len() as u64
        } else {
            1
        };
        context.transactions = context
            .transactions
            .checked_add(count)
            .context("engine transaction count overflow")?;
        Ok(result)
    }
    /// Engine commit happens inside the native write transaction, before redb commit.
    pub fn finalize(&self, block: &BlockRef) -> Result<String> {
        self.finalize_checked(block, None)
    }
    fn finalize_checked(&self, block: &BlockRef, expected: Option<&str>) -> Result<String> {
        let context = self
            .context
            .lock()
            .map_err(|_| anyhow::anyhow!("engine context poisoned"))?;
        ensure!(
            context.block.as_ref() == Some(block),
            "engine finalization outside prepared block"
        );
        self.call(
            "brc20_finaliseBlock",
            json!([block.timestamp, block.hash, context.transactions]),
        )?;
        let trace = self.call("debug_getBlockTraceHash", json!([block.height.to_string()]))?;
        let trace = trace.as_str().context("missing local block trace hash")?;
        ensure!(
            trace.len() == 64
                && trace
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "invalid local trace digest"
        );
        ensure!(
            expected.is_none_or(|expected| expected == trace),
            "local execution replay trace differs from committed native history"
        );
        self.call("brc20_commitToDatabase", json!([]))?;
        Ok(trace.to_string())
    }

    /// Rebuild only the execution component from this application's own committed
    /// native events. The source Store must be stopped and exclusively opened by
    /// this command. No token, ordinal, event, hash or undo rows are rewritten.
    pub fn rebuild_from_native(&self, store: &Store) -> Result<u32> {
        ensure!(store.manifest.plugin_setup.iter().any(|p|p.id=="brc20"
            && serde_json::from_str::<Value>(&p.parameters).is_ok_and(|v|v["profile"]==PROFILE)),
            "engine recovery requires an existing native repaired index, not classic production data");
        let tip = store.tip()?.context("native recovery source is empty")?;
        if tip.height < ACTIVATION {
            return Ok(0);
        }
        let capabilities = self.call("brc20_nativeRepairInfo", json!([]))?;
        ensure!(
            capabilities["version"] == "0.17.0"
                && capabilities["native_bridge_version"] == 1
                && capabilities["reorg_history"] == HISTORY
                && capabilities["record_traces"] == true
                && matches!(
                    capabilities["network"].as_str(),
                    Some("mainnet" | "bitcoin")
                ),
            "engine recovery requires the pinned mainnet build with traces and 128-block history"
        );
        self.call("brc20_clearCaches", json!([]))?;
        self.call("brc20_initialise", json!(["0".repeat(64), 0, 0]))?;
        let mut height = self.height()?;
        ensure!(
            height <= tip.height,
            "engine is ahead of native recovery source"
        );
        while height < ACTIVATION - 1 {
            store.check_free_space()?;
            let count = (ACTIVATION - 1 - height).min(10000);
            self.call("brc20_mine", json!([count, 0]))?;
            self.call("brc20_commitToDatabase", json!([]))?;
            height += count;
        }
        if height >= ACTIVATION {
            let previous = store
                .block(height)?
                .context("missing recovery checkpoint")?
                .block;
            self.check_hash(&previous)?;
            let (_, trace) = store.protocol_read("brc20", |view, _| {
                serde_json::from_slice(
                    &view
                        .get(format!("trace/{height:010}").as_bytes())?
                        .context("missing native trace checkpoint")?,
                )
                .map_err(Into::into)
            })?;
            ensure!(
                self.call("debug_getBlockTraceHash", json!([height.to_string()]))?
                    == trace["block_trace_hash"],
                "engine resume trace checkpoint differs from native source"
            );
        }
        let start = height + 1;
        for height in start..=tip.height {
            store.check_free_space()?;
            let block = store
                .block(height)?
                .context("missing native block during engine recovery")?
                .block;
            let (snapshot, data) = store.protocol_read("brc20", |view, _| {
                let mut events = Vec::<Value>::new();
                view.scan(
                    format!("activity/{height:010}/").as_bytes(),
                    &mut |_, bytes| {
                        events.push(serde_json::from_slice(bytes)?);
                        Ok(())
                    },
                )?;
                let traces: Value = serde_json::from_slice(
                    &view
                        .get(format!("trace/{height:010}").as_bytes())?
                        .context("missing committed native trace")?,
                )?;
                Ok(json!({"events":events,"trace":traces}))
            })?;
            ensure!(
                snapshot.as_ref() == Some(&tip),
                "native recovery source checkpoint changed"
            );
            *self
                .context
                .lock()
                .map_err(|_| anyhow::anyhow!("engine context poisoned"))? = ContextState {
                block: Some(block.clone()),
                transactions: 0,
            };
            for event in data["events"]
                .as_array()
                .context("invalid native event collection")?
            {
                self.replay_event(&block, event)?;
            }
            self.finalize_checked(
                &block,
                Some(
                    data["trace"]["block_trace_hash"]
                        .as_str()
                        .context("missing native trace digest")?,
                ),
            )?;
            if height % 100 == 0 || height == tip.height {
                log::info!(
                    "Rebuilt local execution at {height}/{} from committed native events",
                    tip.height
                );
            }
        }
        *self
            .context
            .lock()
            .map_err(|_| anyhow::anyhow!("engine context poisoned"))? = ContextState::default();
        self.check_hash(&tip)?;
        Ok(tip.height.saturating_sub(start - 1))
    }
    fn replay_event(&self, block: &BlockRef, event: &Value) -> Result<()> {
        let kind = event["event_type"]
            .as_str()
            .context("missing native event type")?;
        let id = event["inscription_id"]
            .as_str()
            .context("missing native event inscription")?;
        let source = || {
            event["source_pkScript"]
                .as_str()
                .context("missing native source script")
        };
        let amount = || -> Result<Value> {
            Ok(json!(format!(
                "0x{:x}",
                event["amount"]
                    .as_str()
                    .context("missing native amount")?
                    .parse::<u128>()?
            )))
        };
        let operation = match kind {
            "brc20prog-deploy-transfer" => Some("deploy"),
            "brc20prog-call-transfer" => Some("call"),
            "brc20prog-transact-transfer" => Some("transact"),
            _ => None,
        };
        if let Some(operation) = operation {
            let mut prefix = if operation == "transact" {
                vec![]
            } else {
                vec![json!(source()?)]
            };
            if operation == "call" {
                let contract = event["contract_address"]
                    .as_str()
                    .map(|s| self.contract_address(s))
                    .transpose()?
                    .unwrap_or(Value::Null);
                prefix.extend([contract, event["contract_inscription_id"].clone()]);
            }
            prefix.extend([event["data"].clone(), event["base64_data"].clone()]);
            let length = event["byte_len"]
                .as_str()
                .context("missing native program byte length")?
                .parse::<u64>()?;
            self.execute(
                block,
                &format!("brc20_{operation}"),
                prefix,
                id,
                vec![
                    json!(length),
                    json!(event["btc_txId"]
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| "0".repeat(64))),
                ],
            )?;
        } else if kind == "transfer-transfer"
            && event["spent_pkScript"] == DESTINATION
            && (block.height >= ALL_TICKERS
                || event["original_tick"]
                    .as_str()
                    .is_some_and(|s| s.len() == 6))
        {
            self.execute(
                block,
                "brc20_deposit",
                vec![json!(source()?), event["tick"].clone(), amount()?],
                id,
                vec![],
            )?;
        } else if kind == "brc20prog-withdraw-transfer"
            && !event["spent_pkScript"]
                .as_str()
                .is_some_and(|s| s.starts_with("6a"))
        {
            self.execute(
                block,
                "brc20_withdraw",
                vec![json!(source()?), event["tick"].clone(), amount()?],
                id,
                vec![],
            )?;
        }
        Ok(())
    }
    pub fn committed(&self, store: &Store, block: &BlockRef) -> Result<()> {
        if block.height < ACTIVATION {
            return Ok(());
        }
        ensure!(
            store.tip()?.as_ref() == Some(block),
            "native commit checkpoint mismatch"
        );
        store.set_external_metadata::<Intent>(INTENT, None)?;
        *self
            .context
            .lock()
            .map_err(|_| anyhow::anyhow!("engine context poisoned"))? = ContextState::default();
        Ok(())
    }
    /// Roll back one shared block with an intent. Engine first; startup completes native undo.
    pub fn rollback(&self, store: &Store) -> Result<()> {
        let tip = store.tip()?.context("missing rollback tip")?;
        if tip.height < ACTIVATION {
            store.rollback_tip()?;
            return Ok(());
        }
        self.reconcile(store)?;
        let target = store
            .block(tip.height - 1)?
            .context("missing native rollback predecessor")?
            .block;
        store.ensure_rollback_to(Some(target.height))?;
        store.set_external_metadata(
            INTENT,
            Some(&Intent {
                previous: tip,
                target,
                rollback: true,
            }),
        )?;
        self.reconcile(store)
    }
}
