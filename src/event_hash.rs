//! Protocol event and ledger hashes, separate from framed logical state hashes.
//! Reference: bestinslot-xyz/OPI, 7933f5d05d978fc226df8126026ed92f8c45d03b.
use anyhow::{ensure, Result};
use bitcoin::hashes::{sha256, Hash, HashEngine};
use serde::{Deserialize, Serialize};

pub const REVISION: &str = "7933f5d05d978fc226df8126026ed92f8c45d03b";
// Frozen database/hash identity. Renaming this would invalidate existing state
// commitments and reject the running database; the public profile is `standard`.
pub const PROFILE: &str = "opi-classic-v2";

/// SHA256 of UTF-8 rows separated by |, with no terminal separator or delimiter
/// escaping. Changing this would change the protocol's consensus hashes.
#[derive(Default)]
pub struct Stream {
    engine: sha256::HashEngine,
    pub records: u64,
    pending_pipes: usize,
}
impl Stream {
    pub fn push(&mut self, row: &[u8]) {
        if self.records != 0 {
            self.append(b"|");
        }
        self.append(row);
        self.records += 1;
    }
    fn append(&mut self, bytes: &[u8]) {
        if let Some(last) = bytes.iter().rposition(|byte| *byte != b'|') {
            self.flush_pipes();
            self.engine.input(&bytes[..=last]);
            self.pending_pipes = bytes.len() - last - 1;
        } else {
            self.pending_pipes += bytes.len();
        }
    }
    fn flush_pipes(&mut self) {
        const PIPES: [u8; 256] = [b'|'; 256];
        while self.pending_pipes != 0 {
            let length = self.pending_pipes.min(PIPES.len());
            self.engine.input(&PIPES[..length]);
            self.pending_pipes -= length;
        }
    }
    pub fn finish(mut self) -> String {
        self.flush_pipes();
        sha256::Hash::from_engine(self.engine).to_string()
    }
    /// Upstream BRC2 removes all final pipe bytes, including bytes inside an
    /// otherwise accepted final base64 field. Internal separators remain exact.
    pub fn finish_trimmed(self) -> String {
        sha256::Hash::from_engine(self.engine).to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn brc2_terminal_pipe_trimming_does_not_change_classic_or_internal_delimiters() {
        let make = || {
            let mut stream = Stream::default();
            stream.push(b"first");
            stream.push(b"end||");
            stream
        };
        assert_eq!(
            make().finish(),
            sha256::Hash::hash(b"first|end||").to_string()
        );
        assert_eq!(
            make().finish_trimmed(),
            sha256::Hash::hash(b"first|end").to_string()
        );
        let mut stream = Stream::default();
        stream.push(b"first||");
        stream.push(b"next");
        assert_eq!(
            stream.finish_trimmed(),
            sha256::Hash::hash(b"first|||next").to_string()
        );
    }
}

pub fn cumulative(previous: Option<&str>, block_hash: &str) -> String {
    match previous {
        None => block_hash.to_string(),
        Some(previous) => {
            sha256::Hash::hash(format!("{previous}{block_hash}").as_bytes()).to_string()
        }
    }
}

/// Internal units have token precision; API balances always have 18 places.
pub fn scaled(amount: u128, decimals: u8) -> Result<u128> {
    ensure!(decimals <= 18, "invalid token precision");
    amount
        .checked_mul(10u128.pow((18 - decimals) as u32))
        .ok_or_else(|| anyhow::anyhow!("token amount overflow"))
}
pub fn decimal(amount: u128, decimals: u8) -> String {
    if decimals == 0 {
        return amount.to_string();
    }
    let scale = 10u128.pow(decimals as u32);
    format!(
        "{}.{:0width$}",
        amount / scale,
        amount % scale,
        width = decimals as usize
    )
}

/// JavaScript string comparison sorts UTF-16 code units, not UTF-8 bytes or
/// PostgreSQL's locale. Hex code units preserve the API's explicit JS sort.
pub fn sort_key(value: &str) -> String {
    value
        .encode_utf16()
        .map(|unit| format!("{unit:04x}"))
        .collect()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BlockHashes {
    pub block_height: u32,
    pub block_hash: String,
    pub block_event_hash: String,
    pub cumulative_event_hash: String,
    pub event_count: u64,
}
