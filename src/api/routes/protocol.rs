//! Read-only protocol API, shared by chain-specific plugin instances.
use crate::{
    api::{AppState, HASH_JOBS},
    plugins::PluginKind,
    state_hash::HashView,
};
use anyhow::{ensure, Context, Result};
use axum::{
    extract::{OriginalUri, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde_json::{json, Value};
use std::collections::HashMap;

pub(super) fn routes(actions: &[&str]) -> Router<AppState> {
    let mut router = Router::new();
    for action in actions {
        router = router.route(&format!("/v1/{{plugin}}/{action}"), get(request));
    }
    router
}
pub(super) fn failure(code: StatusCode, error: impl ToString) -> Response {
    let error = error.to_string();
    let error = error.strip_prefix("bad request: ").unwrap_or(&error);
    (
        code,
        [(
            axum::http::header::CONTENT_TYPE,
            "application/json; charset=utf-8",
        )],
        Json(json!({"error":error.to_string(),"result":null})),
    )
        .into_response()
}

pub(super) fn text_response(text: String) -> Response {
    (
        [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        text,
    )
        .into_response()
}

pub(super) fn json_response(value: Value) -> Response {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "application/json; charset=utf-8",
        )],
        Json(value),
    )
        .into_response()
}

async fn request(
    State(state): State<AppState>,
    Path(alias): Path<String>,
    OriginalUri(uri): OriginalUri,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err(error) = crate::api::index_ready(&state) {
        return failure(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("indexer unavailable: {}", error.into_response().status()),
        );
    }
    let plugin = plugin_alias(&state, alias);
    let Some(implementation) = state.registry.plugin(&plugin) else {
        return failure(StatusCode::NOT_FOUND, "plugin is disabled");
    };
    if !implementation.standard() {
        return failure(
            StatusCode::CONFLICT,
            "Standard protocol rules are not enabled; replay with --protocol-profile standard",
        );
    }
    let kind = implementation.kind();
    let native_brc20 = implementation.engine().is_some();
    let action = uri.path().rsplit('/').next().unwrap_or("").to_string();
    let needs = match action.as_str() {
        "get_hash_of_all_current_balances"
        | "get_current_balance_of_wallet"
        | "balance_on_block"
        | "activity_on_block"
        | "event"
        | "holders"
        | "get_valid_tx_notes_of_wallet"
        | "get_valid_tx_notes_of_ticker"
        | "extras_block_height"
        | "db_version"
        | "event_hash_version" => Some(PluginKind::Tokens),
        "get_hash_of_all_bitmaps" | "get_inscription_id_of_bitmap" => Some(PluginKind::Maps),
        "get_hash_of_all_registered_names"
        | "get_info_of_sns"
        | "get_inscriptions_of_domain"
        | "get_registered_namespaces" => Some(PluginKind::Names),
        _ => None,
    };
    if needs.is_some_and(|k| k != kind) {
        return failure(
            StatusCode::NOT_FOUND,
            "endpoint is unavailable for this plugin",
        );
    }
    if action == "by_inscription" && kind == PluginKind::Tokens {
        return failure(
            StatusCode::NOT_FOUND,
            "endpoint is unavailable for this plugin",
        );
    }
    let permit = match HASH_JOBS.try_acquire() {
        Ok(p) => p,
        Err(_) => {
            return failure(
                StatusCode::TOO_MANY_REQUESTS,
                "a snapshot query is running; retry later",
            )
        }
    };
    let result = tokio::task::spawn_blocking(move || -> Result<Response> {
        let _permit = permit;
        if action == "db_version" {
            // This adapter advertises the OPI wire schema it implements. The
            // embedded storage version remains available in /v1/status.
            if native_brc20 {
                return Ok(text_response("7".into()));
            }
            return Ok(failure(
                StatusCode::NOT_IMPLEMENTED,
                "OPI database version is not declared for this profile",
            ));
        }
        if action == "by_inscription" {
            let id = query
                .get("inscription_id")
                .filter(|id| !id.is_empty() && id.len() <= 128 && !id.contains('\0'))
                .context("bad request: inscription_id must contain 1..128 bytes")?;
            let value = super::inscriptions::lookup(&state, &plugin, kind, id)?;
            if value.is_null() {
                return Ok(failure(
                    StatusCode::NOT_FOUND,
                    if kind == PluginKind::Maps {
                        "bitmap not found"
                    } else {
                        "sns name not found"
                    },
                ));
            }
            return Ok(json_response(json!({"error":null,"result":value})));
        }
        let (_, value) = state.store.protocol_read(&plugin, |view, tip| {
            let tip = tip.context("bad request: no indexed blocks")?;
            let request = ProtocolQuery {
                view,
                tip,
                query: &query,
                state: &state,
                action: &action,
                kind,
                native_brc20,
            };
            match action.as_str() {
                "block_height"
                | "extras_block_height"
                | "event_hash_version"
                | "get_hash_of_all_activity"
                | "get_hash_of_all_current_balances"
                | "get_hash_of_all_bitmaps"
                | "get_hash_of_all_registered_names" => super::hashes::query(&request),
                "get_info_of_sns" | "get_inscriptions_of_domain" | "get_registered_namespaces" => {
                    super::sns::query(&request)
                }
                "get_inscription_id_of_bitmap" => super::bitmap::query(&request),
                _ => super::tokens::protocol_query(&request),
            }
        })?;
        if matches!(
            action.as_str(),
            "block_height" | "extras_block_height" | "event_hash_version"
        ) {
            Ok(text_response(value.to_string()))
        } else {
            Ok(json_response(json!({"error":null,"result":value})))
        }
    })
    .await;
    match result {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            let message = format!("{error:#}");
            let code = if message.starts_with("bad request:") {
                StatusCode::BAD_REQUEST
            } else if message.starts_with("checkpoint changed") {
                StatusCode::CONFLICT
            } else if message == "response too large" {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            failure(
                code,
                message.strip_prefix("bad request: ").unwrap_or(&message),
            )
        }
        Err(error) => failure(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}
pub(super) fn read(view: &dyn HashView, key: &str) -> Result<Option<Value>> {
    view.get(key.as_bytes())?
        .map(|b| Ok(serde_json::from_slice(&b)?))
        .transpose()
}
pub(super) fn rows(view: &dyn HashView, prefix: &[u8]) -> Result<Vec<Value>> {
    let mut rows = Vec::new();
    view.scan(prefix, &mut |_, bytes| {
        ensure!(rows.len() < 10_000, "response too large");
        rows.push(serde_json::from_slice(bytes)?);
        Ok(())
    })?;
    Ok(rows)
}

pub(super) struct ProtocolQuery<'a> {
    pub view: &'a dyn HashView,
    pub tip: &'a crate::types::BlockRef,
    pub query: &'a HashMap<String, String>,
    pub state: &'a AppState,
    pub action: &'a str,
    pub kind: PluginKind,
    pub native_brc20: bool,
}
impl ProtocolQuery<'_> {
    pub fn required(&self, key: &str) -> Result<&str> {
        self.query
            .get(key)
            .map(String::as_str)
            .with_context(|| format!("bad request: {key} is required"))
    }
    pub fn height(&self) -> Result<u32> {
        self.required("block_height")?
            .parse()
            .context("bad request: invalid block_height")
    }
    pub fn normalize(&self, value: &str) -> String {
        if self.native_brc20 {
            crate::plugins::brc20::unicode::lowercase(value)
        } else {
            crate::plugins::classic_unicode::lowercase(value)
        }
    }
    pub fn version(&self) -> String {
        format!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
    }
}
pub(super) fn plugin_alias(state: &AppState, alias: String) -> String {
    match alias.as_str() {
        "bitmap" if state.registry.chain() == crate::config::Chain::Bitcoin => "bitmaps".into(),
        "sns" if state.registry.chain() == crate::config::Chain::Bitcoin => "bns".into(),
        "ltc-names" => "ltc_names".into(),
        _ => alias,
    }
}
