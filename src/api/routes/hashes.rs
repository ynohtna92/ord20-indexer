use super::protocol::ProtocolQuery;
use crate::plugins::PluginKind;
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};

pub(super) fn query(request: &ProtocolQuery<'_>) -> Result<Value> {
    match request.action {
        "block_height" | "extras_block_height" => Ok(json!(request.tip.height)),

        "event_hash_version" => Ok(json!(3)),

        "get_hash_of_all_activity" => {
            let h = request.height()?;
            ensure!(
                h <= request.tip.height,
                "bad request: block not indexed yet"
            );
            let bytes = request
                .view
                .get(format!("hash/{h:010}").as_bytes())?
                .context("bad request: block hash history unavailable")?;
            let hash: crate::event_hash::BlockHashes = serde_json::from_slice(&bytes)?;
            if let Some(expected) = request.query.get("block_hash") {
                ensure!(
                    expected == &hash.block_hash,
                    "checkpoint changed; block hash differs"
                );
            }
            let mut result = json!({"block_height":request.required("block_height")?,"block_event_hash":hash.block_event_hash,"cumulative_event_hash":hash.cumulative_event_hash,"indexer_version":request.version()});
            if request.kind == PluginKind::Tokens {
                let traces = request
                    .view
                    .get(format!("trace/{h:010}").as_bytes())?
                    .map(|bytes| serde_json::from_slice::<Value>(&bytes))
                    .transpose()?;
                result["block_trace_hash"] = traces
                    .as_ref()
                    .map(|v| v["block_trace_hash"].clone())
                    .unwrap_or(json!(""));
                result["cumulative_trace_hash"] = traces
                    .as_ref()
                    .map(|v| v["cumulative_trace_hash"].clone())
                    .unwrap_or(json!(""));
            }
            Ok(result)
        }

        "get_hash_of_all_current_balances"
        | "get_hash_of_all_bitmaps"
        | "get_hash_of_all_registered_names" => {
            if let Some(h) = request.query.get("block_height") {
                ensure!(
                    h.parse::<u32>().ok() == Some(request.tip.height),
                    "checkpoint changed; current-state hash is available only at the indexed tip"
                );
            }
            if let Some(h) = request.query.get("block_hash") {
                ensure!(
                    h == &request.tip.hash,
                    "checkpoint changed; block hash differs"
                );
            }
            let mut stream = crate::event_hash::Stream::default();
            request.view.scan(b"ledger/", &mut |_, bytes| {
                let row: String = serde_json::from_slice(bytes)?;
                if !row.is_empty() {
                    stream.push(row.as_bytes());
                }
                Ok(())
            })?;
            let key = match request.kind {
                PluginKind::Tokens => "current_balances_hash",
                PluginKind::Maps => "current_bitmaps_hash",
                _ => "current_sns_names_hash",
            };
            let mut result =
                json!({"block_height":request.tip.height,"indexer_version":request.version()});
            result[key] = json!(stream.finish());
            Ok(result)
        }

        _ => bail!("bad request: unknown endpoint"),
    }
}

pub(super) fn routes() -> axum::Router<crate::api::AppState> {
    super::protocol::routes(&[
        "block_height",
        "get_hash_of_all_activity",
        "get_hash_of_all_current_balances",
        "get_hash_of_all_bitmaps",
        "get_hash_of_all_registered_names",
        "by_inscription",
    ])
}
