//! The shell's commands on the network (`docs/design-shell-net.md`): each opens
//! a session with the network service, does one thing and closes it. What the
//! shell runs is given neither the session nor the grant.

use core::fmt::Write;

use console::shell::{Failure, NetCommand};
use nacre_net::Ipv4Addr;
use nacre_net::http::{self, HttpError, Response, Url, UrlError};
use nacre_net::proto::Status;
use user::net::{Error, Grant, Session};
use user::{clock, wait_until};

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
pub fn run(command: NetCommand<'_>, grant: u64, files: Option<u64>, interrupt: u64, out: &mut impl Write) -> Result<(), Failure> {
    // What is wrong with the command itself is said before the network is
    // waited for.
    let url = match command {
        NetCommand::Fetch(url, _) => Some(parse(url)?),
        _ => None,
    };
    let grant = Grant::new(grant);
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
        NetCommand::Fetch(_, path) => match (files, &url) {
            (Some(files), Some(url)) => fetch(&mut session, url, path, files, interrupt, out),
            _ => Err(Failure::Said("there is no file system to put it on").into()),
        },
    });
    // A session whose service has ended is not closed, however the command
    // ended: there is nothing to close it at. Its sockets go with it.
    let lost = session.is_lost();
    if !lost {
        let _ = session.close_within(&grant, SESSION_MS);
    }
    done.map_err(|ended| match ended {
        // Whatever the command made of the silence, this is why.
        Ended::Net(Error::Restarted | Error::TimedOut | Error::Ring) if lost => Failure::Said(if there(&grant) { LOST } else { GONE }),
        Ended::Net(error) => said(error),
        Ended::Said(failure) => failure,
    })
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
            UrlError::Secure => "https is not supported",
            UrlError::Malformed => "not a URL this understands; http://host/path",
            UrlError::TooLong => "too long a URL",
        })
    })
}

fn fetch(session: &mut Session, url: &Url<'_>, path: &str, files: u64, interrupt: u64, out: &mut impl Write) -> Result<(), Ended> {
    let address = find(session, url.host)?;
    let mut request = [0; http::MAX_REQUEST];
    let len = http::request(url, &mut request).ok_or(Failure::Said("too long a URL"))?;
    let (socket, _) = session.connect_within(BADGE, (address, url.port), CONNECT_MS)?;
    session.send(socket, &request[..len], SILENCE_MS)?;
    // Nothing is made on the disk before there is something to put there.
    let mut response = Response::new();
    let mut incoming = None;
    let received = receive(session, socket, &mut response, path, files, interrupt, &mut incoming);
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
    let bytes = incoming.written;
    incoming.finish()?;
    writeln!(out, "fetched {bytes} bytes")?;
    Ok(())
}

/// Takes the answer to its end, or to what is wrong with it. `Ok` only when
/// all of the content came.
fn receive<'a>(
    session: &mut Session,
    socket: u16,
    response: &mut Response,
    path: &'a str,
    files: u64,
    interrupt: u64,
    incoming: &mut Option<Incoming<'a>>,
) -> Result<(), Ended> {
    let too_large = Failure::Said("it is larger than 16 MiB");
    let give_up = clock().saturating_add(FETCH_NS);
    let mut heard = clock();
    let mut piece = [0; 2048];
    loop {
        if wait_until(interrupt, 0, 0).is_ok() {
            return Err(Failure::Said("interrupted").into());
        }
        let now = clock();
        if now > give_up || now.saturating_sub(heard) > SILENCE_MS * 1_000_000 {
            return Err(Failure::Said("nothing more came for too long").into());
        }
        let got = match session.read(socket, &mut piece, LOOK_MS)? {
            None => continue,
            Some(0) => return Ok(response.end().map_err(said_of_answer)?),
            Some(got) => got,
        };
        heard = clock();
        let content = response.take(&piece[..got]).map_err(said_of_answer)?;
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
        if response.complete() {
            return Ok(());
        }
    }
}
