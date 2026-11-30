//! Token statistics, unspent transfers and transaction lookups.
use crate::activity::tokens::TokenQuery;
use crate::api::{ApiError, AppState};
use axum::{
    extract::{Path, Query, State as HttpState},
    routing::get,
    Json, Router,
};
use serde_json::Value;
use std::sync::OnceLock;
use tokio::sync::Semaphore;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/{plugin}/ticker/statistics", get(statistics))
        .route("/v1/{plugin}/tickers/statistics", get(tickers))
        .route("/v1/{plugin}/address/transfers", get(transfers))
        .route("/v1/{plugin}/inscription/transaction", get(transaction))
}
async fn statistics(
    HttpState(state): HttpState<AppState>,
    Path(plugin): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Result<Json<Value>, ApiError> {
    query(state, plugin, "token".into(), q).await
}
async fn tickers(
    HttpState(state): HttpState<AppState>,
    Path(plugin): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Result<Json<Value>, ApiError> {
    query(state, plugin, "tokens".into(), q).await
}
async fn transfers(
    HttpState(state): HttpState<AppState>,
    Path(plugin): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Result<Json<Value>, ApiError> {
    query(state, plugin, "notes".into(), q).await
}
async fn transaction(
    HttpState(state): HttpState<AppState>,
    Path(plugin): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Result<Json<Value>, ApiError> {
    query(state, plugin, "transaction".into(), q).await
}
async fn query(
    state: AppState,
    plugin: String,
    kind: String,
    query: TokenQuery,
) -> Result<Json<Value>, ApiError> {
    if state
        .registry
        .plugin(&plugin)
        .is_none_or(|p| p.kind() != crate::plugins::PluginKind::Tokens)
    {
        return Err(ApiError(
            axum::http::StatusCode::NOT_FOUND,
            "token plugin is disabled".into(),
        ));
    }
    crate::api::index_ready(&state)?;
    static JOBS: OnceLock<std::sync::Arc<Semaphore>> = OnceLock::new();
    let permit = JOBS
        .get_or_init(|| std::sync::Arc::new(Semaphore::new(4)))
        .clone()
        .try_acquire_owned()
        .map_err(|_| anyhow::anyhow!("query capacity exceeded"))?;
    let value = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        state.store.token_query(&plugin, &kind, query)
    })
    .await
    .map_err(|e| anyhow::anyhow!("{e}"))??;
    Ok(Json(value))
}
