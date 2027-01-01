# Accurate time

Status: **approved 2026-12-31**. Written against `ab2e9955` (`master`); the
sections describe the system as it was then. Step 1, the ABI (6.1,
`abi/CHANGELOG.md`), is built with this document's merge.

**Decided by the owner**, as recommended: a version's time is recorded with its
quality in the commit's note (layout unchanged, the convention in the format
document); the ABI gets the state, bound and zone, additively; NTS, with
Cloudflare and Netnod as defaults once their terms have been read, and other
servers or none by the owner's choice; a typed time stays when the network
differs by more than a few minutes, and both are shown; a fixed offset first.

**Not approved:** age-thinning, a rate correction, writing to the hardware
clock, plain SNTP by default, a change of the disk format.

The owner: "I want accurate time to be important in nacre and be clear when it
doesn't have it. When possible, we want it set from a network time source."

What was not checked is marked **(unverified)**.

## 1. Today

- The kernel reads the CMOS clock and the firmware's time once, at boot
  (`core/src/wallclock.rs`; `docs/entropy-and-time.md` 7). A clock that gives no
  zone is taken to be UTC. A PC that also runs Windows keeps local time there,
  so Nacre is wrong by the zone.
- `TIME_SET` has one source, `SET`, and counts the steps. Nothing before
  2024-01-01 is taken. Nothing is written back to the hardware clock.
- Only a shell that had the network and `tls` got the clock
  (`user/src/bin/root.rs`), so there was no `date` on the owner's laptop. Since
  #261 every kernel with a shell gives it, and `date` works there.
- The file service of a disk gets no clock, so every version says "time not
  known" (`docs/design-tls.md`, "T3 as built").
- `Clock::from_wall` (`files/src/service.rs`) never confirms a time, so nothing
  is dropped by age.
- A commit's boot identifier, for a disk, is made from the service's start on
  the monotonic clock and a zero wall time (`user/src/bin/files.rs`). It is not
  random and it names a start of the service, not a boot.

## 2. One state, seen the same by everyone

| State | Meaning | Error bound shown |
|---|---|---|
| none | no clock, or one before 2024 | no time at all |
| hardware | the machine's clock, zone not known | up to 14 hours off |
| hardware, zone given | the same, corrected by a zone the owner gave | not checked; minutes, if that clock is kept |
| by hand | typed with `date set` | about a minute |
| network, unproven | plain SNTP | as the server says, and it may lie |
| network | authenticated | half the round trip plus the server's own, growing with age |

The bound grows at 100 parts per million (8.6 s a day) until measured. NTP
assumes 15 ppm for a good oscillator (RFC 5905, `PHI`); ours is calibrated at
boot and is "typically tens of parts per million off"
(`docs/entropy-and-time.md` 7).

**Who says it, without flooding.**
- `date`: always, in one line: `2026-12-31 14:02:11 +01:00 (network, within
  0.3 s)` or `... (machine's clock, zone not known: may be hours off)`.
- The shell at its start: one line, only if the state is not "network" or "zone
  given". After that only when the state changes.
- `versions`: a time saved in a doubtful state is marked, with one line under
  the list saying what the mark means.
- `https` refusals: name the time used and its state.
- The prompt: nothing.
- The kernel's log: one line a change of state.

## 3. What a file's version records

A stamp wrong by the zone looks for ever like a right one. The commit record
(`docs/filesystem-format.md` 5.2) has the wall-clock seconds and no field for
quality, and its reserved bytes must be zero.

| Option | Format | Cost |
|---|---|---|
| A. Record no time while doubtful | none | the laptop keeps "time not known"; real information is thrown away |
| B. Record it, quality in a file of the volume, by boot | none | a file that is versioned, can be deleted or edited, and an older Nacre shows the time bare |
| **C. Record it, quality in the commit's note** | layout unchanged; the note gets a meaning | 0..255 bytes of UTF-8 that exist today and that the file service does not set. The convention goes into the format document, so it needs the owner's word. An older Nacre shows the time bare |
| D. A quality field in the record | changes the format, with a feature flag | cleanest; older builds cannot write such a pool |

**Recommended: C.** For example `time=hw` or `time=net,±1s`. With no clock at
all nothing is recorded, as now.

**Correcting afterwards.** Every stamp has the monotonic clock too. If the
network gives the time later in the same boot, a later commit's note can say
"this boot: add N seconds", and `versions` can show the earlier stamps of that
boot corrected. That needs the boot identifier to be random and one per boot
(1): a change of a value, not of the format. Nothing is rewritten.

## 4. Network time

| | Who can lie | Needs the date first | Standard |
|---|---|---|---|
| SNTP | anyone on the path, by any amount | no | RFC 5905 section 14 |
| NTS | the server; the path can only delay | yes, for the certificate | RFC 8915 |
| Roughtime | the server, and asking three can prove it did | no | RFC 10049, experimental, October 2026 |

- **NTS** (RFC 8915): keys are agreed over TLS 1.3 on TCP port 4460 (ALPN
  `ntske/1`), then NTP packets are authenticated. Cryptography cannot stop
  delay; the error is at most half the round trip (its section 8.6). We have the
  TLS; we would need AES-SIV-CMAC-256 (mandatory), which our provider has not.
- **Roughtime** (RFC 10049): Ed25519-signed answers to a random nonce, UDP or
  TCP port 5319, made for a client that does not know the time. Server keys are
  shipped with the system. Public servers are few and no list is official. We
  have the curve (`curve25519-dalek`) but not Ed25519 verification.
- **Several servers compared** helps against one liar, not against an attacker
  on the path of plain SNTP, who is on the path to all of them.

**The circle.** NTS and `https` need a date to check certificates. RFC 8915
8.5 suggests what we would do: never accept a time before the newest of the
build's list of authorities and the **last good time saved on the pool**; check
certificates against the current clock if it passes that; check that the time
received lies within the certificate's validity; take two operators that agree.

**What an attacker on the network can reach at worst.**

| | Clock back | Clock forward |
|---|---|---|
| SNTP | down to the floor: certificates that expired since then are accepted again, useful with their stolen keys | any amount: every certificate expired (`https` stops); not-yet-valid ones accepted; history at risk only if age-thinning were on |
| NTS | only by stealing a server's key, or an old certificate's key while our clock is already wrong | the same |
| Roughtime | needs the server's key, and two more servers show it | the same |

The pool is not authenticated: whoever can write the disk can set the saved
floor far ahead. That stops `https`; `date` can say so and let the person reset
it. It cannot make an expired certificate good.

**Jumps and steps.**
- The first network answer may move the clock by any amount, never below the
  floor.
- An answer whose bound (half the round trip, and the server's root delay and
  dispersion) is over 1 s is not used at all.
- Later: correct if the clock and the answer differ by more than their bounds
  together and more than 0.5 s, or if the answer is the more certain one and
  either the clock is more than 0.5 s out or its bound has grown by that much.
- A difference over 1000 s after the clock was already good is not applied: it
  is said, and the person decides (the idea of NTP's panic threshold).
- Programs measure intervals with the monotonic clock. The wall clock **steps**,
  backwards too, and the step count says so. Slewing (NTP slews below 125 ms)
  needs a rate correction in the kernel; not in the first stages.

**Servers and privacy.** What leaves the machine: a name lookup, for NTS a TLS
handshake naming the server, then small packets. The server sees the address
and the time of asking. Send nothing else: random source port (RFC 9109
**unverified here**), a random number in place of our clock in the request.
Default, proposed: `time.cloudflare.com` and `nts.netnod.se`, two operators
(their terms of use **unverified**). `pool.ntp.org` offers no NTS and forbids a
system to default to its plain names: a vendor zone must be asked for
(ntppool.org/en/vendors.html). The owner can name their own servers or none.
Ask a few times a day once good, at random times, and back off when refused.

**No answer:** the state stays as it was and its bound grows; said once.

## 5. Who may set the clock

A program `time` with exactly: the clock to read, a network grant (resolve, TCP
to port 4460) and one for UDP to port 123, the random generator, and what the
shell tells it of the settings. No disk. The shell keeps `WRITE`, for `date
set` and for what the rule lets through (as built, below).

**`date set` against the network.** Proposed: what a person types holds until
the next authenticated answer; if that differs by more than a few minutes it is
**not** applied and the shell says both. `date auto` takes the network's.
`date network off` stops asking.

**As built (stage 4): `time` has no right to set the clock, and the shell runs it.**
With `WRITE` the kernel refuses only a time before 2024 or from 2262 on; it knows
no newest time that has passed and does not protect a typed one. So `time` gets
the clock to read only, and tells the shell what it found. The shell already
holds `WRITE` for `date set`; it applies the rule (`nacre-timerule`, host
tested) and sets the clock: never before the floor; from a typed time the
network goes 3 minutes in all (and drift); no step over 1000 s; and after the
first time the steps together are limited to 1000 s, which comes back at 200 ppm
of the time that passes (so drift never uses it up).

*Why the shell and not root.* The kernel's tables are 16 domains and 64 threads,
and the root program gives all of them out (`docs/limits.md`); a program of its
own that holds the clock could not be started beside the others. `time` is a
helper of the shell, in the place `tls` has for one `fetch https://` (a fetch
ends a round that is running, and a round is put off about a minute where no
place is free). A thread of the shell (`user/src/bin/shell/nettime.rs`) keeps
the time: it starts `time` once a start after the settings and the network are
there, then about hourly with a tenth of jitter; a failure is asked again after
1 minute, doubling to a day; `RATE` asks less often; `DENY` or `RSTR` stops that
operator until `date auto` or the next start. The prompt never waits on it.
The one `Guard` of the start is in the shell, which is started once.

*What `time` holds:* a grant to resolve names and connect to port 4460 with one
socket, a grant for UDP to port 123 with one socket (both derived from the
network's by the shell for each round, and taken back when it ends), the random
generator to read, the clock to read, its budget and one endpoint to the shell.
No file, console, device or image. It asks the shell for the names, does NTS key
establishment (TLS 1.3, ALPN `ntske/1`) with each of the two operators, judges
the answer by what it says (another server or another port is refused), asks
each for the time with an authenticated NTP packet, and sends the shell a word
for each operator and a fixed-size report.

*Rules it sends:* two operators that agree, and a time that lies within both
certificates' validity, make the first time (`Report` of kind agreed). Later
one operator alone may only make the clock surer inside its bound, and never
steps it (`Report` of kind alone). If both answer and disagree nothing moves. With
one operator and no clock the clock stays unset and `date` says which operator
is missing.

*When it is saved:* the newest agreed time (`last` in the file) is saved by the shell's main loop when a line of input arrives and whenever `date` runs, and only if it is newer than what was saved. A shell that sits at the prompt untouched for days does not save it until the next line typed; the saving is a short write that does not wait on the network.

*Settings* are in `.nacre/time-network` on the pool (`console::date::Network`):
on or off, two names, and the last agreed time. A file that cannot be read turns
network time off and says so. `date network on|off`, `date server A B|default`
and `date auto` are the shell's commands; the default names are a build setting
(`NACRE_TIME_SERVERS`: `time.cloudflare.com nts.netnod.se`, or `none`), which
every build of the tests sets to `none` so that no test asks a public server
(`scripts/test-matrix.py`, `scripts/test-build-env.py`).

The person overrules it: `date set` and `date auto` reach the rule and start it
again. The floor is the newer of the build's date and the last good time saved,
which is saved only from a time two operators agreed on. `date set` to a time
before it says so and, after a yes, lowers it; `date auto` keeps it. No saved or
first time more than ten years past the build is believed. Where the floor
refuses a time, `date` and a refused `https` say that and how to reset it.

**What a `time` program that is taken over can still do.** It has no right to
the clock, so what it can do is what the shell's rule lets one report do: it
can give the first time of a start, any time from the floor to ten years past
the build, where nobody has typed one; it can move the clock afterwards by no
more than 1000 s and about 17 s a day, and a typed time by no more than 3
minutes and drift. It can outlast the start: a false first time that is saved as
the last good time is the floor of later starts, which refuses the true time
until a person resets it (`date set`), and `https` is refused meanwhile. It can
keep quiet, or say what it likes about itself, which `date` shows as its word;
it can say that an operator asked us to stop. It skips both of the checks that
are made inside it: that two operators agree, and that the time lies within
their certificates' validity. It cannot read a file, the console or the disk,
cannot reach any host or port its two grants do not name, has only the two
sockets, and is ended (with its grants revoked) when its round ends or after 60
seconds.

**The kernel's ABI.**

Possible with no change: `time` sets with `TIME_SET`; everyone else reads `SET`
and cannot tell a network time from a typed one. Quality would be something to
ask the `time` program for, which the file service and `tls` would then need a
capability to.

Proposed, additive (a 6.x minor), needing the owner's word:
- a new call to set with a source (`NETWORK`, `UNPROVEN`, `ZONE`), a bound and
  the zone's minutes (a new call, because `TIME_SET` does not check that its
  unused arguments are zero);
- `TIME_READ` answers the bound and the zone as well; the kernel grows the
  bound with age, so all readers see one state.
- Later, not now: a call for a rate correction.

## 6. Zones

- Times are stored in UTC, always.
- `date zone +01:00`: saved on the pool, used to show and to read `date set`.
- `date hardware local` or `utc`: whether the machine's clock keeps local time
  (Windows) or UTC. With `local`, the kernel's reading is corrected by the zone
  once the settings are read.
- **First a fixed offset.** Daylight saving is then the owner's to change, and
  for an hour or so around the change a local hardware clock may be read an
  hour wrong.
- Later a table of rules from the IANA time zone database: public domain (a few
  source files are BSD, and we would not use them), updated several times a
  year, a few hundred KB compiled **(unverified)**. An old table is wrong only
  where a government has changed a rule since.

**As built (stage 2).** `.nacre/time` on the pool holds a first line `time 1`
and a line a setting: `zone +01:00`, `hardware local` or `hardware utc`; a file
that is not that is said to be damaged. The shell reads it at its start. The
machine's clock is set again (source `ZONE`) **once in a start**, when the zone
and what the clock keeps are first both said: with the zone alone the time is
shown in the zone and stays "may be hours off". Where the firmware gave a zone
for the clock, `local` is not applied. **A later change of either does not move
the time**: it is shown in the new zone at once, saved, and the machine's clock
is read by it at the next start, and the shell says so. Where the pool cannot
be written the setting holds until the next start, and the shell says so.
`versions` and the file listings still show UTC.

**Daylight saving**, with `hardware local`. Nacre does not write the machine's
clock: the other system (Windows) moves it when **it** next runs. While Nacre
runs, `date zone` with the new zone keeps the time right and shows the new
local time. A start of Nacre after Windows has moved the clock reads it rightly
with the new zone. A start **between** the change and Windows' next run, with
the new zone, is an hour off (with the old zone it is right). A clock that
keeps UTC has none of this: only the shown time changes.

## 7. Machines

- **The laptop:** its Wi-Fi is not supported. With `date hardware local` and a
  zone it shows right time from Windows's clock. Network time would need a USB
  Ethernet adapter of the CDC kind that `usbnet` drives; not tried there.
- **No clock (Raspberry Pi):** "none" until the network or a person. The saved
  last good time is only a floor, never shown as the time.
- **Virtual machines:** the host's clock is the hardware clock, usually UTC.
  After a pause or a move the time is wrong until asked again.
- **Sleep:** Nacre does not sleep today. If it comes, waking must mark the time
  doubtful and ask again.
- Nothing is written to the hardware clock: not proposed (Windows owns it).

## 8. What good time would allow, and does not switch on

Dropping history by age stays off. `from_wall` keeps answering "unconfirmed".
Turning it on is a separate decision, after network time has run for a while,
and would need: an authenticated source, two that agree, the existing limit of
a share a pass, and an answer for stamps from the future (a commit stamped 2067
holds age-thinning off until 2067).

## 9. Stages

| | What is built | What the owner sees |
|---|---|---|
| 0 | `date` without a network (#261) | `date` works on the laptop and says where the time came from |
| 1 | the ABI: `TIME_SET_FROM`, and the bound, zone and standing in `TIME_READ` | nothing yet; nobody builds on `SET` standing for every kind of time |
| 2 | `date zone`, `date hardware local` or `utc`, saved on the pool; the state in words | the right local time on the laptop, and a warning until it is |
| 3 | the disk's file service gets the clock to read; quality in the note; a random identifier a boot | `versions` shows times, doubtful ones marked |
| 4 | the `time` program with NTS | time sets itself where there is a network |
| 5 | correction of this boot's stamps; Roughtime or a second NTS operator; named zones | fewer marks |
| later | rate correction; age-thinning (each its own decision) | |

Stage 2 is the one for the next stick.

## 10. Tests

- QEMU with a wrong hardware clock (`-rtc base=` a date, and `localtime`).
- Time servers on the host that lie, delay one way, answer old requests, send
  bad signatures or certificates, send short and long packets, or say nothing.
  The clock must not move below the floor, and the state must be the true one.
- Zones and `date set` on the host; steps counted; the parsers fuzzed.
- A year ahead and back with history on a disk: nothing dropped.

## 11. What was asked of the owner

Answered at the top of this document.

1. A version's time while doubtful: in the commit's note, nothing, or a new
   format.
2. The kernel's ABI: add the state, bound and zone, or leave it.
3. The network protocol: NTS, plain SNTP as well for a server the owner names,
   Roughtime later.
4. Default servers, or none until the owner names one.
5. A typed time against the network's (section 5).
6. Fixed offset first, or named zones at once.

## 12. Read

- RFC 5905 (NTP and SNTP), RFC 8915 (NTS), RFC 10049 (Roughtime), at
  rfc-editor.org.
- ntppool.org/en/vendors.html; developers.cloudflare.com/time-services/nts/usage;
  netnod.se/netnod-time/how-to-use-nts (seen in a search only).
- data.iana.org/time-zones/tzdb/LICENSE.
