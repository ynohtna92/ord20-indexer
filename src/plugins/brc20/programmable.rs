//! Native BRC2 message state and event serialization, based on OPI c8482c0.
//! Apache-2.0 attribution and pinned source are recorded in THIRD_PARTY.md.
use crate::plugins::{
    tokens::{balance, save_balance, Balance, Token, Units},
    Applied, PluginState,
};
use crate::{
    plugins::brc20::execution::{self as execution, Engine},
    types::{BlockRef, InscriptionEvent, Owner},
};
use anyhow::{ensure, Context, Result};
use bitcoin::hashes::{sha256, Hash};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Note {
    pub kind: String,
    pub owner: Owner,
    pub data: Option<String>,
    pub base64_data: Option<String>,
    pub contract: Option<String>,
    pub contract_inscription: Option<String>,
    pub byte_len: u64,
    pub used: bool,
}
impl Note {
    fn fields(&self, id: &str, spent: Option<&str>) -> (Vec<String>, Value) {
        let phase = if spent.is_some() {
            "transfer"
        } else {
            "inscribe"
        };
        let kind = format!("brc20prog-{}-{phase}", self.kind);
        let mut fields = vec![kind.clone(), id.into(), self.owner.script.clone()];
        let mut data = json!({"event_type":kind,"inscription_id":id,"source_pkScript":self.owner.script,
            "source_wallet":self.owner.address.clone().unwrap_or_default(),"data":self.data,"base64_data":self.base64_data});
        if let Some(spent) = spent {
            fields.push(spent.into());
            data["spent_pkScript"] = json!(spent);
        }
        if self.kind == "call" {
            fields.extend([
                self.contract.clone().unwrap_or_default(),
                self.contract_inscription.clone().unwrap_or_default(),
            ]);
            data["contract_address"] = if spent.is_some() {
                json!(self.contract)
            } else {
                json!(self.contract.clone().unwrap_or_default())
            };
            data["contract_inscription_id"] = if spent.is_some() {
                json!(self.contract_inscription)
            } else {
                json!(self.contract_inscription.clone().unwrap_or_default())
            };
        }
        fields.extend([
            self.data.clone().unwrap_or_default(),
            self.base64_data.clone().unwrap_or_default(),
        ]);
        if spent.is_some() {
            fields.push(self.byte_len.to_string());
            data["byte_len"] = json!(self.byte_len.to_string());
        }
        (fields, data)
    }
}

pub fn create_program(
    block: &BlockRef,
    event: &InscriptionEvent,
    value: &Value,
    owner: &Owner,
    state: &mut PluginState<'_, '_>,
) -> Result<Applied> {
    if block.height < execution::ACTIVATION {
        return Ok(Applied::default());
    }
    let kind = match value["op"].as_str() {
        Some("deploy" | "d") => "deploy",
        Some("call" | "c") => "call",
        Some("transact" | "t") => "transact",
        _ => return Ok(Applied::default()),
    };
    let string = |key: &str| value[key].as_str().map(str::to_string);
    let data = string("d");
    let base64_data = string("b");
    if data.is_some() == base64_data.is_some()
        || (kind == "call" && value.get("c").is_none() && value.get("i").is_none())
    {
        return Ok(Applied::default());
    }
    let note = Note {
        kind: kind.into(),
        owner: owner.clone(),
        data,
        base64_data,
        contract: string("c"),
        contract_inscription: string("i"),
        byte_len: event.body.as_ref().context("missing program body")?.len() as u64,
        used: false,
    };
    let (fields, data) = note.fields(&event.inscription.id, None);
    state.put(&format!("program/{}", event.inscription.id), &note)?;
    state.protocol_event(&fields.join(";"), data)?;
    Ok(Applied {
        track: true,
        events: 1,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Withdrawal {
    pub owner: Owner,
    pub ticker: String,
    pub original: String,
    pub amount: Units,
    pub used: bool,
}

pub fn create_withdrawal(
    event: &InscriptionEvent,
    value: &Value,
    owner: &Owner,
    state: &mut PluginState<'_, '_>,
) -> Result<Applied> {
    if value["module"] != "BRC20PROG" || value["op"] != "withdraw" {
        return Ok(Applied::default());
    }
    let Some(original) = value["tick"].as_str() else {
        return Ok(Applied::default());
    };
    let ticker = crate::plugins::brc20::unicode::lowercase(original);
    if original.contains('\0')
        || !(matches!(original.len(), 4 | 5)
            || (crate::plugins::brc20::predeploy::valid_ticker(original)
                && state.height() >= execution::ACTIVATION))
    {
        return Ok(Applied::default());
    }
    let Some(token) = state.get::<Token>(&format!("token/{ticker}"))? else {
        return Ok(Applied::default());
    };
    let Some(amount) = value["amt"]
        .as_str()
        .and_then(|s| crate::plugins::tokens::token_amount(s, token.decimals, false))
    else {
        return Ok(Applied::default());
    };
    let note = Withdrawal {
        owner: owner.clone(),
        ticker,
        original: original.into(),
        amount,
        used: false,
    };
    let row = format!(
        "brc20prog-withdraw-inscribe;{};{};{};{};{}",
        event.inscription.id,
        owner.script,
        note.ticker,
        original,
        crate::event_hash::decimal(amount.0, token.decimals)
    );
    state.protocol_event(&row,json!({"event_type":"brc20prog-withdraw-inscribe","inscription_id":event.inscription.id,
        "source_pkScript":owner.script,"source_wallet":owner.address.clone().unwrap_or_default(),"tick":note.ticker,
        "original_tick":original,"amount":crate::event_hash::scaled(amount.0,token.decimals)?.to_string()}))?;
    state.put(&format!("withdraw/{}", event.inscription.id), &note)?;
    Ok(Applied {
        track: true,
        events: 1,
    })
}

pub fn spend(
    block: &BlockRef,
    event: &InscriptionEvent,
    state: &mut PluginState<'_, '_>,
    engine: &Engine,
) -> Result<Option<Applied>> {
    let program = format!("program/{}", event.inscription.id);
    if let Some(mut note) = state.get::<Note>(&program)? {
        if note.used {
            return Ok(Some(Applied::default()));
        }
        note.used = true;
        state.put(&program, &note)?;
        let spent = event
            .destination
            .as_ref()
            .or(event.inscription.owner.as_ref())
            .map(|o| o.script.as_str());
        if event.sent_as_fee || spent != Some(execution::DESTINATION) {
            return Ok(Some(Applied::default()));
        }
        let (mut fields, mut data) = note.fields(&event.inscription.id, spent);
        let btc_txid = if block.height >= execution::PRAGUE {
            Some(event.transaction.as_str())
        } else {
            None
        };
        if let Some(txid) = btc_txid {
            fields.push(txid.into());
        }
        data["btc_txId"] = json!(btc_txid);
        let mut prefix = vec![json!(note.owner.script)];
        if note.kind == "call" {
            let contract = note
                .contract
                .as_deref()
                .map(|s| engine.contract_address(s))
                .transpose()?
                .unwrap_or(Value::Null);
            prefix.extend([contract, json!(note.contract_inscription)]);
        }
        if note.kind == "transact" {
            prefix.clear();
        }
        prefix.extend([json!(note.data), json!(note.base64_data)]);
        engine.execute(
            block,
            &format!("brc20_{}", note.kind),
            prefix,
            &event.inscription.id,
            vec![
                json!(note.byte_len),
                json!(btc_txid
                    .map(str::to_string)
                    .unwrap_or_else(|| "0".repeat(64))),
            ],
        )?;
        state.protocol_event(&fields.join(";"), data)?;
        return Ok(Some(Applied {
            track: false,
            events: 1,
        }));
    }
    let key = format!("withdraw/{}", event.inscription.id);
    let Some(mut note) = state.get::<Withdrawal>(&key)? else {
        return Ok(None);
    };
    if note.used {
        return Ok(Some(Applied::default()));
    }
    note.used = true;
    state.put(&key, &note)?;
    let receiver = if event.sent_as_fee {
        None
    } else {
        event
            .destination
            .as_ref()
            .or(event.inscription.owner.as_ref())
    };
    let token_key = format!("token/{}", note.ticker);
    let mut token = state
        .get::<Token>(&token_key)?
        .context("missing withdrawal token")?;
    state.protocol_event(&format!("brc20prog-withdraw-transfer;{};{};{};{};{};{}",event.inscription.id,note.owner.script,
        receiver.map(|o|o.script.as_str()).unwrap_or_default(),note.ticker,note.original,crate::event_hash::decimal(note.amount.0,token.decimals)),
        json!({"event_type":"brc20prog-withdraw-transfer","inscription_id":event.inscription.id,"source_pkScript":note.owner.script,
            "source_wallet":note.owner.address.clone().unwrap_or_default(),"spent_pkScript":receiver.map(|o|o.script.as_str()),
            "spent_wallet":receiver.map(|o|o.address.clone().unwrap_or_default()),"tick":note.ticker,"original_tick":note.original,
            "amount":crate::event_hash::scaled(note.amount.0,token.decimals)?.to_string()}))?;
    // Upstream emits the withdrawal-spend event for an OP_RETURN destination, but executes no EVM transaction.
    if receiver.is_some_and(|o| o.script.starts_with("6a")) {
        return Ok(Some(Applied {
            track: false,
            events: 1,
        }));
    }
    let receipt = engine.execute(
        block,
        "brc20_withdraw",
        vec![
            json!(note.owner.script),
            json!(note.ticker),
            json!(format!(
                "0x{:x}",
                crate::event_hash::scaled(note.amount.0, token.decimals)?
            )),
        ],
        &event.inscription.id,
        vec![],
    )?;
    let status = receipt["status"]
        .as_str()
        .context("invalid withdrawal receipt status")?;
    let succeeded = u64::from_str_radix(
        status
            .strip_prefix("0x")
            .context("invalid withdrawal receipt status")?,
        16,
    )? != 0;
    if succeeded {
        let receiver = receiver
            .context("successful withdrawal has no destination; refuse ambiguous fee accounting")?;
        let module = balance(state, &note.ticker, execution::DESTINATION)?;
        ensure!(
            module.available.0 >= note.amount.0,
            "module balance invariant violated"
        );
        let next = Balance {
            available: Units(module.available.0 - note.amount.0),
            reserved: module.reserved,
        };
        save_balance(state, &mut token, execution::DESTINATION, &module, &next)?;
        let before = balance(state, &note.ticker, &receiver.script)?;
        let next = Balance {
            available: Units(
                before
                    .available
                    .0
                    .checked_add(note.amount.0)
                    .context("withdrawal balance overflow")?,
            ),
            reserved: before.reserved,
        };
        save_balance(state, &mut token, &receiver.script, &before, &next)?;
        state.put(&token_key, &token)?;
    }
    Ok(Some(Applied {
        track: false,
        events: 1,
    }))
}

pub fn trace(block: &BlockRef, state: &mut PluginState<'_, '_>, engine: &Engine) -> Result<()> {
    let block_trace_hash = if block.height >= execution::ACTIVATION {
        engine.finalize(block)?
    } else {
        String::new()
    };
    let previous = if block.height <= execution::ACTIVATION {
        String::new()
    } else {
        state
            .protocol_get::<Value>(&format!("trace/{:010}", block.height - 1))?
            .context("missing preceding native trace commitment")?["cumulative_trace_hash"]
            .as_str()
            .context("invalid preceding trace commitment")?
            .to_string()
    };
    let cumulative_trace_hash = if block_trace_hash.is_empty() {
        String::new()
    } else {
        sha256::Hash::hash(format!("{previous}{block_trace_hash}").as_bytes()).to_string()
    };
    let commitment =
        json!({"block_trace_hash":block_trace_hash,"cumulative_trace_hash":cumulative_trace_hash});
    if block.height >= execution::ACTIVATION {
        state.put("execution",&json!({"engine":"0.17.0","height":block.height,"bitcoin_hash":block.hash,"trace":commitment}))?;
    }
    state.protocol_put(&format!("trace/{:010}", block.height), &commitment)
}

pub fn refunds(block: &BlockRef, state: &mut PluginState<'_, '_>) -> Result<Applied> {
    if block.height != execution::REFUND {
        return Ok(Applied::default());
    }
    const SWAP: &str = "6a208cbc2ac9896cac98d304aa42f43b98208ce8ae31c25e48d84ee852834a1a8066";
    let address = "bc1qrj03km5h9ag24cpynyn3l5tvny9cyd0x0le42u";
    use std::str::FromStr;
    let receiver = Owner {
        script: bitcoin::Address::from_str(address)?
            .require_network(bitcoin::Network::Bitcoin)?
            .script_pubkey()
            .to_hex_string(),
        address: Some(address.into()),
    };
    // Sort logical UTF-8 ticker keys explicitly, independent of physical encoding.
    let mut events = 0;
    let mut keys = state.keys("token/")?;
    keys.sort_unstable();
    for key in keys {
        let mut token = state.get::<Token>(&key)?.context("missing refund token")?;
        let before = balance(state, &token.ticker, SWAP)?;
        let amount = before
            .available
            .0
            .checked_add(before.reserved.0)
            .context("refund amount overflow")?;
        if amount == 0 {
            continue;
        }
        ensure!(
            before.reserved.0 == 0,
            "swap refund has outstanding reservations"
        );
        let original = state
            .get::<String>(&format!("original/{}", token.ticker))?
            .context("missing original refund ticker")?;
        let prefix = hex::encode(format!("BRC20SWAPREFUND{}", token.ticker).as_bytes());
        let id = format!("{prefix:0<64}i0");
        let decimal = crate::event_hash::decimal(amount, token.decimals);
        let scaled = crate::event_hash::scaled(amount, token.decimals)?.to_string();
        state.protocol_event(&format!("transfer-inscribe;{id};{SWAP};{};{original};{decimal}",token.ticker),json!({"event_type":"transfer-inscribe","inscription_id":id,"source_pkScript":SWAP,"source_wallet":"","tick":token.ticker,"original_tick":original,"amount":scaled}))?;
        state.protocol_event(&format!("transfer-transfer;{id};{SWAP};{};{};{original};{decimal}",receiver.script,token.ticker),json!({"event_type":"transfer-transfer","inscription_id":id,"source_pkScript":SWAP,"source_wallet":"","spent_pkScript":receiver.script,"spent_wallet":address,"tick":token.ticker,"original_tick":original,"amount":scaled,"using_tx_id":format!("{}:0",block.height)}))?;
        save_balance(state, &mut token, SWAP, &before, &Balance::default())?;
        let previous = balance(state, &token.ticker, &receiver.script)?;
        let next = Balance {
            available: Units(
                previous
                    .available
                    .0
                    .checked_add(amount)
                    .context("refund overflow")?,
            ),
            reserved: previous.reserved,
        };
        save_balance(state, &mut token, &receiver.script, &previous, &next)?;
        state.put(&key, &token)?;
        events += 2;
    }
    Ok(Applied {
        track: false,
        events,
    })
}
