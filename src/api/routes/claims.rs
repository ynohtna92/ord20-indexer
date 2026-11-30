use super::*;

pub(super) async fn claim(
    State(state): State<AppState>,
    Path((plugin, key)): Path<(String, String)>,
) -> Result<Json<Snapshot>, ApiError> {
    let plugin = if plugin == "ltc-names" {
        "ltc_names"
    } else {
        &plugin
    };
    ready(&state, plugin)?;
    let implementation = state.registry.plugin(plugin).expect("enabled plugin");
    match implementation.kind() {
        PluginKind::Names => {
            let parameters = implementation.parameters();
            let suffix = parameters["suffix"].as_str().ok_or_else(|| {
                ApiError(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "name plugin has no namespace".into(),
                )
            })?;
            let name = (if parameters["profile"] == crate::plugins::sns::PROFILE {
                match crate::plugins::sns::parse(key.as_bytes()) {
                    Some(crate::plugins::sns::Registration::Name(name)) => Some(name),
                    _ => None,
                }
            } else if implementation.standard() {
                crate::plugins::names::sns_name(&key)
                    .filter(|name| parameters["all_domains"] == true || name.ends_with(suffix))
            } else {
                normalize_suffix(&key, suffix)
            })
            .ok_or_else(|| ApiError(StatusCode::BAD_REQUEST, format!("invalid {suffix} name")))?;
            lookup(&state, format!("plugin/{plugin}/name/{name}"))
        }
        PluginKind::Maps => {
            let height: u32 = key
                .parse()
                .map_err(|_| ApiError(StatusCode::BAD_REQUEST, "invalid block height".into()))?;
            lookup(&state, format!("plugin/{plugin}/claim/{height}"))
        }
        _ => Err(ApiError(StatusCode::NOT_FOUND, "unknown query".into())),
    }
}
