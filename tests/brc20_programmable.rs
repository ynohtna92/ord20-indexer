mod common;
use anyhow::{bail, Result};
use common::{event, owner, reference};
use ord_metaprotocols::{
    config::Network,
    plugins::brc20::execution::{Engine, Rpc, ACTIVATION, DESTINATION, PRAGUE},
    plugins::Registry,
    store::{Manifest, Store},
    types::{Anchor, BlockRef, BlockStats, InscriptionEvent, Owner},
};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

#[derive(Default)]
struct ExecutionState {
    height: u32,
    durable: u32,
    hashes: BTreeMap<u32, String>,
    calls: Vec<(String, Value)>,
    withdrawal_success: bool,
    trace_hash: Option<String>,
    fail_commit: bool,
    fail_after_commit: bool,
    transact_receipts: usize,
}
#[derive(Default)]
struct FakeRpc(Mutex<ExecutionState>);
impl Rpc for FakeRpc {
    fn call(&self, method: &str, params: Value) -> Result<Value> {
        let mut s = self.0.lock().unwrap();
        s.calls.push((method.into(), params.clone()));
        Ok(match method {
            "brc20_version" => json!("0.17.0"),
            "brc20_nativeRepairInfo" => {
                json!({"version":"0.17.0","native_bridge_version":1,"reorg_history":128,"record_traces":true,"network":"mainnet"})
            }
            "brc20_nativeContractAddress" => Value::Null,
            "brc20_clearCaches" => {
                s.height = s.durable;
                Value::Null
            }
            "eth_blockNumber" => json!(format!("0x{:x}", s.height)),
            "eth_getBlockByNumber" => {
                let h =
                    u32::from_str_radix(params[0].as_str().unwrap().trim_start_matches("0x"), 16)?;
                json!({"hash":s.hashes.get(&h).map(|s|format!("0x{s}"))})
            }
            "brc20_finaliseBlock" => {
                s.height += 1;
                let h = s.height;
                s.hashes.insert(h, params[1].as_str().unwrap().into());
                Value::Null
            }
            "brc20_reorg" => {
                s.height = params[0].as_u64().unwrap() as u32;
                s.durable = s.height;
                Value::Null
            }
            "brc20_commitToDatabase" => {
                if s.fail_commit {
                    bail!("injected engine failure before durability");
                }
                s.durable = s.height;
                if s.fail_after_commit {
                    bail!("injected lost commit response");
                }
                Value::Null
            }
            "debug_getBlockTraceHash" => json!(s.trace_hash.clone().unwrap_or_else(|| {
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into()
            })),
            "brc20_deploy" | "brc20_call" | "brc20_deposit" => json!({"status":"0x1"}),
            "brc20_withdraw" => json!({"status":if s.withdrawal_success {"0x1"} else {"0x0"}}),
            "brc20_transact" => json!(vec![json!({"status":"0x1"}); s.transact_receipts]),
            "brc20_initialise" => Value::Null,
            "brc20_mine" => {
                s.height += params[0].as_u64().unwrap() as u32;
                Value::Null
            }
            _ => bail!("unexpected fake engine method {method}"),
        })
    }
}
struct Harness {
    _dir: tempfile::TempDir,
    store: Store,
    registry: Registry,
    rpc: Arc<FakeRpc>,
    next: u32,
}
impl Harness {
    fn new(height: u32) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let rpc = Arc::new(FakeRpc::default());
        let registry = Registry::with_plugins(vec![Box::new(
            ord_metaprotocols::plugins::tokens::TokenProtocol::with_engine(Arc::new(Engine::new(
                rpc.clone(),
            ))),
        )])
        .unwrap();
        let mut manifest = Manifest::new(Network::Mainnet, &registry);
        manifest.start_height = height - 1;
        let store =
            Store::open_packed(&dir.path().join("index.redb"), manifest, Some(106), 16).unwrap();
        assert!(store.backfill_activity_batch(100).unwrap());
        store
            .set_anchor(Some(Anchor {
                height: height - 2,
                hash: "anchor".into(),
            }))
            .unwrap();
        let prefix = reference(height - 1, "anchor", 0);
        store.commit(prefix.clone(),|state|{
            if height>ACTIVATION {state.put_bytes(format!("opi/brc20/trace/{:010}",height-1).as_bytes(),&serde_json::to_vec(&json!({"block_trace_hash":"11".repeat(32),"cumulative_trace_hash":"22".repeat(32)}))?)?;}
            Ok(BlockStats::default())
        }).unwrap();
        {
            let mut s = rpc.0.lock().unwrap();
            s.height = height - 1;
            s.durable = height - 1;
            s.hashes.insert(height - 1, prefix.hash);
        }
        Self {
            _dir: dir,
            store,
            registry,
            rpc,
            next: height,
        }
    }
    fn commit(&mut self, events: &[InscriptionEvent]) -> Result<BlockRef> {
        let b = reference(self.next, &self.store.tip()?.unwrap().hash, 0);
        self.registry.prepare_block(&self.store, &b)?;
        self.store.commit(b.clone(), |state| {
            let mut count = self.registry.begin_block(&b, state)?;
            for event in events {
                count += self.registry.apply(&b, event, state)?.events;
            }
            self.registry.end_block(&b, state)?;
            Ok(BlockStats {
                protocol_events: count,
                ..Default::default()
            })
        })?;
        self.registry.committed_block(&self.store, &b)?;
        self.next += 1;
        Ok(b)
    }
    fn query(&self, key: &str) -> Value {
        self.store
            .query_json(format!("plugin/brc20/{key}").as_bytes())
            .unwrap()
            .unwrap()
    }
    fn calls(&self, method: &str) -> Vec<Value> {
        self.rpc
            .0
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, p)| p.clone())
            .collect()
    }
}
fn program(id: u8, body: &str) -> InscriptionEvent {
    event(u32::from(id), Some(body), Some(owner(1)))
}
fn spend(note: &InscriptionEvent, destination: Owner) -> InscriptionEvent {
    let mut e = note.clone();
    e.created = false;
    e.body = None;
    e.destination = Some(destination.clone());
    e.inscription.owner = Some(destination);
    e.transaction = "ab".repeat(32);
    e
}
fn module() -> Owner {
    Owner {
        script: DESTINATION.into(),
        address: None,
    }
}

#[test]
fn native_programs_execute_only_on_first_spend_and_keep_original_byte_length() {
    let mut h = Harness::new(ACTIVATION);
    let good = program(1, r#"{ "p":"brc20-prog", "op":"d", "d":"0x00" }"#);
    let wrong = program(
        2,
        r#"{"p":"brc20-prog","op":"call","c":"bad-address","d":"0x"}"#,
    );
    h.commit(&[good.clone(), wrong.clone()]).unwrap();
    assert!(h.calls("brc20_deploy").is_empty());
    h.commit(&[spend(&good, module()), spend(&wrong, owner(2))])
        .unwrap();
    h.commit(&[spend(&good, module()), spend(&wrong, module())])
        .unwrap();
    let calls = h.calls("brc20_deploy");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0][0], owner(1).script);
    assert_eq!(calls[0][7], good.body.unwrap().len());
    assert_eq!(calls[0][8], "0".repeat(64));
    assert!(h.calls("brc20_call").is_empty());
    assert_eq!(h.calls("brc20_finaliseBlock").len(), 3); // includes empty execution blocks
}

#[test]
fn prague_txids_and_multiple_or_zero_transact_receipts_advance_engine_index_correctly() {
    let mut h = Harness::new(PRAGUE);
    let first = program(
        1,
        r#"{"p":"brc20-prog","op":"t","d":"not-hex-is-validated-by-engine"}"#,
    );
    let second = program(2, r#"{"p":"brc20-prog","op":"deploy","b":"AA"}"#);
    h.commit(&[first.clone(), second.clone()]).unwrap();
    h.rpc.0.lock().unwrap().transact_receipts = 3;
    h.commit(&[spend(&first, module()), spend(&second, module())])
        .unwrap();
    assert_eq!(h.calls("brc20_transact")[0][4], 0);
    assert_eq!(h.calls("brc20_deploy")[0][5], 3);
    assert_eq!(h.calls("brc20_deploy")[0][8], "ab".repeat(32));
    let event = h
        .store
        .query_json(format!("opi/brc20/activity/{:010}/{:010}", PRAGUE + 1, 0).as_bytes())
        .unwrap()
        .unwrap();
    assert_eq!(event["btc_txId"], "ab".repeat(32));
    let mut zero = Harness::new(ACTIVATION);
    zero.commit(&[first.clone(), second.clone()]).unwrap();
    zero.commit(&[spend(&first, module()), spend(&second, module())])
        .unwrap();
    assert_eq!(zero.calls("brc20_deploy")[0][5], 0);
}

#[test]
fn message_rejection_gates_do_not_create_executable_notes() {
    let mut h = Harness::new(ACTIVATION);
    for (id, body) in [
        r#"{"p":"brc20-prog","op":"call","d":"0x"}"#,
        r#"{"p":"brc20-prog","op":"d","d":"0x","b":"AA"}"#,
        r#"{"p":"brc20-prog","op":"d","d":3}"#,
        r#"{"p":"brc20-prog","op":"mint","d":"0x"}"#,
    ]
    .iter()
    .enumerate()
    {
        let note = program(id as u8, body);
        h.commit(&[note.clone(), spend(&note, module())]).unwrap();
    }
    let mut cursed = program(10, r#"{"p":"brc20-prog","op":"d","d":"0x"}"#);
    cursed.inscription.cursed = true;
    h.commit(&[cursed.clone(), spend(&cursed, module())])
        .unwrap();
    assert!(h.calls("brc20_deploy").is_empty());
}

#[test]
fn engine_commit_failures_leave_native_tip_unchanged_and_reconcile_durable_engine_ahead() {
    for lost_response in [false, true] {
        let mut h = Harness::new(ACTIVATION);
        let original = h.store.tip().unwrap();
        {
            let mut s = h.rpc.0.lock().unwrap();
            s.fail_after_commit = lost_response;
            s.fail_commit = !lost_response;
        }
        assert!(h.commit(&[]).is_err());
        assert_eq!(h.store.tip().unwrap(), original);
        {
            let mut s = h.rpc.0.lock().unwrap();
            s.fail_after_commit = false;
            s.fail_commit = false;
        }
        h.registry.reconcile_engines(&h.store).unwrap();
        assert_eq!(h.rpc.0.lock().unwrap().durable, ACTIVATION - 1);
        h.commit(&[]).unwrap();
        assert_eq!(h.store.tip().unwrap().unwrap().height, ACTIVATION);
    }
}

#[test]
fn ten_block_catchup_matches_per_block_hashes_and_flushes_partial_batches() {
    let mut single = Harness::new(ACTIVATION + 1);
    let mut batched = Harness::new(ACTIVATION + 1);
    batched.store.configure_catchup(10, 16).unwrap();
    batched.store.set_catchup(true);
    for i in 0..25 {
        let mut events = Vec::new();
        if i == 0 {
            events.push(program(
                200,
                r#"{"p":"brc-20","op":"deploy","tick":"test","max":"1000"}"#,
            ));
        }
        events.push(program(
            i + 1,
            r#"{"p":"brc-20","op":"mint","tick":"test","amt":"1"}"#,
        ));
        single.commit(&events).unwrap();
        batched.commit(&events).unwrap();
        assert_eq!(
            single.store.snapshot_hash().unwrap(),
            batched.store.snapshot_hash().unwrap()
        );
    }
    assert_eq!(batched.calls("brc20_commitToDatabase").len(), 2);
    batched
        .registry
        .plugin("brc20")
        .unwrap()
        .engine()
        .unwrap()
        .flush(&batched.store)
        .unwrap();
    assert_eq!(batched.calls("brc20_commitToDatabase").len(), 3);
    assert_eq!(batched.rpc.0.lock().unwrap().durable, ACTIVATION + 25);
    batched.store.set_catchup(false);
    single.commit(&[]).unwrap();
    batched.commit(&[]).unwrap();
    assert_eq!(
        single.store.snapshot_hash().unwrap(),
        batched.store.snapshot_hash().unwrap()
    );
}

#[test]
fn interrupted_catchup_replays_only_the_recorded_tail() {
    for count in 1..10 {
        let mut h = Harness::new(ACTIVATION + 1);
        let original = h.store.snapshot_hash().unwrap();
        h.store.configure_catchup(10, 16).unwrap();
        h.store.set_catchup(true);
        for _ in 0..count {
            h.commit(&[]).unwrap();
        }
        let expected = h.store.snapshot_hash().unwrap();
        // Startup reconciliation discards precisely the execution state that
        // was not made durable, then restores the shared checkpoint.
        h.registry
            .plugin("brc20")
            .unwrap()
            .engine()
            .unwrap()
            .reconcile(&h.store)
            .unwrap();
        assert_eq!(h.store.snapshot_hash().unwrap(), original);
        h.next = ACTIVATION + 1;
        for _ in 0..count {
            h.commit(&[]).unwrap();
        }
        assert_eq!(h.store.snapshot_hash().unwrap(), expected);
    }
}

#[test]
fn interrupted_batch_boundary_handles_both_sides_of_engine_durability() {
    for durable in [false, true] {
        let mut h = Harness::new(ACTIVATION + 1);
        h.store.configure_catchup(10, 16).unwrap();
        h.store.set_catchup(true);
        for _ in 0..9 {
            h.commit(&[]).unwrap();
        }
        let previous = h.store.tip().unwrap().unwrap();
        {
            let mut s = h.rpc.0.lock().unwrap();
            s.fail_commit = !durable;
            s.fail_after_commit = durable;
        }
        assert!(h.commit(&[]).is_err());
        {
            let mut s = h.rpc.0.lock().unwrap();
            s.fail_commit = false;
            s.fail_after_commit = false;
        }
        let restarted = Engine::new(h.rpc.clone());
        restarted.reconcile(&h.store).unwrap();
        let tip = h.store.tip().unwrap().unwrap();
        assert_eq!(
            tip.height,
            if durable { previous.height } else { ACTIVATION }
        );
        assert_eq!(h.rpc.0.lock().unwrap().durable, tip.height);
    }
}

#[test]
fn reorg_flushes_a_complete_partial_batch_before_undo() {
    let mut h = Harness::new(ACTIVATION + 1);
    h.store.configure_catchup(10, 16).unwrap();
    h.store.set_catchup(true);
    for _ in 0..7 {
        h.commit(&[]).unwrap();
    }
    h.registry.rollback_tip(&h.store).unwrap();
    assert_eq!(h.store.tip().unwrap().unwrap().height, ACTIVATION + 6);
    assert_eq!(h.rpc.0.lock().unwrap().durable, ACTIVATION + 6);
}

#[test]
fn batch_recovery_checks_hashes_before_rewinding_native_state() {
    let mut h = Harness::new(ACTIVATION + 1);
    h.store.configure_catchup(10, 16).unwrap();
    h.store.set_catchup(true);
    for _ in 0..3 {
        h.commit(&[]).unwrap();
    }
    let before = h.store.snapshot_hash().unwrap();
    let tip = h.store.tip().unwrap();
    h.rpc
        .0
        .lock()
        .unwrap()
        .hashes
        .insert(ACTIVATION, "ff".repeat(32));
    assert!(Engine::new(h.rpc.clone()).reconcile(&h.store).is_err());
    assert_eq!(h.store.tip().unwrap(), tip);
    assert_eq!(h.store.snapshot_hash().unwrap(), before);
}

#[test]
fn reorg_106_blocks_keeps_engine_and_native_state_in_step_and_rejects_expired_undo() {
    let mut h = Harness::new(ACTIVATION);
    for _ in 0..110 {
        h.commit(&[]).unwrap();
    }
    assert!(h.store.ensure_rollback_to(Some(ACTIVATION)).is_err());
    let old = h.store.tip().unwrap().unwrap();
    for _ in 0..106 {
        h.registry.rollback_tip(&h.store).unwrap();
    }
    let tip = h.store.tip().unwrap().unwrap();
    assert_eq!(tip.height, old.height - 106);
    assert_eq!(h.rpc.0.lock().unwrap().durable, tip.height);
    assert!(h.registry.rollback_tip(&h.store).is_err());
    assert_eq!(h.store.tip().unwrap().unwrap(), tip);
    assert_eq!(h.rpc.0.lock().unwrap().durable, tip.height);
}

#[test]
fn disk_guard_stops_before_mutation() {
    let h = Harness::new(ACTIVATION);
    assert!(h.store.set_minimum_free_bytes(u64::MAX).is_err());
    let tip = h.store.tip().unwrap();
    assert!(h
        .store
        .commit(
            reference(ACTIVATION, &tip.as_ref().unwrap().hash, 0),
            |_| Ok(BlockStats::default())
        )
        .is_err());
    assert_eq!(h.store.tip().unwrap(), tip);
}

#[test]
fn trace_chain_starts_at_activation_and_survives_rollback_replay() {
    use bitcoin::hashes::{sha256, Hash};
    let mut h = Harness::new(ACTIVATION);
    let first = h.commit(&[]).unwrap();
    let trace = h
        .store
        .query_json(format!("opi/brc20/trace/{ACTIVATION:010}").as_bytes())
        .unwrap()
        .unwrap();
    let digest = trace["block_trace_hash"].as_str().unwrap();
    assert_eq!(
        trace["cumulative_trace_hash"],
        sha256::Hash::hash(digest.as_bytes()).to_string()
    );
    h.registry.rollback_tip(&h.store).unwrap();
    h.next = ACTIVATION;
    assert_eq!(h.commit(&[]).unwrap(), first);
    let again = h
        .store
        .query_json(format!("opi/brc20/trace/{ACTIVATION:010}").as_bytes())
        .unwrap()
        .unwrap();
    assert_eq!(trace, again);
}

#[test]
fn phase_two_deposits_and_successful_failed_or_burned_withdrawals_preserve_native_supply() {
    use ord_metaprotocols::plugins::brc20::execution::ALL_TICKERS;
    for height in [ACTIVATION, ALL_TICKERS] {
        let mut h = Harness::new(height);
        let deploy = program(
            10,
            r#"{"p":"brc-20","op":"deploy","tick":"TeSt","dec":"0","max":"100"}"#,
        );
        let mint = program(
            11,
            r#"{"p":"brc-20","op":"mint","tick":"test","amt":"100"}"#,
        );
        let transfer = program(
            12,
            r#"{"p":"brc-20","op":"transfer","tick":"test","amt":"40"}"#,
        );
        h.commit(&[deploy, mint, transfer.clone()]).unwrap();
        h.commit(&[spend(&transfer, module())]).unwrap();
        assert_eq!(
            h.query(&format!("balance/test/{}", owner(1).script))["available"],
            "60"
        );
        if height == ACTIVATION {
            assert!(h.calls("brc20_deposit").is_empty());
            assert_eq!(h.query("token/test")["burned"], "40");
            continue;
        }
        assert_eq!(h.calls("brc20_deposit").len(), 1);
        assert_eq!(
            h.query(&format!("balance/test/{DESTINATION}"))["available"],
            "40"
        );
        let failed = program(
            20,
            r#"{"p":"brc20-module","module":"BRC20PROG","op":"withdraw","tick":"test","amt":"25"}"#,
        );
        let success = program(
            21,
            r#"{"p":"brc20-module","module":"BRC20PROG","op":"withdraw","tick":"test","amt":"25"}"#,
        );
        let burned = program(
            22,
            r#"{"p":"brc20-module","module":"BRC20PROG","op":"withdraw","tick":"test","amt":"2"}"#,
        );
        h.commit(&[failed.clone(), success.clone(), burned.clone()])
            .unwrap();
        h.commit(&[spend(&failed, owner(2))]).unwrap();
        assert_eq!(
            h.query(&format!("balance/test/{DESTINATION}"))["available"],
            "40"
        );
        h.rpc.0.lock().unwrap().withdrawal_success = true;
        h.commit(&[
            spend(&failed, owner(2)),
            spend(&success, owner(2)),
            spend(&burned, module()),
        ])
        .unwrap();
        assert_eq!(h.calls("brc20_withdraw").len(), 2); // failed note cannot execute twice; burn executes none
        assert_eq!(
            h.query(&format!("balance/test/{DESTINATION}"))["available"],
            "15"
        );
        assert_eq!(
            h.query(&format!("balance/test/{}", owner(2).script))["available"],
            "25"
        );
        assert_eq!(h.query("token/test")["minted"], "100");
        assert_eq!(h.query("token/test")["burned"], "0");
    }
}

#[path = "support/brc20_engine_live.rs"]
mod live;

#[test]
fn execution_only_rebuild_preserves_native_state_and_checks_traces_before_commit() {
    let mut h = Harness::new(ACTIVATION);
    let note = program(1, r#"{"p":"brc20-prog","op":"deploy","d":"0x00"}"#);
    h.commit(std::slice::from_ref(&note)).unwrap();
    h.commit(&[spend(&note, module())]).unwrap();
    h.commit(&[]).unwrap();
    let before = serde_json::to_value(
        h.store
            .state_hashes(&h.registry, Some("brc20"), None, None)
            .unwrap(),
    )
    .unwrap();
    let tip = h.store.tip().unwrap();
    {
        let mut s = h.rpc.0.lock().unwrap();
        s.height = 0;
        s.durable = 0;
        s.hashes.clear();
        s.trace_hash = Some("ff".repeat(32));
    }
    let engine = h.registry.plugin("brc20").unwrap().engine().unwrap();
    assert!(engine.reconcile(&h.store).is_err()); // missing engine never rewinds native state
    assert!(engine.rebuild_from_native(&h.store).is_err());
    assert_eq!(h.rpc.0.lock().unwrap().durable, ACTIVATION - 1); // mismatch was not committed
    assert_eq!(h.store.tip().unwrap(), tip);
    h.rpc.0.lock().unwrap().trace_hash = None;
    assert_eq!(engine.rebuild_from_native(&h.store).unwrap(), 3);
    assert_eq!(engine.rebuild_from_native(&h.store).unwrap(), 0); // resumable/no-op at the same verified tip
    engine.reconcile(&h.store).unwrap();
    assert_eq!(
        serde_json::to_value(
            h.store
                .state_hashes(&h.registry, Some("brc20"), None, None)
                .unwrap()
        )
        .unwrap(),
        before
    );
}

#[test]
fn swap_refunds_precede_ordinary_events_and_restore_exact_balances_on_rollback() {
    use ord_metaprotocols::plugins::brc20::execution::REFUND;
    let mut h = Harness::new(REFUND - 1);
    let swap = Owner {
        script: "6a208cbc2ac9896cac98d304aa42f43b98208ce8ae31c25e48d84ee852834a1a8066".into(),
        address: None,
    };
    let mut events = Vec::new();
    for (id, ticker, amount) in [(1, "ZzZz", "40"), (3, "aaaa", "10")] {
        events.push(program(
            id,
            &json!({"p":"brc-20","op":"deploy","tick":ticker,"max":"100","dec":"0"}).to_string(),
        ));
        let mut mint = program(
            id + 1,
            &json!({"p":"brc-20","op":"mint","tick":ticker,"amt":amount}).to_string(),
        );
        mint.inscription.owner = None;
        mint.inscription.location = ord_metaprotocols::types::Location::Burned;
        mint.destination = Some(swap.clone());
        events.push(mint);
    }
    h.commit(&events).unwrap();
    let before = serde_json::to_value(
        h.store
            .state_hashes(&h.registry, Some("brc20"), None, None)
            .unwrap(),
    )
    .unwrap();
    h.commit(&[]).unwrap();
    let (_, activity) = h
        .store
        .protocol_read("brc20", |view, _| {
            let mut events = Vec::<Value>::new();
            view.scan(
                format!("activity/{REFUND:010}/").as_bytes(),
                &mut |_, bytes| {
                    events.push(serde_json::from_slice(bytes)?);
                    Ok(())
                },
            )?;
            Ok(json!(events))
        })
        .unwrap();
    assert_eq!(activity.as_array().unwrap().len(), 4);
    assert_eq!(activity[0]["tick"], "aaaa");
    assert_eq!(activity[2]["tick"], "zzzz");
    assert_eq!(activity[2]["original_tick"], "ZzZz");
    assert_eq!(activity[1]["using_tx_id"], format!("{REFUND}:0"));
    assert_eq!(
        h.query(&format!("balance/zzzz/{}", swap.script))["available"],
        "0"
    );
    assert!(h.calls("brc20_deposit").is_empty());
    h.registry.rollback_tip(&h.store).unwrap();
    assert_eq!(
        serde_json::to_value(
            h.store
                .state_hashes(&h.registry, Some("brc20"), None, None)
                .unwrap()
        )
        .unwrap(),
        before
    );
}

#[test]
fn repaired_unicode_is_frozen_at_17_without_changing_classic_profile_identity() {
    use ord_metaprotocols::config::{Chain, ProtocolProfile};
    use ord_metaprotocols::{
        plugins::brc20::unicode::lowercase,
        plugins::{tokens::TokenProtocol, ProtocolPlugin},
    };
    let old =
        TokenProtocol::with_profile(Chain::Bitcoin, Network::Mainnet, ProtocolProfile::Standard);
    let repaired = TokenProtocol::with_engine(Arc::new(Engine::new(Arc::new(FakeRpc::default()))));
    assert!(old.info().version.ends_with("unicode-16.0.0"));
    assert!(repaired.info().version.ends_with("unicode-17.0.0"));
    assert_eq!(old.normalize_ticker("\u{16ea0}"), "\u{16ea0}");
    assert_eq!(repaired.normalize_ticker("\u{16ea0}"), "\u{16ebb}");
    assert_eq!(lowercase("\u{a7ce}x"), "\u{a7cf}x");
    assert_eq!(lowercase("\u{16ea0}Σ"), "\u{16ebb}ς");
    for value in ["AbCd", "İ", "ΟΣ", "ΟΣΑ", "A\u{345}Σ", "KABC", "Straße"] {
        assert_eq!(lowercase(value), value.to_lowercase());
    }
    let mut h = Harness::new(ACTIVATION);
    h.commit(&[program(
        1,
        &json!({"p":"brc-20","op":"deploy","tick":"\u{16ea0}","max":"10"}).to_string(),
    )])
    .unwrap();
    assert_eq!(
        h.query("token/\u{16ebb}")["maximum"],
        "10000000000000000000"
    );
}

#[test]
fn block_cache_reads_once_observes_writes_and_removals_and_does_not_escape_undo() {
    let h = Harness::new(ACTIVATION);
    let block = reference(ACTIVATION, &h.store.tip().unwrap().unwrap().hash, 0);
    let key = format!("plugin/brc20/balance/test/{}", owner(1).script);
    h.registry.prepare_block(&h.store, &block).unwrap();
    h.store
        .commit(block.clone(), |state| {
            assert!(state.bytes(key.as_bytes())?.is_none());
            let first = serde_json::to_vec(&json!({"available":"7","reserved":"0"}))?;
            let second = serde_json::to_vec(&json!({"available":"9","reserved":"0"}))?;
            state.put_bytes(key.as_bytes(), &first)?;
            for _ in 0..1000 {
                assert_eq!(state.bytes(key.as_bytes())?.unwrap(), first);
            }
            state.put_bytes(key.as_bytes(), &second)?;
            assert_eq!(state.bytes(key.as_bytes())?.unwrap(), second);
            state.remove(key.as_bytes())?;
            assert!(state.bytes(key.as_bytes())?.is_none());
            state.put_bytes(key.as_bytes(), &first)?;
            let (hits, misses, bytes) = state.protocol_cache_stats();
            assert!(hits >= 1000);
            assert_eq!(misses, 1);
            assert!(bytes < 16 * 1024 * 1024);
            h.registry.end_block(&block, state)?;
            Ok(BlockStats::default())
        })
        .unwrap();
    h.registry.committed_block(&h.store, &block).unwrap();
    h.registry.rollback_tip(&h.store).unwrap();
    assert!(h.store.query_json(key.as_bytes()).unwrap().is_none());
}
