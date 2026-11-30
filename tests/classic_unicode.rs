use bitcoin::hashes::{sha256, Hash, HashEngine};
use ord_metaprotocols::plugins::classic_unicode;

// Captured from the deployed Rust 1.90 / Unicode 16 implementation before the
// compiler upgrade. Covers every scalar, whitespace/control and sigma context.
const UNICODE16_DIGEST: &str = "6efe32b02eee7b65bf3fb7a3ce7940e1de9302b053dc7495a39b86216310af0b";

#[test]
fn classic_rules_match_the_complete_unicode16_reference() {
    assert_eq!(classic_unicode::VERSION, (16, 0, 0));
    let reference_compiler = std::char::UNICODE_VERSION == (16, 0, 0);
    let mut digest = sha256::Hash::engine();
    for cp in 0..=0x10ffff {
        let Some(c) = char::from_u32(cp) else {
            continue;
        };
        if reference_compiler {
            assert_eq!(
                classic_unicode::is_whitespace(c),
                c.is_whitespace(),
                "U+{cp:X}"
            );
            assert_eq!(classic_unicode::is_control(c), c.is_control(), "U+{cp:X}");
        }
        digest.input(&[
            u8::from(classic_unicode::is_whitespace(c)),
            u8::from(classic_unicode::is_control(c)),
        ]);
        for text in [
            c.to_string(),
            format!("A\u{3a3}{c}"),
            format!("A\u{3a3}{c}A"),
            format!("A{c}\u{3a3}"),
        ] {
            let frozen = classic_unicode::lowercase(&text);
            if reference_compiler {
                assert_eq!(frozen, text.to_lowercase(), "U+{cp:X}: {text:?}");
            }
            digest.input(&(frozen.len() as u32).to_le_bytes());
            digest.input(frozen.as_bytes());
        }
    }
    let digest = sha256::Hash::from_engine(digest).to_string();
    println!("Unicode 16 reference digest: {digest}");
    assert_eq!(digest, UNICODE16_DIGEST);
}
