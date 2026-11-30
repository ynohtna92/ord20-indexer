//! Chain-independent OPI token resources, with optional Bitcoin programmable views.
mod addresses;
mod brc20_explorer;
mod brc20_program;
mod protocol;
mod query;
pub(super) use protocol::query as protocol_query;
mod tickers;

pub(super) fn routes() -> axum::Router<crate::api::AppState> {
    protocol::routes().merge(query::routes())
}
