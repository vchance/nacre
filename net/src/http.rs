//! What fetching a file over HTTP needs, over byte slices
//! (`docs/design-shell-net.md`): a URL, the request, and the head of the answer.
//! The peer is hostile: every length is bounded, and an answer that can be read
//! in two ways is refused rather than guessed at (RFC 9112).

use crate::Ipv4Addr;

/// The longest path of a URL, its query included. A signed download address is 500 to 1 000 bytes, one with a
/// session's token in it (AWS's) up to about 2 000; 2 048 is also what the oldest common clients and servers take.
pub const MAX_PATH: usize = 2048;
/// The longest `Location` of a redirect that is followed (`docs/design-shell-net.md`).
pub const MAX_LOCATION: usize = 2048;
/// Room for an address in the form [`canonical`] writes.
pub const MAX_URL: usize = "https://".len() + crate::proto::MAX_NAME + ":65535".len() + MAX_PATH;
/// The most redirects one fetch follows.
pub const MAX_HOPS: usize = 5;
/// Room for any request [`request`] makes.
pub const MAX_REQUEST: usize = MAX_PATH + crate::proto::MAX_NAME + 128;
/// The most bytes of an answer before its content.
pub const MAX_HEAD: usize = 32 << 10;
/// Bytes of a line that are looked at. A longer one is an error only if it is one
/// that is looked at. A `Location` may be longer than this: see [`KEPT`].
const LINE: usize = 256;
/// Bytes of a line that are kept: a `Location` of [`MAX_LOCATION`], its name and blanks.
const KEPT: usize = MAX_LOCATION + 64;

/// `http://host[:port][/path]`, or `https://` (port 443 unless it says).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Url<'a> {
    pub host: &'a str,
    pub port: u16,
    /// With its first `/`; empty for `/`.
    pub path: &'a str,
    /// `https`: the connection is TLS (`docs/design-tls.md`).
    pub secure: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UrlError {
    Malformed,
    TooLong,
    /// The host is neither an address nor a name: `1.2.3`, `010.0.2.2` (an address in no form this takes), `a..b`.
    Host,
}

/// The host name `text` is, without the one final dot a name may have (`example.com.` is `example.com`: the name the resolver,
/// the certificate's check, the SNI and the `Host` line all use). `None` if it is not a name: labels of one to 63 letters, digits,
/// `-` and `_`, none empty, and a last label that is not all digits (so a dotted number that is not an address, `1.2.3`, is
/// not taken for a name).
pub fn name(text: &str) -> Option<&str> {
    let bare = text.strip_suffix('.').unwrap_or(text);
    let mut last = "";
    for label in bare.split('.') {
        if label.is_empty() || label.len() > 63 {
            return None;
        }
        last = label;
    }
    (!last.bytes().all(|b| b.is_ascii_digit())).then_some(bare)
}

/// Whether `text` can be a host name, see [`name`].
pub fn is_name(text: &str) -> bool {
    name(text).is_some()
}

/// The address `text` is, if it is four decimal numbers.
pub fn address(text: &str) -> Option<Ipv4Addr> {
    let mut parts = text.split('.');
    let mut out = [0; 4];
    for byte in &mut out {
        let part = parts.next()?;
        // `010` is eight to some and ten to others.
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) || part.len() > 1 && part.starts_with('0') {
            return None;
        }
        *byte = part.parse().ok()?;
    }
    parts.next().is_none().then_some(Ipv4Addr(out))
}

pub fn parse_url(text: &str) -> Result<Url<'_>, UrlError> {
    let (scheme, rest) = text.split_once("://").ok_or(UrlError::Malformed)?;
    let secure = scheme.eq_ignore_ascii_case("https");
    if !secure && !scheme.eq_ignore_ascii_case("http") {
        return Err(UrlError::Malformed);
    }
    let rest = rest.split('#').next().unwrap_or("");
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    // A query needs a path before it, which the request would have to add.
    if path.starts_with('?') {
        return Err(UrlError::Malformed);
    }
    let (host, port) = match authority.split_once(':') {
        None => (authority, if secure { 443 } else { 80 }),
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            (host, port.parse().ok().filter(|&p| p != 0).ok_or(UrlError::Malformed)?)
        }
        Some(_) => return Err(UrlError::Malformed),
    };
    if host.len() > crate::proto::MAX_NAME || path.len() > MAX_PATH {
        return Err(UrlError::TooLong);
    }
    // What goes into the request as it is: nothing that could end a line.
    if host.is_empty() || !host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_')) {
        return Err(UrlError::Malformed);
    }
    if !path.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(UrlError::Malformed);
    }
    // The one final dot of a name is not part of it: what is used from here is the name without it.
    let host = if address(host).is_some() { host } else { name(host).ok_or(UrlError::Host)? };
    Ok(Url { host, port, path, secure })
}

/// Writes the request for `url` to `out`: how long it is. `None` if it does not
/// fit, which [`MAX_REQUEST`] does.
///
/// HTTP/1.0, so that the answer is not in chunks and ends with the connection.
pub fn request(url: &Url<'_>, out: &mut [u8]) -> Option<usize> {
    use core::fmt::Write;
    struct Into<'a>(&'a mut [u8], usize);
    impl Write for Into<'_> {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let end = self.1.checked_add(s.len()).ok_or(core::fmt::Error)?;
            self.0.get_mut(self.1..end).ok_or(core::fmt::Error)?.copy_from_slice(s.as_bytes());
            self.1 = end;
            Ok(())
        }
    }
    let mut out = Into(out, 0);
    let path = if url.path.is_empty() { "/" } else { url.path };
    write!(out, "GET {path} HTTP/1.0\r\nHost: {}", url.host).ok()?;
    if url.port != if url.secure { 443 } else { 80 } {
        write!(out, ":{}", url.port).ok()?;
    }
    out.write_str("\r\nUser-Agent: fetch\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n").ok()?;
    Some(out.1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpError {
    /// Not HTTP, or a head that can be read in two ways.
    Malformed,
    /// More than [`MAX_HEAD`] bytes before the content.
    TooLong,
    /// Any status but 200.
    Status(u16),
    /// The content is compressed or in chunks, which was not asked for.
    Encoded,
    /// The connection ended before all of it came.
    Short,
}

/// An answer as it comes in.
pub struct Response {
    line: [u8; KEPT],
    /// The length of the line so far, which may be more than is kept.
    line_len: usize,
    head: usize,
    status: Option<u16>,
    length: Option<u64>,
    in_content: bool,
    got: u64,
    failed: Option<HttpError>,
    /// The value of a `Location` header that came whole, for a redirect to say where it points.
    location: [u8; MAX_LOCATION],
    location_len: usize,
    /// How many `Location` headers there were (no more than 2 are counted), and whether the first was too long to keep.
    locations: u8,
    location_long: bool,
}

/// What the head of an answer said of where it has moved to. The bytes are the server's: not for the terminal, and
/// not an address until [`Chain::follow`] (or [`redirect`], to tell it) has looked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Location<'a> {
    /// No `Location`, or an empty one.
    Nowhere,
    At(&'a [u8]),
    /// More than [`MAX_LOCATION`] bytes.
    TooLong,
    /// Two `Location` headers: it can be read two ways.
    Twice,
}

impl Default for Response {
    fn default() -> Self {
        Self::new()
    }
}

impl Response {
    pub const fn new() -> Self {
        Self {
            line: [0; KEPT],
            line_len: 0,
            head: 0,
            status: None,
            length: None,
            in_content: false,
            got: 0,
            failed: None,
            location: [0; MAX_LOCATION],
            location_len: 0,
            locations: 0,
            location_long: false,
        }
    }

    /// Takes what came next: the part of it that is content. Once it has
    /// failed it stays so.
    pub fn take<'a>(&mut self, bytes: &'a [u8]) -> Result<&'a [u8], HttpError> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        let taken = self.take_inner(bytes);
        self.failed = taken.err();
        taken
    }

    fn take_inner<'a>(&mut self, mut bytes: &'a [u8]) -> Result<&'a [u8], HttpError> {
        while !self.in_content {
            let Some((&byte, rest)) = bytes.split_first() else { return Ok(&[]) };
            bytes = rest;
            self.head += 1;
            if self.head > MAX_HEAD {
                return Err(HttpError::TooLong);
            }
            if byte == b'\n' {
                self.end_line()?;
                self.line_len = 0;
            } else {
                if let Some(place) = self.line.get_mut(self.line_len) {
                    *place = byte;
                }
                self.line_len += 1;
            }
        }
        // What comes after the length it gave is not of this answer.
        let left = self.length.map_or(u64::MAX, |length| length - self.got);
        let content = bytes.get(..usize::try_from(left).unwrap_or(usize::MAX)).unwrap_or(bytes);
        self.got += content.len() as u64;
        Ok(content)
    }

    fn end_line(&mut self) -> Result<(), HttpError> {
        let whole = self.line_len <= LINE;
        let kept = self.line_len <= KEPT;
        let line = self.line.get(..self.line_len.min(KEPT)).unwrap_or(&[]);
        let line = if kept { line.strip_suffix(b"\r").unwrap_or(line) } else { line };
        let Some(status) = self.status else {
            self.status = Some(status_of(line).ok_or(HttpError::Malformed)?);
            return Ok(());
        };
        if line.is_empty() {
            if status != 200 {
                return Err(HttpError::Status(status));
            }
            self.in_content = true;
            return Ok(());
        }
        // A line that begins with a blank goes on from the one before in old
        // HTTP and not in new.
        let colon = line.iter().take(LINE).position(|&b| b == b':').ok_or(HttpError::Malformed)?;
        let (name, value) = line.split_at(colon);
        if name.is_empty() || !name.iter().all(|&b| b.is_ascii_graphic()) {
            return Err(HttpError::Malformed);
        }
        let value = value.get(1..).unwrap_or(&[]).trim_ascii();
        let is = |what: &str| name.eq_ignore_ascii_case(what.as_bytes());
        if is("location") {
            self.locations = self.locations.saturating_add(1).min(2);
            match self.location.get_mut(..value.len()).filter(|_| kept && self.locations == 1) {
                Some(to) => {
                    to.copy_from_slice(value);
                    self.location_len = value.len();
                }
                None => self.location_long |= self.locations == 1,
            }
        }
        if is("content-length") {
            let length = number(value).filter(|_| whole).ok_or(HttpError::Malformed)?;
            if self.length.is_some_and(|before| before != length) {
                return Err(HttpError::Malformed);
            }
            self.length = Some(length);
        } else if (is("transfer-encoding") || is("content-encoding")) && !(whole && value.eq_ignore_ascii_case(b"identity")) {
            // An error page may be compressed: its status says more. A redirect's content is not read at all, and
            // where it points may come after this line.
            if !is_redirect(status) {
                return Err(if status == 200 { HttpError::Encoded } else { HttpError::Status(status) });
            }
        }
        Ok(())
    }

    /// Whether all of the content its length names has come.
    pub fn complete(&self) -> bool {
        self.in_content && self.length == Some(self.got)
    }

    /// Where a redirect says it points.
    pub fn location(&self) -> Location<'_> {
        match self.locations {
            0 => Location::Nowhere,
            1 if self.location_long => Location::TooLong,
            1 if self.location_len == 0 => Location::Nowhere,
            1 => Location::At(self.location.get(..self.location_len).unwrap_or(&[])),
            _ => Location::Twice,
        }
    }

    /// How long the content says it is, once the head has come.
    pub fn length(&self) -> Option<u64> {
        self.length.filter(|_| self.in_content)
    }

    /// The connection ended: whether everything had come.
    pub fn end(&self) -> Result<(), HttpError> {
        match self.failed {
            Some(error) => Err(error),
            None if self.head == 0 => Err(HttpError::Short),
            None if self.in_content && self.length.is_none_or(|length| length == self.got) => Ok(()),
            None => Err(HttpError::Short),
        }
    }
}

/// `HTTP/1.x NNN ...`.
fn status_of(line: &[u8]) -> Option<u16> {
    let rest = line.strip_prefix(b"HTTP/1.")?;
    let [minor, b' ', a, b, c, rest @ ..] = rest else { return None };
    if !minor.is_ascii_digit() || !rest.is_empty() && !rest.starts_with(b" ") {
        return None;
    }
    number(&[*a, *b, *c]).filter(|n| (100..600).contains(n)).map(|n| n as u16)
}

fn number(digits: &[u8]) -> Option<u64> {
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    core::str::from_utf8(digits).ok()?.parse().ok()
}

/// Whether a status says that what was asked for is somewhere else, and where is in `Location`.
pub fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// Where a redirect points, as far as it is for the user to be told. This is for a fetch that follows nothing
/// (one that began with `http://`), and all that it says of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Redirect<'a> {
    /// An `https` address.
    Address(&'a str),
    /// A path, with its first `/`: at the server and with the scheme that were asked.
    Path(&'a str),
    /// An `http` address: where to is not said.
    Plain,
    /// Nothing that is shown: none, one not kept (too long), one of bytes that are not for a terminal, or in another form.
    Unshown,
}

/// What of `target` (a `Location`) is something to print: an `https` address or a path, of visible ASCII and not more
/// than 200 bytes. It is the server's: nothing else of it gets out of here.
pub fn redirect(target: &[u8]) -> Redirect<'_> {
    let Ok(text) = core::str::from_utf8(target) else { return Redirect::Unshown };
    if text.len() > 200 || !text.bytes().all(|b| b.is_ascii_graphic()) {
        return Redirect::Unshown;
    }
    let begins = |scheme: &str| text.len() > scheme.len() && text.get(..scheme.len()).is_some_and(|s| s.eq_ignore_ascii_case(scheme));
    if begins("https://") {
        Redirect::Address(text)
    } else if begins("http://") {
        Redirect::Plain
    } else if text.starts_with('/') && !text.starts_with("//") {
        // `//host/path` names another server: not a path.
        Redirect::Path(text)
    } else {
        Redirect::Unshown
    }
}

/// Writes `url` in one form, for two addresses of one thing to be the same bytes: the scheme and the host in lower case,
/// the port only when it is not the scheme's own, and a path of at least `/`. How long it is; `None` if it does not fit,
/// which [`MAX_URL`] does.
pub fn canonical(url: &Url<'_>, out: &mut [u8]) -> Option<usize> {
    let mut len = 0usize;
    let mut put = |bytes: &[u8], lower: bool| {
        let to = out.get_mut(len..len.checked_add(bytes.len())?)?;
        to.copy_from_slice(bytes);
        if lower {
            to.make_ascii_lowercase();
        }
        len += bytes.len();
        Some(())
    };
    put(if url.secure { b"https://" } else { b"http://" }, false)?;
    put(url.host.as_bytes(), true)?;
    if url.port != if url.secure { 443 } else { 80 } {
        let mut digits = [0; 6];
        let mut at = digits.len();
        let mut port = url.port;
        while port != 0 {
            at -= 1;
            *digits.get_mut(at)? = b'0' + (port % 10) as u8;
            port /= 10;
        }
        at -= 1;
        *digits.get_mut(at)? = b':';
        put(digits.get(at..)?, false)?;
    }
    // A redirect may give a query with no path (`https://host?q`); the path of it is `/`.
    if url.path.is_empty() || url.path.starts_with('?') {
        put(b"/", false)?;
    }
    put(url.path.as_bytes(), false)?;
    Some(len)
}

/// Why a redirect of an `https` fetch is not followed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// The one time limit of the whole chain has passed.
    TooLate,
    Nowhere,
    TooLong,
    Twice,
    /// Bytes that are not visible ASCII.
    Bytes,
    /// To `http`.
    Plain,
    /// Another scheme.
    Scheme,
    /// `user@host` or `user:password@host`.
    UserInfo,
    /// A form that is relative to the path that was asked: `page`, `../page`, `?query`.
    Relative,
    /// Not an address this takes (the host, the port).
    Address,
    /// An address that was asked before.
    Loop,
    /// More than [`MAX_HOPS`] redirects.
    TooMany,
    /// To an address that is not public, after one that is ([`Chain::admit`]).
    Local,
}

impl core::fmt::Display for Stop {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Stop::TooLong => return write!(f, "the address it points to is over {MAX_LOCATION} bytes"),
            Stop::TooMany => return write!(f, "more than {MAX_HOPS} redirects"),
            Stop::TooLate => "the redirects took too long",
            Stop::Nowhere => "it has moved, and does not say where",
            Stop::Twice => "it points two ways",
            Stop::Bytes => "the address it points to has bytes that an address cannot have",
            Stop::Plain => "it points to an address without https, which is not followed",
            Stop::Scheme => "it points to an address that is not https, which is not followed",
            Stop::UserInfo => "it points to an address with a user name in it, which is not followed",
            Stop::Relative => "it points to an address relative to the one asked, which is not followed",
            Stop::Address => "it points to an address that is not understood",
            Stop::Loop => "the redirects go round in a circle",
            Stop::Local => "the site points into the local network; type that address yourself to fetch it",
        })
    }
}

/// The blocks that are not of the open internet's unicast addresses (the IANA special-purpose registry, multicast and
/// what is reserved): a network's address and the bits of it that count.
const NOT_PUBLIC: [([u8; 4], u8); 13] = [
    ([0, 0, 0, 0], 8),
    ([10, 0, 0, 0], 8),
    ([100, 64, 0, 0], 10),
    ([127, 0, 0, 0], 8),
    ([169, 254, 0, 0], 16),
    ([172, 16, 0, 0], 12),
    ([192, 0, 0, 0], 24),
    ([192, 0, 2, 0], 24),
    ([192, 168, 0, 0], 16),
    ([198, 18, 0, 0], 15),
    ([198, 51, 100, 0], 24),
    ([203, 0, 113, 0], 24),
    // 224.0.0.0/4, multicast, and 240.0.0.0/4, reserved, the broadcast address among it.
    ([224, 0, 0, 0], 3),
];

/// Whether `address` is a public one: a global unicast address that is not in this machine's own subnet, given as the
/// lease's address and prefix (a local network may use public addresses). A prefix of 0 names no subnet.
pub fn is_public(address: Ipv4Addr, subnet: (Ipv4Addr, u8)) -> bool {
    let number = u32::from_be_bytes(address.0);
    let within = |base: [u8; 4], prefix: u8| prefix != 0 && (number ^ u32::from_be_bytes(base)) >> (32 - u32::from(prefix.min(32))) == 0;
    !NOT_PUBLIC.iter().any(|&(base, prefix)| within(base, prefix)) && !within(subnet.0.0, subnet.1)
}

/// An address that a [`Chain`] let be connected to: there is no other way to make one, so a connection that wants one
/// cannot miss the check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Admitted(Ipv4Addr);

impl Admitted {
    pub fn address(self) -> Ipv4Addr {
        self.0
    }
}

/// The redirects of one `https` fetch: how many there have been, where they have been, until when, and whether it has
/// been to the open internet.
pub struct Chain {
    /// A number for each address asked: two that are the same address have the same number. Two that are not could by
    /// chance (or by a server's work), and then the second is refused as a circle, which saves nothing.
    seen: [u64; MAX_HOPS + 1],
    asked: usize,
    until: u64,
    /// A public address was admitted.
    public: bool,
}

/// FNV-1a.
fn number_of(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3))
}

impl Chain {
    /// The chain that begins at `first`, which ends (on whatever clock) at `until`.
    pub fn new(first: &Url<'_>, until: u64) -> Chain {
        let mut text = [0; MAX_URL];
        let len = canonical(first, &mut text).unwrap_or(0);
        let mut seen = [0; MAX_HOPS + 1];
        seen[0] = number_of(text.get(..len).unwrap_or(&[]));
        Chain { seen, asked: 1, until, public: false }
    }

    /// Whether `address`, which a host of the chain resolved to (the first one's too), may be connected to: once one of
    /// them was public ([`is_public`]), no later one that is not. A site out there cannot send this machine into its
    /// own network; a chain that stays inside it goes where it says.
    pub fn admit(&mut self, address: Ipv4Addr, subnet: (Ipv4Addr, u8)) -> Result<Admitted, Stop> {
        let public = is_public(address, subnet);
        if self.public && !public {
            return Err(Stop::Local);
        }
        self.public |= public;
        Ok(Admitted(address))
    }

    /// The address to ask after `from` answered with `location`, written to `out` in the form of [`canonical`]: how
    /// long it is, and [`parse_url`] takes it. Only ever an `https` address. A fragment is dropped.
    ///
    /// Taken: `https://...`, `//host/path` (which is `https`, as `from` is) and `/path` (at `from`'s host and port).
    pub fn follow(&mut self, from: &Url<'_>, location: Location<'_>, now: u64, out: &mut [u8; MAX_URL]) -> Result<usize, Stop> {
        if now >= self.until {
            return Err(Stop::TooLate);
        }
        let target = match location {
            Location::Nowhere => return Err(Stop::Nowhere),
            Location::TooLong => return Err(Stop::TooLong),
            Location::Twice => return Err(Stop::Twice),
            Location::At(target) => target,
        };
        if target.len() > MAX_LOCATION {
            return Err(Stop::TooLong);
        }
        if !target.iter().all(u8::is_ascii_graphic) {
            return Err(Stop::Bytes);
        }
        let text = core::str::from_utf8(target).map_err(|_| Stop::Bytes)?;
        let text = text.split('#').next().unwrap_or("");
        if text.is_empty() {
            return Err(Stop::Nowhere);
        }
        // The host and port, and what follows them; `None` for a path at the same server.
        let elsewhere = match text.find([':', '/', '?']) {
            Some(at) if text.as_bytes().get(at) == Some(&b':') => {
                let (scheme, rest) = text.split_at(at);
                if scheme.eq_ignore_ascii_case("http") {
                    return Err(Stop::Plain);
                }
                if !scheme.eq_ignore_ascii_case("https") {
                    return Err(Stop::Scheme);
                }
                Some(rest.strip_prefix("://").ok_or(Stop::Address)?)
            }
            _ => match text.strip_prefix("//") {
                Some(rest) => Some(rest),
                None if text.starts_with('/') => None,
                None => return Err(Stop::Relative),
            },
        };
        let url = match elsewhere {
            None => Url { path: text, ..*from },
            Some(rest) => {
                let end = rest.find(['/', '?']).unwrap_or(rest.len());
                let (authority, path) = rest.split_at(end);
                if authority.contains('@') {
                    return Err(Stop::UserInfo);
                }
                let (host, port) = match authority.split_once(':') {
                    None => (authority, 443),
                    Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
                        (host, port.parse().ok().filter(|&p| p != 0).ok_or(Stop::Address)?)
                    }
                    Some(_) => return Err(Stop::Address),
                };
                if host.is_empty() || host.len() > crate::proto::MAX_NAME + 1 || !host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_')) {
                    return Err(Stop::Address);
                }
                let host = if address(host).is_some() { host } else { name(host).filter(|h| h.len() <= crate::proto::MAX_NAME).ok_or(Stop::Address)? };
                Url { host, port, path, secure: true }
            }
        };
        // The path is no longer than the `Location` it came from, so a request with it fits.
        const _: () = assert!(MAX_LOCATION <= MAX_PATH);
        // `from` is `https`: nothing else is followed from here, whatever the caller handed in.
        let url = Url { secure: true, ..url };
        let len = canonical(&url, out).ok_or(Stop::TooLong)?;
        let number = number_of(out.get(..len).unwrap_or(&[]));
        if self.seen.iter().take(self.asked).any(|&n| n == number) {
            return Err(Stop::Loop);
        }
        *self.seen.get_mut(self.asked).ok_or(Stop::TooMany)? = number;
        self.asked += 1;
        Ok(len)
    }
}
