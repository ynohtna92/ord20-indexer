use clap::Parser;
use ord_metaprotocols::config::Args;

fn native() -> Args {
    Args::try_parse_from([
        "test",
        "--bitcoin-native",
        "--chain",
        "bitcoin",
        "--network",
        "mainnet",
        "--protocol-profile",
        "standard",
    ])
    .unwrap()
}

#[test]
fn native_production_requires_complete_profile() {
    let args = native();
    assert!(args.native_index());
    assert!(args.validate().is_ok());
    for plugins in [vec!["brc20".into()], vec!["bns".into(), "brc20".into()]] {
        let mut args = native();
        args.plugins = plugins;
        assert!(args.validate().is_err());
    }
    let mut args = native();
    args.chain = ord_metaprotocols::config::Chain::Litecoin;
    assert!(args.validate().is_err());
}

#[test]
fn retired_repair_and_cutover_options_are_not_part_of_the_runtime_cli() {
    for flag in ["--brc20-repair", "--sns-repair", "--bitmap-repair"] {
        assert!(Args::try_parse_from(["test", flag]).is_err(), "{flag}");
    }
    for flag in ["--repair-source-dir", "--brc20-read-url", "--sns-read-url"] {
        assert!(
            Args::try_parse_from(["test", flag, "unused"]).is_err(),
            "{flag}"
        );
    }
    assert!(Args::try_parse_from(["test", "merge-bitmaps"]).is_err());
}

#[test]
fn embedded_execution_needs_no_private_http_credentials_and_batching_needs_undo() {
    let mut args = native();
    assert!(args.validate().is_ok());
    args.undo_retention_blocks = Some(9);
    assert!(args.validate().is_err());
}

#[test]
fn external_engine_options_are_removed() {
    for flag in [
        "--brc20-engine-url",
        "--brc20-engine-user",
        "--brc20-engine-password",
    ] {
        assert!(Args::try_parse_from(["test", flag, "unused"]).is_err());
    }
    assert!(Args::try_parse_from(["test", "--brc20-engine-embedded"]).is_err());
}
