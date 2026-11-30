//! OPI's batched inscription lookups, using one committed snapshot per request.
use super::protocol::{failure, read, rows};
use crate::{
    api::{AppState, HASH_JOBS},
    plugins::PluginKind,
    state_hash::HashView,
};
use anyhow::{Context, Result};
use axum::{
    body::Bytes,
    extract::{rejection::BytesRejection, Path, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{json, Value};
use std::collections::HashMap;

fn inscription_ids(body: &[u8]) -> Result<Vec<String>> {
    let shape = || {
        anyhow::anyhow!(
            "the body must be JSON {{\"inscription_ids\":[...]}} with 1 to 500 inscription ids"
        )
    };
    let value: Value = serde_json::from_slice(body).map_err(|_| shape())?;
    let list = value
        .get("inscription_ids")
        .and_then(Value::as_array)
        .filter(|list| (1..=500).contains(&list.len()))
        .ok_or_else(shape)?;
    list.iter().enumerate().map(|(i,item)| {
        let parse = || {
            let text = item.as_str()?;
            let txid = text.get(..64)?;
            let index = text.get(64..)?.strip_prefix('i')?;
            if !txid.bytes().all(|c| c.is_ascii_hexdigit()) || index.is_empty()
                || index.len() > 10 || !index.bytes().all(|c| c.is_ascii_digit()) { return None; }
            let index = index.parse::<u32>().ok()?;
            Some(format!("{}i{index}", txid.to_ascii_lowercase()))
        };
        parse().with_context(||format!("inscription_ids[{i}] must be an inscription id <txid>i<index> (64 hex digits, `i` and a 32-bit index)"))
    }).collect()
}

pub(super) fn name(view: &dyn HashView, id: &str) -> Result<Value> {
    let Some(key) = read(view, &format!("asset/{id}"))? else {
        return Ok(Value::Null);
    };
    let record = read(view, key.as_str().context("invalid inscription lookup")?)?
        .context("missing inscription registration")?;
    let name = record["name"]
        .as_str()
        .context("invalid name registration")?;
    Ok(
        json!({"inscription_id":id, "inscription_number":record["inscription"]["number"],
        "name":name, "namespace":name.split_once('.').context("invalid name registration")?.1,
        "block_height":record["inscription"]["height"]}),
    )
}

pub(super) async fn names(
    State(state): State<AppState>,
    Path(alias): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    request(state, alias, body, PluginKind::Names).await
}
pub(super) async fn events(
    State(state): State<AppState>,
    Path(alias): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    request(state, alias, body, PluginKind::Tokens).await
}

async fn request(
    state: AppState,
    alias: String,
    body: Result<Bytes, BytesRejection>,
    kind: PluginKind,
) -> Response {
    let ids = match body {
        Ok(body) => match inscription_ids(&body) {
            Ok(ids) => ids,
            Err(error) => return failure(StatusCode::BAD_REQUEST, error),
        },
        Err(error) => return failure(error.status(), error.body_text()),
    };
    let plugin = super::protocol::plugin_alias(&state, alias);
    let Some(implementation) = state.registry.plugin(&plugin) else {
        return failure(StatusCode::NOT_FOUND, "plugin is disabled");
    };
    if implementation.kind() != kind {
        return failure(
            StatusCode::NOT_FOUND,
            "endpoint is unavailable for this plugin",
        );
    }
    if !implementation.standard() {
        return failure(
            StatusCode::CONFLICT,
            "Standard protocol rules are not enabled; replay with --protocol-profile standard",
        );
    }
    if let Err(error) = crate::api::index_ready(&state) {
        return failure(error.0, error.1);
    }
    let permit = match HASH_JOBS.try_acquire() {
        Ok(permit) => permit,
        Err(_) => {
            return failure(
                StatusCode::TOO_MANY_REQUESTS,
                "a snapshot query is running; retry later",
            )
        }
    };
    let result = tokio::task::spawn_blocking(move || -> Result<Response> {
        let _permit = permit;
        // Resolve each distinct id once, then reproduce the caller's order and duplicates.
        let mut by_id = HashMap::new();
        let (tip, _) = if kind == PluginKind::Names {
            state.store.plugin_read(&plugin, |view, _| {
                for id in &ids {
                    if !by_id.contains_key(id) {
                        by_id.insert(id.clone(), name(view, id)?);
                    }
                }
                Ok(Value::Null)
            })?
        } else {
            state.store.protocol_read(&plugin, |view, _| {
                let mut count = 0;
                for id in &ids {
                    if !by_id.contains_key(id) {
                        let events = rows(view, format!("event/{id}/").as_bytes())?;
                        count += events.len();
                        anyhow::ensure!(count <= 10_000, "response too large");
                        by_id.insert(id.clone(), json!(events));
                    }
                }
                Ok(Value::Null)
            })?
        };
        if kind == PluginKind::Tokens {
            let expanded: usize = ids
                .iter()
                .map(|id| by_id[id].as_array().map_or(0, Vec::len))
                .sum();
            anyhow::ensure!(expanded <= 10_000, "response too large");
        }
        let entries: Vec<_> = ids
            .into_iter()
            .map(|id| {
                let value = by_id.get(&id).expect("requested id resolved");
                if kind == PluginKind::Names {
                    json!({"inscription_id":id,"name":value})
                } else {
                    json!({"inscription_id":id,"events":value})
                }
            })
            .collect();
        let field = if kind == PluginKind::Names {
            "names"
        } else {
            "inscriptions"
        };
        let mut result = json!({"block_height":tip.map(|tip|tip.height)});
        result[field] = json!(entries);
        Ok(super::protocol::json_response(
            json!({"error":null,"result":result}),
        ))
    })
    .await;
    match result {
        Ok(Ok(response)) => response,
        Ok(Err(error)) if error.to_string() == "response too large" => {
            failure(StatusCode::PAYLOAD_TOO_LARGE, error)
        }
        Ok(Err(error)) => failure(StatusCode::INTERNAL_SERVER_ERROR, error),
        Err(error) => failure(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

pub(super) fn lookup(state: &AppState, plugin: &str, kind: PluginKind, id: &str) -> Result<Value> {
    let (_, value) = state.store.plugin_read(plugin, |view, _| {
                let Some(key) = read(view, &format!("asset/{id}"))? else { return Ok(Value::Null); };
                let key = key.as_str().context("invalid inscription lookup")?;
                let record = read(view, key)?.context("missing inscription registration")?;
                let inscription = &record["inscription"];
                anyhow::ensure!(inscription["id"] == id, "inscription registration differs");
                let mut value = json!({"inscription_id":id,"inscription_number":inscription["number"],"block_height":inscription["height"]});
                if kind == PluginKind::Maps {
                    let number = if state.registry.chain() == crate::config::Chain::Litecoin { "litemap_number" } else { "bitmap_number" };
                    value[number] = record["claimed_height"].clone();
                } else {
                    let name = record["name"].as_str().context("invalid name registration")?;
                    value["name"] = json!(name);
                    value["namespace"] = json!(name.split_once('.').context("invalid name registration")?.1);
                }
                Ok(value)
            })?;
    Ok(value)
}
