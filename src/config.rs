use anyhow::{bail, Result};
use clap::{Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use std::{net::SocketAddr, path::PathBuf};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Chain {
    #[default]
    Bitcoin,
    Litecoin,
    Dogecoin,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum ProtocolProfile {
    #[default]
    Legacy,
    #[value(alias = "opi-classic")]
    Standard,
}

impl Chain {
    /// Twice the documented historical depth; Dogecoin uses Bitcoin's fallback.
    /// See docs/operations.md for sources and the limits of historical records.
    pub fn default_undo_retention_blocks(self) -> u32 {
        match self {
            Self::Bitcoin | Self::Dogecoin => 106,
            Self::Litecoin => 26,
        }
    }

    pub fn token_profile(self) -> (&'static str, &'static str) {
        match self {
            Self::Bitcoin => ("brc20", "brc-20"),
            Self::Litecoin => ("ltc20", "ltc-20"),
            Self::Dogecoin => ("drc20", "drc-20"),
        }
    }
    pub fn name_profile(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Bitcoin => Some(("bns", ".btc")),
            Self::Litecoin => Some(("ltc_names", ".ltc")),
            Self::Dogecoin => None,
        }
    }
    pub fn map_profile(self) -> (&'static str, &'static str) {
        match self {
            Self::Bitcoin => ("bitmaps", ".bitmap"),
            Self::Litecoin => ("litemaps", ".litemap"),
            Self::Dogecoin => ("dogemaps", ".dogemap"),
        }
    }
    pub fn plugins(self) -> &'static [&'static str] {
        match self {
            Self::Bitcoin => &["brc20", "bns", "bitmaps"],
            Self::Litecoin => &["ltc20", "ltc_names", "litemaps"],
            Self::Dogecoin => &["drc20", "dogemaps"],
        }
    }
    pub fn params(self, network: Network) -> ChainParams {
        ChainParams {
            chain: self,
            network,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChainParams {
    pub chain: Chain,
    pub network: Network,
}

// Compatibility for callers of the original Litecoin library API.
impl From<Network> for ChainParams {
    fn from(network: Network) -> Self {
        Chain::Litecoin.params(network)
    }
}

impl ChainParams {
    pub fn genesis(self) -> String {
        match self.chain {
            Chain::Litecoin => self.network.genesis().into(),
            Chain::Bitcoin => bitcoin::blockdata::constants::genesis_block(match self.network {
                Network::Mainnet => bitcoin::Network::Bitcoin,
                Network::Testnet => bitcoin::Network::Testnet,
                Network::Regtest => bitcoin::Network::Regtest,
            })
            .block_hash()
            .to_string(),
            Chain::Dogecoin => match self.network {
                Network::Mainnet => {
                    "1a91e3dace36e2be3bf030a65679fe821aa1d6ef92e7c9902eb318182c355691"
                }
                Network::Testnet => {
                    "bb0a78264637406b6360aad926284d544d7049f45189db5664f3c4d07350559e"
                }
                Network::Regtest => {
                    "3d2160a3b5dc4a9d62e7e66a295f70313ac808440ef7400d6c0772171ce973a5"
                }
            }
            .into(),
        }
    }
    pub fn first_inscription(self) -> u32 {
        match (self.chain, self.network) {
            (_, Network::Regtest) => 0,
            (Chain::Litecoin, _) => self.network.first_inscription(),
            (Chain::Bitcoin, Network::Mainnet) => 767_430,
            (Chain::Bitcoin, _) => 2_413_343,
            // Doginals reference indexer's replay floors, not a claim that the
            // first block at each floor contains an inscription.
            (Chain::Dogecoin, Network::Mainnet) => 4_600_000,
            (Chain::Dogecoin, _) => 4_250_000,
        }
    }
    pub fn jubilee(self) -> u32 {
        match (self.chain, self.network) {
            (Chain::Litecoin, _) => self.network.jubilee(),
            (Chain::Bitcoin, Network::Mainnet) => 824_544,
            (Chain::Bitcoin, Network::Testnet) => 2_544_192,
            (Chain::Bitcoin, Network::Regtest) => 110,
            (Chain::Dogecoin, _) => u32::MAX, // Doginals have no Jubilee/curses.
        }
    }
    pub fn subsidy(self, height: u32) -> u64 {
        match self.chain {
            Chain::Litecoin => self.network.subsidy(height),
            Chain::Bitcoin => {
                let halvings = height
                    / if self.network == Network::Regtest {
                        150
                    } else {
                        210_000
                    };
                5_000_000_000u64.checked_shr(halvings).unwrap_or(0)
            }
            Chain::Dogecoin => {
                // Main/test replay floors are after the tail reward activation.
                // Regtest uses simplified rewards from genesis.
                let interval = if self.network == Network::Regtest {
                    150
                } else {
                    100_000
                };
                if height < 6 * interval {
                    50_000_000_000_000u64 >> (height / interval)
                } else {
                    1_000_000_000_000
                }
            }
        }
    }
    pub fn block_interval(self) -> f64 {
        match self.chain {
            Chain::Bitcoin => 600.0,
            Chain::Litecoin => 150.0,
            Chain::Dogecoin => 60.0,
        }
    }
    pub fn rpc_port(self) -> u16 {
        match (self.chain, self.network) {
            (Chain::Bitcoin, Network::Mainnet) => 8332,
            (Chain::Bitcoin, Network::Testnet) => 18332,
            (Chain::Bitcoin, Network::Regtest) => 18443,
            (Chain::Litecoin, Network::Mainnet) => 9332,
            (Chain::Litecoin, Network::Testnet) => 19332,
            (Chain::Litecoin, Network::Regtest) => 19443,
            (Chain::Dogecoin, Network::Mainnet) => 22555,
            (Chain::Dogecoin, Network::Testnet) => 44555,
            (Chain::Dogecoin, Network::Regtest) => 18332,
        }
    }
    pub fn address_prefixes(self) -> (u8, u8) {
        match (self.chain, self.network) {
            (Chain::Bitcoin, Network::Mainnet) => (0, 5),
            (Chain::Bitcoin, _) => (111, 196),
            (Chain::Litecoin, Network::Mainnet) => (48, 50),
            (Chain::Litecoin, _) => (111, 58),
            (Chain::Dogecoin, Network::Mainnet) => (30, 22),
            (Chain::Dogecoin, Network::Testnet) => (113, 196),
            (Chain::Dogecoin, Network::Regtest) => (111, 196),
        }
    }
    pub fn hrp(self) -> Option<&'static str> {
        match (self.chain, self.network) {
            (Chain::Bitcoin, Network::Mainnet) => Some("bc"),
            (Chain::Bitcoin, Network::Testnet) => Some("tb"),
            (Chain::Bitcoin, Network::Regtest) => Some("bcrt"),
            (Chain::Litecoin, Network::Mainnet) => Some("ltc"),
            (Chain::Litecoin, Network::Testnet) => Some("tltc"),
            (Chain::Litecoin, Network::Regtest) => Some("rltc"),
            (Chain::Dogecoin, _) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
pub enum Network {
    Mainnet,
    Testnet,
    Regtest,
}

impl Network {
    pub fn core_name(self) -> &'static str {
        match self {
            Self::Mainnet => "main",
            Self::Testnet => "test",
            Self::Regtest => "regtest",
        }
    }
    pub fn genesis(self) -> &'static str {
        match self {
            Self::Mainnet => "12a765e31ffd4059bada1e25190f6e98c99d9714d334efa41a195a7e7e04bfe2",
            Self::Testnet => "4966625a4b2851d9fdee139e56211a0d88575f59ed816ff5e6a63deb4e3e29a0",
            Self::Regtest => "530827f38f93b43ed12af0b3ad25a288dc02ed74d6d7857862df51fc56c416f9",
        }
    }
    pub fn jubilee(self) -> u32 {
        match self {
            Self::Mainnet => 2_608_704,
            Self::Testnet => 3_096_576,
            Self::Regtest => 110,
        }
    }
    pub fn first_inscription(self) -> u32 {
        match self {
            Self::Mainnet => 2_424_429,
            Self::Testnet => 2_669_127,
            Self::Regtest => 0,
        }
    }
    pub fn subsidy(self, height: u32) -> u64 {
        let interval = if self == Self::Regtest { 150 } else { 840_000 };
        let halvings = height / interval;
        if halvings >= 64 {
            0
        } else {
            5_000_000_000 >> halvings
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Transport {
    Auto,
    Rpc,
    Rest,
    RpcJson,
}

/// Input lookup is a runtime optimization; it never changes protocol semantics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum PrevoutMode {
    Auto,
    Transactions,
    Block,
}

#[derive(Parser, Debug)]
#[command(version, about)]
pub struct Args {
    #[arg(long, env = "RPC_URL", global = true)]
    pub rpc_url: Option<String>,
    #[arg(long, env = "RPC_USER", global = true)]
    pub rpc_user: Option<String>,
    #[arg(long, env = "RPC_PASSWORD", hide_env_values = true, global = true)]
    pub rpc_password: Option<String>,
    #[arg(long, env = "RPC_COOKIE_FILE", global = true)]
    pub rpc_cookie_file: Option<PathBuf>,
    #[arg(
        long,
        env = "BLOCK_TRANSPORT",
        value_enum,
        default_value = "auto",
        global = true
    )]
    pub transport: Transport,
    #[arg(
        long,
        env = "CHAIN",
        value_enum,
        default_value = "bitcoin",
        global = true
    )]
    pub chain: Chain,
    #[arg(
        long,
        env = "NETWORK",
        value_enum,
        default_value = "mainnet",
        global = true
    )]
    pub network: Network,
    #[arg(long, env = "DATA_DIR", default_value = "data", global = true)]
    pub data_dir: PathBuf,
    #[arg(long, env = "PLUGINS", value_delimiter = ',', global = true)]
    pub plugins: Vec<String>,
    /// Protocol semantics are pinned in the database; switching requires replay.
    #[arg(
        long,
        env = "PROTOCOL_PROFILE",
        value_enum,
        default_value = "legacy",
        global = true
    )]
    pub protocol_profile: ProtocolProfile,
    /// Bitcoin mainnet with native BRC-20 execution, SNS and bitmap indexing.
    #[arg(long, env = "BITCOIN_NATIVE", global = true)]
    pub bitcoin_native: bool,
    /// Publish committed Bitcoin protocol hashes to OPI.network (opt-in).
    #[arg(long, env = "OPI_REPORTING", default_value_t = false, action = clap::ArgAction::Set, num_args = 0..=1, require_equals = true, default_missing_value = "true", global = true)]
    pub opi_reporting: bool,
    #[arg(
        long,
        env = "OPI_REPORT_NAME",
        default_value = "ord-metaprotocols",
        global = true
    )]
    pub opi_report_name: String,
    #[arg(
        long,
        env = "OPI_REPORT_URL",
        default_value = "https://api.opi.network/report_block",
        global = true
    )]
    pub opi_report_url: String,
    #[arg(long, env = "BRC20_ENGINE_URL", global = true)]
    pub brc20_engine_url: Option<String>,
    #[arg(long, env = "BRC20_ENGINE_USER", global = true)]
    pub brc20_engine_user: Option<String>,
    #[arg(
        long,
        env = "BRC20_ENGINE_PASSWORD",
        hide_env_values = true,
        global = true
    )]
    pub brc20_engine_password: Option<String>,
    /// Finish at an inclusive canonical checkpoint, leaving a resumable index.
    #[arg(long, global = true)]
    pub stop_height: Option<u32>,
    /// Native indexing stops before a write if free disk drops below this floor.
    #[arg(long, default_value_t = 32, global = true)]
    pub min_free_gib: u32,
    /// Recent undo window (Bitcoin/Dogecoin: 106, Litecoin: 26); hashes remain permanent.
    #[arg(long, env="UNDO_RETENTION_BLOCKS", value_parser=clap::value_parser!(u32).range(1..), global=true)]
    pub undo_retention_blocks: Option<u32>,
    /// Embedded database cache in MiB; runtime tuning does not change index identity.
    #[arg(long, env = "DATABASE_CACHE_MIB", default_value_t = 128, value_parser = clap::value_parser!(u32).range(16..=65536), global = true)]
    pub database_cache_mib: u32,
    /// Maximum block download/decode window, including the block being committed.
    #[arg(long, env = "PREFETCH_BLOCKS", default_value_t = 4, value_parser = clap::value_parser!(u8).range(1..=16), global = true)]
    pub prefetch: u8,
    /// Transactions is lightweight on all chains; auto/block opt into Bitcoin block undo.
    #[arg(
        long,
        env = "PREVOUT_MODE",
        value_enum,
        default_value = "transactions",
        global = true
    )]
    pub prevout_mode: PrevoutMode,
    /// Historical transaction requests per HTTP batch; independent of the block window.
    #[arg(long, env = "PREVOUT_BATCH_SIZE", default_value_t = 8, value_parser = clap::value_parser!(u8).range(1..=8), global = true)]
    pub prevout_batch_size: u8,
    /// Parallel input-lookup HTTP requests; each batch executes sequentially in Core.
    #[arg(long, env = "PREVOUT_CONCURRENCY", default_value_t = 8, value_parser = clap::value_parser!(u8).range(1..=16), global = true)]
    pub prevout_concurrency: u8,
    #[arg(
        long,
        env = "HTTP_BIND",
        default_value = "127.0.0.1:8080",
        global = true
    )]
    pub bind: SocketAddr,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Serve the bundled BRC-20 execution component without opening the index.
    Brc20Execution,
    /// Rebuild only execution state from this application's stopped, repaired native index.
    RebuildBrc20Engine,
    /// Hash a consistent logical ledger snapshot; local database must be stopped.
    StateHashes {
        #[arg(long)]
        plugin: Option<String>,
        /// Query a running API instead of opening a local database.
        #[arg(long)]
        url: Option<String>,
        #[arg(long)]
        height: Option<u32>,
        #[arg(long)]
        block_hash: Option<String>,
    },
    /// Show live rates, replay percentage, elapsed time and catch-up ETA via HTTP.
    Monitor {
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        url: String,
        #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u64).range(1..=3600))]
        interval: u64,
        #[arg(long)]
        once: bool,
    },
    /// Follow Core's active tip and serve the read-only HTTP API.
    Run,
    /// Follow Core's active tip without starting the HTTP server.
    Index {
        #[arg(long)]
        once: bool,
    },
    /// Print a consistent snapshot of local index status.
    Status,
    /// Query plugin state from the local database.
    Query { plugin: String, key: String },
}

impl Args {
    pub fn native_index(&self) -> bool {
        self.bitcoin_native
    }

    pub fn undo_retention_blocks(&self) -> u32 {
        self.undo_retention_blocks
            .unwrap_or_else(|| self.chain.default_undo_retention_blocks())
    }

    pub fn params(&self) -> ChainParams {
        self.chain.params(self.network)
    }
    pub fn rpc_url(&self) -> String {
        self.rpc_url
            .clone()
            .unwrap_or_else(|| format!("http://127.0.0.1:{}", self.params().rpc_port()))
    }
    pub fn validate(&self) -> Result<()> {
        if self.opi_reporting {
            if !self.bitcoin_native || !matches!(self.command.as_ref(), None | Some(Command::Run)) {
                bail!("--opi-reporting requires --bitcoin-native run");
            }
            if self.opi_report_name.trim().is_empty() || self.opi_report_name.len() > 128 {
                bail!("OPI report name must contain 1..128 bytes");
            }
            let url = reqwest::Url::parse(&self.opi_report_url)?;
            if !matches!(url.scheme(), "http" | "https")
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.fragment().is_some()
            {
                bail!(
                    "OPI report URL must be an HTTP(S) endpoint without credentials or a fragment"
                );
            }
        }
        if matches!(self.command.as_ref(), Some(Command::RebuildBrc20Engine))
            && !self.native_index()
        {
            bail!("rebuild-brc20-engine requires --bitcoin-native and an existing native database");
        }
        if self.native_index() {
            let mut selected: Vec<&str> = self.plugins.iter().map(String::as_str).collect();
            selected.sort_unstable();
            let expected = vec!["bitmaps", "bns", "brc20"];
            if self.chain != Chain::Bitcoin
                || self.network != Network::Mainnet
                || self.protocol_profile != ProtocolProfile::Standard
                || (!selected.is_empty() && selected != expected)
            {
                bail!("native indexing requires Bitcoin mainnet, --protocol-profile standard and all three native plugins");
            }
            if self.brc20_engine_url.is_none() {
                bail!("native indexing requires --brc20-engine-url");
            }
            if self.brc20_engine_user.is_none() || self.brc20_engine_password.is_none() {
                bail!("native indexing requires BRC20_ENGINE_USER and BRC20_ENGINE_PASSWORD for the private engine methods");
            }
            if self.undo_retention_blocks() >= crate::plugins::brc20::execution::HISTORY {
                bail!("native undo must be smaller than the engine's 128-block history");
            }
        } else if self.brc20_engine_url.is_some()
            || self.brc20_engine_user.is_some()
            || self.brc20_engine_password.is_some()
        {
            bail!("engine options require --bitcoin-native");
        }
        if self.brc20_engine_user.is_some() != self.brc20_engine_password.is_some() {
            bail!("engine user and password must be supplied together");
        }
        if self.prevout_mode == PrevoutMode::Block && self.chain != Chain::Bitcoin {
            bail!("PREVOUT_MODE=block requires Bitcoin; use auto or transactions for Litecoin/Dogecoin");
        }
        if self.rpc_cookie_file.is_some()
            && (self.rpc_user.is_some() || self.rpc_password.is_some())
        {
            bail!("choose cookie authentication or RPC_USER/RPC_PASSWORD, not both");
        }
        if self.rpc_user.is_some() != self.rpc_password.is_some() {
            bail!("RPC_USER and RPC_PASSWORD must be supplied together");
        }
        Ok(())
    }
}
