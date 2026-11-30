//! Shared token protocol methods over each selected plugin's records.
use super::super::protocol::{read, rows, ProtocolQuery};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};

pub(in crate::api::routes) fn query(request: &ProtocolQuery<'_>) -> Result<Value> {
    match request.action {
        "get_current_balance_of_wallet" | "balance_on_block" => {
            let tick = request.normalize(request.required("ticker")?);
            let script = if request.action == "get_current_balance_of_wallet"
                && request.query.get("address").is_some_and(|a| !a.is_empty())
            {
                crate::chain::script_for_owner(
                    request.required("address")?,
                    request.state.store.manifest.params(),
                )
                .context("bad request: invalid address")?
            } else {
                request.required("pkscript")?.to_string()
            };
            let key = format!("balance/{script}/{}", hex::encode(tick.as_bytes()));
            let mut balance = if request.action == "balance_on_block" {
                let h = request.height()?;
                ensure!(
                    h <= request.tip.height.saturating_add(1),
                    "bad request: block not indexed yet"
                );
                request
                    .view
                    .last_before(
                        format!("{key}/").as_bytes(),
                        format!("{key}/{h:010}").as_bytes(),
                    )?
                    .map(|bytes| serde_json::from_slice(&bytes))
                    .transpose()?
            } else {
                read(request.view, &key)?
            }
            .context("bad request: no balance found")?;
            if request.action == "get_current_balance_of_wallet" {
                balance["block_height"] = json!(request.tip.height);
            }
            Ok(balance)
        }

        "activity_on_block" => {
            let h = request.height()?;
            ensure!(
                h <= request.tip.height,
                "bad request: block not indexed yet"
            );
            Ok(json!(rows(
                request.view,
                format!("activity/{h:010}/").as_bytes()
            )?))
        }

        "event" => Ok(json!(rows(
            request.view,
            format!("event/{}/", request.required("inscription_id")?).as_bytes()
        )?)),

        "holders" => {
            let ticker = request.normalize(request.required("ticker")?);
            let mut holders = rows(
                request.view,
                format!("holder/{}/", hex::encode(ticker.as_bytes())).as_bytes(),
            )?;
            ensure!(!holders.is_empty(), "bad request: no unused tx found");
            holders.retain(|row| row["overall_balance"].as_str() != Some("0"));
            holders.sort_by(|a, b| {
                let amount = |row: &Value| {
                    row["overall_balance"]
                        .as_str()
                        .and_then(|s| s.parse::<u128>().ok())
                        .unwrap_or(0)
                };
                amount(b)
                    .cmp(&amount(a))
                    .then_with(|| a["pkscript"].as_str().cmp(&b["pkscript"].as_str()))
            });
            for row in &mut holders {
                row["wallet"] = json!(crate::chain::address(
                    &crate::chain::script_from_hex(
                        row["pkscript"].as_str().context("invalid holder script")?
                    )?,
                    request.state.store.manifest.params()
                )
                .unwrap_or_default());
            }
            Ok(json!({"unused_txes":holders,"block_height":request.tip.height}))
        }

        "get_valid_tx_notes_of_wallet" | "get_valid_tx_notes_of_ticker" => {
            let prefix = if request.action == "get_valid_tx_notes_of_ticker" {
                format!(
                    "notes/ticker/{}/",
                    hex::encode(request.normalize(request.required("ticker")?).as_bytes())
                )
            } else {
                let script = if request.query.get("address").is_some_and(|a| !a.is_empty()) {
                    crate::chain::script_for_owner(
                        request.required("address")?,
                        request.state.store.manifest.params(),
                    )
                    .context("bad request: invalid address")?
                } else {
                    request.required("pkscript")?.to_string()
                };
                format!("notes/wallet/{script}/")
            };
            let mut notes = rows(request.view, prefix.as_bytes())?;
            ensure!(!notes.is_empty(), "bad request: no unused tx found");
            for row in &mut notes {
                if request.action == "get_valid_tx_notes_of_wallet" {
                    row.as_object_mut()
                        .context("invalid note")?
                        .remove("current_holder_pkscript");
                    row.as_object_mut()
                        .context("invalid note")?
                        .remove("current_holder_wallet");
                } else {
                    row.as_object_mut().context("invalid note")?.remove("tick");
                }
            }
            Ok(json!({"unused_txes":notes,"block_height":request.tip.height}))
        }

        _ => bail!("bad request: unknown endpoint"),
    }
}

pub(super) fn routes() -> axum::Router<crate::api::AppState> {
    super::super::protocol::routes(&[
        "db_version",
        "extras_block_height",
        "event_hash_version",
        "get_current_balance_of_wallet",
        "balance_on_block",
        "activity_on_block",
        "event",
        "holders",
        "get_valid_tx_notes_of_wallet",
        "get_valid_tx_notes_of_ticker",
    ])
    .route(
        "/v1/{plugin}/events_by_inscriptions",
        axum::routing::post(super::super::inscriptions::events),
    )
}
