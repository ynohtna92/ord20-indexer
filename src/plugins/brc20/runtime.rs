//! Bundled BRC-20 server entry point. Execution remains in its own process;
//! this command never opens the metaprotocol index database.
use anyhow::{bail, Context, Result};

fn cookie_credentials(cookie: &str) -> Result<(&str, &str)> {
    let cookie = cookie.trim();
    if let Some((user, password)) = cookie.split_once(':') {
        if !user.is_empty() && !password.is_empty() && !cookie.contains(['\0', '\r', '\n']) {
            return Ok((user, password));
        }
    }
    bail!("Bitcoin Core RPC cookie is incomplete or invalid");
}

pub async fn run(args: &crate::config::Args) -> Result<()> {
    anyhow::ensure!(
        args.chain == crate::config::Chain::Bitcoin
            && args.network == crate::config::Network::Mainnet,
        "BRC-20 execution requires Bitcoin mainnet"
    );
    // Resolve credentials before opening either database. Never mutate the
    // process environment after Tokio has started worker threads.
    let cookie = args
        .rpc_cookie_file
        .as_ref()
        .map(|p| p.as_os_str().to_owned())
        .or_else(|| std::env::var_os("CORE_RPC_COOKIE_FILE"))
        .map(|path| std::fs::read_to_string(path).context("cannot read Bitcoin Core RPC cookie"))
        .transpose()?;
    let credentials = cookie.as_deref().map(cookie_credentials).transpose()?;
    #[cfg(all(target_os = "linux", feature = "brc20-execution"))]
    {
        use anyhow::ensure;
        let mut config = brc20_prog::Brc20ProgConfig::from_env();
        // Upstream defaults to signet. This command serves the pinned native
        // Bitcoin mainnet profile, including its mandatory execution traces.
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
        if let Some(user) = &args.brc20_engine_user {
            config.brc20_prog_rpc_server_user = Some(user.clone());
        }
        if let Some(password) = &args.brc20_engine_password {
            config.brc20_prog_rpc_server_password = Some(password.clone());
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
            config.bitcoin_rpc_user = user.to_owned();
            config.bitcoin_rpc_password = password.to_owned();
        }
        for listener in std::iter::once(&config.brc20_prog_rpc_server_url)
            .chain(config.brc20_prog_admin_rpc_server_url.iter())
        {
            let address: std::net::SocketAddr = listener
                .parse()
                .context("invalid BRC-20 listener address")?;
            ensure!(
                address.ip().is_loopback(),
                "BRC-20 execution listeners must use loopback addresses"
            );
        }
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "warn".into()),
            )
            .try_init();
        let server = brc20_prog::start(config).await.map_err(|_| {
            anyhow::anyhow!(
                "BRC-20 execution startup failed; check configuration and execution state"
            )
        })?;
        tokio::select! {
            () = server.clone().stopped() => {},
            () = shutdown_signal() => {
                server.stop().context("cannot stop BRC-20 execution server")?;
                server.stopped().await;
            }
        }
        Ok(())
    }
    #[cfg(not(all(target_os = "linux", feature = "brc20-execution")))]
    {
        let _ = credentials;
        bail!("bundled BRC-20 execution requires a Linux build with the brc20-execution feature");
    }
}

#[cfg(all(target_os = "linux", feature = "brc20-execution"))]
async fn shutdown_signal() {
    if let Ok(mut terminate) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
    } else {
        let _ = tokio::signal::ctrl_c().await;
    }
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
