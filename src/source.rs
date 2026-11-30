use crate::{
    chain::{decode_block_for_chain, DecodedBlock, MAX_RESPONSE_BYTES},
    config::{Args, Chain, Network, PrevoutMode, Transport},
    prevouts::PrevoutCache,
};
use anyhow::{bail, ensure, Context, Result};
use futures::{stream, StreamExt};
use reqwest::{Client, RequestBuilder, Response, Url};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, AtomicU8, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    sync::{mpsc, OwnedSemaphorePermit, Semaphore},
    task::JoinHandle,
};

#[derive(Clone)]
pub struct Core {
    client: Client,
    url: Url,
    auth: Auth,
    transport: Transport,
    ids: Arc<AtomicU64>,
    budget: Arc<Semaphore>,
    rpc_budget: Arc<Semaphore>,
    pub(crate) prevouts: Arc<Mutex<PrevoutCache>>,
    pub(crate) prevout_mode: PrevoutMode,
    pub(crate) prevout_batch_size: usize,
    pub(crate) block_prevout_support: Arc<AtomicU8>,
    prevout_concurrency: usize,
    pub(crate) received_bytes: Arc<AtomicU64>,
    pub network: Network,
    pub chain: Chain,
    pub stop_height: Option<u32>,
    native_reads: bool,
}

#[derive(Clone)]
enum Auth {
    Password(String, String),
    Cookie(PathBuf),
    None,
}

fn core_read_method(builder: &RequestBuilder) -> Option<&'static str> {
    let request = builder.try_clone()?.build().ok()?;
    if request.method() == reqwest::Method::GET && request.url().path().starts_with("/rest/") {
        return Some("REST GET");
    }
    if request.method() != reqwest::Method::POST {
        return None;
    }
    let body: Value = serde_json::from_slice(request.body()?.as_bytes()?).ok()?;
    let first = body
        .as_array()
        .and_then(|batch| batch.first())
        .unwrap_or(&body);
    let name = first["method"].as_str()?;
    let method = [
        "getblockchaininfo",
        "getblockhash",
        "getblock",
        "getrawtransaction",
        "getindexinfo",
        "getnetworkinfo",
    ]
    .into_iter()
    .find(|method| *method == name)?;
    if body.as_array().is_some_and(|batch| {
        batch.is_empty() || batch.iter().any(|request| request["method"] != method)
    }) {
        return None;
    }
    Some(method)
}

/// Keep large JSON results out of serde_json::Value; decode only requested fields.
#[derive(Deserialize)]
struct RpcReply {
    id: u64,
    result: Option<Box<serde_json::value::RawValue>>,
    error: Option<Value>,
}

fn decode_reply<T: DeserializeOwned>(reply: RpcReply, expected: u64, method: &str) -> Result<T> {
    ensure!(
        reply.id == expected,
        "Core RPC {method}: response ID mismatch"
    );
    if let Some(error) = reply.error {
        bail!("Core RPC {method}: {error}");
    }
    serde_json::from_str(reply.result.as_deref().map_or("null", |value| value.get()))
        .with_context(|| format!("unexpected Core RPC {method} result"))
}

#[derive(Debug)]
pub(crate) struct ResponseTooLarge;
impl std::fmt::Display for ResponseTooLarge {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Core response exceeds 128 MiB")
    }
}
impl std::error::Error for ResponseTooLarge {}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChainInfo {
    pub chain: String,
    pub blocks: u32,
    pub bestblockhash: String,
    pub initialblockdownload: bool,
    pub pruned: bool,
    pub pruneheight: Option<u32>,
}

pub struct FetchedBlock {
    pub height: u32,
    pub hash: String,
    pub decoded: DecodedBlock,
    pub wire_bytes: u64,
}

/// The window slot stays occupied until the consumer finishes this block.
pub struct PrefetchedBlock {
    pub block: FetchedBlock,
    _slot: OwnedSemaphorePermit,
}

impl PrefetchedBlock {
    pub(crate) fn into_parts(self) -> (FetchedBlock, OwnedSemaphorePermit) {
        (self.block, self._slot)
    }
}

/// Download independently of the database writer, with ordered delivery and a
/// fixed window covering in-flight, queued and currently applied blocks.
pub struct BlockPrefetch {
    receiver: mpsc::Receiver<Result<PrefetchedBlock>>,
    worker: Option<JoinHandle<()>>,
}

impl BlockPrefetch {
    pub async fn next(&mut self) -> Result<Option<PrefetchedBlock>> {
        match self.receiver.recv().await {
            Some(result) => result.map(Some),
            None => {
                if let Some(worker) = self.worker.take() {
                    worker.await.context("block prefetch worker failed")?;
                }
                Ok(None)
            }
        }
    }
}

impl Drop for BlockPrefetch {
    fn drop(&mut self) {
        // Reorgs, shutdown and failed commits must discard the old branch's work.
        if let Some(worker) = &self.worker {
            worker.abort();
        }
    }
}

impl Core {
    pub fn new(args: &Args) -> Result<Self> {
        let url = Url::parse(&args.rpc_url()).context("invalid RPC_URL")?;
        ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.username().is_empty()
                && url.password().is_none(),
            "RPC_URL must be HTTP(S), without embedded credentials"
        );
        ensure!(
            url.query().is_none() && url.fragment().is_none(),
            "RPC_URL cannot contain a query or fragment"
        );
        let auth = if let Some(path) = &args.rpc_cookie_file {
            Auth::Cookie(path.clone())
        } else if let (Some(user), Some(password)) = (&args.rpc_user, &args.rpc_password) {
            Auth::Password(user.clone(), password.clone())
        } else {
            Auth::None
        };
        Ok(Self {
            client: Client::builder()
                .timeout(Duration::from_secs(if args.native_index() {
                    120
                } else {
                    30
                }))
                .connect_timeout(Duration::from_secs(10))
                .build()?,
            url,
            auth,
            transport: args.transport,
            ids: Arc::new(AtomicU64::new(1)),
            budget: Arc::new(Semaphore::new(64 * 1024)),
            rpc_budget: Arc::new(Semaphore::new(16 * 1024)),
            prevouts: Arc::new(Mutex::new(PrevoutCache::new(65_536))),
            prevout_mode: args.prevout_mode,
            prevout_batch_size: args.prevout_batch_size as usize,
            prevout_concurrency: args.prevout_concurrency as usize,
            block_prevout_support: Arc::new(AtomicU8::new(0)),
            received_bytes: Arc::new(AtomicU64::new(0)),
            network: args.network,
            chain: args.chain,
            stop_height: args.stop_height,
            native_reads: args.native_index(),
        })
    }

    fn authenticate(&self, request: RequestBuilder) -> Result<RequestBuilder> {
        match &self.auth {
            Auth::Password(user, password) => Ok(request.basic_auth(user, Some(password))),
            Auth::Cookie(path) => {
                let cookie =
                    std::fs::read_to_string(path).context("could not read RPC cookie file")?;
                let (user, password) = cookie
                    .trim()
                    .split_once(':')
                    .context("invalid RPC cookie")?;
                Ok(request.basic_auth(user, Some(password)))
            }
            Auth::None => Ok(request),
        }
    }

    async fn send(&self, request: RequestBuilder) -> Result<Response> {
        // Only Core reads are replayable. Engine writes use a different client and
        // retain their fail-stop/reconciliation behavior, as do unknown Core RPCs.
        let method = self
            .native_reads
            .then(|| core_read_method(&request))
            .flatten();
        let attempts = if method.is_some() { 3 } else { 1 };
        let mut original = Some(request);
        for attempt in 0..attempts {
            let next = if attempt + 1 == attempts {
                original.take().expect("last request")
            } else {
                original
                    .as_ref()
                    .and_then(RequestBuilder::try_clone)
                    .context("Core read request cannot be cloned")?
            };
            match self.authenticate(next)?.send().await {
                Ok(response) => return Ok(response),
                Err(error) => {
                    let timeout = error.is_timeout();
                    let connect = error.is_connect();
                    let transient = timeout || connect || error.is_request();
                    if attempt + 1 < attempts && transient {
                        let delay = attempt + 1;
                        log::warn!("Core read {} transport failure (timeout={timeout}, connect={connect}); retry {}/2 in {delay}s", method.expect("read retry"), attempt + 1);
                        tokio::time::sleep(Duration::from_secs(delay)).await;
                        continue;
                    }
                    return Err(anyhow::anyhow!(
                        "Core HTTP request failed (timeout={timeout}, connect={connect}): {}",
                        error.without_url()
                    ));
                }
            }
        }
        unreachable!("bounded Core attempts always return")
    }

    async fn body(
        &self,
        mut response: Response,
        budget: &Arc<Semaphore>,
        capacity: u32,
    ) -> Result<(Vec<u8>, OwnedSemaphorePermit)> {
        let length = response
            .content_length()
            .unwrap_or(MAX_RESPONSE_BYTES as u64);
        if length > MAX_RESPONSE_BYTES as u64 {
            return Err(ResponseTooLarge.into());
        }
        let permits = length.div_ceil(1024).clamp(1, capacity as u64) as u32;
        let permit = budget.clone().acquire_many_owned(permits).await?;
        let mut bytes = Vec::with_capacity(length.min(4 * 1024 * 1024) as usize);
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| anyhow::anyhow!("Core body failed: {}", error.without_url()))?
        {
            self.received_bytes
                .fetch_add(chunk.len() as u64, Ordering::Relaxed);
            if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(ResponseTooLarge.into());
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok((bytes, permit))
    }

    /// Received HTTP response bodies, including blocks, prevouts and control RPC.
    pub fn received_bytes(&self) -> u64 {
        self.received_bytes.load(Ordering::Relaxed)
    }

    pub fn prevout_concurrency(&self) -> usize {
        self.prevout_concurrency
    }

    pub async fn call<T: DeserializeOwned>(&self, method: &str, params: Value) -> Result<T> {
        let lookup = method == "getrawtransaction" || (method == "getblock" && params[1] == 3);
        if lookup {
            let mut cache = self.prevouts.lock().expect("prevout cache poisoned");
            cache.stats.http_requests += 1;
            cache.stats.rpc_requests += u64::from(method == "getrawtransaction");
            cache.stats.block_requests += u64::from(method == "getblock");
        }
        let id = self.ids.fetch_add(1, Ordering::Relaxed);
        let response = self
            .send(
                self.client
                    .post(self.url.clone())
                    .json(&json!({"jsonrpc":"1.0","id":id,"method":method,"params":params})),
            )
            .await?;
        ensure!(
            response.status().is_success(),
            "Core RPC {method}: HTTP {}",
            response.status()
        );
        let (bytes, _permit) = self.body(response, &self.rpc_budget, 16 * 1024).await?;
        if lookup {
            self.prevouts
                .lock()
                .expect("prevout cache poisoned")
                .stats
                .response_bytes += bytes.len() as u64;
        }
        decode_reply(
            serde_json::from_slice(&bytes).context("invalid Core RPC JSON")?,
            id,
            method,
        )
    }

    pub(crate) async fn call_many<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Vec<Value>,
    ) -> Result<Vec<T>> {
        ensure!(
            !params.is_empty() && params.len() <= 2048,
            "invalid Core RPC batch size"
        );
        if params.len() == 1 {
            return Ok(vec![
                self.call(method, params.into_iter().next().expect("one request"))
                    .await?,
            ]);
        }
        let ids: Vec<_> = (0..params.len())
            .map(|_| self.ids.fetch_add(1, Ordering::Relaxed))
            .collect();
        let requests: Vec<_> = ids
            .iter()
            .zip(params)
            .map(|(id, params)| json!({"jsonrpc":"1.0","id":id,"method":method,"params":params}))
            .collect();
        if method == "getrawtransaction" {
            let mut cache = self.prevouts.lock().expect("prevout cache poisoned");
            cache.stats.http_requests += 1;
            cache.stats.rpc_requests += ids.len() as u64;
        }
        let response = self
            .send(self.client.post(self.url.clone()).json(&requests))
            .await?;
        ensure!(
            response.status().is_success(),
            "Core RPC {method} batch: HTTP {}",
            response.status()
        );
        let (bytes, _permit) = self.body(response, &self.rpc_budget, 16 * 1024).await?;
        if method == "getrawtransaction" {
            self.prevouts
                .lock()
                .expect("prevout cache poisoned")
                .stats
                .response_bytes += bytes.len() as u64;
        }
        let replies: Vec<RpcReply> =
            serde_json::from_slice(&bytes).context("invalid Core batch JSON")?;
        let mut indexed = std::collections::BTreeMap::new();
        for reply in replies {
            ensure!(
                indexed.insert(reply.id, reply).is_none(),
                "duplicate Core batch response ID"
            );
        }
        ensure!(indexed.len() == ids.len(), "incomplete Core batch response");
        ids.into_iter()
            .map(|id| {
                decode_reply(
                    indexed
                        .remove(&id)
                        .context("unknown/missing Core batch response ID")?,
                    id,
                    method,
                )
            })
            .collect()
    }

    pub async fn info(&self) -> Result<ChainInfo> {
        self.call("getblockchaininfo", json!([])).await
    }
    pub async fn hash(&self, height: u32) -> Result<String> {
        self.call("getblockhash", json!([height])).await
    }

    pub async fn hashes(&self, start: u32, count: u32) -> Result<Vec<(u32, String)>> {
        ensure!(count > 0 && count <= 2048, "invalid block hash batch size");
        let mut ids = Vec::with_capacity(count as usize);
        let mut requests = Vec::with_capacity(count as usize);
        for offset in 0..count {
            let height = start.checked_add(offset).context("height overflow")?;
            let id = self.ids.fetch_add(1, Ordering::Relaxed);
            ids.push((height, id));
            requests
                .push(json!({"jsonrpc":"1.0","id":id,"method":"getblockhash","params":[height]}));
        }
        let response = self
            .send(self.client.post(self.url.clone()).json(&requests))
            .await?;
        ensure!(
            response.status().is_success(),
            "Core hash batch: HTTP {}",
            response.status()
        );
        let (bytes, _permit) = self.body(response, &self.rpc_budget, 16 * 1024).await?;
        let replies: Vec<Value> = serde_json::from_slice(&bytes)?;
        let mut results = std::collections::BTreeMap::new();
        for reply in replies {
            ensure!(
                reply["error"].is_null(),
                "Core hash batch: {}",
                reply["error"]
            );
            let id = reply["id"].as_u64().context("missing batch response ID")?;
            ensure!(
                results
                    .insert(
                        id,
                        reply["result"]
                            .as_str()
                            .context("missing block hash")?
                            .to_string()
                    )
                    .is_none(),
                "duplicate batch response ID"
            );
        }
        ensure!(results.len() == ids.len(), "incomplete Core hash batch");
        ids.into_iter()
            .map(|(height, id)| {
                Ok((
                    height,
                    results.remove(&id).context("Core hash batch ID mismatch")?,
                ))
            })
            .collect()
    }

    pub async fn initialize(&mut self) -> Result<ChainInfo> {
        let info = self.info().await?;
        ensure!(
            info.chain == self.network.core_name(),
            "Core network does not match configured network"
        );
        ensure!(
            self.hash(0).await? == self.chain.params(self.network).genesis(),
            "unexpected genesis block"
        );
        if self.transport == Transport::Auto {
            self.transport = if self.rest_available().await? {
                Transport::Rest
            } else {
                Transport::Rpc
            };
            log::info!("Selected {:?} block transport", self.transport);
        }
        Ok(info)
    }

    pub async fn rest_available(&self) -> Result<bool> {
        let url = self.url.join("rest/chaininfo.json")?;
        let response = self.send(self.client.get(url)).await?;
        Ok(response.status().is_success())
    }

    pub fn with_transport(&self, transport: Transport) -> Self {
        let mut core = self.clone();
        core.transport = transport;
        core
    }

    pub fn prefetch(&self, start: u32, end: u32, concurrency: usize) -> BlockPrefetch {
        let width = concurrency.clamp(1, 16);
        let (sender, receiver) = mpsc::channel(width);
        let core = self.clone();
        let worker = tokio::spawn(async move {
            let slots = Arc::new(Semaphore::new(width));
            let hashes_core = core.clone();
            let jobs = stream::try_unfold(
                (u64::from(start), VecDeque::new()),
                move |(mut next, mut jobs)| {
                    let core = hashes_core.clone();
                    async move {
                        if jobs.is_empty() {
                            if next > u64::from(end) {
                                return Ok::<_, anyhow::Error>(None);
                            }
                            let count = (u64::from(end) - next + 1).min(width as u64) as u32;
                            jobs.extend(core.hashes(next as u32, count).await?);
                            next += u64::from(count);
                        }
                        let job = jobs.pop_front().context("empty block hash batch")?;
                        Ok(Some((job, (next, jobs))))
                    }
                },
            );
            let fetched = jobs
                .map(|job| {
                    let core = core.clone();
                    let slots = slots.clone();
                    async move {
                        let slot = slots.acquire_owned().await?;
                        let (height, hash) = job?;
                        Ok(PrefetchedBlock {
                            block: core.fetch(height, hash).await?,
                            _slot: slot,
                        })
                    }
                })
                .buffered(width);
            tokio::pin!(fetched);
            while let Some(result) = fetched.next().await {
                let failed = result.is_err();
                if sender.send(result).await.is_err() || failed {
                    break;
                }
            }
        });
        BlockPrefetch {
            receiver,
            worker: Some(worker),
        }
    }

    pub async fn fetch(&self, height: u32, hash: String) -> Result<FetchedBlock> {
        if self.transport == Transport::RpcJson {
            return self.fetch_json(height, hash).await;
        }
        let (bytes, wire_bytes, permit, rpc_id) =
            if self.transport == Transport::Rest {
                let response = self
                    .send(
                        self.client
                            .get(self.url.join(&format!("rest/block/{hash}.bin"))?),
                    )
                    .await?;
                ensure!(
                    response.status().is_success(),
                    "Core REST block: HTTP {}",
                    response.status()
                );
                let (bytes, permit) = self.body(response, &self.budget, 64 * 1024).await?;
                let wire_bytes = bytes.len() as u64;
                (bytes, wire_bytes, permit, None)
            } else {
                let id = self.ids.fetch_add(1, Ordering::Relaxed);
                let response = self
                    .send(self.client.post(self.url.clone()).json(
                        &json!({"jsonrpc":"1.0","id":id,"method":"getblock","params":[hash,0]}),
                    ))
                    .await?;
                ensure!(
                    response.status().is_success(),
                    "Core RPC getblock: HTTP {}",
                    response.status()
                );
                let (bytes, permit) = self.body(response, &self.budget, 64 * 1024).await?;
                let wire_bytes = bytes.len() as u64;
                (bytes, wire_bytes, permit, Some(id))
            };
        let chain = self.chain;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let bytes = if let Some(id) = rpc_id {
                #[derive(Deserialize)]
                struct Reply {
                    id: u64,
                    result: Option<String>,
                    error: Option<Value>,
                }
                let reply: Reply = serde_json::from_slice(&bytes)?;
                ensure!(reply.id == id, "Core RPC response ID mismatch");
                if let Some(error) = reply.error {
                    bail!("Core RPC getblock: {error}");
                }
                hex::decode(reply.result.context("missing block hex")?)?
            } else {
                bytes
            };
            let decoded = decode_block_for_chain(&bytes, &hash, chain)
                .with_context(|| format!("decode block {height} ({hash})"))?;
            Ok(FetchedBlock {
                height,
                hash,
                decoded,
                wire_bytes,
            })
        })
        .await?
    }

    async fn fetch_json(&self, height: u32, hash: String) -> Result<FetchedBlock> {
        use bitcoin::{block, hashes::Hash, Block, BlockHash, CompactTarget, TxMerkleNode};
        let id = self.ids.fetch_add(1, Ordering::Relaxed);
        let response = self
            .send(
                self.client
                    .post(self.url.clone())
                    .json(&json!({"jsonrpc":"1.0","id":id,"method":"getblock","params":[hash,2]})),
            )
            .await?;
        ensure!(
            response.status().is_success(),
            "Core JSON getblock: HTTP {}",
            response.status()
        );
        let (bytes, permit) = self.body(response, &self.budget, 64 * 1024).await?;
        let chain = self.chain;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let wire_bytes = bytes.len() as u64;
            let reply: Value = serde_json::from_slice(&bytes)?;
            ensure!(reply["id"] == id, "Core RPC response ID mismatch");
            ensure!(
                reply["error"].is_null(),
                "Core JSON getblock: {}",
                reply["error"]
            );
            let value = &reply["result"];
            let header = block::Header {
                version: block::Version::from_consensus(
                    value["version"].as_i64().context("missing version")? as i32,
                ),
                prev_blockhash: value["previousblockhash"]
                    .as_str()
                    .map(str::parse)
                    .transpose()?
                    .unwrap_or(BlockHash::all_zeros()),
                merkle_root: value["merkleroot"]
                    .as_str()
                    .context("missing merkle root")?
                    .parse::<TxMerkleNode>()?,
                time: u32::try_from(value["time"].as_u64().context("missing time")?)?,
                bits: CompactTarget::from_consensus(u32::from_str_radix(
                    value["bits"].as_str().context("missing bits")?,
                    16,
                )?),
                nonce: u32::try_from(value["nonce"].as_u64().context("missing nonce")?)?,
            };
            ensure!(
                header.block_hash().to_string() == hash,
                "JSON block hash mismatch"
            );
            let mut transactions = Vec::new();
            for reference in value["tx"].as_array().context("missing transactions")? {
                let bytes = hex::decode(
                    reference["hex"]
                        .as_str()
                        .context("missing transaction hex")?,
                )?;
                let mut reader = std::io::Cursor::new(bytes.as_slice());
                let (transaction, _) =
                    crate::chain::decode_transaction_for_chain(&mut reader, chain)?;
                ensure!(
                    reader.position() == bytes.len() as u64,
                    "trailing JSON transaction bytes"
                );
                ensure!(
                    Some(transaction.compute_txid().to_string().as_str())
                        == reference["txid"].as_str(),
                    "JSON transaction ID mismatch"
                );
                transactions.push(transaction);
            }
            let block = Block {
                header,
                txdata: transactions,
            };
            ensure!(
                block.check_merkle_root(),
                "JSON transaction merkle root mismatch"
            );
            Ok(FetchedBlock {
                height,
                hash,
                decoded: DecodedBlock {
                    block,
                    omitted_bytes: 0,
                },
                wire_bytes,
            })
        })
        .await?
    }

    pub async fn wait_for_tip(&self) -> Result<()> {
        if let Err(error) = self.call::<Value>("waitfornewblock", json!([5000])).await {
            tokio::time::sleep(Duration::from_secs(5)).await;
            return Err(error);
        }
        Ok(())
    }
}
