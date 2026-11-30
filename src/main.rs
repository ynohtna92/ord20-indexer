use anyhow::{ensure, Result};
use clap::Parser;
use ord_metaprotocols::{
    api::{self, AppState},
    config::{Args, Command},
    indexer::{Indexer, RuntimeStatus},
    plugins::Registry,
    source::Core,
    store::{Manifest, Store},
};
use std::sync::{Arc, RwLock};
use tokio::sync::watch;

#[tokio::main]
async fn main() -> Result<()> {
    dotenv::dotenv().ok();
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("warn,ord_metaprotocols=info"),
    )
    .init();
    let args = Args::parse();
    if let Some(Command::Brc20Execution) = &args.command {
        return ord_metaprotocols::plugins::brc20::runtime::run(&args).await;
    }
    if let Some(Command::StateHashes {
        plugin,
        url: Some(url),
        height,
        block_hash,
    }) = &args.command
    {
        return ord_metaprotocols::state_hash::fetch(
            url,
            plugin.as_deref(),
            *height,
            block_hash.as_deref(),
        )
        .await;
    }
    if let Some(Command::Monitor {
        url,
        interval,
        once,
    }) = &args.command
    {
        return ord_metaprotocols::monitor::run(url, *interval, *once).await;
    }
    args.validate()?;
    let registry = Arc::new(if args.native_index() {
        let url = args.brc20_engine_url.clone().expect("validated engine URL");
        let auth = args
            .brc20_engine_user
            .clone()
            .zip(args.brc20_engine_password.clone());
        tokio::task::spawn_blocking(move || {
            let rpc = ord_metaprotocols::plugins::brc20::execution::HttpRpc::new(&url, auth)?;
            let engine = Arc::new(ord_metaprotocols::plugins::brc20::execution::Engine::new(
                Arc::new(rpc),
            ));
            Registry::with_bitcoin_native(engine)
        })
        .await??
    } else {
        Registry::with_profile(
            args.chain,
            args.network,
            &args.plugins,
            args.protocol_profile,
        )?
    });
    let command = args.command.as_ref().unwrap_or(&Command::Run);
    let path = args.data_dir.join("index.redb");
    if matches!(
        command,
        Command::Status
            | Command::Query { .. }
            | Command::StateHashes { .. }
            | Command::RebuildBrc20Engine
    ) {
        ensure!(path.is_file(), "database does not exist at {}; status/query never create an index. Use monitor --once or GET /v1/status for the running service, or set --data-dir to the existing database directory", path.display());
    }
    let manifest = Manifest::new(args.network, &registry);
    let retention = if matches!(
        command,
        Command::Status | Command::Query { .. } | Command::StateHashes { .. }
    ) {
        None
    } else {
        Some(args.undo_retention_blocks())
    };
    let store = Arc::new(Store::open_packed(
        &path,
        manifest,
        retention,
        args.database_cache_mib,
    )?);
    if args.native_index() {
        store.set_minimum_free_bytes(u64::from(args.min_free_gib) * 1024 * 1024 * 1024)?;
    }
    if matches!(command, Command::RebuildBrc20Engine) {
        let registry = registry.clone();
        let blocks = tokio::task::spawn_blocking(move || {
            registry
                .plugin("brc20")
                .and_then(|p| p.engine())
                .expect("validated native registry")
                .rebuild_from_native(&store)
        })
        .await??;
        println!("Rebuilt {blocks} execution blocks from local committed native history; native protocol rows were preserved");
        return Ok(());
    }
    match command {
        Command::StateHashes {
            plugin,
            height,
            block_hash,
            ..
        } => {
            println!(
                "{}",
                serde_json::to_string_pretty(&store.state_hashes(
                    &registry,
                    plugin.as_deref(),
                    *height,
                    block_hash.as_deref()
                )?)?
            );
            return Ok(());
        }
        Command::Status => {
            println!("{}", serde_json::to_string_pretty(&store.status()?)?);
            return Ok(());
        }
        Command::Query { plugin, key } => {
            ensure!(
                registry.info().iter().any(|info| &info.id == plugin),
                "plugin is not enabled"
            );
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &store.query_snapshot(format!("plugin/{plugin}/{key}").as_bytes())?
                )?
            );
            return Ok(());
        }
        _ => {}
    }
    let mut core = Core::new(&args)?;
    core.initialize().await?;
    core.require_transaction_index().await?;
    let runtime = Arc::new(RwLock::new(RuntimeStatus::default()));
    let indexer = Indexer {
        core,
        store: store.clone(),
        registry: registry.clone(),
        runtime: runtime.clone(),
        prefetch: args.prefetch as usize,
    };
    let (shutdown_sender, shutdown) = watch::channel(false);
    let signal_sender = shutdown_sender.clone();
    tokio::spawn(async move {
        shutdown_signal().await;
        let _ = signal_sender.send(true);
    });
    let once = matches!(command, Command::Index { once: true });
    if matches!(command, Command::Run) {
        let listener = tokio::net::TcpListener::bind(args.bind).await?;
        let reporter = if args.opi_reporting {
            let reporter = ord_metaprotocols::opi_report::Reporter::new(
                &args.opi_report_url,
                &args.opi_report_name,
            )?;
            let store = store.clone();
            let runtime = runtime.clone();
            let shutdown = shutdown.clone();
            Some(tokio::spawn(async move {
                reporter.run(store, runtime, shutdown).await;
            }))
        } else {
            None
        };
        log::info!("Read-only API listening on {}", args.bind);
        let state = AppState {
            store,
            registry,
            runtime,
        };
        let app = api::router(state);
        let mut api_shutdown = shutdown.clone();
        let api = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                while !*api_shutdown.borrow() {
                    if api_shutdown.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await
        });
        let result = indexer.run(false, shutdown).await;
        let _ = shutdown_sender.send(true);
        if let Some(reporter) = reporter {
            reporter.await?;
        }
        api.await??;
        result?;
    } else {
        indexer.run(once, shutdown).await?;
    }
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        if let Ok(mut terminate) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! {_=tokio::signal::ctrl_c()=>{},_=terminate.recv()=>{}}
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
