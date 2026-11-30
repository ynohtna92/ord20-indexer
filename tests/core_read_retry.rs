use clap::Parser;
use ord_metaprotocols::{config::Args, source::Core};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn peer(
    failures: usize,
    status: u16,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    let task = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut data = Vec::new();
            let mut buffer = [0u8; 4096];
            let body = loop {
                let n = socket.read(&mut buffer).await.unwrap();
                if n == 0 {
                    break None;
                }
                data.extend_from_slice(&buffer[..n]);
                if let Some(at) = data.windows(4).position(|window| window == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&data[..at]);
                    let length = headers
                        .lines()
                        .find_map(|line| {
                            line.split_once(':')
                                .filter(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                                .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if data.len() >= at + 4 + length {
                        break Some(data[at + 4..at + 4 + length].to_vec());
                    }
                }
            };
            let Some(body) = body else {
                continue;
            };
            let request: Value = serde_json::from_slice(&body).unwrap();
            let attempt = seen.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt <= failures {
                socket.shutdown().await.unwrap();
                continue;
            }
            let body =
                json!({"id":request["id"],"result":"verified-block-hash","error":null}).to_string();
            let response=format!("HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    (format!("http://{address}"), count, task)
}
fn core(url: &str, repair: bool) -> Core {
    let mut args = Args::parse_from(["test", "--chain", "bitcoin", "--rpc-url", url]);
    args.bitcoin_native = repair;
    Core::new(&args).unwrap()
}

#[tokio::test]
async fn native_core_read_retries_dropped_responses_and_returns_the_verified_reply() {
    let (url, count, task) = peer(2, 200).await;
    assert_eq!(
        core(&url, true).hash(10).await.unwrap(),
        "verified-block-hash"
    );
    assert_eq!(count.load(Ordering::SeqCst), 3);
    task.abort();
}

#[tokio::test]
async fn exhausted_read_retries_still_fail_closed_and_are_bounded() {
    let (url, count, task) = peer(100, 200).await;
    let error = core(&url, true).hash(10).await.unwrap_err();
    assert!(format!("{error:#}").contains("Core HTTP request failed"));
    assert_eq!(count.load(Ordering::SeqCst), 3);
    task.abort();
}

#[tokio::test]
async fn mutating_core_calls_and_classic_profiles_are_not_reissued() {
    for (repair, method) in [(true, "sendrawtransaction"), (false, "getblockhash")] {
        let (url, count, task) = peer(100, 200).await;
        assert!(core(&url, repair)
            .call::<Value>(method, json!([10]))
            .await
            .is_err());
        assert_eq!(count.load(Ordering::SeqCst), 1);
        task.abort();
    }
}

#[tokio::test]
async fn authentication_and_http_failures_are_not_retried() {
    let (url, count, task) = peer(0, 401).await;
    assert!(format!("{:#}", core(&url, true).hash(10).await.unwrap_err()).contains("HTTP 401"));
    assert_eq!(count.load(Ordering::SeqCst), 1);
    task.abort();
}
