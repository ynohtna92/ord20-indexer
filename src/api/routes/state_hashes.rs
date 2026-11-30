use super::*;

pub(super) async fn plugin_state_hash(
    state: State<AppState>,
    Path(plugin): Path<String>,
    Query(mut query): Query<HashQuery>,
) -> Result<Json<crate::state_hash::HashReport>, ApiError> {
    query.plugin = Some(if plugin == "ltc-names" {
        "ltc_names".into()
    } else {
        plugin
    });
    state_hashes(state, Query(query)).await
}

pub(super) async fn state_hashes(
    State(state): State<AppState>,
    Query(query): Query<HashQuery>,
) -> Result<Json<crate::state_hash::HashReport>, ApiError> {
    if let Some(id) = &query.plugin {
        ready(&state, id)?;
    } else {
        index_ready(&state)?;
    }
    let permit = HASH_JOBS.try_acquire().map_err(|_| {
        ApiError(
            StatusCode::TOO_MANY_REQUESTS,
            "a state hash scan is already running; retry later".into(),
        )
    })?;
    let report = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        state.store.state_hashes(
            &state.registry,
            query.plugin.as_deref(),
            query.height,
            query.block_hash.as_deref(),
        )
    })
    .await
    .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))??;
    Ok(Json(report))
}
