mod common;
use anyhow::{bail, Result};
use axum::{
    body::{to_bytes, Body},
    http::Request,
    Router,
};
use ord_metaprotocols::{
    api::{self, AppState},
    config::Network,
    indexer::RuntimeStatus,
    plugins::brc20::execution::{Engine, Rpc, ACTIVATION, DESTINATION},
    plugins::Registry,
    store::{Manifest, State, Store},
    types::{Anchor, BlockStats},
};
use serde_json::{json, Value};
use sha3::{Digest, Keccak256};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, RwLock},
};
use tower::ServiceExt;

const CONTRACT: &str = "0x1111111111111111111111111111111111111111";
const UNMAPPED: &str = "0x2222222222222222222222222222222222222222";
const ZERO: &str = "0x0000000000000000000000000000000000000000";
fn hash(bytes: &[u8]) -> String {
    format!("0x{}", hex::encode(Keccak256::digest(bytes)))
}
fn evm(script: &str) -> String {
    format!("0x{}", &hash(&hex::decode(script).unwrap())[26..])
}
fn topic(address: &str) -> String {
    format!("0x{:0>64}", &address[2..])
}
fn log(height: u32, index: u32, address: &str, topics: Vec<String>, data: String) -> Value {
    json!({"blockNumber":format!("0x{height:x}"),"transactionIndex":"0x0","logIndex":format!("0x{index:x}"),"address":address,"topics":topics,"data":data})
}
fn transfer(height: u32, index: u32, from: &str, to: &str, amount: u128) -> Value {
    log(
        height,
        index,
        CONTRACT,
        vec![
            hash(b"Transfer(address,address,uint256)"),
            topic(from),
            topic(to),
        ],
        format!("0x{amount:064x}"),
    )
}
#[derive(Default)]
struct Mock {
    blocks: RwLock<BTreeMap<u32, String>>,
    logs: RwLock<Vec<Value>>,
    calls: Mutex<Vec<(String, Value)>>,
}
impl Rpc for Mock {
    fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.calls
            .lock()
            .unwrap()
            .push((method.into(), params.clone()));
        match method {
            "eth_getBlockByNumber" => {
                let height =
                    u32::from_str_radix(params[0].as_str().unwrap().trim_start_matches("0x"), 16)?;
                Ok(self
                    .blocks
                    .read()
                    .unwrap()
                    .get(&height)
                    .map_or(Value::Null, |hash| json!({"hash":format!("0x{hash}")})))
            }
            "eth_getLogs" => {
                let quantity = |v: &Value| {
                    u32::from_str_radix(v.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
                };
                let (from, to) = (
                    quantity(&params[0]["fromBlock"]),
                    quantity(&params[0]["toBlock"]),
                );
                assert!(to - from < 6);
                Ok(json!(self
                    .logs
                    .read()
                    .unwrap()
                    .iter()
                    .filter(|log| (from..=to).contains(&quantity(&log["blockNumber"])))
                    .cloned()
                    .collect::<Vec<_>>()))
            }
            "eth_call" => {
                assert_eq!(params[0]["to"], CONTRACT);
                assert_eq!(params[0]["data"], "0x06fdde03");
                Ok(json!(format!(
                    "0x{:064x}{:064x}{:0<64}",
                    32,
                    4,
                    hex::encode(b"test")
                )))
            }
            _ => bail!("unexpected or mutating RPC {method}"),
        }
    }
}
fn put(state: &mut State<'_>, key: &str, value: Value) -> Result<()> {
    state.put_bytes(key.as_bytes(), &serde_json::to_vec(&value)?)
}
async fn get(app: &Router, path: &str, status: u16) -> Value {
    for _ in 0..500 {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let code = response.status();
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1 << 24).await.unwrap())
                .unwrap();
        if code == 503
            && status != 503
            && body["error"]
                .as_str()
                .is_some_and(|s| s.contains("preparing"))
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            continue;
        }
        assert_eq!(code, status, "{path}: {body}");
        return body;
    }
    panic!("query cache did not finish");
}

#[tokio::test]
async fn opi_catalog_merges_programmable_balances_and_keeps_checkpoint_consistency() {
    let dir = tempfile::tempdir().unwrap();
    let rpc = Arc::new(Mock::default());
    let registry =
        Arc::new(Registry::with_bitcoin_native(Arc::new(Engine::new(rpc.clone()))).unwrap());
    let mut manifest = Manifest::new(Network::Mainnet, &registry);
    manifest.start_height = ACTIVATION;
    let store = Arc::new(
        Store::open_packed(&dir.path().join("index.redb"), manifest, Some(4), 16).unwrap(),
    );
    store
        .set_anchor(Some(Anchor {
            height: ACTIVATION - 1,
            hash: "previous".into(),
        }))
        .unwrap();
    let alice = format!("0014{}", "ab".repeat(20));
    let bob = format!("0014{}", "cd".repeat(20));
    let mut carol = common::owner(9);
    carol.address = ord_metaprotocols::chain::address(
        &ord_metaprotocols::chain::script_from_hex(&carol.script).unwrap(),
        store.manifest.params(),
    );
    let alice_address = ord_metaprotocols::chain::address(
        &ord_metaprotocols::chain::script_from_hex(&alice).unwrap(),
        store.manifest.params(),
    )
    .unwrap();
    let bob_address = ord_metaprotocols::chain::address(
        &ord_metaprotocols::chain::script_from_hex(&bob).unwrap(),
        store.manifest.params(),
    )
    .unwrap();
    let alice_evm = evm(&alice);
    let bob_evm = evm(&bob);
    let deploy = format!("{:064x}i0", 1);
    let block = common::reference(ACTIVATION, "previous", 1);
    rpc.blocks
        .write()
        .unwrap()
        .insert(block.height, block.hash.clone());
    let unit = 10u128.pow(18);
    rpc.logs.write().unwrap().extend([
        log(
            ACTIVATION,
            0,
            "0xc54dd4581af2dbf18e4d90840226756e9d2b3cdb",
            vec![
                hash(b"BRC20Created(bytes,address)"),
                hash(b"test"),
                topic(CONTRACT),
            ],
            "0x".into(),
        ),
        transfer(ACTIVATION, 1, ZERO, &alice_evm, 20 * unit),
        transfer(ACTIVATION, 2, &alice_evm, UNMAPPED, 13 * unit),
        transfer(ACTIVATION, 3, UNMAPPED, ZERO, unit),
        transfer(ACTIVATION, 4, &alice_evm, &alice_evm, 2 * unit),
    ]);
    store.commit(block.clone(),|state| {
        put(state,"plugin/brc20/token/test",json!({"ticker":"test","deployment":deploy,"decimals":0,"maximum":"100","mint_limit":"10","minted":"50","burned":"2","unattributed":"0","holders":3}))?;
        state.protocol_event("brc20","deploy-row",json!({"event_type":"deploy-inscribe","inscription_id":deploy,"tick":"test","original_tick":"TeSt","deployer_pkScript":alice,"deployer_wallet":alice_address}))?;
        let zero_deploy=format!("{:064x}i0",2);
        put(state,"plugin/brc20/token/zero",json!({"ticker":"zero","deployment":zero_deploy,"decimals":0,"maximum":"200","mint_limit":"200","minted":"200","burned":"200","unattributed":"0","holders":0}))?;
        state.protocol_event("brc20","zero-deploy-row",json!({"event_type":"deploy-inscribe","inscription_id":zero_deploy,"tick":"zero","original_tick":"ZeRo","deployer_pkScript":bob,"deployer_wallet":bob_address}))?;
        let call_id=format!("{:064x}i0",3);
        put(state,&format!("plugin/brc20/program/{call_id}"),json!({"kind":"call","owner":carol,"data":"0x00","base64_data":null,"contract":CONTRACT,"contract_inscription":null,"byte_len":1,"used":false}))?;
        state.protocol_event("brc20","program-only-owner",json!({"event_type":"brc20prog-call-inscribe","inscription_id":call_id,"source_pkScript":carol.script,"source_wallet":carol.address}))?;
        for (script,balance,available) in [(&alice,18,15),(&bob,10,10),(&DESTINATION.to_string(),20,20)] {
            let row=json!({"pkscript":script,"overall_balance":(balance*unit).to_string(),"available_balance":(available*unit).to_string()});
            put(state,&format!("opi/brc20/balance/{script}/74657374"),row.clone())?;
            put(state,&format!("opi/brc20/holder/74657374/{script}"),row)?;
        }
        Ok(BlockStats::default())
    }).unwrap();
    let app = api::router(AppState {
        store: store.clone(),
        registry,
        runtime: Arc::new(RwLock::new(RuntimeStatus {
            phase: "tip".into(),
            ..Default::default()
        })),
    });
    let before = store.snapshot_hash().unwrap();
    let expected = json!({"tick":"test","original_tick":"TeSt","decimals":18,"ticker_decimals":0,
        "max_supply":"100000000000000000000","minted_supply":"50000000000000000000","remaining_supply":"50000000000000000000",
        "burned_supply":"2000000000000000000","limit_per_mint":"10000000000000000000","is_self_mint":false,
        "deploy_inscription_id":deploy,"deploy_block_height":ACTIVATION,"holders":2,"prog_holders":2,
        "prog_contract_address":CONTRACT,"block_height":ACTIVATION});
    assert_eq!(
        get(&app, "/v1/brc20/ticker?ticker=TEST", 200).await,
        json!({"error":null,"result":expected})
    );
    let mut by_contract = expected.clone();
    by_contract["prog_ticker_hash"] = json!(hash(b"test"));
    assert_eq!(
        get(
            &app,
            &format!("/v1/brc20/ticker/by_contract?contract_address={CONTRACT}"),
            200
        )
        .await["result"],
        by_contract
    );
    let first = get(&app, "/v1/brc20/ticker/holders?ticker=TEST&limit=1", 200).await;
    assert_eq!(
        first["result"],
        json!({"ticker":"test","decimals":18,"ticker_decimals":0,"block_height":ACTIVATION,"offset":0,"limit":1,"has_more":true,
        "holders":[{"address":alice_address,"pkscript":alice,"evm_address":alice_evm,"balance":"18000000000000000000","available_balance":"15000000000000000000","prog_balance":"7000000000000000000","total_balance":"25000000000000000000"}]})
    );
    let second = get(
        &app,
        "/v1/brc20/ticker/holders?ticker=test&offset=1&limit=2",
        200,
    )
    .await;
    assert_eq!(second["result"]["holders"][0]["evm_address"], UNMAPPED);
    assert!(second["result"]["holders"][0]["pkscript"].is_null());
    assert_eq!(second["result"]["holders"][1]["address"], bob_address);
    assert_eq!(second["result"]["has_more"], false);
    let wallet = get(
        &app,
        &format!("/v1/brc20/address/balances?address={alice_evm}"),
        200,
    )
    .await;
    assert_eq!(
        wallet["result"],
        json!({"address":alice_address,"evm_address":alice_evm,"offset":0,"limit":100,"has_more":false,"block_height":ACTIVATION,
        "balances":[{"tick":"test","decimals":18,"ticker_decimals":0,"balance":"18000000000000000000","available_balance":"15000000000000000000","prog_balance":"7000000000000000000","total_balance":"25000000000000000000"}]})
    );
    assert_eq!(
        get(
            &app,
            &format!("/v1/brc20/address/balances?address={alice_address}"),
            200
        )
        .await,
        wallet
    );
    assert_eq!(
        get(
            &app,
            &format!("/v1/brc20/address/balances?address={alice}"),
            200
        )
        .await["result"]["balances"],
        json!([])
    );
    assert_eq!(
        get(
            &app,
            &format!(
                "/v1/brc20/address/balances?address=0x{}",
                alice_evm[2..].to_ascii_uppercase()
            ),
            200
        )
        .await,
        wallet
    );
    let unmapped = get(
        &app,
        &format!("/v1/brc20/address/balances?address={UNMAPPED}"),
        200,
    )
    .await;
    assert!(unmapped["result"]["address"].is_null());
    assert_eq!(
        unmapped["result"]["balances"][0]["total_balance"],
        "12000000000000000000"
    );
    assert_eq!(
        get(
            &app,
            &format!("/v1/brc20/explorer/btc_address/{alice_evm}"),
            200
        )
        .await,
        json!({"btc_address":alice_address})
    );
    assert_eq!(
        get(
            &app,
            &format!("/v1/brc20/explorer/balances/{alice_evm}"),
            200
        )
        .await,
        json!({"items":[{"external_token_name":"test","external_value":"18000000000000000000","external_decimals":"0"}]})
    );
    assert_eq!(
        get(
            &app,
            &format!("/v1/brc20/explorer/address_tabs_counters/{alice_evm}"),
            200
        )
        .await["token_balances_count"],
        1
    );
    assert_eq!(
        get(
            &app,
            &format!("/v1/brc20/explorer/btc_address/{UNMAPPED}"),
            200
        )
        .await,
        json!({"btc_address":null})
    );
    assert_eq!(
        get(
            &app,
            &format!("/v1/brc20/explorer/btc_address/{}", evm(&carol.script)),
            200
        )
        .await,
        json!({"btc_address":carol.address})
    );
    assert_eq!(
        get(&app, "/v1/brc20/explorer/tokens?q=te_t", 200).await,
        json!({"items":[{"address":"","type":"ERC-20","symbol":"test","name":"test","decimals":"0","holders":"3","exchange_rate":null,"total_supply":"50000000000000000000","icon_url":null,"circulating_market_cap":null}],"next_page_params":null})
    );
    assert_eq!(
        get(
            &app,
            "/v1/brc20/tickers?sort=deploy_height&order=asc&search=TE&limit=1",
            200
        )
        .await["result"]["tickers"][0]["original_tick"],
        "TeSt"
    );
    assert_eq!(
        get(&app, "/v1/brc20/tickers?offset=2", 200).await["result"]["tickers"],
        json!([])
    );
    for sort in ["max_supply", "mint_progress"] {
        assert_eq!(
            get(&app, &format!("/v1/brc20/tickers?sort={sort}&limit=1"), 200).await["result"]
                ["tickers"][0]["tick"],
            "zero"
        );
    }
    assert_eq!(
        get(&app, "/v1/brc20/tickers?limit=1", 200).await["result"]["has_more"],
        true
    );
    assert_eq!(
        get(&app, "/v1/brc20/tickers?offset=1&limit=1", 200).await["result"]["tickers"][0]["tick"],
        "zero"
    );
    let log_calls = rpc
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, _)| m == "eth_getLogs")
        .count();
    assert_eq!(
        log_calls, 1,
        "warm queries must reuse the programmable view"
    );
    assert_eq!(
        before,
        store.snapshot_hash().unwrap(),
        "API reads must not mutate protocol state"
    );
    for (path, expected_status) in [
        ("ticker", 400),
        ("ticker?ticker=absent", 404),
        ("ticker?ticker=test&ticker=other", 400),
        ("ticker/by_contract?contract_address=bad", 400),
        (
            "ticker/by_contract?contract_address=0x3333333333333333333333333333333333333333",
            404,
        ),
        ("tickers?sort=bad", 400),
        ("tickers?order=bad", 400),
        ("tickers?limit=501", 400),
        ("tickers?offset=-1", 400),
        ("address/balances", 400),
        ("ticker/holders?ticker=test&limit=0", 400),
    ] {
        get(&app, &format!("/v1/brc20/{path}"), expected_status).await;
    }
    // Incremental logs, then rollback to the prior canonical hash and balances.
    let next = common::reference(ACTIVATION + 1, &block.hash, 1);
    store
        .commit(next.clone(), |_| Ok(BlockStats::default()))
        .unwrap();
    rpc.blocks
        .write()
        .unwrap()
        .insert(next.height, next.hash.clone());
    rpc.logs
        .write()
        .unwrap()
        .push(transfer(next.height, 0, &alice_evm, &bob_evm, 2 * unit));
    assert_eq!(
        get(
            &app,
            &format!("/v1/brc20/address/balances?address={alice_evm}"),
            200
        )
        .await["result"]["balances"][0]["prog_balance"],
        "5000000000000000000"
    );
    let last = rpc
        .calls
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|(m, _)| m == "eth_getLogs")
        .unwrap()
        .1
        .clone();
    assert_eq!(last[0]["fromBlock"], format!("0x{:x}", next.height));
    store.rollback_tip().unwrap();
    rpc.blocks.write().unwrap().remove(&next.height);
    rpc.logs.write().unwrap().pop();
    assert_eq!(
        get(
            &app,
            &format!("/v1/brc20/address/balances?address={alice_evm}"),
            200
        )
        .await,
        wallet
    );
    rpc.blocks
        .write()
        .unwrap()
        .insert(block.height, "different-fork".into());
    get(&app, "/v1/brc20/ticker?ticker=test", 503).await;
    assert_eq!(before, store.snapshot_hash().unwrap());
}
