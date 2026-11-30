mod common;
use common::*;
use ord_metaprotocols::{config::Network, store::Store, types::BlockStats};

#[test]
fn chain_retention_defaults_and_cli_overrides_are_independent_of_environment() {
    use clap::{CommandFactory, FromArgMatches};
    use ord_metaprotocols::config::{Args, Chain};
    let command = || {
        Args::command()
            .mut_arg("chain", |arg| arg.env(None::<&str>))
            .mut_arg("undo_retention_blocks", |arg| {
                assert_eq!(arg.get_env().unwrap(), "UNDO_RETENTION_BLOCKS");
                arg.env(None::<&str>)
            })
    };
    for (chain, name, expected) in [
        (Chain::Bitcoin, "bitcoin", 106),
        (Chain::Litecoin, "litecoin", 26),
        (Chain::Dogecoin, "dogecoin", 106),
    ] {
        let args = Args::from_arg_matches(
            &command()
                .try_get_matches_from(["test", "--chain", name])
                .unwrap(),
        )
        .unwrap();
        assert_eq!(args.chain, chain);
        assert_eq!(args.undo_retention_blocks, None);
        assert_eq!(args.undo_retention_blocks(), expected);
        let args = Args::from_arg_matches(
            &command()
                .try_get_matches_from(["test", "--chain", name, "--undo-retention-blocks", "144"])
                .unwrap(),
        )
        .unwrap();
        assert_eq!(args.undo_retention_blocks(), 144);
    }
    assert!(command()
        .try_get_matches_from(["test", "--undo-retention-blocks", "0"])
        .is_err());
    assert!(command()
        .try_get_matches_from(["test", "--undo-retention-blocks", "-1"])
        .is_err());
}

#[test]
fn lowering_retention_on_restart_prunes_on_commit_and_preserves_protocol_state() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("index.redb");
    let store = Store::open_retained(&path, manifest(Network::Mainnet), 10).unwrap();
    let mut previous = String::new();
    for height in 0..10 {
        let block = reference(height, &previous, 0);
        previous = block.hash.clone();
        store
            .commit(block, |state| {
                state.put(b"height", &height)?;
                Ok(BlockStats::default())
            })
            .unwrap();
    }
    let before = store.snapshot_hash().unwrap();
    drop(store);
    let store = Store::open_retained(&path, manifest(Network::Mainnet), 3).unwrap();
    assert_eq!(store.snapshot_hash().unwrap(), before);
    assert_eq!(store.status().unwrap().undo_retention_blocks, Some(3));
    assert_eq!(store.status().unwrap().undo_blocks, 10);
    store
        .commit(reference(10, &previous, 0), |_| Ok(BlockStats::default()))
        .unwrap();
    let status = store.status().unwrap();
    assert_eq!(status.undo_blocks, 3);
    assert_eq!(status.undo_start_height, Some(8));
    store.ensure_rollback_to(Some(7)).unwrap();
    assert!(store.ensure_rollback_to(Some(6)).is_err());
    for _ in 0..3 {
        store.rollback_tip().unwrap();
    }
    assert_eq!(store.tip().unwrap().unwrap().height, 7);
    assert!(store.rollback_tip().is_err());
}

#[test]
fn expired_undo_is_pruned_atomically_and_deep_reorg_checks_preserve_state() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("index.redb");
    let store = Store::open_retained(&path, manifest(Network::Mainnet), 3).unwrap();
    let mut previous = String::new();
    for height in 0..10 {
        let block = reference(height, &previous, 0);
        previous = block.hash.clone();
        store
            .commit(block, |state| {
                state.put(b"height", &height)?;
                Ok(BlockStats::default())
            })
            .unwrap();
    }
    let status = store.status().unwrap();
    assert_eq!(status.undo_blocks, 3);
    assert_eq!(status.undo_start_height, Some(7));
    assert_eq!(status.undo_retention_blocks, Some(3));
    assert!(status.undo_bytes > 0);
    let before = store.snapshot_hash().unwrap();
    assert!(store.ensure_rollback_to(Some(5)).is_err());
    assert!(store.ensure_rollback_to(None).is_err());
    assert_eq!(store.snapshot_hash().unwrap(), before);
    assert_eq!(store.tip().unwrap().unwrap().height, 9);
    store.ensure_rollback_to(Some(6)).unwrap();
    for _ in 0..3 {
        store.rollback_tip().unwrap();
    }
    assert_eq!(store.tip().unwrap().unwrap().height, 6);
    assert_eq!(store.status().unwrap().undo_bytes, 0);
    assert!(store.rollback_tip().is_err());
    drop(store);
    let store = Store::open(&path, manifest(Network::Mainnet)).unwrap();
    assert_eq!(store.status().unwrap().undo_retention_blocks, Some(3));
    let parent = store.tip().unwrap().unwrap().hash;
    store
        .commit(reference(7, &parent, 1), |state| {
            state.put(b"height", &7u32)?;
            Ok(BlockStats::default())
        })
        .unwrap();
    assert_eq!(store.status().unwrap().undo_blocks, 1);
    let before = store.status().unwrap();
    assert!(store
        .commit(
            reference(8, &store.tip().unwrap().unwrap().hash, 1),
            |state| {
                state.put(b"height", &8u32)?;
                anyhow::bail!("fail before prune")
            }
        )
        .is_err());
    let after = store.status().unwrap();
    assert_eq!(before.undo_bytes, after.undo_bytes);
    assert_eq!(before.indexed_tip, after.indexed_tip);
}
