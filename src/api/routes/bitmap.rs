use super::protocol::{read, ProtocolQuery};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

pub(super) fn query(request: &ProtocolQuery<'_>) -> Result<Value> {
    match request.action {
        "get_inscription_id_of_bitmap" => {
            let number = request.required("bitmap_number")?;
            let height: u32 = number
                .parse()
                .context("bad request: invalid bitmap_number")?;
            let record = read(request.view, &format!("claim/{height}"))?
                .context("bad request: bitmap not found")?;
            Ok(json!({"inscription_id":record["inscription_id"],"bitmap_number":number}))
        }

        _ => bail!("bad request: unknown endpoint"),
    }
}

pub(super) fn routes() -> axum::Router<crate::api::AppState> {
    super::protocol::routes(&["get_inscription_id_of_bitmap"])
}
