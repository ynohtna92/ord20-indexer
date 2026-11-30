use super::protocol::{read, rows, ProtocolQuery};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};

pub(super) fn query(request: &ProtocolQuery<'_>) -> Result<Value> {
    match request.action {
        "get_info_of_sns" => {
            let name = request.required("name")?;
            let record = read(request.view, &format!("registration/{name}"))?
                .context("bad request: sns name not found")?;
            Ok(
                json!({"inscription_id":record["inscription_id"],"inscription_number":record["inscription_number"],"domain":name.split_once('.').context("invalid stored name")?.1,"sns_name":name}),
            )
        }

        "get_inscriptions_of_domain" => {
            let domain = request.required("domain")?;
            let mut rows = Vec::new();
            request.view.scan(b"registration/",&mut |_,bytes|{
                        let row:Value=serde_json::from_slice(bytes)?;
                        let name=row["name"].as_str().context("missing name")?;
                        if name.split_once('.').is_some_and(|(_,d)|d==domain) {rows.push(json!({"inscription_id":row["inscription_id"],"inscription_number":row["inscription_number"],"sns_name":name}));ensure!(rows.len()<=10_000,"response too large");} Ok(())
                    })?;
            rows.sort_by_key(|row| row["inscription_number"].as_i64());
            Ok(json!(rows))
        }

        "get_registered_namespaces" => {
            let mut records = rows(request.view, b"namespace/")?;
            records.sort_by_key(|row| row["inscription_number"].as_i64());
            Ok(json!(records))
        }

        _ => bail!("bad request: unknown endpoint"),
    }
}

pub(super) fn routes() -> axum::Router<crate::api::AppState> {
    super::protocol::routes(&[
        "get_info_of_sns",
        "get_inscriptions_of_domain",
        "get_registered_namespaces",
    ])
    .route(
        "/v1/{plugin}/by_inscriptions",
        axum::routing::post(super::inscriptions::names),
    )
}
