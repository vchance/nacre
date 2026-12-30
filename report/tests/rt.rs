use nacre_report::{rt_report, Lines};

fn made(ring: &str) -> (String, Option<&'static str>) {
    let bytes = ring.as_bytes();
    let get = |i: usize| bytes.get(i).copied();
    let mut into = vec![0; 4096];
    let (used, why) = rt_report(&Lines { get: &get, len: bytes.len(), lost: false }, "abc1234", &mut into);
    (String::from_utf8(into[..used].to_vec()).unwrap(), why)
}

const WHOLE: &str = "rtr: phase idle\nrtr: timer idle all: n=1\nrtr: quiet\nrtr: program end\nrtr: stop\n\
                     rtr: hold idle all: n=2\nrtr: kernel end\n";

#[test]
fn a_whole_report_holds_the_figures_and_no_steering_lines() {
    let (text, why) = made(WHOLE);
    assert_eq!(why, None);
    assert!(text.starts_with("nacre real-time response report, revision abc1234\n"));
    assert!(text.contains("\ntimer idle all: n=1\nhold idle all: n=2\n"), "{text}");
    assert!(text.ends_with("report: end\n"));
    assert!(!text.contains("phase") && !text.contains("quiet") && !text.contains("program end"));
}

#[test]
fn a_report_that_is_not_whole_says_why_and_does_not_end() {
    for ring in [
        WHOLE.replace("rtr: kernel end\n", ""),
        WHOLE.replace("rtr: program end\n", ""),
        format!("{WHOLE}nvr-lost\n"),
    ] {
        let (text, why) = made(&ring);
        assert!(why.is_some(), "{ring}");
        assert!(text.contains("INCOMPLETE: ") && !text.contains("report: end"), "{text}");
    }
}
