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

#[test]
fn a_word_run_into_nvme_off_still_switches_the_drive_off() {
    for text in [
        &b"usb-keyboard=2,nvme=off"[..],
        b"usb-net=1,nvme=off",
        b"usb-net=1;NVME=OFF",
        b"trusted-dma=00:03.0,nvme=off",
        b"hot-plug-ports=00:1d.0,nvme=off",
    ] {
        assert!(parse(text).nvme_off, "{text:?}");
        assert!(iommu::config::asks_nvme_off(text), "{text:?}");
        // And it gives nothing: no device trusted, no port named.
        assert_eq!(Config::parse(text).trusted().count(), 0, "{text:?}");
    }
    assert!(parse(b"usb-keyboard=2;x").unknown && parse(b"usb-net=1 usb-net=2").unknown);
    // UTF-16, with its mark: nothing can be read, and that is said.
    let mut utf16 = vec![0xff, 0xfe];
    utf16.extend("nvme=off\r\n".encode_utf16().flat_map(u16::to_le_bytes));
    assert!(parse(&utf16).unknown);
    assert!(!iommu::config::asks_nvme_off(&utf16));
    assert!(!Config::parse(&utf16).shared_groups());
}
