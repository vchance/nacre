//! `nacre_net::http`: URLs, requests, and answers in any pieces from a server
//! that means harm.

use nacre_net::Ipv4Addr;
use nacre_net::http::*;
use proptest::prelude::*;

#[test]
fn urls() {
    let ok = |text| parse_url(text).map(|u| (u.host, u.port, u.path));
    assert_eq!(ok("http://example.com"), Ok(("example.com", 80, "")));
    assert_eq!(ok("HTTP://10.0.2.2:8080/a/b?c=d#e"), Ok(("10.0.2.2", 8080, "/a/b?c=d")));
    assert_eq!(ok("https://example.com/"), Ok(("example.com", 443, "/")));
    assert_eq!(ok("HTTPS://10.0.2.2:8443/a"), Ok(("10.0.2.2", 8443, "/a")));
    assert!(parse_url("https://a/").unwrap().secure && !parse_url("http://a/").unwrap().secure);
    for bad in [
        "", "example.com", "ftp://a/", "http://", "http:///x", "http://a:/x", "http://a:0/", "http://a:65536/", "http://a:+1/",
        "http://user@a/", "http://a:b@c/", "http://[::1]/", "http://a b/", "http://a/b c", "http://a/\r\nX: y", "http://a\r\n/",
        "http://a?b", "http://\u{e9}/", "http://a/\u{e9}",
    ] {
        assert_eq!(ok(bad), Err(UrlError::Malformed), "{bad:?}");
    }
    for bad in ["http://1.2.3/", "http://010.0.2.2/", "http://a..b/", "http://.a/", "https://256.1.1.1/", "http://1.2.3.4.5/"] {
        assert_eq!(ok(bad), Err(UrlError::Host), "{bad:?}");
    }
    // One final dot is a name's own, and is not part of what is used.
    assert_eq!(ok("http://example.com./x"), Ok(("example.com", 80, "/x")));
    assert_eq!(ok("https://localhost.:8443/"), Ok(("localhost", 8443, "/")));
    for bad in ["http://example.com../", "http://./", "http://a.b../", "http://1.2.3./", "http://..a/"] {
        assert!(parse_url(bad).is_err(), "{bad:?}");
    }
    // The `Host` line has the name without the dot.
    let mut out = [0; MAX_REQUEST];
    let n = request(&parse_url("http://example.com./x").unwrap(), &mut out).unwrap();
    assert!(out[..n].starts_with(b"GET /x HTTP/1.0\r\nHost: example.com\r\n"));
    assert_eq!((name("example.com."), name("example.com"), name("a.."), name("."), name("1.2.3."), name("")), (Some("example.com"), Some("example.com"), None, None, None, None));
    for good in ["http://a/", "http://a.b-c_d.example/", "http://1a/", "http://localhost:8080/", "http://10.0.2.2/", "http://a1.2b/"] {
        assert!(parse_url(good).is_ok(), "{good:?}");
    }
    assert_eq!(parse_url(&format!("http://{}/", "a".repeat(300))), Err(UrlError::TooLong));
    assert_eq!(parse_url(&format!("http://a/{}", "a".repeat(MAX_PATH))), Err(UrlError::TooLong));
}

#[test]
fn addresses() {
    assert_eq!(address("10.0.2.2"), Some(Ipv4Addr([10, 0, 2, 2])));
    assert_eq!(address("255.0.0.255"), Some(Ipv4Addr([255, 0, 0, 255])));
    for not in ["", "1.2.3", "1.2.3.4.5", "1.2.3.256", "1.2.3.", "a.b.c.d", "010.0.0.1", "1.2.3.+4", "1.2.3.4 "] {
        assert_eq!(address(not), None, "{not:?}");
    }
}

#[test]
fn the_longest_request_fits() {
    // 253 characters of host, in labels of at most 63.
    let host = [&"h".repeat(63), &"h".repeat(63), &"h".repeat(63), &"h".repeat(61)].map(String::as_str).join(".");
    assert_eq!(host.len(), 253);
    let url = format!("http://{host}:65535/{}", "p".repeat(MAX_PATH - 1));
    let mut out = [0; MAX_REQUEST];
    let n = request(&parse_url(&url).unwrap(), &mut out).unwrap();
    assert!(out[..n].ends_with(b"\r\n\r\n"));
    let n = request(&parse_url("http://a.test:81").unwrap(), &mut out).unwrap();
    assert!(out[..n].starts_with(b"GET / HTTP/1.0\r\nHost: a.test:81\r\n"));
    assert_eq!(request(&parse_url("http://a").unwrap(), &mut [0; 20]), None);
    // The port is named in `Host` unless it is the scheme's own.
    let mut host = |url: &str| {
        let n = request(&parse_url(url).unwrap(), &mut out).unwrap();
        String::from_utf8_lossy(&out[..n]).lines().nth(1).unwrap().to_string()
    };
    assert_eq!(host("https://a.test/"), "Host: a.test");
    assert_eq!(host("https://a.test:80/"), "Host: a.test:80");
    assert_eq!(host("https://a.test:8443/"), "Host: a.test:8443");
    assert_eq!(host("http://a.test:443/"), "Host: a.test:443");
    assert_eq!(host("http://a.test/"), "Host: a.test");
}

/// The whole request, so that nothing is added to it unnoticed: it goes to servers of others, and says nothing of the system or the machine.
#[test]
fn a_request_says_nothing_of_the_machine_that_sends_it() {
    let mut out = [0; MAX_REQUEST];
    let n = request(&parse_url("https://a.test/x").unwrap(), &mut out).unwrap();
    assert_eq!(&out[..n], b"GET /x HTTP/1.0\r\nHost: a.test\r\nUser-Agent: fetch\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n");
}

#[test]
fn an_answer_with_no_status_line_is_nothing_and_an_empty_one_is_nothing() {
    // TLS cannot tell an early close from an empty answer (docs/design-tls.md, T2): the shell asks the answer.
    assert_eq!(read(b"", 1), Err(HttpError::Short));
    for cut in [&b"H"[..], b"HTTP/1.1 200", b"HTTP/1.1 200 OK\r\n", b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n"] {
        assert_eq!(read(cut, 3), Err(HttpError::Short), "{cut:?}");
    }
    assert_eq!(read(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n", 3), Ok(vec![]));
    assert_eq!(read(b"hello\r\n\r\n", 3), Err(HttpError::Malformed));
}

#[test]
fn a_redirect_says_where_and_only_what_is_for_the_terminal() {
    let mut response = Response::new();
    let got = response.take(b"HTTP/1.1 302 Found\r\nLocation: https://a.test/x\r\n\r\n");
    assert_eq!(got, Err(HttpError::Status(302)));
    assert_eq!(response.location(), Location::At(b"https://a.test/x"));
    assert_eq!(redirect(b"https://a.test/x"), Redirect::Address("https://a.test/x"));
    assert_eq!(redirect(b"HTTPS://A.test/"), Redirect::Address("HTTPS://A.test/"));
    assert_eq!(redirect(b"/en-US/"), Redirect::Path("/en-US/"));
    assert_eq!(redirect(b"http://a.test/"), Redirect::Plain);
    for not in [&b""[..], b"https://", b"relative", b"//other.test/x", b"ftp://a.test/", b"/a\x1b[2J", b"https://a b", b"HTTPS://A.TEST/\xff"] {
        assert_eq!(redirect(not), Redirect::Unshown, "{not:?}");
    }
    assert_eq!(redirect(format!("https://{}", "a".repeat(200)).as_bytes()), Redirect::Unshown);
    assert_eq!(redirect(format!("/{}", "a".repeat(200)).as_bytes()), Redirect::Unshown);
}

/// The whole of an answer, a piece at a time.
fn read(answer: &[u8], piece: usize) -> Result<Vec<u8>, HttpError> {
    let mut response = Response::new();
    let mut content = Vec::new();
    for bytes in answer.chunks(piece.max(1)) {
        content.extend(response.take(bytes)?);
        if response.complete() {
            break;
        }
    }
    response.end().map(|()| content)
}

fn all_pieces(answer: &[u8]) -> Result<Vec<u8>, HttpError> {
    let whole = read(answer, answer.len());
    for piece in [1, 2, 3, 7, 64] {
        assert_eq!(read(answer, piece), whole, "in pieces of {piece}");
    }
    whole
}

#[test]
fn answers() {
    let ok = |answer: &str| all_pieces(answer.as_bytes()).map(|c| String::from_utf8(c).unwrap());
    assert_eq!(ok("HTTP/1.0 200 OK\r\nContent-Length: 5\r\n\r\nhello"), Ok("hello".into()));
    // Until the connection ends; a bare line feed; no reason.
    assert_eq!(ok("HTTP/1.1 200\nServer: x\n\nhello\r\n"), Ok("hello\r\n".into()));
    assert_eq!(ok("HTTP/1.1 200 OK\r\ncontent-LENGTH:5\r\nContent-Length: 5\r\n\r\nhellomore"), Ok("hello".into()));
    assert_eq!(ok("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"), Ok("".into()));
    assert_eq!(ok("HTTP/1.1 200 OK\r\nTransfer-Encoding: identity\r\n\r\nx"), Ok("x".into()));
    // A long line nobody looks at.
    assert_eq!(ok(&format!("HTTP/1.1 200 OK\r\nCookie: {}\r\n\r\nx", "c".repeat(9000))), Ok("x".into()));
}

#[test]
fn answers_that_are_refused() {
    let bad = |answer: &str| all_pieces(answer.as_bytes()).unwrap_err();
    assert_eq!(bad(""), HttpError::Short);
    assert_eq!(bad("HTTP/1.0 200 OK\r\nContent-Length: 6\r\n\r\nhello"), HttpError::Short);
    assert_eq!(bad("HTTP/1.0 200 OK\r\nContent-Length: 6\r\n"), HttpError::Short);
    assert_eq!(bad("HTTP/1.0 404 Not Found\r\nContent-Length: 1\r\n\r\nx"), HttpError::Status(404));
    assert_eq!(bad("HTTP/1.0 301 Moved\r\nLocation: http://b/\r\n\r\n"), HttpError::Status(301));
    assert_eq!(bad("HTTP/1.0 500 No\r\nContent-Encoding: gzip\r\n\r\n"), HttpError::Status(500));
    assert_eq!(bad("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"), HttpError::Encoded);
    assert_eq!(bad("HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\n\r\nx"), HttpError::Encoded);
    for malformed in [
        "SSH-2.0-x\r\n", "HTTP/2 200 OK\r\n", "HTTP/1.1  200 OK\r\n", "HTTP/1.1 20 OK\r\n", "HTTP/1.1 2000 OK\r\n", "HTTP/1.1 999 X\r\n", "\r\n",
        "HTTP/1.1 200 OK\r\nno colon\r\n", "HTTP/1.1 200 OK\r\n: x\r\n", "HTTP/1.1 200 OK\r\nA: b\r\n more\r\n",
        "HTTP/1.1 200 OK\r\n folded: x\r\n", "HTTP/1.1 200 OK\r\nContent-Length : 5\r\n",
        "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 6\r\n", "HTTP/1.1 200 OK\r\nContent-Length: 5, 5\r\n",
        "HTTP/1.1 200 OK\r\nContent-Length: -5\r\n", "HTTP/1.1 200 OK\r\nContent-Length: +5\r\n", "HTTP/1.1 200 OK\r\nContent-Length:\r\n",
        "HTTP/1.1 200 OK\r\nContent-Length: 18446744073709551616\r\n",
    ] {
        assert_eq!(bad(malformed), HttpError::Malformed, "{malformed:?}");
    }
    // A length whose digits go on past what is kept of a line.
    assert_eq!(bad(&format!("HTTP/1.1 200 OK\r\nContent-Length: {}5\r\n", "0".repeat(300))), HttpError::Malformed);
    let endless = "HTTP/1.1 200 OK\r\n".to_string() + &"X: y\r\n".repeat(MAX_HEAD / 6);
    assert_eq!(bad(&endless), HttpError::TooLong);
    assert_eq!(bad(&"H".repeat(MAX_HEAD + 1)), HttpError::TooLong);
}

proptest! {
    /// Any bytes, in any pieces: no panic, the same outcome however they are
    /// cut, and never more content than was said.
    #[test]
    fn any_bytes_in_any_pieces(
        head in prop_oneof![Just(""), Just("HTTP/1.1 200 OK\r\n"), Just("HTTP/1.0 200 OK\r\nContent-Length: 9\r\n\r\n"), Just("HTTP/1.0 200 OK\r\n\r\n")],
        noise in proptest::collection::vec(prop_oneof![any::<u8>(), Just(b'\n'), Just(b':'), Just(b'\r'), Just(b' ')], 0..600),
        piece in 1usize..50,
    ) {
        let bytes: Vec<u8> = head.bytes().chain(noise.iter().copied()).collect();
        let whole = read(&bytes, bytes.len());
        prop_assert_eq!(&read(&bytes, piece), &whole);
        if head.contains("Length") {
            prop_assert_eq!(whole.map(|c| c.len()), if noise.len() >= 9 { Ok(9) } else { Err(HttpError::Short) });
        }
    }

    #[test]
    fn a_url_never_puts_a_second_line_in_the_request(text in "http://[ -~\r\n]{0,40}") {
        if let Ok(url) = parse_url(&text) {
            let mut out = [0; MAX_REQUEST];
            let n = request(&url, &mut out).unwrap();
            prop_assert_eq!(out[..n].iter().filter(|&&b| b == b'\n').count(), 6);
        }
    }
}

/// What a redirect's head says of where it points.
fn location(head: &str) -> (HttpError, Option<Vec<u8>>, &'static str) {
    let mut response = Response::new();
    let error = response.take(head.as_bytes()).unwrap_err();
    match response.location() {
        Location::At(to) => (error, Some(to.to_vec()), "at"),
        Location::Nowhere => (error, None, "nowhere"),
        Location::TooLong => (error, None, "long"),
        Location::Twice => (error, None, "twice"),
    }
}

#[test]
fn a_location_is_kept_whole_up_to_its_limit() {
    let moved = |value: &str| format!("HTTP/1.1 302 Found\r\nLocation: {value}\r\n\r\n");
    for len in [1, 245, 246, 247, 900, MAX_LOCATION - 1, MAX_LOCATION] {
        let to = "a".repeat(len);
        assert_eq!(location(&moved(&to)), (HttpError::Status(302), Some(to.into_bytes()), "at"), "{len}");
    }
    for len in [MAX_LOCATION + 1, MAX_LOCATION + 60, MAX_LOCATION + 65, 9000] {
        assert_eq!(location(&moved(&"a".repeat(len))).2, "long", "{len}");
    }
    // The blanks before a value count to the line: one that did not fit is not followed cut.
    let blanks = format!("HTTP/1.1 302 Found\r\nLocation: {}/{}\r\n\r\n", " ".repeat(500), "a".repeat(1999));
    assert_eq!(location(&blanks).2, "long");
    assert_eq!(location(&moved("")).2, "nowhere");
    assert_eq!(location("HTTP/1.1 302 Found\r\n\r\n").2, "nowhere");
    assert_eq!(location("HTTP/1.1 302 Found\r\nLocation: /a\r\nlocation: /b\r\n\r\n").2, "twice");
    assert_eq!(location("HTTP/1.1 302 Found\r\nLocation: /a\r\nLocation: /a\r\n\r\n").2, "twice");
    // A content that is in chunks or compressed is not read, so it does not hide where the redirect points.
    let coded = "HTTP/1.1 302 Found\r\nTransfer-Encoding: chunked\r\nContent-Encoding: gzip\r\nLocation: /a\r\n\r\n";
    assert_eq!(location(coded), (HttpError::Status(302), Some(b"/a".to_vec()), "at"));
    // The longer room is the `Location`'s alone: a header's name ends where it did.
    let long_name = format!("HTTP/1.1 200 OK\r\n{}: x\r\n\r\n", "n".repeat(300));
    assert_eq!(all_pieces(long_name.as_bytes()), Err(HttpError::Malformed));
}

const FROM: &str = "https://from.test:8443/dir/page?q";

/// Where a redirect from [`FROM`] with `location` goes.
fn goes(location: &[u8]) -> Result<String, Stop> {
    let from = parse_url(FROM).unwrap();
    let mut out = [0; MAX_URL];
    let len = Chain::new(&from, 100).follow(&from, Location::At(location), 0, &mut out)?;
    Ok(String::from_utf8(out[..len].to_vec()).unwrap())
}

#[test]
fn a_redirect_is_joined_to_the_address_that_was_asked() {
    let ok = |location: &str| goes(location.as_bytes()).unwrap();
    assert_eq!(ok("https://to.test/x?y=1"), "https://to.test/x?y=1");
    assert_eq!(ok("HTTPS://To.Test./A"), "https://to.test/A");
    assert_eq!(ok("https://to.test"), "https://to.test/");
    assert_eq!(ok("https://to.test:443/a"), "https://to.test/a");
    assert_eq!(ok("https://to.test:80/a"), "https://to.test:80/a");
    assert_eq!(ok("https://10.0.2.2:9/a#frag"), "https://10.0.2.2:9/a");
    assert_eq!(ok("/x/y?z=https://other.test:1/@"), "https://from.test:8443/x/y?z=https://other.test:1/@");
    assert_eq!(ok("/x#://"), "https://from.test:8443/x");
    assert_eq!(ok("//to.test/path"), "https://to.test/path");
    assert_eq!(ok("//to.test:99"), "https://to.test:99/");
    assert_eq!(ok("https://to.test?x=/a"), "https://to.test/?x=/a");
    assert_eq!(ok("//to.test:99?x#y"), "https://to.test:99/?x");
}

#[test]
fn a_redirect_that_is_not_followed_says_why() {
    for (location, why) in [
        (&b""[..], Stop::Nowhere),
        (b"#top", Stop::Nowhere),
        (b"/a b", Stop::Bytes),
        (b"/a\r\nHost: x", Stop::Bytes),
        (b"https://to.test/\x1b[2J", Stop::Bytes),
        (b"https://to.test/\0", Stop::Bytes),
        (b"https://to.test/\xc3\xa9", Stop::Bytes),
        (b"https://to.test/#\x07", Stop::Bytes),
        (b"http://to.test/", Stop::Plain),
        (b"HtTp://to.test/", Stop::Plain),
        (b"http:/x", Stop::Plain),
        (b"ftp://to.test/", Stop::Scheme),
        (b"file:///etc", Stop::Scheme),
        (b"javascript:alert(1)", Stop::Scheme),
        (b"mailto:a@b", Stop::Scheme),
        (b"https:/x", Stop::Address),
        (b"https:x", Stop::Address),
        (b"https://user@to.test/", Stop::UserInfo),
        (b"https://user:password@to.test/", Stop::UserInfo),
        (b"//user@to.test/", Stop::UserInfo),
        (b"page", Stop::Relative),
        (b"../page", Stop::Relative),
        (b"?q=2", Stop::Relative),
        (b"https://", Stop::Address),
        (b"https:///x", Stop::Address),
        (b"///x", Stop::Address),
        (b"//", Stop::Address),
        (b"https://to.test:0/", Stop::Address),
        (b"https://to.test:65536/", Stop::Address),
        (b"https://to.test:/", Stop::Address),
        (b"https://[::1]/", Stop::Address),
        (b"https://1.2.3/", Stop::Address),
        (b"https://a..b/", Stop::Address),
        (b"https://a\\b/", Stop::Address),
    ] {
        assert_eq!(goes(location), Err(why), "{:?}", String::from_utf8_lossy(location));
    }
    assert_eq!(goes(format!("/{}", "a".repeat(MAX_LOCATION - 1)).as_bytes()).map(|u| u.len()), Ok("https://from.test:8443".len() + MAX_LOCATION));
    assert_eq!(goes(format!("/{}", "a".repeat(MAX_LOCATION)).as_bytes()), Err(Stop::TooLong));
    // Over the limit as it came, though not once the fragment is gone.
    assert_eq!(goes(format!("/a#{}", "a".repeat(MAX_LOCATION)).as_bytes()), Err(Stop::TooLong));
    assert_eq!(goes(format!("https://{}/", "a.".repeat(200)).as_bytes()), Err(Stop::Address));
    let from = parse_url(FROM).unwrap();
    let mut out = [0; MAX_URL];
    for (location, why) in [(Location::Nowhere, Stop::Nowhere), (Location::TooLong, Stop::TooLong), (Location::Twice, Stop::Twice)] {
        assert_eq!(Chain::new(&from, 100).follow(&from, location, 0, &mut out), Err(why));
    }
}

/// Follows each of `locations` in turn: where it ended.
fn chain(first: &str, locations: &[&str]) -> Result<String, Stop> {
    let mut text = first.to_string();
    let mut chain = Chain::new(&parse_url(first).unwrap(), 100);
    for location in locations {
        let mut out = [0; MAX_URL];
        let len = chain.follow(&parse_url(&text).unwrap(), Location::At(location.as_bytes()), 0, &mut out)?;
        text = String::from_utf8(out[..len].to_vec()).unwrap();
    }
    Ok(text)
}

#[test]
fn a_chain_has_five_redirects_and_no_circle() {
    assert_eq!(chain("https://a.test/0", &["/1", "/2", "/3", "/4", "/5"]), Ok("https://a.test/5".into()));
    assert_eq!(chain("https://a.test/0", &["/1", "/2", "/3", "/4", "/5", "/6"]), Err(Stop::TooMany));
    assert_eq!(chain("https://a.test/0", &["/0"]), Err(Stop::Loop));
    assert_eq!(chain("https://A.test:443", &["https://a.TEST./#x"]), Err(Stop::Loop));
    assert_eq!(chain("https://a.test/0", &["https://b.test/0", "https://a.test/0"]), Err(Stop::Loop));
    assert_eq!(chain("https://a.test/0", &["/1", "/2", "/1"]), Err(Stop::Loop));
    // Paths are told apart by their case, and a server by its port.
    assert_eq!(chain("https://a.test/x", &["/X", "https://a.test:8/x"]), Ok("https://a.test:8/x".into()));
}

#[test]
fn a_chain_has_one_time_limit() {
    let from = parse_url("https://a.test/0").unwrap();
    let mut chain = Chain::new(&from, 100);
    let mut out = [0; MAX_URL];
    assert!(chain.follow(&from, Location::At(b"/1"), 99, &mut out).is_ok());
    assert_eq!(chain.follow(&from, Location::At(b"/2"), 100, &mut out), Err(Stop::TooLate));
}

#[test]
fn the_longest_redirect_makes_a_request() {
    let host = [&"h".repeat(63), &"h".repeat(63), &"h".repeat(63), &"h".repeat(61)].map(String::as_str).join(".");
    let from = parse_url("https://a.test/").unwrap();
    let head = format!("https://{host}:65535/");
    let location = format!("{head}{}", "p".repeat(MAX_LOCATION - head.len()));
    let mut out = [0; MAX_URL];
    let len = Chain::new(&from, 100).follow(&from, Location::At(location.as_bytes()), 0, &mut out).unwrap();
    let url = parse_url(core::str::from_utf8(&out[..len]).unwrap()).unwrap();
    assert!(request(&url, &mut [0; MAX_REQUEST]).is_some());
}

proptest! {
    /// Whatever a server says of where it moved: an `https` address that parses, and a request of six lines.
    #[test]
    fn a_followed_address_is_https_and_adds_no_line(
        start in prop_oneof![Just(""), Just("/"), Just("//"), Just("https://"), Just("https://a."), Just("http:")],
        rest in "[ -~\r\n\t]{0,60}",
    ) {
        if let Ok(to) = goes(format!("{start}{rest}").as_bytes()) {
            let url = parse_url(&to).unwrap();
            prop_assert!(url.secure);
            let mut out = [0; MAX_REQUEST];
            let n = request(&url, &mut out).unwrap();
            prop_assert_eq!(out[..n].iter().filter(|&&b| b == b'\n').count(), 6);
        }
    }
}

#[test]
fn which_statuses_are_redirects() {
    for (status, is) in [
        (200, false), (299, false), (300, false), (301, true), (302, true), (303, true), (304, false), (305, false), (306, false), (307, true),
        (308, true), (309, false), (404, false),
    ] {
        assert_eq!(is_redirect(status), is, "{status}");
    }
}

/// The lease of the boots' network.
const SUBNET: (Ipv4Addr, u8) = (Ipv4Addr([10, 0, 2, 15]), 24);

#[test]
fn which_addresses_are_public() {
    let public = |text: &str| is_public(address(text).unwrap(), SUBNET);
    // The first and the last of each block that is not, and the neighbours of both.
    for (below, first, last, above) in [
        ("", "0.0.0.0", "0.255.255.255", "1.0.0.0"),
        ("9.255.255.255", "10.0.0.0", "10.255.255.255", "11.0.0.0"),
        ("100.63.255.255", "100.64.0.0", "100.127.255.255", "100.128.0.0"),
        ("126.255.255.255", "127.0.0.0", "127.255.255.255", "128.0.0.0"),
        ("169.253.255.255", "169.254.0.0", "169.254.255.255", "169.255.0.0"),
        ("172.15.255.255", "172.16.0.0", "172.31.255.255", "172.32.0.0"),
        ("191.255.255.255", "192.0.0.0", "192.0.0.255", "192.0.1.0"),
        ("192.0.1.255", "192.0.2.0", "192.0.2.255", "192.0.3.0"),
        ("192.167.255.255", "192.168.0.0", "192.168.255.255", "192.169.0.0"),
        ("198.17.255.255", "198.18.0.0", "198.19.255.255", "198.20.0.0"),
        ("198.51.99.255", "198.51.100.0", "198.51.100.255", "198.51.101.0"),
        ("203.0.112.255", "203.0.113.0", "203.0.113.255", "203.0.114.0"),
        ("223.255.255.255", "224.0.0.0", "255.255.255.255", ""),
    ] {
        assert!(!public(first) && !public(last), "{first} to {last}");
        for near in [below, above] {
            assert!(near.is_empty() || public(near), "{near}");
        }
    }
    // The lease's subnet, where it is of public addresses; a prefix of 0 names none.
    let subnet = (Ipv4Addr([8, 8, 9, 20]), 23);
    for (text, is) in [("8.8.7.255", true), ("8.8.8.0", false), ("8.8.9.255", false), ("8.8.10.0", true)] {
        assert_eq!(is_public(address(text).unwrap(), subnet), is, "{text}");
    }
    assert!(is_public(Ipv4Addr([8, 8, 8, 8]), (Ipv4Addr([8, 8, 8, 8]), 0)));
    assert!(!is_public(Ipv4Addr([8, 8, 8, 8]), (Ipv4Addr([8, 8, 8, 8]), 32)));
}

#[test]
fn a_chain_that_has_been_outside_does_not_come_in() {
    let first = parse_url("https://a.test/").unwrap();
    let (inside, outside) = (Ipv4Addr([10, 0, 2, 2]), Ipv4Addr([93, 184, 216, 34]));
    let admit = |chain: &mut Chain, to: Ipv4Addr| chain.admit(to, SUBNET).map(Admitted::address);
    // Inside to inside, inside to outside, outside to outside.
    let mut chain = Chain::new(&first, 100);
    for to in [inside, inside, outside, outside] {
        assert_eq!(admit(&mut chain, to), Ok(to));
    }
    // And then not back, however many are tried.
    assert_eq!(admit(&mut chain, inside), Err(Stop::Local));
    assert_eq!(admit(&mut chain, Ipv4Addr([192, 168, 1, 1])), Err(Stop::Local));
    assert_eq!(admit(&mut chain, outside), Ok(outside));
    // The first address counts.
    let mut chain = Chain::new(&first, 100);
    assert_eq!(admit(&mut chain, outside), Ok(outside));
    assert_eq!(admit(&mut chain, Ipv4Addr([127, 0, 0, 1])), Err(Stop::Local));
}
