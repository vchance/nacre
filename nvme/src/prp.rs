//! Physical region pages for a buffer that is contiguous in the device's
//! address space.

use crate::controller::PAGE;

/// The two pointers of a command, and how many entries the list page holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Prps {
    /// PRP entry 1.
    pub first: u64,
    /// PRP entry 2: 0, the second page, or the list page.
    pub second: u64,
    /// Entries the list page must hold: the second page onwards. 0 if
    /// `second` is not the list.
    pub listed: usize,
}

/// The pointers for `bytes` bytes at page-aligned `at`, with the list page at
/// `list`. `None` for nothing, or more than one list page holds.
pub fn prps(at: u64, bytes: u64, list: u64) -> Option<Prps> {
    let page = PAGE as u64;
    if bytes == 0 || at % page != 0 || at.checked_add(bytes).is_none() {
        return None;
    }
    let pages = bytes.div_ceil(page);
    Some(match pages {
        1 => Prps { first: at, second: 0, listed: 0 },
        2 => Prps { first: at, second: at + page, listed: 0 },
        n if n - 1 <= page / 8 => Prps { first: at, second: list, listed: (n - 1) as usize },
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_two_three_and_512_pages() {
        let (at, list) = (0x2000_0000, 0x9000);
        let p = |first, second, listed| Some(Prps { first, second, listed });
        assert_eq!(prps(at, 512, list), p(at, 0, 0));
        assert_eq!(prps(at, 4096, list), p(at, 0, 0));
        assert_eq!(prps(at, 4097, list), p(at, at + 4096, 0));
        assert_eq!(prps(at, 3 * 4096, list), p(at, list, 2));
        assert_eq!(prps(at, 2 << 20, list), p(at, list, 511));
        assert_eq!(prps(at, 513 * 4096, list), p(at, list, 512));
        assert_eq!(prps(at, 514 * 4096, list), None);
        assert_eq!(prps(at, 0, list), None);
        assert_eq!(prps(at + 512, 512, list), None);
    }
}
