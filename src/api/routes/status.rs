use super::*;

pub(super) async fn status(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let status = state.store.status()?;
    let runtime = state
        .runtime
        .read()
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "runtime status unavailable".into(),
            )
        })?
        .clone();
    let lag = runtime.source_tip.map(|tip| {
        status
            .indexed_tip
            .as_ref()
            .map(|indexed| tip.saturating_sub(indexed.height))
            .unwrap_or_else(|| {
                tip.checked_sub(status.manifest.start_height)
                    .map(|distance| distance.saturating_add(1))
                    .unwrap_or(0)
            })
    });
    let mut progress = runtime.progress.snapshot(ProgressState {
        start_height: status.manifest.start_height,
        indexed_height: status.indexed_tip.as_ref().map(|tip| tip.height),
        indexed_block_timestamp: status.indexed_block_timestamp,
        source_tip: runtime.source_tip,
        phase: &runtime.phase,
        source_online: runtime.source_online,
    });
    progress.initial_sync = status.initial_sync.clone();
    Ok(Json(
        json!({"app":env!("CARGO_PKG_NAME"),"version":env!("CARGO_PKG_VERSION"),"chain":status.manifest.chain,"anchor":status.anchor,"anchor_kind":status.anchor_kind,"indexed_block_timestamp":status.indexed_block_timestamp,"indexed_block_time":status.indexed_block_time,"index":status,"runtime":runtime,"lag_blocks":lag,"progress":progress}),
    ))
}

pub(super) async fn plugins(State(state): State<AppState>) -> Json<Value> {
    let plugins:Vec<_>=state.registry.iter().map(|p|json!({"id":p.info().id,"version":p.info().version,"chain":p.chain(),"kind":p.kind(),"parameters":p.parameters()})).collect();
    Json(json!({"plugins":plugins}))
}
