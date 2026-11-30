//! Opt-in OPI hash reporting. Never imports state or writes index metadata.
use crate::{event_hash::BlockHashes, indexer::RuntimeStatus, store::Store};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
    time::Duration,
};
use tokio::sync::watch;

pub struct Reporter {
    client: reqwest::Client,
    url: String,
    name: String,
    sent: BTreeMap<String, Value>,
}

impl Reporter {
    pub fn new(url: &str, name: &str) -> Result<Self> {
        Ok(Self {
            client: reqwest::Client::builder()
                .user_agent(concat!("ord-metaprotocols/", env!("CARGO_PKG_VERSION")))
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            url: url.into(),
            name: name.into(),
            sent: BTreeMap::new(),
        })
    }

    pub async fn run(
        mut self,
        store: Arc<Store>,
        runtime: Arc<RwLock<RuntimeStatus>>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        log::info!("OPI hash reporting enabled for native Bitcoin mainnet");
        let mut timer = tokio::time::interval(Duration::from_secs(30));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            if *shutdown.borrow() {
                return;
            }
            tokio::select! {
                _ = shutdown.changed() => return,
                _ = timer.tick() => {}
            }
            tokio::select! {
                _ = shutdown.changed() => return,
                result = self.report_once(store.clone(), runtime.clone()) => {
                    if let Err(error) = result {
                        // Do not log URLs, server response bodies or private RPC configuration.
                        log::warn!("OPI reporting deferred: {error:#}");
                    }
                }
            }
        }
    }

    /// Failed submissions retry on the next tick; accepted reports are deduplicated
    /// by their full contents, so a replacement block at the same height is sent.
    pub async fn report_once(
        &mut self,
        store: Arc<Store>,
        runtime: Arc<RwLock<RuntimeStatus>>,
    ) -> Result<usize> {
        let tip = {
            let runtime = runtime
                .read()
                .map_err(|_| anyhow::anyhow!("runtime status unavailable"))?;
            if runtime.phase != "tip" || !runtime.source_online || runtime.last_error.is_some() {
                return Ok(0);
            }
            runtime.source_tip
        };
        let Some(tip) = tip else {
            return Ok(0);
        };
        let name = self.name.clone();
        let reports = tokio::task::spawn_blocking(move || payloads(&store, &name, tip)).await??;
        let mut submitted = 0;
        let mut failure = None;
        for report in reports {
            let kind = report["type"]
                .as_str()
                .context("report type unavailable")?
                .to_owned();
            if self.sent.get(&kind) == Some(&report) {
                continue;
            }
            let response = self
                .client
                .post(&self.url)
                .header(
                    reqwest::header::USER_AGENT,
                    report["version"]
                        .as_str()
                        .context("report client identifier unavailable")?,
                )
                .json(&report)
                .send()
                .await;
            match response {
                Ok(response) if response.status() == reqwest::StatusCode::OK => {
                    log::info!(
                        "OPI accepted {kind} hash report at {}",
                        report["block_height"]
                    );
                    self.sent.insert(kind, report);
                    submitted += 1;
                }
                Ok(response) => {
                    failure = Some(anyhow::anyhow!(
                        "{kind} endpoint returned HTTP {}",
                        response.status().as_u16()
                    ))
                }
                Err(_) => {
                    failure = Some(anyhow::anyhow!(
                        "{kind} endpoint request failed or timed out"
                    ))
                }
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(submitted),
        }
    }
}

fn payloads(store: &Store, name: &str, height: u32) -> Result<Vec<Value>> {
    ensure!(
        store.manifest.chain == crate::config::Chain::Bitcoin
            && store.manifest.network == crate::config::Network::Mainnet
            && store
                .manifest
                .plugin_setup
                .iter()
                .any(|p| p.id == "brc20" && p.parameters.contains("brc20-native-repair-v1"))
            && store
                .manifest
                .plugin_setup
                .iter()
                .any(|p| p.id == "bns" && p.parameters.contains("sns-native-repair-v1")),
        "reporting requires the native Bitcoin manifest"
    );
    let mut reports = Vec::new();
    for (plugin, kind, compatibility_version) in [
        ("brc20", "brc20", 7),
        ("bns", "sns", 5),
        ("bitmaps", "bitmap", 4),
    ] {
        let (_, report) = store.protocol_read(plugin, |view, checkpoint| {
            let Some(checkpoint) = checkpoint.filter(|c| c.height == height) else { return Ok(Value::Null); };
            let bytes = view.get(format!("hash/{height:010}").as_bytes())?.context("committed event hashes unavailable")?;
            let hash: BlockHashes = serde_json::from_slice(&bytes)?;
            ensure!(hash.block_height == height && hash.block_hash == checkpoint.hash, "event hash checkpoint differs");
            let mut report = json!({
                "name": name, "type": kind, "node_type": "full_node", "network_type": "mainnet",
                "version": format!("ord-metaprotocols-{kind} v{}", env!("CARGO_PKG_VERSION")),
                // OPI wire compatibility versions; not the local redb schema version.
                "db_version": compatibility_version,
                "block_height": height, "block_hash": checkpoint.hash,
                "block_event_hash": hash.block_event_hash, "cumulative_event_hash": hash.cumulative_event_hash,
            });
            if plugin == "brc20" {
                let traces = view.get(format!("trace/{height:010}").as_bytes())?
                    .map(|v| serde_json::from_slice::<Value>(&v)).transpose()?;
                ensure!(height < 912690 || traces.is_some(), "committed execution traces unavailable");
                report["event_hash_version"] = json!(3);
                report["block_time"] = json!(checkpoint.timestamp);
                for field in ["block_trace_hash", "cumulative_trace_hash"] {
                    report[field] = match &traces {
                        Some(traces) => json!(traces[field].as_str().context("execution trace hash unavailable")?),
                        None => json!(""),
                    };
                }
            }
            Ok(report)
        })?;
        if report.is_null() {
            return Ok(Vec::new());
        }
        // Each report is a consistent snapshot; avoid sending a mixed branch batch.
        if reports
            .first()
            .is_some_and(|first: &Value| first["block_hash"] != report["block_hash"])
        {
            return Ok(Vec::new());
        }
        reports.push(report);
    }
    Ok(reports)
}
