//! Bundled BRC-20 execution, opened once in the indexer process.
use anyhow::{bail, Context, Result};

#[cfg(all(target_os = "linux", feature = "brc20-execution"))]
struct Embedded {
    prog: brc20_prog::Brc20Prog,
    runtime: tokio::runtime::Handle,
    stop_listener: Box<dyn Fn() + Send + Sync>,
}

#[cfg(all(target_os = "linux", feature = "brc20-execution"))]
impl Drop for Embedded {
    fn drop(&mut self) {
        (self.stop_listener)();
    }
}

#[cfg(all(target_os = "linux", feature = "brc20-execution"))]
impl super::execution::Rpc for Embedded {
    fn call(&self, method: &str, params: serde_json::Value) -> Result<serde_json::Value> {
        use brc20_prog::Brc20ProgApiServer;
        // Invoke the typed engine ABI directly: no socket, HTTP envelope or
        // JSON text parsing. This runs on the indexer's blocking worker.
        macro_rules! invoke {
            ($method:ident) => {{
                anyhow::ensure!(params.as_array().is_some_and(Vec::is_empty), "invalid embedded arguments");
                serde_json::to_value(self.runtime.block_on(self.prog.$method())
                    .map_err(|_| anyhow::anyhow!("embedded engine rejected {method}; reconcile before retry"))?)?
            }};
            ($method:ident, $($arg:ident),+) => {{
                let ($($arg,)+) = serde_json::from_value(params).context("invalid embedded arguments")?;
                serde_json::to_value(self.runtime.block_on(self.prog.$method($($arg),+))
                    .map_err(|_| anyhow::anyhow!("embedded engine rejected {method}; reconcile before retry"))?)?
            }};
        }
        Ok(match method {
            "brc20_version" => invoke!(brc20_version),
            "brc20_nativeRepairInfo" => invoke!(native_repair_info),
            "brc20_nativeContractAddress" => invoke!(native_contract_address, address),
            "eth_blockNumber" => invoke!(eth_block_number),
            "eth_chainId" => invoke!(eth_chain_id),
            "eth_getBlockByNumber" => invoke!(eth_get_block_by_number, block, full),
            "eth_getLogs" => invoke!(eth_get_logs, filter),
            "eth_call" => invoke!(eth_call, call, block),
            "brc20_initialise" => invoke!(brc20_initialise, hash, timestamp, height),
            "brc20_mine" => invoke!(brc20_mine, count, timestamp),
            "brc20_deploy" => invoke!(
                brc20_deploy,
                from,
                data,
                base64,
                timestamp,
                hash,
                index,
                id,
                len,
                txid
            ),
            "brc20_call" => invoke!(
                brc20_call,
                from,
                address,
                contract_id,
                data,
                base64,
                timestamp,
                hash,
                index,
                id,
                len,
                txid
            ),
            "brc20_transact" => invoke!(
                brc20_transact,
                data,
                base64,
                timestamp,
                hash,
                index,
                id,
                len,
                txid
            ),
            "brc20_deposit" => invoke!(
                brc20_deposit,
                to,
                ticker,
                amount,
                timestamp,
                hash,
                index,
                id
            ),
            "brc20_balance" => invoke!(brc20_balance, script, ticker),
            "brc20_getTxReceiptByInscriptionId" => {
                invoke!(brc20_get_tx_receipt_by_inscription_id, id)
            }
            "brc20_withdraw" => invoke!(
                brc20_withdraw,
                from,
                ticker,
                amount,
                timestamp,
                hash,
                index,
                id
            ),
            "brc20_finaliseBlock" => invoke!(brc20_finalise_block, timestamp, hash, count),
            "debug_getBlockTraceHash" => invoke!(debug_get_block_trace_hash, block),
            "brc20_commitToDatabase" => invoke!(brc20_commit_to_database),
            "brc20_clearCaches" => invoke!(brc20_clear_caches),
            "brc20_reorg" => invoke!(brc20_reorg, height),
            _ => bail!("unsupported embedded engine method"),
        })
    }
}

/// Open the existing execution database in-process; RocksDB enforces exclusive access.
pub fn open(args: &crate::config::Args) -> Result<std::sync::Arc<dyn super::execution::Rpc>> {
    let credentials = credentials(args)?;
    #[cfg(all(target_os = "linux", feature = "brc20-execution"))]
    {
        anyhow::ensure!(
            args.chain == crate::config::Chain::Bitcoin
                && args.network == crate::config::Network::Mainnet,
            "BRC-20 execution requires Bitcoin mainnet"
        );
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "warn".into()),
            )
            .try_init();
        let config = configuration(args, credentials)?;
        let listener: std::net::SocketAddr = config
            .brc20_prog_rpc_server_url
            .parse()
            .context("invalid BRC-20 listener address")?;
        anyhow::ensure!(
            listener.ip().is_loopback(),
            "BRC-20 execution listeners must use loopback addresses"
        );
        let prog = brc20_prog::Brc20Prog::open(config)
            .map_err(|_| anyhow::anyhow!("cannot open embedded BRC-20 execution; check configuration and exclusive database access"))?;
        let runtime = tokio::runtime::Handle::current();
        let server = runtime
            .block_on(prog.start_public_rpc_server())
            .map_err(|_| anyhow::anyhow!("cannot start embedded public execution RPC"))?;
        Ok(std::sync::Arc::new(Embedded {
            prog,
            runtime,
            stop_listener: Box::new(move || {
                let _ = server.stop();
            }),
        }))
    }
    #[cfg(not(all(target_os = "linux", feature = "brc20-execution")))]
    {
        let _ = (args, credentials);
        bail!("embedded BRC-20 execution requires a Linux build with the brc20-execution feature");
    }
}

#[cfg(all(target_os = "linux", feature = "brc20-execution"))]
fn configuration(
    args: &crate::config::Args,
    credentials: Option<(String, String)>,
) -> Result<brc20_prog::Brc20ProgConfig> {
    let mut config = brc20_prog::Brc20ProgConfig::from_env();
    config.bitcoin_rpc_network = "mainnet".into();
    config.chain_id = super::execution::EVM_CHAIN_ID;
    config.evm_record_traces = true;
    if args.rpc_url.is_some() || std::env::var_os("BITCOIN_RPC_URL").is_none() {
        config.bitcoin_rpc_url = args.rpc_url();
    }
    if let Some(user) = &args.rpc_user {
        config.bitcoin_rpc_user = user.clone();
    }
    if let Some(password) = &args.rpc_password {
        config.bitcoin_rpc_password = password.clone();
    }
    if std::env::var_os("BRC20_PROG_DB_PATH").is_none() {
        config.db_path = args
            .data_dir
            .join("brc20-execution")
            .to_str()
            .context("execution path must be UTF-8")?
            .to_owned();
    }
    if let Some((user, password)) = credentials {
        config.bitcoin_rpc_user = user;
        config.bitcoin_rpc_password = password;
    }
    Ok(config)
}

fn credentials(args: &crate::config::Args) -> Result<Option<(String, String)>> {
    let path = args
        .rpc_cookie_file
        .as_ref()
        .map(|p| p.as_os_str().to_owned())
        .or_else(|| std::env::var_os("CORE_RPC_COOKIE_FILE"));
    path.map(|path| {
        let cookie =
            std::fs::read_to_string(path).context("cannot read Bitcoin Core RPC cookie")?;
        let (user, password) = cookie_credentials(&cookie)?;
        Ok((user.to_owned(), password.to_owned()))
    })
    .transpose()
}

fn cookie_credentials(cookie: &str) -> Result<(&str, &str)> {
    let cookie = cookie.trim();
    if let Some((user, password)) = cookie.split_once(':') {
        if !user.is_empty() && !password.is_empty() && !cookie.contains(['\0', '\r', '\n']) {
            return Ok((user, password));
        }
    }
    bail!("Bitcoin Core RPC cookie is incomplete or invalid");
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cookies_allow_password_colons_and_errors_never_disclose_contents() {
        assert_eq!(
            cookie_credentials("user:pass:word\n").unwrap(),
            ("user", "pass:word")
        );
        for invalid in [
            "",
            "secret",
            ":secret",
            "user:",
            "user:secret\nother",
            "user:secret\0",
        ] {
            assert_eq!(
                cookie_credentials(invalid).unwrap_err().to_string(),
                "Bitcoin Core RPC cookie is incomplete or invalid"
            );
        }
    }
}
