//! OPI-compatible prefix search over existing native name/map B-tree keys.
use super::protocol::{failure, json_response};
use crate::api::{AppState, HASH_JOBS};
use crate::{config::Chain, plugins::PluginKind, state_hash::HashView};
use anyhow::{ensure, Context, Result};
use axum::{
    extract::{Path, RawQuery, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    time::{Duration, Instant},
};

const MAX_ROWS: usize = 100_000;
struct Query {
    prefix: String,
    namespace: Option<String>,
    after: Option<String>,
    limit: usize,
}
impl Query {
    fn parse(raw: &str) -> Result<Self> {
        let mut url = reqwest::Url::parse("http://search.invalid/")?;
        url.set_query(Some(raw));
        let mut values = HashMap::new();
        for (key, value) in url.query_pairs() {
            let base = key.split('[').next().unwrap_or_default();
            if !["prefix", "namespace", "after", "limit"].contains(&base) {
                continue;
            }
            ensure!(
                base == key && !values.contains_key(base),
                "bad request: {base} must be a single value"
            );
            values.insert(key.into_owned(), value.into_owned());
        }
        let prefix = values
            .remove("prefix")
            .filter(|v| !v.is_empty())
            .context("bad request: prefix is required")?;
        for (key, value) in values
            .iter()
            .map(|(k, v)| (k.as_str(), v))
            .chain(std::iter::once(("prefix", &prefix)))
        {
            if key != "limit" {
                ensure!(
                    value.len() <= 2048 && !value.contains('\0'),
                    "bad request: {key} must be at most 2048 bytes without NUL"
                );
            }
        }
        let limit = values
            .remove("limit")
            .map(|s| integer(&s, "limit", 1, 500))
            .transpose()?
            .unwrap_or(100) as usize;
        Ok(Self {
            prefix,
            namespace: values.remove("namespace").filter(|s| !s.is_empty()),
            after: values.remove("after"),
            limit,
        })
    }
}
fn integer(s: &str, name: &str, min: u64, max: u64) -> Result<u64> {
    let value = (!s.is_empty() && s.len() <= 18 && s.bytes().all(|c| c.is_ascii_digit()))
        .then(|| s.parse::<u64>().ok())
        .flatten();
    value
        .filter(|v| (min..=max).contains(v))
        .with_context(|| format!("bad request: {name} must be an integer from {min} to {max}"))
}
pub(super) async fn request(
    State(state): State<AppState>,
    Path(alias): Path<String>,
    RawQuery(raw): RawQuery,
) -> Response {
    let chain = state.registry.chain();
    let plugin = match (chain, alias.as_str()) {
        (Chain::Bitcoin, "sns" | "bns") => "bns",
        (Chain::Bitcoin, "bitmap" | "bitmaps") => "bitmaps",
        (Chain::Litecoin, "ltc-names" | "ltc_names") => "ltc_names",
        (Chain::Litecoin, "litemaps") => "litemaps",
        _ => {
            return failure(
                StatusCode::NOT_FOUND,
                "search is unavailable for this plugin",
            )
        }
    };
    let Some(implementation) = state.registry.plugin(plugin) else {
        return failure(StatusCode::NOT_FOUND, "plugin is disabled");
    };
    if !implementation.standard() {
        return failure(
            StatusCode::NOT_FOUND,
            "search requires a standard name or map index",
        );
    }
    if let Err(error) = crate::api::index_ready(&state) {
        return failure(error.0, error.1);
    }
    let query = match Query::parse(raw.as_deref().unwrap_or_default()) {
        Ok(q) => q,
        Err(e) => return failure(StatusCode::BAD_REQUEST, e),
    };
    let permit = match HASH_JOBS.try_acquire() {
        Ok(p) => p,
        Err(_) => {
            return failure(
                StatusCode::TOO_MANY_REQUESTS,
                "a snapshot query is running; retry later",
            )
        }
    };
    let maps = implementation.kind() == PluginKind::Maps;
    match tokio::task::spawn_blocking(move || -> Result<Value> {
        let _permit = permit;
        let mut budget = Budget {
            rows: 0,
            deadline: Instant::now() + Duration::from_secs(2),
        };
        let (_, value) = state.store.plugin_read(plugin, |view, checkpoint| {
            if maps {
                bitmaps(
                    view,
                    &query,
                    checkpoint.map_or(0, |b| b.height),
                    &mut budget,
                    chain,
                )
            } else {
                let lowercase = if chain == Chain::Litecoin {
                    crate::plugins::classic_unicode::lowercase as fn(&str) -> String
                } else {
                    lowercase
                };
                names(view, &query, &mut budget, lowercase)
            }
        })?;
        Ok(value)
    })
    .await
    {
        Ok(Ok(value)) => json_response(json!({"error":null,"result":value})),
        Ok(Err(error)) => {
            let message = error.to_string();
            let status = if message.starts_with("bad request:") {
                StatusCode::BAD_REQUEST
            } else if message.starts_with("search budget") {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            failure(status, message)
        }
        Err(error) => failure(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}
struct Budget {
    rows: usize,
    deadline: Instant,
}
impl Budget {
    fn step(&mut self) -> Result<()> {
        self.rows += 1;
        ensure!(
            self.rows <= MAX_ROWS && Instant::now() < self.deadline,
            "search budget exceeded; use a more specific prefix or namespace"
        );
        Ok(())
    }
}
fn prefix_end(prefix: &[u8]) -> Vec<u8> {
    let mut end = prefix.to_vec();
    while end.last() == Some(&255) {
        end.pop();
    }
    *end.last_mut().expect("nonempty textual prefix") += 1;
    end
}
fn projected(record: &Value, map_number: Option<&str>) -> Result<Value> {
    let inscription = &record["inscription"];
    ensure!(
        inscription["id"].is_string()
            && inscription["number"].is_i64()
            && inscription["height"].is_u64(),
        "invalid search inscription"
    );
    let mut row = json!({"inscription_id":inscription["id"],"inscription_number":inscription["number"],"block_height":inscription["height"]});
    if let Some(number) = map_number {
        row[number] = record["claimed_height"].clone();
        ensure!(row[number].is_u64(), "invalid map registration");
    } else {
        let name = record["name"]
            .as_str()
            .context("invalid name registration")?;
        row["name"] = json!(name);
        row["namespace"] = json!(name.split_once('.').context("invalid name registration")?.1);
    }
    Ok(row)
}
fn lowercase(s: &str) -> String {
    crate::plugins::sns::unicode::to_lowercase(s)
}
fn forms(first: String, second: String) -> Vec<String> {
    if first == second {
        vec![first]
    } else {
        vec![first, second]
    }
}
fn names(
    view: &dyn HashView,
    query: &Query,
    budget: &mut Budget,
    lowercase: fn(&str) -> String,
) -> Result<Value> {
    let closed = lowercase(&query.prefix);
    let mut open = lowercase(&format!("{}a", query.prefix));
    open.pop();
    let prefixes = forms(closed, open);
    let namespaces = query
        .namespace
        .as_ref()
        .map(|n| forms(lowercase(n), lowercase(&format!("a.{n}"))[2..].to_owned()));
    let mut rows = BTreeMap::new();
    for prefix in &prefixes {
        let base = format!("name/{prefix}").into_bytes();
        let end = prefix_end(&base);
        let mut start = base.clone();
        if let Some(after) = query.after.as_ref().filter(|s| !s.is_empty()) {
            let mut cursor = format!("name/{after}").into_bytes();
            cursor.push(0);
            if cursor > start {
                start = cursor;
            }
        }
        if start >= end {
            continue;
        }
        let mut matched = 0;
        view.scan_range(&start, &end, None, &mut |key, bytes| {
            budget.step()?;
            let record: Value = serde_json::from_slice(bytes)?;
            let row = projected(&record, None)?;
            ensure!(
                key == format!(
                    "name/{}",
                    row["name"].as_str().context("missing search name")?
                )
                .as_bytes(),
                "search name differs from index key"
            );
            if namespaces
                .as_ref()
                .is_none_or(|ns| ns.iter().any(|n| row["namespace"] == *n))
            {
                rows.insert(
                    row["name"]
                        .as_str()
                        .context("missing search name")?
                        .to_owned(),
                    row,
                );
                matched += 1;
            }
            Ok(matched <= query.limit)
        })?;
    }
    let has_more = rows.len() > query.limit;
    let names: Vec<_> = rows.into_values().take(query.limit).collect();
    let next = if has_more {
        names.last().map(|r| r["name"].clone())
    } else {
        None
    };
    Ok(
        json!({"prefix":prefixes[0],"namespace":namespaces.as_ref().map(|n|&n[0]),"limit":query.limit,"has_more":has_more,"next_after":next,"names":names}),
    )
}
fn ranges(prefix: &str) -> Result<Vec<(u64, u64)>> {
    ensure!(
        !prefix.is_empty() && prefix.len() <= 10 && prefix.bytes().all(|b| b.is_ascii_digit()),
        "bad request: prefix must be 1 to 10 decimal digits"
    );
    if prefix.starts_with('0') {
        return Ok(if prefix == "0" {
            vec![(0, 0)]
        } else {
            Vec::new()
        });
    }
    let value = prefix.parse::<u64>()?;
    let mut scale = 1;
    let mut ranges = Vec::new();
    for _ in prefix.len()..=10 {
        let low = value * scale;
        if low > i32::MAX as u64 {
            break;
        }
        ranges.push((low, ((value + 1) * scale - 1).min(i32::MAX as u64)));
        scale *= 10;
    }
    Ok(ranges)
}
fn bitmaps(
    view: &dyn HashView,
    query: &Query,
    height: u32,
    budget: &mut Budget,
    chain: Chain,
) -> Result<Value> {
    let (number, collection) = if chain == Chain::Litecoin {
        ("litemap_number", "litemaps")
    } else {
        ("bitmap_number", "bitmaps")
    };
    let ranges = ranges(&query.prefix)?;
    let after = query
        .after
        .as_ref()
        .map(|s| integer(s, "after", 0, i32::MAX as u64))
        .transpose()?;
    let mut rows = Vec::new();
    for (low, high) in ranges {
        let high = high.min(u64::from(height));
        let low = low.max(after.map_or(0, |n| n + 1));
        if low > high {
            continue;
        }
        let start = format!("claim/{low}").into_bytes();
        let mut end = format!("claim/{high}").into_bytes();
        end.push(0);
        view.scan_range(&start, &end, Some(start.len()), &mut |key, bytes| {
            budget.step()?;
            let record: Value = serde_json::from_slice(bytes)?;
            let row = projected(&record, Some(number))?;
            ensure!(
                key == format!(
                    "claim/{}",
                    row[number].as_u64().context("invalid bitmap number")?
                )
                .as_bytes(),
                "search bitmap differs from index key"
            );
            rows.push(row);
            Ok(rows.len() <= query.limit)
        })?;
        if rows.len() > query.limit {
            break;
        }
    }
    let has_more = rows.len() > query.limit;
    rows.truncate(query.limit);
    let next = if has_more {
        rows.last().map(|r| r[number].clone())
    } else {
        None
    };
    let mut result =
        json!({"prefix":query.prefix,"limit":query.limit,"has_more":has_more,"next_after":next});
    result[collection] = json!(rows);
    Ok(result)
}
