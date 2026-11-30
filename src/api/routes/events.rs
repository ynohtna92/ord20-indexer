use super::*;

pub(super) async fn request(
    State(state): State<AppState>,
    Path(plugin): Path<String>,
    Query(query): Query<crate::activity::ActivityQuery>,
) -> Result<Json<Value>, ApiError> {
    let plugin = match plugin.as_str() {
        "ltc-names" => "ltc_names".to_owned(),
        "sns" if state.registry.chain() == crate::config::Chain::Bitcoin => "bns".to_owned(),
        "bitmap" if state.registry.chain() == crate::config::Chain::Bitcoin => "bitmaps".to_owned(),
        _ => plugin,
    };
    ready(&state, &plugin)?;
    static JOBS: Semaphore = Semaphore::const_new(4);
    let permit = JOBS.try_acquire().map_err(|_| {
        ApiError(
            StatusCode::TOO_MANY_REQUESTS,
            "activity queries are busy; retry later".into(),
        )
    })?;
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        state.store.address_activity(&plugin, query)
    })
    .await
    .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))??;
    Ok(Json(result))
}
