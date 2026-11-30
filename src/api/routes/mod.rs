//! HTTP resources. Protocol adapters and application extensions keep distinct contracts.
mod bitmap;
mod claims;
mod events;
mod hashes;
mod inscriptions;
mod metadata;
mod protocol;
mod search;
mod sns;
mod state_hashes;
mod status;
mod token_queries;
mod tokens;

use super::*;
use crate::progress::ProgressState;
use axum::{
    extract::{Path, Query, State},
    routing::get,
};
use serde::Deserialize;

#[derive(Default, Deserialize)]
struct HashQuery {
    plugin: Option<String>,
    height: Option<u32>,
    block_hash: Option<String>,
}
pub(super) fn router() -> Router<AppState> {
    Router::new()
        .merge(hashes::routes())
        .merge(bitmap::routes())
        .merge(metadata::routes())
        .route("/v1/{plugin}/search", get(search::request))
        .merge(token_queries::routes())
        .merge(tokens::routes())
        .merge(sns::routes())
        .route("/v1/status", get(status::status))
        .route("/v1/plugins", get(status::plugins))
        .route("/v1/state-hashes", get(state_hashes::state_hashes))
        .route(
            "/v1/{plugin}/state-hash",
            get(state_hashes::plugin_state_hash),
        )
        .route("/v1/{plugin}/{key}", get(claims::claim))
        .route("/v1/{plugin}/events", get(events::request))
}
