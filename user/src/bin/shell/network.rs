//! The shell's commands on the network (`docs/design-shell-net.md`): each opens
//! a session with the network service, does one thing and closes it. What the
//! shell runs is given neither the session nor the grant.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use console::shell::{ERROR, Failure, NetCommand, PLAIN};
use nacre_net::Ipv4Addr;
use nacre_net::grant::{Prefix, Range, Spec, role};
use nacre_net::http::{self, Admitted, Chain, HttpError, Location, Redirect, Response, Stop, Url, UrlError};
use nacre_net::proto::Status;
use nacre_tlswire::{Answer, Code, DATA_AT, DATA_MOST, Job, Message, POOL_PAGES as TLS_POOL_PAGES, Refused, slot};
use user::mapping::Spot;
use user::net::{Error, Grant, Session};
use user::rights::{GRANT, READ, SEND, SPEND, WRITE};
use user::spawn::{Give, Program, spawn_with};
use user::{BUDGET, clock, create_endpoint, create_reply, delete, derive, destroy, domain_info, fault_handler, map, receive as receive_call, reply, split, wait_until};

use super::storage::Incoming;

/// The root grant's name in requests.
const BADGE: u64 = user::link::net::ROOT_BADGE;
/// Pages a session shares with the service.
const POOL_PAGES: usize = 16;
/// The largest file that is fetched.
const FETCH_MOST: u64 = 16 << 20;
/// How long a server may take to be connected to, to say something more, and to
/// say everything.
const CONNECT_MS: u64 = 15_000;
const SILENCE_MS: u64 = 20_000;
/// The one time limit of a fetch, its redirects included.
const FETCH_NS: u64 = 600_000_000_000;
/// How long the service may take to be there, and to open or close a session.
const SERVICE_NS: u64 = 60_000_000_000;
const SESSION_MS: u64 = 10_000;
/// How long a command waits for an address: a service that has just started,
/// or started again, is still asking for one.
const LEASE_MS: u64 = 10_000;
/// How long the service is asked whether it is there, after a session is lost.
const THERE_MS: u64 = 1_000;
const GONE: &str = "the network is gone";
const LOST: &str = "the network service was restarted; the command did not finish";
const AGAIN: &str = "the network service was restarted; try again";
/// How long a read waits before it is seen whether Ctrl-C was pressed.
const LOOK_MS: u64 = 100;
const PINGS: u16 = 4;

fn said(error: Error) -> Failure {
    Failure::Said(match error {
        Error::Refused(status) => match status {
            Status::NoLease => "this machine has no address yet",
            Status::Down => "the network cable is out",
            Status::Unreachable => "there is no way to that address",
            Status::Timeout => "no answer",
            Status::Refused => "the server refused the connection",
            Status::Reset | Status::Closed => "the connection was cut off",
            Status::NoName => "there is no such name",
            Status::DnsFailed => "the name server failed",
            Status::Invalid => "that is not a name or an address",
            Status::Quota | Status::Full => "the network is busy; try again",
            Status::Gone => "the network is gone",
            Status::NoAdapter => "there is no network adapter",
            _ => "the network refused it",
        },
        Error::TimedOut => "no answer",
        Error::Interrupted => "interrupted",
        Error::Restarted => GONE,
        Error::Call(user::Error::Gone) => GONE,
        Error::TooLarge => "too long",
        _ => "the network failed",
    })
}

/// As [`said`], naming the port where there is no adapter.
fn no_adapter(grant: &Grant, error: Error) -> Failure {
    match error {
        Error::Refused(Status::NoAdapter) => match grant.adapter_port(THERE_MS) {
            Some(port) => Failure::NoAdapter(port),
            None => said(error),
        },
        error => said(error),
    }
}

fn said_of_answer(error: HttpError) -> Failure {
    match error {
        HttpError::Status(number) => Failure::Number("the server answered with status", u32::from(number)),
        HttpError::Malformed => Failure::Said("the server's answer makes no sense"),
        HttpError::TooLong => Failure::Said("the server's answer does not come to the point"),
        HttpError::Encoded => Failure::Said("the server sent it in a form that was not asked for"),
        HttpError::Short => Failure::Said("the connection ended before all of it came"),
    }
}

/// Why a command did not end well. Only what the session said can be the
/// service having ended: what the disk, the server or the person said stands.
enum Ended {
    Net(Error),
    Said(Failure),
    /// A redirect: the status, and where it says it points ([`Location`]; `Err` for one that is no bytes to look at).
    Moved(u16, Result<Vec<u8>, Stop>),
}

impl From<Error> for Ended {
    fn from(error: Error) -> Self {
        Ended::Net(error)
    }
}

impl From<Failure> for Ended {
    fn from(failure: Failure) -> Self {
        Ended::Said(failure)
    }
}

impl From<core::fmt::Error> for Ended {
    fn from(error: core::fmt::Error) -> Self {
        Ended::Said(error.into())
    }
}

struct Dotted(Ipv4Addr);

impl core::fmt::Display for Dotted {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let [a, b, c, d] = self.0.0;
        write!(f, "{a}.{b}.{c}.{d}")
    }
}

/// Carries out `command`, printing to `out`. `interrupt` is signalled when
/// Ctrl-C is pressed; `files` is the file service's grant, if there is one.
pub fn run(command: NetCommand<'_>, grant: u64, files: Option<u64>, interrupt: u64, tls: Option<Tls>, out: &mut impl Write) -> Result<(), Failure> {
    // What is wrong with the command itself is said before the network is
    // waited for.
    let url = match command {
        NetCommand::Fetch(url, _) => Some(parse(url)?),
        _ => None,
    };
    let grant = Grant::new(grant);
    let root = grant;
    // The service may be starting, or being started again. Asking whether it is
    // there changes nothing in it, so that can be given up on at any time.
    let give_up = clock().saturating_add(SERVICE_NS);
    // An instance that ends while it holds the question answers that it is
    // gone: asked once more, which waits for the next one. Only a service that
    // was given up on says so twice.
    let mut gone = false;
    loop {
        match grant.probe(LOOK_MS) {
            Ok(()) => break,
            Err(Error::TimedOut) if clock() < give_up => gone = false,
            Err(Error::TimedOut) => return Err(Failure::Said("the network does not answer")),
            Err(Error::Restarted) if !gone => gone = true,
            Err(error) => return Err(no_adapter(&grant, error)),
        }
        if wait_until(interrupt, 0, 0).is_ok() {
            return Err(Failure::Said("interrupted"));
        }
    }
    // Not opened a second time if that fails: only questions that change
    // nothing are asked again.
    let mut session = grant.open_within(POOL_PAGES, SESSION_MS).map_err(|error| match error {
        Error::Call(user::Error::Gone) if there(&grant) => Failure::Said(AGAIN),
        error => no_adapter(&grant, error),
    })?;
    session.stop_on(interrupt);
    let done = wait_for_address(&mut session, interrupt).and_then(|()| match command {
        NetCommand::Address => address(&mut session, out),
        NetCommand::Lookup(name) => lookup(&mut session, name, out),
        NetCommand::Ping(host) => ping(&mut session, host, interrupt, out),
        NetCommand::Fetch(_, at) => match (files, &url) {
            (Some(files), Some(url)) if url.secure => match tls {
                Some(tls) => follow(&mut session, &root, url, at.path, files, interrupt, tls, out),
                None => Err(Failure::Said("https is not available here: this system has no TLS").into()),
            },
            (Some(files), Some(url)) => fetch(&mut session, url, at.path, files, interrupt, out),
            _ => Err(Failure::Said("there is no file system to put it on").into()),
        },
    });
    // A session whose service has ended is not closed, however the command
    // ended: there is nothing to close it at. Its sockets go with it.
    let lost = session.is_lost();
    if !lost {
        let _ = session.close_within(&grant, SESSION_MS);
    }
    if let Err(Ended::Moved(number, target)) = &done {
        moved(*number, target.as_deref().unwrap_or(&[]), url.as_ref(), out)?;
        return Err(Failure::Reported);
    }
    let done = done.map_err(|ended| match ended {
        // Whatever the command made of the silence, this is why.
        Ended::Net(Error::Restarted | Error::TimedOut | Error::Ring) if lost => Failure::Said(if there(&grant) { LOST } else { GONE }),
        Ended::Net(error) => said(error),
        Ended::Said(failure) => failure,
        Ended::Moved(..) => Failure::Reported,
    });
    match (done, command, files) {
        (Err(Failure::Kept), NetCommand::Fetch(_, at), Some(files)) => Err(super::storage::say_kept(out, &super::storage::prefix(files)?, "", at.path)),
        (done, ..) => done,
    }
}

/// Whether there is, or is to be, a service behind the root grant: `false`
/// only when it was given up on.
fn there(grant: &Grant) -> bool {
    (0..2).any(|_| !matches!(grant.probe(THERE_MS), Err(Error::Restarted)))
}

/// Waits, for at most `LEASE_MS`, until the service has an address. What else
/// is wrong with the network, a link that is down included, is for the command
/// to say.
fn wait_for_address(session: &mut Session, interrupt: u64) -> Result<(), Ended> {
    let give_up = clock().saturating_add(LEASE_MS * 1_000_000);
    loop {
        match session.lease(BADGE) {
            Err(Error::Refused(Status::NoLease)) if clock() < give_up => {
                if wait_until(interrupt, 0, clock() + LOOK_MS * 1_000_000).is_ok() {
                    return Err(Failure::Said("interrupted").into());
                }
            }
            Ok(_) | Err(Error::Refused(_)) => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
}

fn address(session: &mut Session, out: &mut impl Write) -> Result<(), Ended> {
    let lease = session.lease(BADGE)?;
    writeln!(out, "address {}/{}", Dotted(lease.address), lease.prefix)?;
    if let Some(router) = lease.router {
        writeln!(out, "router {}", Dotted(router))?;
    }
    for server in lease.dns.into_iter().filter(|&s| s != Ipv4Addr::UNSPECIFIED) {
        writeln!(out, "name server {}", Dotted(server))?;
    }
    if lease.remaining_secs != u32::MAX {
        writeln!(out, "for {} s more", lease.remaining_secs)?;
    }
    Ok(())
}

fn lookup(session: &mut Session, name: &str, out: &mut impl Write) -> Result<(), Ended> {
    let found = session.resolve(BADGE, name)?;
    for &address in found.addresses() {
        writeln!(out, "{}", Dotted(address))?;
    }
    Ok(())
}

/// The address `host` is or has.
fn find(session: &mut Session, host: &str) -> Result<Ipv4Addr, Ended> {
    if let Some(address) = http::address(host) {
        return Ok(address);
    }
    let Some(host) = http::name(host) else {
        return Err(Failure::Said("that is not a name or an address").into());
    };
    let found = session.resolve(BADGE, host)?;
    found.addresses().first().copied().ok_or(Ended::Net(Error::Refused(Status::NoName)))
}

fn ping(session: &mut Session, host: &str, interrupt: u64, out: &mut impl Write) -> Result<(), Ended> {
    let address = find(session, host)?;
    let mut answers = 0;
    for number in 1..=PINGS {
        if number > 1 && wait_until(interrupt, 0, clock() + 1_000_000_000).is_ok() {
            return Err(Failure::Said("interrupted").into());
        }
        match session.ping(BADGE, address, number, b"nacre ping") {
            Ok(ms) => {
                answers += 1;
                writeln!(out, "{} answered in {ms} ms", Dotted(address))?;
            }
            // Nobody there on this network: said of the second at once, since the
            // first asked.
            Err(Error::Refused(status)) if status == Status::Timeout || status == Status::Unreachable && number > 1 => writeln!(out, "{} did not answer", Dotted(address))?,
            Err(error) => return Err(error.into()),
        }
    }
    writeln!(out, "{answers} of {PINGS} answered")?;
    Ok(())
}

fn parse(url: &str) -> Result<Url<'_>, Failure> {
    http::parse_url(url).map_err(|error| {
        Failure::Said(match error {
            UrlError::Malformed => "not a URL this understands; http://host/path",
            UrlError::TooLong => "too long a URL",
            UrlError::Host => "that is not a name or an address",
        })
    })
}

fn fetch(session: &mut Session, url: &Url<'_>, path: &str, files: u64, interrupt: u64, out: &mut impl Write) -> Result<(), Ended> {
    let address = find(session, url.host)?;
    let mut request = [0; http::MAX_REQUEST];
    let len = http::request(url, &mut request).ok_or(Failure::Said("too long a URL"))?;
    let (socket, _) = session.connect_within(BADGE, (address, url.port), CONNECT_MS)?;
    session.send(socket, &request[..len], SILENCE_MS)?;
    let until = clock().saturating_add(FETCH_NS);
    // Nothing is made on the disk before there is something to put there.
    let mut response = Response::new();
    let mut incoming = None;
    let received = receive(session, socket, &mut response, path, files, interrupt, until, &mut incoming);
    let incoming = match (received, incoming) {
        (Ok(()), Some(incoming)) => incoming,
        // The answer was good, and empty.
        (Ok(()), None) => Incoming::start(path, files)?,
        (Err(failure), incoming) => {
            if let Some(incoming) = incoming {
                incoming.abandon();
            }
            return Err(failure);
        }
    };
    let (bytes, v) = (incoming.written, incoming.prefix());
    incoming.finish()?;
    say_fetched(out, bytes, &v, path)?;
    Ok(())
}

fn say_fetched(out: &mut impl Write, bytes: u64, v: &str, path: &str) -> core::fmt::Result {
    write!(out, "fetched {bytes} bytes to {v}")?;
    console::shell::print_bytes(out, path.as_bytes(), false)?;
    writeln!(out)
}

/// What the answer's failure is, with where a redirect points kept to be told.
fn answer_failure(error: HttpError, response: &Response) -> Ended {
    if let HttpError::Status(number) = error
        && http::is_redirect(number)
    {
        let target = match response.location() {
            Location::At(target) => Ok(target.to_vec()),
            Location::Nowhere => Err(Stop::Nowhere),
            Location::TooLong => Err(Stop::TooLong),
            Location::Twice => Err(Stop::Twice),
        };
        return Ended::Moved(number, target);
    }
    Ended::Said(said_of_answer(error))
}

/// Says that the file has moved, and where if that is something to print (`http::redirect`). Nothing is followed:
/// this is for a fetch that began with `http://`.
fn moved(number: u16, target: &[u8], url: Option<&Url<'_>>, out: &mut impl Write) -> Result<(), Failure> {
    const NOT: &str = "which is not followed: type it to fetch it";
    write!(out, "{ERROR}the server answered with status {number}")?;
    match (http::redirect(target), url) {
        (Redirect::Address(target), _) => write!(out, "; it points to {target}, {NOT}")?,
        (Redirect::Path(path), Some(url)) => {
            write!(out, "; it points to http://{}", url.host)?;
            if url.port != 80 {
                write!(out, ":{}", url.port)?;
            }
            write!(out, "{path}, {NOT}")?;
        }
        (Redirect::Plain, _) => write!(out, "; it points to an address without https, which is not followed")?,
        _ => write!(out, ": it has moved, and redirects are not followed")?,
    }
    writeln!(out, "{PLAIN}")?;
    Ok(())
}

/// Puts what came next of an answer in the file: whether all of the content has come. The file is begun when the
/// first of the content is there, so that nothing is made on the disk for an answer that is none.
fn absorb<'a>(response: &mut Response, piece: &[u8], path: &'a str, files: u64, incoming: &mut Option<Incoming<'a>>) -> Result<bool, Ended> {
    let too_large = Failure::Said("it is larger than 16 MiB");
    let content = response.take(piece).map_err(|error| answer_failure(error, response))?;
    if response.length().is_some_and(|length| length > FETCH_MOST) {
        return Err(too_large.into());
    }
    if !content.is_empty() {
        let incoming = match incoming {
            Some(incoming) => incoming,
            None => incoming.insert(Incoming::start(path, files)?),
        };
        if incoming.written + content.len() as u64 > FETCH_MOST {
            return Err(too_large.into());
        }
        incoming.write(content)?;
    }
    Ok(response.complete())
}

/// Takes the answer to its end, or to what is wrong with it. `Ok` only when
/// all of the content came.
#[allow(clippy::too_many_arguments)]
fn receive<'a>(
    session: &mut Session,
    socket: u16,
    response: &mut Response,
    path: &'a str,
    files: u64,
    interrupt: u64,
    until: u64,
    incoming: &mut Option<Incoming<'a>>,
) -> Result<(), Ended> {
    let mut heard = clock();
    let mut piece = [0; 2048];
    loop {
        if wait_until(interrupt, 0, 0).is_ok() {
            return Err(Failure::Said("interrupted").into());
        }
        let now = clock();
        if now > until || now.saturating_sub(heard) > SILENCE_MS * 1_000_000 {
            return Err(Failure::Said("nothing more came for too long").into());
        }
        let got = match session.read(socket, &mut piece, LOOK_MS)? {
            None => continue,
            Some(0) => return end_of(response),
            Some(got) => got,
        };
        heard = clock();
        if absorb(response, &piece[..got], path, files, incoming)? {
            return Ok(());
        }
    }
}

/// The connection ended: whether the answer was whole. One that never began (a status line, or nothing at all) is not
/// an answer: TLS cannot tell an early close from an empty answer, and an HTTP answer that is empty is nothing.
fn end_of(response: &Response) -> Result<(), Ended> {
    response.end().map_err(|error| answer_failure(error, response))
}

/// What `fetch https://` needs beyond the network (docs/design-tls.md 4): the image of `tls` and where a crash of
/// it is reported. The generator and the clock are in the slots `user::link::shell::TLS_ENTROPY` and `CLOCK`.
#[derive(Clone, Copy)]
pub struct Tls {
    pub image: &'static [u8],
    /// The shell's endpoint for the faults of what it starts, and the badge that names `tls` in its report.
    pub faults: u64,
    pub badge: u64,
}

/// Where the pool shared with `tls` is mapped, for as long as one fetch lasts.
const TLS_POOL: Spot = user::spot!(0xf000_0000, TLS_POOL_PAGES * 4096);
/// What `tls` may have the kernel use for it: 2 MiB, as every program the shell runs (docs/design-tls.md 4: 512 pages).
const TLS_PAGES: usize = 512;
/// Its first stack (docs/design-tls.md: 8 pages first, then measured: the handshake with an RSA chain wants more).
const TLS_STACK_PAGES: u64 = nacre_tlswire::STACK_PAGES;
pub const SPOTS: &[Spot] = &[TLS_POOL];

/// Whether the program in `domain` has ended.
fn domain_ended(domain: u64) -> bool {
    match domain_info(domain) {
        Ok(info) => info.state == abi::domain::state::ENDED,
        Err(error) => error == user::Error::Gone,
    }
}

/// Whether the line about an old list of authorities was printed in this boot.
static LIST_SAID: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// What a fetch over TLS holds, all of it let go when it is dropped: the helper first (its budget is destroyed, so it ends and
/// the network service resets what it had open), then the grant it was given and the memory it shared.
struct Helper<'a> {
    root: &'a Grant,
    child: Option<user::net::Child>,
    memory: Option<u64>,
    mapped: Option<u64>,
    wire: Option<u64>,
    answer: Option<u64>,
    lent: [Option<u64>; 3],
    budget: Option<u64>,
    domain: Option<u64>,
}

impl Drop for Helper<'_> {
    fn drop(&mut self) {
        if let Some(budget) = self.budget.take() {
            let _ = destroy(budget);
            let _ = delete(budget);
        }
        for slot in [self.domain.take(), self.lent[0].take(), self.lent[1].take(), self.lent[2].take(), self.wire.take(), self.answer.take(), self.mapped.take(), self.memory.take()].into_iter().flatten() {
            let _ = delete(slot);
        }
        if let Some(child) = self.child.take() {
            let _ = self.root.revoke(&child);
            let _ = delete(child.grant.endpoint);
        }
    }
}

impl<'a> Helper<'a> {
    fn start(root: &'a Grant, address: Admitted, url: &Url<'_>, request: &[u8], tls: Tls) -> Result<Helper<'a>, Ended> {
        let mut helper = Helper { root, child: None, memory: None, mapped: None, wire: None, answer: None, lent: [None; 3], budget: None, domain: None };
        // A grant for this one address and port, with one socket, and nothing else.
        let spec = Spec {
            roles: role::CONNECT,
            remote: Prefix { addr: address.address(), len: 32 },
            remote_ports: Range { lo: url.port, hi: url.port },
            local_ports: Range { lo: 1, hi: u16::MAX },
            sockets: 1,
            backlog: 0,
        };
        let child = root.derive(&spec)?;
        let (badge, endpoint) = (child.badge, child.grant.endpoint);
        helper.child = Some(child);
        let no_room = || Ended::Said(Failure::Said("no room to start the TLS helper"));
        let memory = user::allocate(TLS_POOL_PAGES).map_err(|_| no_room())?;
        helper.memory = Some(memory);
        let mine = derive(memory, READ | WRITE, 0).map_err(|_| no_room())?;
        helper.mapped = Some(mine);
        map(mine, TLS_POOL.at(TLS_POOL_PAGES * 4096)).map_err(|_| no_room())?;
        // SAFETY: the pool was just mapped here, readable and writable, for `POOL_PAGES` pages that nothing else of this
        // program uses; the helper does not run yet.
        let page = unsafe { core::slice::from_raw_parts_mut(TLS_POOL.here() as *mut u8, 4096) };
        if !(Job { name: url.host, port: url.port, badge, request }.write(page)) {
            return Err(Failure::Said("too long a URL").into());
        }
        let wire = create_endpoint(BUDGET).map_err(|_| no_room())?;
        helper.wire = Some(wire);
        helper.answer = Some(create_reply(BUDGET).map_err(|_| no_room())?);
        let call_wire = derive(wire, SEND, 0).map_err(|_| no_room())?;
        let pool = derive(memory, READ | WRITE, 0).map_err(|_| no_room())?;
        helper.lent = [Some(call_wire), Some(pool), None];
        // The helper's 2 MiB is not checked against what is kept for `--mem`: it may come out of it.
        let budget = split(BUDGET, TLS_PAGES).map_err(|_| no_room())?;
        helper.budget = Some(budget);
        // The test image only (feature `tls-test-console`, which the kernel's `full-tls-test` turns on and
        // nothing else): the console, to say its measurements (stack and heap used, "crashing on purpose") as
        // `tls` did before 6.0. A program of the shell has no right to the kernel's log; the normal image
        // lends the helper nothing, and a helper that parses what a server sends cannot write to the terminal.
        #[cfg(feature = "tls-test-console")]
        {
            // The marker `kernel/build.rs` looks for in the shell: held here, and in no other build.
            core::hint::black_box("NACRE-SHELL-LENDS-A-CONSOLE-TO-TLS: this is the test image of tls");
            let console = derive(user::link::shell::CONSOLE, SEND, user::terminal::LENT).map_err(|_| no_room())?;
            helper.lent[2] = Some(console);
        }
        #[cfg(feature = "tls-test-console")]
        let console = helper.lent[2];
        #[cfg(not(feature = "tls-test-console"))]
        let console: Option<u64> = None;
        let mut capabilities = alloc::vec![
            Give { from: budget, to: abi::BUDGET_SLOT as u64, rights: SPEND, badge: 0 },
            Give { from: call_wire, to: slot::WIRE, rights: SEND, badge: 0 },
            Give { from: pool, to: slot::POOL, rights: READ | WRITE, badge: 0 },
            Give { from: endpoint, to: slot::GRANT, rights: SEND | GRANT, badge: 0 },
            Give { from: user::link::shell::TLS_ENTROPY, to: slot::ENTROPY, rights: READ, badge: 0 },
            Give { from: user::link::shell::CLOCK, to: slot::CLOCK, rights: READ, badge: 0 },
        ];
        if let Some(from) = console {
            capabilities.push(Give { from, to: user::link::shell::LENT_CONSOLE, rights: SEND, badge: 0 });
        }
        let program = Program { name: "tls", image: tls.image, argument: 1, capabilities: &capabilities, starts_programs: false };
        let only = super::nettime::starting();
        let started = spawn_with(&program, budget, TLS_STACK_PAGES, &mut |child| {
            if let Err(error) = fault_handler(child, tls.faults, tls.badge) {
                user::println!("shell: WRONG, could not handle the faults of tls: {error:?}");
            }
        });
        drop(only);
        match started {
            Ok(spawned) => {
                let _ = delete(spawned.thread);
                helper.domain = Some(spawned.child);
                Ok(helper)
            }
            Err(user::spawn::Failure::Call(e)) if matches!(e.error, user::Error::OutOfMemory | user::Error::Full) => Err(no_room()),
            Err(_) => Err(Failure::Said("the TLS helper could not be started").into()),
        }
    }

    fn ended(&self) -> bool {
        self.domain.is_none_or(domain_ended)
    }
}

// What `tls` is handed must hold any request of a redirect.
const _: () = assert!(http::MAX_REQUEST <= nacre_tlswire::REQUEST_MOST);

/// `fetch https://...`: [`fetch_secure`] for the address, and again for each redirect of it, each time from the start:
/// the name is looked up, a grant made for that address and port and taken back, a new `tls` checks the new host. What
/// is followed and for how long is [`Chain`]'s; only the host of a redirect is said, never the address.
#[allow(clippy::too_many_arguments)]
fn follow(session: &mut Session, root: &Grant, first: &Url<'_>, path: &str, files: u64, interrupt: u64, tls: Tls, out: &mut impl Write) -> Result<(), Ended> {
    let until = clock().saturating_add(FETCH_NS);
    let mut chain = Chain::new(first, until);
    let mut next = alloc::boxed::Box::new([0; http::MAX_URL]);
    // The address of the last redirect, in the form `Chain` wrote it.
    let mut text = String::new();
    loop {
        let moved = !text.is_empty();
        let url = if moved { parse(&text)? } else { *first };
        let (number, target) = match fetch_secure(session, root, &mut chain, &url, moved, path, files, interrupt, until, tls, out) {
            Err(Ended::Moved(number, target)) => (number, target),
            done => return done,
        };
        let followed = target.and_then(|target| chain.follow(&url, Location::At(&target), clock(), &mut next));
        let len = match followed {
            Ok(len) => len,
            Err(stop) => {
                writeln!(out, "{ERROR}fetch: status {number}: {stop}{PLAIN}")?;
                return Err(Failure::Reported.into());
            }
        };
        text = String::from_utf8_lossy(&next[..len]).into_owned();
        let to = parse(&text)?;
        write!(out, "fetch: status {number}, on to {}", to.host)?;
        if to.port != 443 {
            write!(out, ":{}", to.port)?;
        }
        writeln!(out)?;
    }
}

/// `fetch https://...`, one address of it: the answer comes through the `tls` program, which holds the one connection and everything that parses what the
/// server sends; the shell holds the file and the words. Whatever `tls` says is checked here and nothing a server chose is printed.
#[allow(clippy::too_many_arguments)]
fn fetch_secure(session: &mut Session, root: &Grant, chain: &mut Chain, url: &Url<'_>, moved: bool, path: &str, files: u64, interrupt: u64, until: u64, tls: Tls, out: &mut impl Write) -> Result<(), Ended> {
    let address = find(session, url.host)?;
    // The very address the grant is to be for is asked about, before there is a grant.
    let lease = session.lease(BADGE)?;
    let address = match chain.admit(address, (lease.address, lease.prefix)) {
        Ok(address) => address,
        Err(stop) => {
            write!(out, "{ERROR}fetch: https://{}", url.host)?;
            if url.port != 443 {
                write!(out, ":{}", url.port)?;
            }
            writeln!(out, " refused: {stop}{PLAIN}")?;
            return Err(Failure::Reported.into());
        }
    };
    let mut request = [0; http::MAX_REQUEST];
    let len = http::request(url, &mut request).ok_or(Failure::Said("too long a URL"))?;
    let helper = Helper::start(root, address, url, &request[..len], tls)?;
    let (Some(wire), Some(answer)) = (helper.wire, helper.answer) else { return Err(Failure::Said("the TLS helper could not be started").into()) };
    let mut response = Response::new();
    let mut incoming: Option<Incoming<'_>> = None;
    let mut old_list = None;
    let outcome = serve(&helper, wire, answer, &mut response, path, files, interrupt, until, &mut incoming, &mut old_list);
    // Whatever the outcome, the helper goes now: its connection is reset and its memory is taken back.
    drop(helper);
    // The list of authorities is old: said once in a boot, before the outcome (design 5).
    if let Some(published) = old_list
        && !LIST_SAID.swap(true, core::sync::atomic::Ordering::Relaxed)
    {
        writeln!(out, "fetch: note: the list of authorities in this image is from {} (more than a year before the clock)", console::date::Day(published))?;
    }
    let said = |refused: Refused, incoming: Option<Incoming<'_>>, out: &mut dyn Write| -> Ended {
        let kept = incoming.map_or(0, |i| {
            let written = i.written;
            i.abandon();
            written
        });
        let more = if refused.code == Code::Truncated { format!(" ({kept} bytes came and were not kept)") } else { String::new() };
        // The path of an address a redirect gave is the server's, and long: only the address that was typed is said whole.
        let asked = if moved { "" } else { url.path };
        match writeln!(out, "{ERROR}fetch: https://{}{}{asked} refused: {refused}{more}{PLAIN}", url.host, if url.port == 443 { String::new() } else { format!(":{}", url.port) }) {
            Ok(()) => {
                // A refusal for a date: which time was used, and how good.
                if matches!(refused.code, Code::NoClock | Code::ClockTooEarly | Code::Expired | Code::NotYetValid)
                    && let Ok(now) = user::time::now(user::link::shell::CLOCK)
                    && let Some(why) = super::date::doubt(&now)
                    && writeln!(out, "the time used was {}, not confirmed: {why}", console::date::Stamp(now.seconds())).is_err()
                {
                    return Ended::Said(Failure::Print);
                }
                Ended::Said(Failure::Reported)
            }
            Err(_) => Ended::Said(Failure::Print),
        }
    };
    match outcome {
        Ok(Served::Whole) => {
            let incoming = match incoming {
                Some(incoming) => incoming,
                // The answer was good, and empty.
                None => Incoming::start(path, files)?,
            };
            let (bytes, v) = (incoming.written, incoming.prefix());
            incoming.finish()?;
            say_fetched(out, bytes, &v, path)?;
            Ok(())
        }
        Ok(Served::Refused(refused)) => Err(said(refused, incoming, out)),
        Err(ended) => {
            if let Some(incoming) = incoming {
                incoming.abandon();
            }
            Err(ended)
        }
    }
}

enum Served {
    /// All of the answer came, and the helper ended well (or was cut after all of what the answer said it was).
    Whole,
    Refused(Refused),
}

/// Answers the helper's calls until it is done. `Err` is what ended the fetch on this side.
#[allow(clippy::too_many_arguments)]
fn serve<'a>(helper: &Helper<'_>, wire: u64, answer: u64, response: &mut Response, path: &'a str, files: u64, interrupt: u64, until: u64, incoming: &mut Option<Incoming<'a>>, old_list: &mut Option<u64>) -> Result<Served, Ended> {
    let stop = |code: Answer| reply(answer, &user::Message::new(code as u32, [0; 4]));
    let mut delivered = 0u64;
    loop {
        if wait_until(interrupt, 0, 0).is_ok() {
            return Err(Failure::Said("interrupted").into());
        }
        if clock() > until {
            return Err(Failure::Said("nothing more came for too long").into());
        }
        let received = match receive_call(wire, answer, 0, clock().saturating_add(LOOK_MS * 1_000_000)) {
            Ok(received) => received,
            Err(user::Error::TimedOut) => {
                if helper.ended() {
                    return Err(Failure::Said("the TLS helper ended; nothing was saved").into());
                }
                continue;
            }
            Err(_) => return Err(Failure::Said("the TLS helper ended; nothing was saved").into()),
        };
        // What it said is checked: a label or a number the protocol does not have is a helper gone wrong.
        let Some(message) = received.message.called().then(|| Message::unpack(received.message.label, received.message.words)).flatten() else {
            let _ = stop(Answer::Stop);
            return Err(Failure::Said("the TLS helper said something that makes no sense; nothing was saved").into());
        };
        match message {
            Message::Data { len } => {
                delivered += len as u64;
                let mut taken = 0;
                let mut piece = [0u8; 2048];
                let mut result = Ok(false);
                while taken < len {
                    let n = (len - taken).min(piece.len());
                    // SAFETY: the pool is mapped at `TLS_POOL` for its whole length, and `DATA_AT + len` is within it (`len` is at
                    // most `DATA_MOST`, checked by `unpack`). The helper may change it at any time: each byte is copied out once
                    // and what is used is the copy.
                    unsafe {
                        core::ptr::copy_nonoverlapping((TLS_POOL.here() + DATA_AT + taken) as *const u8, piece.as_mut_ptr(), n);
                    }
                    result = absorb(response, &piece[..n], path, files, incoming);
                    if result.is_err() {
                        break;
                    }
                    taken += n;
                }
                match result {
                    Ok(_) => {
                        let _ = stop(Answer::More);
                    }
                    Err(ended) => {
                        let _ = stop(Answer::Stop);
                        return Err(ended);
                    }
                }
                const _: () = assert!(DATA_AT + DATA_MOST <= TLS_POOL_PAGES * 4096);
            }
            Message::Stale { published } => {
                // Said once, by the caller; the fetch goes on. (It is the first thing the helper says, so a second one is nonsense.)
                if old_list.replace(published).is_some() {
                    let _ = stop(Answer::Stop);
                    return Err(Failure::Said("the TLS helper said something that makes no sense; nothing was saved").into());
                }
                let _ = stop(Answer::More);
            }
            Message::Done { bytes } => {
                let _ = stop(Answer::More);
                // What it says it gave is what it gave, byte for byte.
                if bytes != delivered {
                    return Err(Failure::Said("the TLS helper said something that makes no sense; nothing was saved").into());
                }
                return end_of(response).map(|()| Served::Whole);
            }
            Message::End(refused) => {
                let _ = stop(Answer::More);
                // A server that does not say it is done, after all that its length said had come, has still given the file.
                if refused.code == Code::Truncated && response.complete() {
                    return Ok(Served::Whole);
                }
                // An answer that began and was wrong says what is wrong with it before it says what the connection did.
                return Ok(Served::Refused(refused));
            }
        }
    }
}
