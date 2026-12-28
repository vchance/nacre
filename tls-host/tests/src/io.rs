use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nacre_tls::{Clock, Config, Io, IoError, Limits, Refusal};

/// Seconds since 1970 of a date and hour (UTC).
pub fn unix(y: i64, m: i64, d: i64, h: i64) -> u64 {
    // Days from civil (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    (days * 86_400 + h * 3600) as u64
}

/// A clock that says what the test says (or has no idea).
pub struct Fixed(pub Option<u64>);

impl Clock for Fixed {
    fn unix_time(&self) -> Option<u64> {
        self.0
    }
    fn source(&self) -> &str {
        "the test clock"
    }
}

/// Random numbers from the host. (The test is not about them.)
pub fn os_fill(buf: &mut [u8]) -> bool {
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(buf)).is_ok()
}

/// A transport over TCP that counts what it writes.
pub struct TcpIo {
    pub tcp: TcpStream,
    start: Instant,
    pub written: usize,
    /// The size of each write, in order.
    pub writes: Vec<usize>,
}

impl TcpIo {
    pub fn connect(port: u16) -> TcpIo {
        let tcp = TcpStream::connect(("127.0.0.1", port)).expect("the test server is listening");
        tcp.set_nodelay(true).unwrap();
        TcpIo { tcp, start: Instant::now(), written: 0, writes: Vec::new() }
    }
}

impl Io for TcpIo {
    fn now_ms(&mut self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    fn read(&mut self, buf: &mut [u8], wait_ms: u64) -> Result<usize, IoError> {
        self.tcp.set_read_timeout(Some(Duration::from_millis(wait_ms.max(1)))).unwrap();
        match self.tcp.read(buf) {
            Ok(n) => Ok(n),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => Err(IoError::Timeout),
            Err(_) => Err(IoError::Failed),
        }
    }

    fn write_all(&mut self, buf: &[u8], wait_ms: u64) -> Result<(), IoError> {
        self.tcp.set_write_timeout(Some(Duration::from_millis(wait_ms.max(1)))).unwrap();
        self.written += buf.len();
        self.writes.push(buf.len());
        self.tcp.write_all(buf).map_err(|_| IoError::Failed)
    }
}

/// What one fetch came to.
pub struct Run {
    pub result: Result<u64, Refusal>,
    /// What the sink got.
    pub body: Vec<u8>,
    /// Bytes our side wrote to the connection.
    pub written: usize,
    /// The size of each write our side made.
    pub writes: Vec<usize>,
    pub millis: u128,
}

pub const REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: good.test\r\nConnection: close\r\n\r\n";

/// A fetch of `host` from the server on `port`, with `config`, the limits, and a request.
pub fn fetch(config: &Config, host: &str, port: u16, limits: &Limits) -> Run {
    let mut io = TcpIo::connect(port);
    let mut body = Vec::new();
    let t = Instant::now();
    let result = nacre_tls::get(config, host, &mut io, REQUEST, limits, &mut |b| {
        body.extend_from_slice(b);
        // A client whose limit is gone must fail a test, not run it for ever (scripts/mutate-tls.py
        // takes limits out): stop it, which the test sees as `Stopped`.
        body.len() < (64 << 20) && t.elapsed() < Duration::from_secs(10)
    })
    .map(|o| o.bytes);
    Run { result, body, written: io.written, writes: io.writes.clone(), millis: t.elapsed().as_millis() }
}

pub fn config_with(roots: &[&[u8]], now: Option<u64>) -> Config {
    Config::with_test_roots(roots, os_fill, Arc::new(Fixed(now))).expect("a configuration")
}
