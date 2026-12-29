use console::date::{Stamp, parse};
use console::shell::{Command, DateCommand, ParseError, parse as line};

#[test]
fn a_day_and_a_time_are_seconds_since_1970() {
    assert_eq!(parse("1970-01-01", "00:00:00"), Some(0));
    assert_eq!(parse("2024-01-01", "00:00:00"), Some(1_704_067_200));
    assert_eq!(parse("2027-03-01", "12:00"), Some(1_803_902_400));
    assert_eq!(parse("2027-03-01", "12:00:00Z"), Some(1_803_902_400));
    // A leap day, and the one that is not.
    assert_eq!(parse("2028-02-29", "23:59:59"), Some(1_835_481_599));
    assert_eq!(parse("2100-02-29", "00:00:00"), None);
    assert!(parse("2000-02-29", "00:00:00").is_some());
    // The last year the clock carries (2^63 ns), and the first it cannot.
    assert!(parse("2261-12-31", "23:59:59").is_some());
    assert_eq!(parse("2262-01-01", "00:00:00"), None);
    assert_eq!(parse("1969-12-31", "23:59:59"), None);
}

#[test]
fn only_that_form_is_read() {
    for (day, time) in [
        ("2027-3-01", "12:00"), ("27-03-01", "12:00"), ("2027/03/01", "12:00"), ("2027-13-01", "12:00"), ("2027-00-10", "12:00"),
        ("2027-04-31", "12:00"), ("2027-03-00", "12:00"), ("2027-03-01-01", "12:00"), ("2027-03-01", "24:00"), ("2027-03-01", "12:60"),
        ("2027-03-01", "12:00:60"), ("2027-03-01", "12"), ("2027-03-01", "1:00"), ("2027-03-01", "12:00:00:00"), ("2027-03-01", ""),
        ("", "12:00"), ("2027-03-01", "12:00+01:00"), ("2027-03-01", "+2:00"), ("2027-03-01", "-1:00"), ("+027-03-01", "12:00"),
        ("2027-03-01", "12:00 "), (" 2027-03-01", "12:00"), ("２０２７-03-01", "12:00"),
    ] {
        assert_eq!(parse(day, time), None, "{day} {time}");
    }
}

#[test]
fn a_stamp_reads_back() {
    for seconds in [1_704_067_200, 1_803_902_400, 1_835_481_599, 4_102_444_800, 9_214_646_399] {
        let text = Stamp(seconds).to_string();
        let (day, rest) = text.split_once(' ').unwrap();
        let time = rest.strip_suffix(" UTC").unwrap();
        assert_eq!(parse(day, time), Some(seconds), "{text}");
    }
    assert_eq!(Stamp(1_803_902_400).to_string(), "2027-03-01 12:00:00 UTC");
}

#[test]
fn the_command_is_date_and_date_set() {
    assert_eq!(line(b"date"), Ok(Command::Date(DateCommand::Show)));
    assert_eq!(line(b"date set 2027-03-01 12:00:00"), Ok(Command::Date(DateCommand::Set(1_803_902_400))));
    assert_eq!(line(b"date set 2027-03-01T12:00:00"), Ok(Command::Date(DateCommand::Set(1_803_902_400))));
    assert_eq!(line(b"date  set\t2027-03-01   12:00"), Ok(Command::Date(DateCommand::Set(1_803_902_400))));
    assert_eq!(line(b"date set"), Err(ParseError::Missing));
    assert_eq!(line(b"date set 2027-03-01"), Err(ParseError::Missing));
    assert_eq!(line(b"date set 2027-03-01 12:00 now"), Err(ParseError::Extra));
    assert_eq!(line(b"date set 2027-03-01T"), Err(ParseError::Date));
    assert_eq!(line(b"date set tomorrow noon"), Err(ParseError::Date));
    assert_eq!(line(b"date now"), Err(ParseError::Unknown));
    assert_eq!(line(b"date 2027-03-01 12:00"), Err(ParseError::Unknown));
    assert_eq!(line(b"date show"), Err(ParseError::Unknown));
}
