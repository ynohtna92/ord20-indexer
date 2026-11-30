//! Isolated process regression: releasing free pages must retain live buffers and index state.
mod common;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn fragmented_free_heap_is_released_without_changing_live_data_or_index() {
    use common::{manifest, reference};
    use ord_metaprotocols::{config::Network, memory::release_unused_heap, store::Store};

    fn anonymous_bytes() -> u64 {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        status
            .lines()
            .find_map(|line| line.strip_prefix("RssAnon:"))
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse::<u64>()
            .unwrap()
            * 1024
    }

    fn live_value(store: &Store) -> Option<Vec<u8>> {
        store
            .read_bytes_many(&[b"memory-test/live".to_vec()])
            .unwrap()
            .pop()
            .flatten()
            .map(|bytes| bincode::deserialize(&bytes).unwrap())
    }

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("index.redb");
    let expected_manifest = manifest(Network::Mainnet);
    let store = Store::open_packed(&path, expected_manifest.clone(), Some(4), 16).unwrap();
    let expected_manifest = store.manifest.clone();
    let block = reference(0, "", 0);
    store
        .commit(block.clone(), |state| {
            state.put(b"memory-test/live", &vec![7u8; 65536])?;
            Ok(Default::default())
        })
        .unwrap();
    let before_status = serde_json::to_value(store.status().unwrap()).unwrap();

    // Small chunks stay below glibc's mmap threshold. Alternating live chunks
    // pin the surrounding arena, reproducing free interior pages after a peak.
    let mut chunks: Vec<Option<Vec<u8>>> = (0..2048)
        .map(|i| Some(vec![(i % 251) as u8; 65536]))
        .collect();
    for i in (0..chunks.len()).step_by(2) {
        chunks[i] = None;
    }
    let before = anonymous_bytes();
    assert_eq!(release_unused_heap(), Some(true));
    let after = anonymous_bytes();
    assert!(
        before.saturating_sub(after) >= 16 * 1024 * 1024,
        "expected freed interior pages to be returned: before={before}, after={after}"
    );
    for (i, chunk) in chunks.iter().enumerate() {
        if let Some(chunk) = chunk {
            assert!(chunk.iter().all(|byte| *byte == (i % 251) as u8));
        }
    }
    assert_eq!(
        serde_json::to_value(store.status().unwrap()).unwrap(),
        before_status
    );
    assert_eq!(live_value(&store), Some(vec![7; 65536]));
    drop(store);
    let reopened = Store::open_packed(&path, expected_manifest.clone(), Some(4), 16).unwrap();
    assert_eq!(reopened.manifest, expected_manifest);
    assert_eq!(reopened.tip().unwrap().unwrap(), block);
    assert_eq!(live_value(&reopened), Some(vec![7; 65536]));
    reopened.rollback_tip().unwrap();
    assert!(reopened.tip().unwrap().is_none());
    assert!(live_value(&reopened).is_none());
}
