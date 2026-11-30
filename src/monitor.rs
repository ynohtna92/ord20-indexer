use crate::progress::ProgressSnapshot;
use anyhow::{ensure, Context, Result};
use reqwest::{Client, Url};
use serde::Deserialize;
use std::{
    io::{self, IsTerminal, Write},
    time::Duration,
};

#[derive(Deserialize)]
struct Status {
    runtime: Runtime,
    progress: ProgressSnapshot,
}
#[derive(Deserialize)]
struct Runtime {
    phase: String,
    last_error: Option<String>,
}

async fn fetch(client: &Client, url: &Url) -> Result<Status> {
    let mut response = client.get(url.clone()).send().await?.error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= 1024 * 1024,
            "status response is too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).context("status response has no supported progress metrics")
}

/// Read the running API. Never opens a database or connects to Core.
pub async fn run(url: &str, interval_seconds: u64, once: bool) -> Result<()> {
    let url = Url::parse(url).context("invalid API URL")?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "API URL must be HTTP(S) without credentials, query or fragment"
    );
    let url = url.join("/v1/status")?;
    let client = Client::builder().timeout(Duration::from_secs(10)).build()?;
    let terminal = io::stdout().is_terminal();
    let stop = tokio::signal::ctrl_c();
    tokio::pin!(stop);
    loop {
        let result = tokio::select! { _=&mut stop=>break, result=fetch(&client,&url)=>result };
        match result {
            Ok(status) => {
                if terminal && !once {
                    print!("\x1b[H\x1b[2J");
                }
                println!("{}", status.progress.display(&status.runtime.phase));
                if let Some(error) = status.runtime.last_error {
                    println!("Error: {error}");
                }
                io::stdout().flush()?;
            }
            Err(error) => {
                if once {
                    return Err(error);
                }
                eprintln!("Status unavailable: {error:#}; retrying");
            }
        }
        if once {
            break;
        }
        tokio::select! { _=&mut stop=>break, _=tokio::time::sleep(Duration::from_secs(interval_seconds))=>{} }
    }
    Ok(())
}
