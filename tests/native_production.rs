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
        "--brc20-engine-url",
        "http://127.0.0.1:18546",
        "--brc20-engine-user",
        "test",
        "--brc20-engine-password",
        "test-only",
    ])
    .unwrap()
}

#[test]
fn native_production_requires_complete_profile_and_private_engine() {
    let args = native();
    assert!(args.native_index());
    assert!(args.validate().is_ok());
    for plugins in [vec!["brc20".into()], vec!["bns".into(), "brc20".into()]] {
        let mut args = native();
        args.plugins = plugins;
        assert!(args.validate().is_err());
    }
    let mut args = native();
    args.brc20_engine_password = None;
    assert!(args.validate().is_err());
    let mut args = native();
    args.brc20_engine_url = None;
    assert!(args.validate().is_err());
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
