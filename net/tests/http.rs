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
    assert_eq!(redirect(response.location()), Redirect::Address("https://a.test/x"));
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
