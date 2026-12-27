//! The kernel's parser of the boot options and the root task's agree on which
//! words there are (`nacre_usb::words`).

use iommu::config::Config;
use nacre_usb::options::parse;
use nacre_usb::words::{FROM_KERNEL, KERNEL, ROOT, is_in};

/// A word of the entry `known`, with a value that both can read.
fn word(known: &[u8]) -> Vec<u8> {
    let mut word = known.to_vec();
    if known.ends_with(b"=") {
        word.extend_from_slice(if known.starts_with(b"usb") { b"2" } else { b"0:1.0" });
    }
    word
}

#[test]
fn neither_parser_calls_a_word_of_the_others_a_mistake() {
    for &known in KERNEL.iter().chain(ROOT) {
        let text = word(known);
        let config = Config::parse(&text);
        assert_eq!(config.ignored, 0, "{text:?}");
        assert_eq!(config.usb_words, usize::from(ROOT.contains(&known)), "{text:?}");
        assert!(!parse(&text).unknown, "{text:?}");
    }
    let text = b"nmve=off";
    assert_eq!(Config::parse(text).ignored, 1);
    assert!(parse(text).unknown);
}

/// Every byte string of a parser's source that looks like an option is in the
/// list: a word added to one parser alone fails here.
#[test]
fn every_word_in_a_parsers_source_is_in_the_list() {
    for source in [include_str!("../src/config.rs"), include_str!("../../usb/src/options.rs")] {
        let mut found = 0;
        for text in source.split("b\"").skip(1) {
            let literal = text.split('"').next().unwrap().as_bytes();
            let option = literal.len() > 1
                && literal.contains(&b'-') | literal.contains(&b'=')
                && literal.iter().all(|&b| b.is_ascii_lowercase() || b == b'-' || b == b'=');
            if option {
                found += 1;
                let listed = [KERNEL, ROOT, FROM_KERNEL].iter().any(|list| is_in(literal, list));
                assert!(listed, "{} is not in nacre_usb::words", String::from_utf8_lossy(literal));
            }
        }
        assert!(found > 0);
    }
}
