//! When a certificate says it holds. Only for a certificate that the TLS
//! client has already verified: nothing here checks anything.

/// One DER value: its tag, its content, and what follows it.
fn value(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&[tag, first], rest) = input.split_first_chunk()?;
    let (length, rest) = if first < 0x80 {
        (usize::from(first), rest)
    } else {
        let bytes = usize::from(first & 0x7f);
        if bytes == 0 || bytes > 3 {
            return None;
        }
        let (digits, rest) = rest.split_at_checked(bytes)?;
        (digits.iter().fold(0, |n, &b| n << 8 | usize::from(b)), rest)
    };
    let (content, after) = rest.split_at_checked(length)?;
    Some((tag, content, after))
}

/// A `UTCTime` or `GeneralizedTime` in UTC as nanoseconds since 1970.
fn moment(tag: u8, text: &[u8]) -> Option<u64> {
    let digits = text.strip_suffix(b"Z")?;
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let number = |at: &[u8]| at.iter().fold(0i64, |n, &d| n * 10 + i64::from(d - b'0'));
    let (year, rest) = match (tag, digits.len()) {
        (0x17, 12) => {
            let (y, rest) = digits.split_at(2);
            let y = number(y);
            (if y < 50 { 2000 + y } else { 1900 + y }, rest)
        }
        (0x18, 14) => {
            let (y, rest) = digits.split_at(4);
            (number(y), rest)
        }
        _ => return None,
    };
    let mut two = rest.chunks_exact(2).map(number);
    let (month, day, hour, minute, second) = (two.next()?, two.next()?, two.next()?, two.next()?, two.next()?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    // Days since 1970-01-01, counting from March so that the leap day is last.
    let y = year - i64::from(month <= 2);
    let (era, of_era) = (y.div_euclid(400), y.rem_euclid(400));
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468;
    let seconds = days * 86_400 + hour * 3600 + minute * 60 + second;
    Some(u64::try_from(seconds).unwrap_or(0).saturating_mul(1_000_000_000))
}

/// The `notBefore` and `notAfter` of a certificate in DER.
pub fn validity(certificate: &[u8]) -> Option<(u64, u64)> {
    let (0x30, whole, _) = value(certificate)? else { return None };
    let (0x30, mut fields, _) = value(whole)? else { return None };
    // The version, if it is written out.
    if fields.first() == Some(&0xa0) {
        fields = value(fields)?.2;
    }
    // Serial number, signature algorithm, issuer.
    for _ in 0..3 {
        fields = value(fields)?.2;
    }
    let (0x30, dates, _) = value(fields)? else { return None };
    let (from_tag, from, rest) = value(dates)?;
    let (to_tag, to, _) = value(rest)?;
    Some((moment(from_tag, from)?, moment(to_tag, to)?))
}
