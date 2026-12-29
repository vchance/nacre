//! What fetching a file over HTTP needs, over byte slices
//! (`docs/design-shell-net.md`): a URL, the request, and the head of the answer.
//! The peer is hostile: every length is bounded, and an answer that can be read
//! in two ways is refused rather than guessed at (RFC 9112).

use crate::Ipv4Addr;

/// The longest path of a URL.
pub const MAX_PATH: usize = 256;
/// Room for any request [`request`] makes.
pub const MAX_REQUEST: usize = MAX_PATH + crate::proto::MAX_NAME + 128;
/// The most bytes of an answer before its content.
pub const MAX_HEAD: usize = 32 << 10;
/// Bytes of a line that are kept. A longer one is an error only if it is one
/// that is looked at.
const LINE: usize = 256;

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
    line: [u8; LINE],
    /// The length of the line so far, which may be more than is kept.
    line_len: usize,
    head: usize,
    status: Option<u16>,
    length: Option<u64>,
    in_content: bool,
    got: u64,
    failed: Option<HttpError>,
    /// The value of a `Location` header that came whole, for a redirect to be told where it points.
    location: [u8; LINE],
    location_len: usize,
}

impl Default for Response {
    fn default() -> Self {
        Self::new()
    }
}

impl Response {
    pub const fn new() -> Self {
        Self { line: [0; LINE], line_len: 0, head: 0, status: None, length: None, in_content: false, got: 0, failed: None, location: [0; LINE], location_len: 0 }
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
        let line = self.line.get(..self.line_len.min(LINE)).unwrap_or(&[]);
        let line = if whole { line.strip_suffix(b"\r").unwrap_or(line) } else { line };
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
        let colon = line.iter().position(|&b| b == b':').ok_or(HttpError::Malformed)?;
        let (name, value) = line.split_at(colon);
        if name.is_empty() || !name.iter().all(|&b| b.is_ascii_graphic()) {
            return Err(HttpError::Malformed);
        }
        let value = value.get(1..).unwrap_or(&[]).trim_ascii();
        let is = |what: &str| name.eq_ignore_ascii_case(what.as_bytes());
        if is("location") && whole {
            let kept = value.get(..LINE).unwrap_or(value);
            if let Some(to) = self.location.get_mut(..kept.len()) {
                to.copy_from_slice(kept);
                self.location_len = kept.len();
            }
        }
        if is("content-length") {
            let length = number(value).filter(|_| whole).ok_or(HttpError::Malformed)?;
            if self.length.is_some_and(|before| before != length) {
                return Err(HttpError::Malformed);
            }
            self.length = Some(length);
        } else if (is("transfer-encoding") || is("content-encoding")) && !(whole && value.eq_ignore_ascii_case(b"identity")) {
            // An error page may be compressed: its status says more.
            return Err(if status == 200 { HttpError::Encoded } else { HttpError::Status(status) });
        }
        Ok(())
    }

    /// Whether all of the content its length names has come.
    pub fn complete(&self) -> bool {
        self.in_content && self.length == Some(self.got)
    }

    /// Where a redirect says it points, if the header came whole. It is what the server wrote: not for the
    /// terminal until [`printable`] has said so.
    pub fn location(&self) -> &[u8] {
        self.location.get(..self.location_len).unwrap_or(&[])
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

/// Where a redirect points, as far as it is for the user to be told. A redirect is reported and never followed,
/// and this is all of it that is said.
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
