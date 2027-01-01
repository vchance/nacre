//! The test time server: NTS key establishment and NTP for the boots that try `time` (docs/design-time.md 10).
//!
//!   nacre-nts-test-server --chain FILE --key FILE --base UNIX_SECONDS [--ke-port 4460] [--ntp-port 123] [--operator NAME=MODE[:MILLIS]]...
//!
//! It says what it serves on a line of its own: `ready`. Then, one line for each thing that happens: `ke NAME`, `ntp NAME MODE`.
//!
//! The time it tells is `--base` plus the time since it started, plus the operator's offset: the boots set the guest's clock to `--base`
//! and start the server just before QEMU, so that the two run together. An operator is a name the client asked for in its ClientHello (SNI):
//! the same process is two servers of two names. MODE:
//!   normal        answers as it should (with the offset MILLIS, default 0)
//!   mute          key establishment as `normal`, and no answer to any question
//!   deny, rate    the answer is a kiss-o'-death (`DENY`, `RATE`), authenticated
//!   no-nts        key establishment ends with an error record
//!   other-server  key establishment names another server
//!   other-port    key establishment names another port
//! A name with no operator is `normal`. The keys and cookies are kept in memory and nowhere else.
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nacre_nts::{Key, open, seal};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection};

const ERA: u64 = 2_208_988_800;
const NS: u64 = 1_000_000_000;

struct Operator {
    name: String,
    mode: String,
    offset_ms: i64,
}

struct Entry {
    operator: usize,
    to_server: [u8; 32],
    to_client: [u8; 32],
}

struct State {
    operators: Vec<Operator>,
    /// The cookie's first eight bytes, and what they stand for.
    cookies: Mutex<HashMap<u64, Entry>>,
    started: Instant,
    base: u64,
    next: Mutex<u64>,
}

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

fn say(line: &str) {
    println!("{line}");
    let _ = std::io::stdout().flush();
}

fn read_chain(path: &str) -> Vec<CertificateDer<'static>> {
    let bytes = std::fs::read(path).expect("chain file");
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let n = u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        out.push(CertificateDer::from(bytes[at + 4..at + 4 + n].to_vec()));
        at += 4 + n;
    }
    out
}

fn record(out: &mut Vec<u8>, kind: u16, body: &[u8]) {
    out.extend_from_slice(&kind.to_be_bytes());
    out.extend_from_slice(&(body.len() as u16).to_be_bytes());
    out.extend_from_slice(body);
}

impl State {
    fn operator(&self, name: &str) -> usize {
        self.operators.iter().position(|o| o.name.eq_ignore_ascii_case(name)).unwrap_or(0)
    }

    /// A new cookie for `operator` with these keys: 100 bytes, its first eight the number that finds it again.
    fn cookie(&self, operator: usize, to_server: [u8; 32], to_client: [u8; 32]) -> Vec<u8> {
        let mut next = self.next.lock().unwrap();
        *next += 1;
        let id = (std::process::id() as u64) << 32 | *next;
        let mut cookie = vec![0x5a; 100];
        cookie[..8].copy_from_slice(&id.to_be_bytes());
        self.cookies.lock().unwrap().insert(id, Entry { operator, to_server, to_client });
        cookie
    }

    /// The server's time now, for `operator`, in nanoseconds since 1970.
    fn now(&self, operator: usize) -> u64 {
        let elapsed = self.started.elapsed().as_nanos() as i64;
        let offset = self.operators[operator].offset_ms * 1_000_000;
        (self.base as i64 * NS as i64 + elapsed + offset) as u64
    }
}

fn serve_ke(mut tcp: TcpStream, config: Arc<ServerConfig>, state: Arc<State>) {
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(20)));
    let Ok(mut conn) = ServerConnection::new(config) else { return };
    let mut asked = Vec::new();
    // The request: records up to the end record.
    loop {
        let mut got = [0u8; 256];
        let n = match rustls::Stream::new(&mut conn, &mut tcp).read(&mut got) {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        asked.extend_from_slice(&got[..n]);
        if asked.ends_with(&[0x80, 0, 0, 0]) {
            break;
        }
    }
    let name = conn.server_name().unwrap_or("").to_string();
    let who = state.operator(&name);
    let mode = state.operators[who].mode.clone();
    say(&format!("ke {name} {mode}"));
    let mut answer = Vec::new();
    if mode == "no-nts" {
        record(&mut answer, 0x8002, &[0, 1]);
        record(&mut answer, 0x8000, &[]);
    } else {
        let mut keys = [[0u8; 32]; 2];
        for way in 0..2u8 {
            if conn.export_keying_material(&mut keys[way as usize], b"EXPORTER-network-time-security", Some(&[0, 0, 0, 15, way])).is_err() {
                return;
            }
        }
        record(&mut answer, 0x8001, &[0, 0]);
        record(&mut answer, 0x8004, &[0, 15]);
        if mode == "other-server" {
            record(&mut answer, 6, b"other.example.com");
        }
        if mode == "other-port" {
            record(&mut answer, 7, &4123u16.to_be_bytes());
        }
        for _ in 0..4 {
            let cookie = state.cookie(who, keys[0], keys[1]);
            record(&mut answer, 5, &cookie);
        }
        record(&mut answer, 0x8000, &[]);
    }
    let mut stream = rustls::Stream::new(&mut conn, &mut tcp);
    if stream.write_all(&answer).is_err() {
        return;
    }
    stream.conn.send_close_notify();
    let _ = stream.conn.complete_io(stream.sock);
}

fn field_at(packet: &[u8], at: usize) -> Option<(u16, &[u8], usize)> {
    let head: [u8; 4] = packet.get(at..at + 4)?.try_into().ok()?;
    let length = usize::from(u16::from_be_bytes([head[2], head[3]]));
    if length < 4 || length % 4 != 0 {
        return None;
    }
    Some((u16::from_be_bytes([head[0], head[1]]), packet.get(at + 4..at + length)?, at + length))
}

fn ntp_time(ns: u64) -> [u8; 8] {
    let seconds = (ns / NS + ERA) as u32;
    let fraction = (((ns % NS) << 32) / NS) as u32;
    [seconds.to_be_bytes(), fraction.to_be_bytes()].concat().try_into().unwrap()
}

/// The answer to one question, or nothing.
fn answer(state: &State, packet: &[u8]) -> Option<Vec<u8>> {
    if packet.len() < 48 || packet[0] & 0x3f != 0x23 {
        return None;
    }
    let (mut unique, mut cookie, mut sealed) = (None, None, None);
    let mut at = 48;
    while let Some((kind, body, next)) = field_at(packet, at) {
        match kind {
            0x0104 => unique = Some(body),
            0x0204 => cookie = Some(body),
            0x0404 => sealed = Some((at, body)),
            _ => {}
        }
        at = next;
    }
    let (unique, cookie, (auth_at, auth)) = (unique?, cookie?, sealed?);
    let id = u64::from_be_bytes(cookie.get(..8)?.try_into().ok()?);
    let (operator, to_server, to_client) = {
        let entry = state.cookies.lock().unwrap();
        let entry = entry.get(&id)?;
        (entry.operator, entry.to_server, entry.to_client)
    };
    let nonce_length = usize::from(u16::from_be_bytes([*auth.first()?, *auth.get(1)?]));
    let sealed_length = usize::from(u16::from_be_bytes([*auth.get(2)?, *auth.get(3)?]));
    let nonce = auth.get(4..4 + nonce_length)?;
    let start = 4 + nonce_length.next_multiple_of(4);
    let text = auth.get(start..start + sealed_length)?;
    open(&Key::new(&mut { to_server }), &[&packet[..auth_at], nonce], text)?;
    let mode = state.operators[operator].mode.clone();
    say(&format!("ntp {} {mode}", state.operators[operator].name));
    if mode == "mute" {
        return None;
    }
    let mut out = vec![0u8; 48];
    out[0] = 0x24;
    out[1] = 2;
    if mode == "deny" || mode == "rate" {
        out[1] = 0;
        out[12..16].copy_from_slice(if mode == "deny" { b"DENY" } else { b"RATE" });
    }
    out[24..32].copy_from_slice(&packet[40..48]);
    let now = ntp_time(state.now(operator));
    out[32..40].copy_from_slice(&now);
    out[40..48].copy_from_slice(&now);
    out.extend_from_slice(&[1, 4, 0, 36]);
    out.extend_from_slice(unique);
    let mut plain = vec![2, 4, 0, 104];
    plain.extend_from_slice(&state.cookie(operator, to_server, to_client));
    let nonce = [3u8; 16];
    let sealed = seal(&Key::new(&mut { to_client }), &[&out, &nonce], &plain)?;
    let length = 4 + 4 + nonce.len() + sealed.len();
    out.extend_from_slice(&[4, 4]);
    out.extend_from_slice(&(length as u16).to_be_bytes());
    out.extend_from_slice(&16u16.to_be_bytes());
    out.extend_from_slice(&(sealed.len() as u16).to_be_bytes());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&sealed);
    Some(out)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let chain = read_chain(&arg(&args, "--chain").expect("--chain"));
    let key = std::fs::read(arg(&args, "--key").expect("--key")).expect("key file");
    let base: u64 = arg(&args, "--base").expect("--base").parse().expect("seconds");
    let ke_port: u16 = arg(&args, "--ke-port").map_or(4460, |p| p.parse().expect("port"));
    let ntp_port: u16 = arg(&args, "--ntp-port").map_or(123, |p| p.parse().expect("port"));
    let mut operators = vec![Operator { name: String::new(), mode: "normal".into(), offset_ms: 0 }];
    for (i, a) in args.iter().enumerate() {
        if a == "--operator" {
            let spec = args.get(i + 1).expect("--operator NAME=MODE[:MILLIS]");
            let (name, rest) = spec.split_once('=').expect("NAME=MODE");
            let (mode, millis) = rest.split_once(':').unwrap_or((rest, "0"));
            operators.push(Operator { name: name.into(), mode: mode.into(), offset_ms: millis.parse().expect("millis") });
        }
    }
    #[allow(deprecated)] // no post-quantum groups, as the client has none
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("versions")
        .with_no_client_auth()
        .with_single_cert(chain, PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)))
        .expect("a certificate and its key");
    config.alpn_protocols = vec![b"ntske/1".to_vec()];
    let config = Arc::new(config);
    let state = Arc::new(State { operators, cookies: Mutex::new(HashMap::new()), started: Instant::now(), base, next: Mutex::new(0) });

    let listener = TcpListener::bind(("0.0.0.0", ke_port)).expect("the key establishment port");
    let socket = UdpSocket::bind(("0.0.0.0", ntp_port)).expect("the NTP port");
    {
        let state = state.clone();
        std::thread::spawn(move || {
            let mut buffer = [0u8; 2048];
            while let Ok((n, from)) = socket.recv_from(&mut buffer) {
                if let Some(out) = answer(&state, &buffer[..n]) {
                    let _ = socket.send_to(&out, from);
                }
            }
        });
    }
    say("ready");
    for tcp in listener.incoming().flatten() {
        let (config, state) = (config.clone(), state.clone());
        std::thread::spawn(move || serve_ke(tcp, config, state));
    }
}
