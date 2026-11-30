//! Self-contained contract tests. No upstream implementation is compiled or executed.
use ord_metaprotocols::{
    envelope::Payload,
    plugins::{
        names::{sns_name, sns_namespace},
        tokens::{token_amount, token_decimals},
    },
};
use serde_json::{json, Value};

#[test]
fn json_numbers_must_pass_the_finite_number_gate() {
    use ord_metaprotocols::plugins::tokens::token_json;
    assert!(token_json(br#"{"p":"brc-20","extra":1e999}"#).is_none());
    assert!(token_json(br#"{"p":"brc-20","extra":[-1e999]}"#).is_none());
    assert!(token_json(br#"{"p":"brc-20","extra":1e100}"#).is_some());
    assert!(token_json(br#"{"p":"brc-20","extra":0.00000000000000000001}"#).is_some());
}

#[test]
fn token_fields_follow_the_decimal_contract() {
    assert_eq!(token_decimals(None), Some(18));
    for (value, expected) in [
        (Value::Null, Some(18)),
        (json!(0), Some(18)),
        (json!(19), Some(18)),
        (json!(true), Some(18)),
        (json!([]), Some(18)),
        (json!({}), Some(18)),
        (json!("0"), Some(0)),
        (json!("18"), Some(18)),
        (json!("00018"), Some(18)),
        (json!(""), None),
        (json!("19"), None),
        (json!("256"), None),
        (json!("-1"), None),
        (json!("+1"), None),
        (json!("1.0"), None),
        (json!("1e1"), None),
        (json!(" 1"), None),
        (json!("1 "), None),
        (json!("no"), None),
        (json!("\u{661}"), None),
    ] {
        assert_eq!(token_decimals(Some(&value)), expected, "{value}");
    }
    const SCALE: u128 = 1_000_000_000_000_000_000;
    // Exact value at precision 18 and minimum precision required by the input's
    // spelling. Mathematical expectations replace the copied reference parser.
    let cases = [
        ("0", Some((0, 0))),
        ("00", Some((0, 0))),
        ("0.0", Some((0, 1))),
        ("1", Some((SCALE, 0))),
        ("0001", Some((SCALE, 0))),
        ("1.0", Some((SCALE, 1))),
        ("1.00", Some((SCALE, 2))),
        ("0.01", Some((10_000_000_000_000_000, 2))),
        ("1.001", Some((1_001_000_000_000_000_000, 3))),
        ("0.000000000000000001", Some((1, 18))),
        (
            "18446744073709551615",
            Some(((u64::MAX as u128) * SCALE, 0)),
        ),
        (
            "18446744073709551615.000000000000000000",
            Some(((u64::MAX as u128) * SCALE, 18)),
        ),
        (".1", None),
        ("1.", None),
        ("0.0000000000000000001", None),
        ("18446744073709551615.1", None),
        ("18446744073709551616", None),
        ("340282366920938463463374607431768211455", None),
        ("-1", None),
        ("+1", None),
        ("1e2", None),
        ("NaN", None),
        ("Infinity", None),
        (" 1", None),
        ("1 ", None),
        ("\u{661}", None),
        ("1..0", None),
        ("", None),
    ];
    for decimals in 0..=18 {
        for allow_zero in [false, true] {
            for (value, exact) in cases {
                let expected = exact
                    .filter(|(amount, minimum)| {
                        decimals >= *minimum && (allow_zero || *amount != 0)
                    })
                    .map(|(amount, _)| amount / 10u128.pow((18 - decimals) as u32));
                assert_eq!(
                    token_amount(value, decimals, allow_zero).map(|n| n.0),
                    expected,
                    "{value:?}, decimals={decimals}, zero={allow_zero}"
                );
            }
        }
    }
}

#[test]
fn sns_names_and_namespaces_match_captured_behavior() {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/sns-parsing.json")).unwrap();
    assert_eq!(fixture["revision"], ord_metaprotocols::event_hash::REVISION);
    for case in fixture["cases"].as_array().unwrap() {
        let body = case["body"].as_str().unwrap();
        assert_eq!(
            sns_name(body),
            case["name"].as_str().map(str::to_string),
            "name {body:?}"
        );
        assert_eq!(
            sns_namespace(body),
            case["namespace"].as_str().map(str::to_string),
            "namespace {body:?}"
        );
    }
}

#[test]
fn protocol_parent_uses_fixed_width_and_big_endian_index() {
    for (suffix, expected) in [
        (vec![], Some(0)),
        (vec![1], Some(16777216)),
        (vec![2, 1], Some(33619968)),
        (vec![1, 0], None),
        (vec![0, 0, 0, 0], Some(0)),
        (vec![0, 0, 0, 1], Some(1)),
        (vec![1, 0, 0, 0], Some(16777216)),
        (vec![1, 2, 3, 4, 5], None),
    ] {
        let mut parent = vec![1; 32];
        parent.extend(suffix);
        let payload = Payload {
            parent: Some(parent),
            ..Default::default()
        };
        assert_eq!(
            payload.protocol_parent(),
            expected.map(|index| format!("{}i{index}", "01".repeat(32)))
        );
    }
}
