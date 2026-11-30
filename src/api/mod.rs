mod routes;

use crate::{
    indexer::SharedRuntime,
    plugins::{names::normalize_suffix, PluginKind, Registry},
    store::{Snapshot, Store},
};
use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json, Router,
};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::Semaphore;
pub(crate) static HASH_JOBS: Semaphore = Semaphore::const_new(1);

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<Store>,
    pub registry: Arc<Registry>,
    pub runtime: SharedRuntime,
}

pub(crate) struct ApiError(StatusCode, String);
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error":self.1}))).into_response()
    }
}
impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        let text = format!("{error:#}");
        let code = if text.starts_with("cursor expired") || text.starts_with("checkpoint changed") {
            StatusCode::CONFLICT
        } else if text.starts_with("activity response") {
            StatusCode::PAYLOAD_TOO_LARGE
        } else if text.starts_with("query capacity") {
            StatusCode::TOO_MANY_REQUESTS
        } else if text.starts_with("activity index") {
            StatusCode::SERVICE_UNAVAILABLE
        } else if text.contains("cursor")
            || text.starts_with("limit must")
            || text.starts_with("bad request:")
        {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };
        Self(code, text)
    }
}

pub fn router(state: AppState) -> Router {
    routes::router().with_state(state)
}

fn ready(state: &AppState, plugin: &str) -> Result<(), ApiError> {
    if !state.registry.info().iter().any(|info| info.id == plugin) {
        return Err(ApiError(StatusCode::NOT_FOUND, "plugin is disabled".into()));
    }
    index_ready(state)
}

pub(crate) fn index_ready(state: &AppState) -> Result<(), ApiError> {
    let runtime = state.runtime.read().map_err(|_| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "runtime status unavailable".into(),
        )
    })?;
    // Derived activity preparation does not alter the committed protocol state.
    // The activity endpoint separately rejects incomplete audit indexes.
    if !matches!(
        runtime.phase.as_str(),
        "tip" | "indexing" | "backfilling-activity"
    ) {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("indexer is {}", runtime.phase),
        ));
    }
    Ok(())
}

fn lookup(state: &AppState, key: String) -> Result<Json<Snapshot>, ApiError> {
    let snapshot = state.store.query_snapshot(key.as_bytes())?;
    if snapshot.data.is_null() {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            "record not found at the indexed tip".into(),
        ));
    }
    Ok(Json(snapshot))
}
