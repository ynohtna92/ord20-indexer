//! Bitcoin predeploy commitments. These are independent of token ticker parsing.
//! Reference: OPI c8482c023266624fcae53700faf51869169ad5d5.
use crate::{config::Network, types::Owner};
use bitcoin::hashes::{sha256d, Hash};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Predeploy {
    pub inscription_id: String,
    pub predeployer: Owner,
    pub hash: String,
    pub block_height: u32,
}

pub fn activation(network: Network) -> u32 {
    match network {
        Network::Mainnet => 912_690,
        Network::Testnet | Network::Regtest => 0,
    }
}

/// Upstream measures original UTF-8 bytes, then checks the lowercased ticker.
pub fn valid_ticker(original: &str) -> bool {
    original.len() == 6
        && crate::plugins::classic_unicode::lowercase(original)
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

impl Predeploy {
    /// OPI records any string commitment verbatim, without validating its hex
    /// spelling or length until a deployment actually refers to it.
    pub fn parse(
        network: Network,
        height: u32,
        inscription_id: &str,
        predeployer: &Owner,
        value: &Value,
    ) -> Option<Self> {
        if height < activation(network).saturating_sub(10)
            || value.get("p")?.as_str()? != "brc-20"
            || value.get("op")?.as_str()? != "predeploy"
        {
            return None;
        }
        Some(Self {
            inscription_id: inscription_id.into(),
            predeployer: predeployer.clone(),
            hash: value.get("hash")?.as_str()?.into(),
            block_height: height,
        })
    }

    pub fn event_row(&self) -> String {
        format!(
            "predeploy-inscribe;{};{};{};{}",
            self.inscription_id, self.predeployer.script, self.hash, self.block_height
        )
    }

    pub fn event(&self) -> Value {
        json!({
            "event_type":"predeploy-inscribe",
            "inscription_id":self.inscription_id,
            "predeployer_pkScript":self.predeployer.script,
            "predeployer_wallet":self.predeployer.address.as_deref().unwrap_or_default(),
            "hash":self.hash,
            "block_height":self.block_height.to_string(),
        })
    }

    /// The decoder separately verifies that the referenced parent is spent in
    /// the deployment transaction. Here we validate its age and commitment.
    pub fn permits_deployment(
        &self,
        network: Network,
        height: u32,
        original_ticker: &str,
        salt: &str,
    ) -> bool {
        if height < activation(network)
            || height
                .checked_sub(self.block_height)
                .is_none_or(|age| age < 3)
            || !valid_ticker(original_ticker)
        {
            return false;
        }
        let (Ok(salt), Ok(script)) = (hex::decode(salt), hex::decode(&self.predeployer.script))
        else {
            return false;
        };
        let mut bytes = original_ticker.as_bytes().to_vec();
        bytes.extend(salt);
        bytes.extend(script);
        // sha256d's Display reverses its bytes; OPI uses the digest's hex order.
        self.hash == hex::encode(sha256d::Hash::hash(&bytes).to_byte_array())
    }
}
