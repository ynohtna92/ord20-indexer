//! OPI metadata that does not require a database scan.
use super::protocol::{failure, plugin_alias, text_response};
use crate::api::AppState;
use axum::{
    extract::{ConnectInfo, Path, State},
    http::StatusCode,
    response::Response,
    routing::get,
    Extension, Router,
};
use std::net::SocketAddr;

pub(super) fn routes() -> Router<AppState> {
    Router::new().route("/v1/{plugin}/ip", get(ip))
}

async fn ip(
    State(state): State<AppState>,
    Path(alias): Path<String>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Response {
    let plugin = plugin_alias(&state, alias);
    if state.registry.plugin(&plugin).is_none() {
        return failure(StatusCode::NOT_FOUND, "plugin is disabled");
    }
    match peer {
        Some(Extension(ConnectInfo(peer))) => text_response(peer.ip().to_string()),
        None => failure(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
    }
}
