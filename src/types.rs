use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockRef {
    pub height: u32,
    pub hash: String,
    pub previous_hash: String,
    pub timestamp: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Anchor {
    pub height: u32,
    pub hash: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owner {
    pub script: String,
    pub address: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Location {
    Output { outpoint: String, offset: u64 },
    Burned,
    Lost,
    Unbound,
    Untrackable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inscription {
    pub id: String,
    pub sequence: u64,
    pub number: i64,
    pub height: u32,
    pub transaction_index: u32,
    pub envelope_index: u32,
    pub cursed: bool,
    pub vindicated: bool,
    pub owner: Option<Owner>,
    pub location: Location,
}

impl Inscription {
    pub fn eligible(&self) -> bool {
        !self.cursed && !matches!(self.location, Location::Unbound)
    }
}

#[derive(Clone, Debug)]
pub struct InscriptionEvent {
    /// Block-local ordinal transfer index, independent of database row IDs.
    pub transfer_id: Option<String>,
    /// Parent is accepted only when the referenced inscription is an input.
    pub parent_id: Option<String>,
    /// Raw destination, including otherwise untracked burn outputs.
    pub destination: Option<Owner>,
    pub inscription: Inscription,
    pub transaction: String,
    pub created: bool,
    pub sent_as_fee: bool,
    pub content_type: Option<String>,
    pub content_encoding: Option<Vec<u8>>,
    pub body: Option<Vec<u8>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counters {
    pub blessed: u64,
    pub cursed: u64,
    pub sequence: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Mark {
    pub id: String,
    pub number: i64,
    pub sequence: u64,
    pub cursed: bool,
    pub vindicated: bool,
    pub offset: u64,
    pub tracked: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Coin {
    pub value: u64,
    pub inscriptions: Vec<Mark>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BlockStats {
    pub transactions: u32,
    pub inscriptions: u32,
    pub protocol_events: u32,
    pub wire_bytes: u64,
}

pub fn inscription_key(id: &str) -> Vec<u8> {
    format!("inscription/{id}").into_bytes()
}

pub fn coin_key(outpoint: bitcoin::OutPoint) -> Vec<u8> {
    use bitcoin::hashes::Hash;
    let mut key = Vec::with_capacity(37);
    key.push(b'u');
    key.extend_from_slice(outpoint.txid.as_byte_array());
    key.extend_from_slice(&outpoint.vout.to_be_bytes());
    key
}
