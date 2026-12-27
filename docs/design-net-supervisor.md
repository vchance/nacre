# Supervision of `net` and `vnet` in the shell system

Status: **built** (2026-12-24). It follows `docs/restart-n6.md`,
`docs/design-restart.md` and `docs/design-shell-net.md`. The kernels `shell-net` and
`shell-net-crash` this note names are now `full` and `full-crash`
(`docs/design-one-kernel.md` 8.1). No disk format, kernel
ABI or security rule changes. "Read" means read in
the code, "assumed" is marked. Sections 1 and 2 say how things stood before
the work; line numbers are of that time.

## 1. Where things stand

The supervisor is **already in the shell system**. `shell-net` carries the root
task's program a second time as `netroot` (`kernel/src/kmain.rs:145`), and it
runs the same `netsup::run` as the test kernels, with `given` set
(`user/src/bin/root.rs:1615-1629`): no test client, no end
(`netsup.rs:322-329`, `409`), DHCP always (`netsup.rs:280`).
`restart-n6.md` "Divergences and deferred" item 8 is out of date: it was
written before `design-shell-net.md`.

What is missing:

1. No restart has ever run in this kernel (`design-shell-net.md` section 4,
   "Not tested"), and it has no way to cause one.
2. The shell does not know that its session died. It waits out a deadline and
   says something else (section 2).

So this track is a test hook, matrix lines and a change in the shell and its
client library. The supervisor itself should need little or nothing.

## 2. What happened when a service ended, before

Read in the code, then run with stage S1's lines, the shell unchanged.

**Run (S1).** Restarts under `netroot` work as read, both of `net` and of
`vnet` (rewire), five in a row and the give-up at the sixth; `netroot` has the
same free slots (20) after each. Under a fetch, a `vnet` fault leaves the fetch
to complete byte for byte; a `net` fault ends it after the silence limit with
"nothing more came for too long" and the old file unchanged. After the give-up
the network commands say "the network is gone" and files work. One thing the
reading missed, with no crash involved: a `ping` typed as soon as the prompt
is there can come before the DHCP lease and say "this machine has no address
yet" (seen in the first run; `x86-virtio-blk-shell-net` types one there too,
so it can fail that way). Not run: an end under `ping` or `lookup`, or while
the shell's `INFO` or `OPEN` is held; those rows are still the reading.

**Supervisor.** `vnet` ends: `net` is kept and told to attach to the new driver
(rewire, `netsup.rs:311`, `docs/restart-w1.md`), so sessions and TCP
connections survive; if that fails, both restart. `net` ends: its budget is
destroyed and its nodes revoked (`netsup.rs:212-220`), a new instance starts.

**Shell, after a `vnet` end.** A command in progress goes on. Frames are lost:
an echo may be missed, TCP resends.

**Shell, after a `net` end in the middle of a command.** No completion comes.
Each wait has a deadline, so nothing hangs, but:

| Command | Waits | Says |
|---|---|---|
| `ping`, `lookup`, `network` | 5 to 12 s | "no answer" |
| `fetch`, connecting or sending | 15 to 20 s | "no answer" |
| `fetch`, reading | 20 s (`network.rs:25`) | "nothing more came for too long" |
| any, if the next submit signals the dead doorbell | none | "the network failed" |

`fetch` removes `.incoming-<name>` on each of these (`network.rs:189`), so the
file under the final name is untouched.

**Shell, between commands or in the gap.** The root grant survives and calls
through it queue until the new instance receives; the shell waits up to 60 s
(`network.rs:86`). Two faults here (read):

- an instance that ends while it holds the shell's `INFO` or `OPEN` answers
  `Gone`, and the shell says "the network is gone" (`network.rs:52-53`), which
  is wrong while a new instance is on the way;
- the new instance has no DHCP lease yet, so a command typed at once can say
  "this machine has no address yet".

**Leaks.** None found by reading. The client revokes its session memory in
`Drop` (`user/src/net.rs:759`). A capability to a destroyed object stays in its
slot, dead, until deleted (`docs/teardown.md:95`), so `Drop` deletes the right
slot. Not measured.

**Not covered.** A death during the very first start is not retried: `netroot`
gives the network up (`netsup.rs:317`). If `netroot` itself ends, nothing
restarts the services. A hung service is not noticed (no watchdog).

## 3. The supervisor: what is reused

All of it. `netsup` is tied to `netcheck` only at places that `given` already
switches off: the client start, the `CLIENT_ENDED` and `KILL` events, the time
limit, and `STOP`/`SHUTDOWN` at the end. Nothing needs to be separated, and no
second supervisor is written.

**Beside storage.** They are two domains, not two loops in one. Storage is
supervised by `root`, the network by `netroot`, because their capabilities do
not fit in 32 slots together (`design-shell-net.md` section 2). Each has its
own notification, event bits, policy and slots. Kept as it is.

- Budgets: `netroot` has `NETROOT_PAGES` = 3 × 1024 pages (`root.rs:1612`): its
  own memory and two children of 1024. A destroyed child's pages return to it,
  so a restart needs nothing more. It cannot take pages from storage.
- Startup order: unchanged. `root` hands the device to `netroot`, then starts
  the disk and the shell; the network comes up meanwhile.
- A network crash loop shares only CPU time with storage.

## 4. Policy

Unchanged from `design-restart.md` section 7 and `nacre_supervise`:

- Backoff 0, then 100 ms doubling to 10 s (`supervise/src/lib.rs:32-34`).
- Limit: 5 own restarts per service in 10 minutes; the next death gives up.
  A restart in a cascade does not count.
- Healthy: ready for 60 s resets the backoff, not the window. Ready is what it
  is now: `vnet` answered the hand-over; `net` attached to `vnet`
  (`netsup.rs:620`). Not the DHCP lease: a network without a DHCP server must
  not count as a crash.
- Give up (`netsup.rs:635`): both services go, the endpoints close, the device
  capabilities are deleted (bus mastering off). `netroot` ends. The shell and
  storage go on; network commands say "the network is gone" until reboot.

**Shutdown.** The shell system has none: no power-off command, and `netroot`
returns only after giving up. Cutting power needs no network step; a
half-fetched file stays as `.incoming-<name>`, as now. The test kernels keep
their order (`STOP` to `net`, then `SHUTDOWN` to `vnet`); a client's end that
arrives during a backoff is kept and handled after the start. A power-off added
later must use the same order and cancel a pending start instead.

## 5. The shell

**Noticing.** The session's doorbell is a capability to `net`'s notification
(`user/src/bin/net.rs:314`, `800`), which dies with `net`'s budget. A signal on
it then answers `GONE`; on a live service it is harmless. No new call, label or
right is needed.

- `user::net::Session`: in `complete` (`net.rs:375`), when `stop_on` is set,
  signal the doorbell at each 100 ms slice and also on a ring error; `GONE`
  gives `Error::Restarted`. The same in the full-ring loop of `submit`
  (`net.rs:353`), which has no deadline today. Programs without `stop_on`
  (`netcheck`) behave as now.
- The shell then asks the root grant once (`INFO`, no effect). It answers, or
  is still waiting: "the network service was restarted; the command did not
  finish". It answers `Gone`: "the network is gone".
- Only what the session itself said (`Restarted`, `TimedOut`, a broken ring)
  is said that way. A full disk, a commit of unknown outcome, a file over 16
  MiB or an HTTP status stands as it is, though `net` died at that moment.
- It does not call `CLOSE` for a lost session, however the command ended.
- An answer `net` posted just before it died is still delivered: the library
  looks at the ring once more after it sees the death.

**Getting a session.** In the probe loop a first `Gone` is asked again; only a
second one means given up (the endpoint never closes while `netroot` holds it,
so after a restart the second call queues). A `Gone` from `OPEN` is not
answered with a second `OPEN`: the command ends with "the network service was
restarted; try again". Before `ping`, `lookup`, `network` and `fetch`,
`NoLease` is asked again for up to 10 s, with Ctrl-C. A URL is checked before
that, and with the link down and no lease `LEASE` answers `Down`, so neither is
waited for. What is left of the wait: with the link up and no DHCP server
answering, each of these commands takes the full 10 s to say there is no
address. A link that is still coming up is said to be out at once.

**No silent repeat.** Only `INFO` and the lease query are asked again; neither
changes anything. `ping`, `lookup` and the HTTP request are never sent twice by
the shell. The next command typed opens a new session.

**Half a file.** As now: written as `.incoming-<name>`, renamed only when all of
it came, removed on failure. A dead `net` sends no end of stream, so an answer
without `Content-Length` cannot be taken for whole because of a restart (read:
the end is a completion from the service). If `net` ends after the last byte,
the file is saved.

## 6. No widening, nothing stale

- The only grant in the shell system is the root grant. Each instance builds its
  root as `Spec::everything` from its own code (`net/src/stack.rs:548`). Nobody
  configures egress rules or quotas at run time and `netsup` derives no grant,
  so what exists after a restart is what existed before.
- A derived grant, if a later program has one, is revoked with the instance node
  and not made again by the supervisor. Its holder must be given a new one by
  whoever holds the parent. The supervisor must never remake it.
- Grant generations carry the instance number. Sessions are named by number and
  a token from fresh secrets (`stack.rs:757-763`), so an old `CLOSE` cannot
  touch a new session. The old doorbell is dead.
- `STOP`, `REATTACH` and `vnet`'s link badge stay with `netroot` and `net`.

## 7. Tests

**Asking for a crash.** A cargo feature, `net-crash-test`, of the `user` crate,
turned on by a kernel feature `full-crash` (= `full`; `compile_error!`
with `nvme-write` and `nvme-zero`), passed down as `kernel/build.rs:72` passes
the NVMe features. With it:

- `lookup crash-net-<s>.test`: `net` answers `NoName` and, `s` seconds later,
  writes to address 0;
- `lookup crash-vnet-<s>.test`: `net` also sends `vnet` one test descriptor on
  their ring, and `vnet` does the same after `s` seconds.

The delay puts the death under a fetch or in an idle prompt. It is a real fault,
not `domain_end`. It needs no image slot, no capability and nothing in the
supervisor, and, unlike a marker in the traffic, a resent packet cannot kill the
new instance. A normal build has none of it; the matrix checks that the normal
kernel's image does not contain `crash-net-`. The existing `net-kill=` hook is
not used: its asker is `netcheck`, which the shell is not.

**Matrix lines**, run by the daily workflow with the whole matrix
(`.github/workflows/daily.yml`), not by the pull request checks. They use the
host's HTTP server, one path of which sends a file in pieces over 15 s:

| Line | Shows |
|---|---|
| `x86-full-net-restart` | `net` faults at an idle prompt, then `ping` and `fetch` work; under a `ping` and under a fetch: the message, within 4 s of the fault, the old file unchanged, the next command works; the doorbell answered `Gone`. Only the fetch proves the check while a request waits (a fault between two pings is found by the next one's signal). A second boot with no DHCP server: an `https` URL is refused within 5 s, `network` takes the 10 s wait, and with the link taken down `ping` says the cable is out within 5 s |
| `x86-full-vnet-restart` | the same two places for `vnet`; under a fetch the file arrives whole (rewire), and no session is taken for lost |
| `x86-full-net-giveup` | five restarts, the sixth fault under a `ping`: given up, the network is gone; `files`, `write`, `show` work |

Each also wants: as many restarts as asked for, the same free slots in
`netroot` after each, nothing restarted in storage, no `.incoming-` file, the
host's reading of the disk, each path asked of the server once, and the memory
check. `x86-full-shell-net` wants a kernel without the marks of the test
build (`crash-net-`, `crash-vnet-`, `TEST BUILD`): the matrix refuses to make a
stick of any x86 kernel that has one, the test kernel apart, and the three lines
above want a test kernel with all of them, so that the check cannot be empty.

**Host tests.** The parser of the test names (`supervise/src/netcrash.rs`) and,
in `supervise/tests/policy.rs`, `net` at its limit and an end of `vnet`. The
shell's messages and the client library are in crates without host tests; the
matrix covers them. No line makes a submission ring full: the bound was tried
by hand, with a kernel changed to believe the ring full.

## 8. Stages and size

| Stage | Content | Estimate (lines) |
|---|---|---|
| S1 | crash hook, the three lines with only restart and give-up checked; fix what they find | 120 Rust, 200 Python |
| S2 | doorbell check, the shell's messages, probe and lease wait; the lines check them | 110 Rust, 60 Python |
| S3 | notes: `restart-n6.md` item 8, `design-shell-net.md`, this note's status | 30 |

S1 was the risk, a restart under `netroot` never having run; it ran as read.

## 9. Decisions and known limits

Decided 2026-12-24, each keeping the behaviour of before:

- **Known limit: after giving up, only a reboot brings the network back.** A
  peer that can crash `net` six times in 10 minutes turns it off. There is no
  `network restart` command.
- **The shell repeats nothing** that may have had an effect.
- **The test code stays behind a cargo feature**, with the check of the images.
- **Known limit: `netroot` is not supervised, and a death in the first start is
  not retried.** Neither has been seen.
