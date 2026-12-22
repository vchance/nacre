# Rewire stage W1: `net` survives a restart of `vnet`

Status: **built** (2026-12-22). Stage W1 of `docs/design-rewire.md` (branch
`origin/design-rewire`, section 4.1 and 10), on N6 (`docs/restart-n6.md`).
This replaces, for the `net` <- `vnet` edge only, N6's rule that `net` is
ended and restarted with `vnet`. `files` and the storage drivers are not
touched (W2 and W3).

## What it does

When `vnet` ends, root no longer ends `net`. It reaps the old driver
(budget `DESTROY`, so its DMA space goes while `net` still runs), starts the
new one, hands it `CONFIG`, then sends `net` a `REATTACH`. `net` lays out
its ring afresh, derives new capabilities to the ring and the two pools,
calls `ATTACH` on the same `VNET` link (root keeps that endpoint with
`RECEIVE`, so the call is received by the new driver), checks the MAC,
posts all RX buffers again and carries on. Sessions, grants, TCP sockets,
the lease and the ARP cache are never touched: nothing of `net`'s state
refers to the old driver.

* `net` (`user/src/bin/net.rs`):
  * `attach_vnet` is the `ATTACH` call, shared by the start and the
    re-attach.
  * **Detached.** When a signal on the driver's bell fails (`ring::Error::Bell`,
    seen from a completion read, a submit or an RX post), `net` sets
    `vnet_lost`: it reads nothing from the ring, sends nothing to it (frames
    for the wire are dropped as on a link that went away; frames to
    ourselves still work), and goes on serving clients and running the
    stack's timers.
  * **`REATTACH`** (label 9, only on `REATTACH_BADGE` = 3, the capability root
    mints; any other badge is `Denied`). If the bell still answers and `net`
    is not detached, the call is ignored (`OK`). Otherwise `reattach`: `ring::init`,
    `ATTACH`, MAC must equal the stack's (else the call answers `Gone` and root
    cascades), old bell deleted, `Client::attach`, all 256 RX buffers posted,
    TX buffers free, the link bit compared with the stack's and passed on only if
    it differs. The answer to root is the end of the gap.
  * **`net` never calls `ATTACH` on its own after a loss.** A new driver takes
    its first call as the hand-over and refuses (and retires on) anything but
    `CONFIG`; an `ATTACH` that wins the race against root's `CONFIG` ended the
    new driver (seen in the first version of this stage, which attached on the
    bell's failure). Only root knows when the driver is configured.
  * The stack's link is **not** taken down for the gap. `Stack::link(false)`
    then `link(true)` starts DHCP over and drops the lease (host test
    `a_link_reported_down_for_the_gap_would_cost_the_lease`); the design's
    `Stack::link(false)` in the detached state was therefore not used.
* Root (`user/src/bin/root/netsup.rs`): option `net-rewire=on|off`
  (`nacre_supervise::netkill::parse_rewire`, default **on**). On `VNET_ENDED`
  with rewire on, `net` is not ended; `restart_plan` restarts `vnet` as before and,
  where the policy's cascade says "restart `net`", calls `REATTACH` on the
  badged capability instead (`rewire_net`, 15 s), then `policy.started`/`ready`
  for `net` and prints `root: net rewired (vnet instance k)`. If `net` is already
  ended, the call is refused, or 15 s pass, it prints `root: net did not attach
  to the new vnet; ending it, as the cascade does` and the N6 cascade runs
  (end and reap `net`, start the next instance, uncounted). A kill of `net`
  itself is unchanged.
* The policy is W0's: root calls `set_rewirable(NET, VNET)` (unless
  `net-rewire=off`), `restart_plan` matches on `Action::Rewire`, and on a
  refusal, a timeout or an ended `net` it calls `rewire_failed`, which gives
  the uncounted cascade restart. A successful rewire changes nothing in the
  policy (root does not call `started` or `ready` for `net` after one): `net` stays at its instance (host test
  `net_keeps_its_instance_across_rewires_and_the_fallback_is_the_next_number`).

## Test harness

`net-rewire=on|off|refuse` in the options file (`refuse` is the fallback test, below); the test client (`netcheck`) gets
`REWIRE_BIT` in its argument (only with `net-kill=vnet` and rewire on) and
runs `run_rewire`: lease, a round of ping/UDP/TCP, `REATTACH` through the root
grant (must be refused), one TCP connection to the host's echo server that
stays open, and per kill: echo 2 KiB chunks (distinct pattern each) for 4 s
across the kill, probe the grant (never `Restarted`), same grant instance,
lease asked from a new session (same address), UDP works; then an orderly
close. Matrix line `x86-vnet-rewire` (`--service-kills`, `--seed`); the
existing `x86-vnet-restart` and `x86-net-restart` write `net-rewire=off`, so
the cascade stays tested. The line asserts: one `net: attached to vnet`, k
`attached to vnet again`, k `root: net rewired`, no `root: net restarted`, one
`net: lease`, no session ended, `vnet: the stack is attached` k+1 times, 0 DMA
faults counted by the last driver, device status at each hand-over with
`DRIVER_OK` clear, the host's echo server saw one whole connection of exactly
the bytes the client counted, and in the capture: one DISCOVER, REQUEST and
ACK in all, exactly two TCP connections (the round's and the kept one), no RST
from the guest, a datagram after every kill.

Results (local, QEMU TCG): `x86-vnet-rewire` passes at seeds 5 (3 kills), 1, 2, 3
(5 kills): 183 to 275 echoes on the one connection, slowest echo across a kill
247 ms to 2.3 s (grows with the policy's backoff, 100 ms doubling), 0 RSTs, one
lease. `x86-net-restart`, `x86-vnet-restart`, `x86-net-tcp-q35`,
`x86-net-dhcp-q35` pass at seed 5.

Host tests: `net/tests/tcp_link.rs` `a_link_gap_does_not_end_the_connection`
(the TCP harness gained a `blackout` window in which the link carries nothing
and loses what was in flight; gaps of 0.3 to 8 s, both directions, data
intact, no error); `service_dhcp.rs` lease and ARP cache kept when the same
link value is reported again, and the contrary case; `grant.rs`
`the_reattach_badge_names_no_grant`; `netkill` parser tests.

## Stale and wrong cases, as the design lists them

| Case | Behaviour | Tested |
|---|---|---|
| The old driver's bell | `signal` answers an error once its notification is destroyed; `net` goes detached | Yes (every kill) |
| `REATTACH` through a grant or the root grant | `Denied`, nothing changes | Yes (`netcheck`) |
| `REATTACH` while the bell answers and not detached | `OK`, ignored, one log line | Host reasoning and code only; the line sees 0 of these |
| A new driver with another MAC | `net` does not join it, answers `Gone`; root ends and restarts `net` | Code only (QEMU has one NIC) |
| REATTACH refused, timed out, or `net` dead | `rewire_failed`, then the cascade (end `net`, start the next instance) | Matrix `x86-vnet-rewire-fallback` (`net-rewire=refuse`: root treats the rewire as refused without calling `net`, so root's and the policy's fallback run, not `net`'s own refusal) and policy host tests |
| Frames on the old ring, buffers the device owned | Never read: the ring is laid out again, all buffers re-posted after the new answer | By construction; correct echoes and 0 faults |
| Old pool windows in the old driver's DMA space | Removed by `DESTROY` while `net` runs | Yes: 0 DMA faults, the next transfers correct (design 7.2's "unverified" is shown on QEMU's VT-d; not on hardware) |

## Known limits

1. **The gap is packet loss and a stall, not zero.** Every frame sent or
   received during the gap is lost; a TCP peer retransmits. Echoes across a
   kill took 0.25 to 2.3 s in the runs, which is the restart (backoff doubles to
   the fifth kill), not `net`.
2. **Policy bookkeeping** is exact: a rewire does not move `net`'s instance.
3. **Root blocks on `REATTACH` up to 15 s** and does not serve other events
   meanwhile; that nothing else root supervises must not wait that long is
   unverified (only `netcheck` in these kernels).
4. **Clients' `ATTACH` rate.** The new driver has its own 8-in-60-s limit; a
   rewire is one `ATTACH`.
5. **Link flaps.** If the new driver reported the link down and then up, the
   stack would start DHCP over (this is the right behaviour for a link that
   really moved). The tests saw `link up` each time and no flap.
6. **Blocking in one call.** `reattach` is one blocking `ATTACH` call (the
   driver is waiting, so it is short); clients' calls queue for it.
7. **A `net` that is dead or hung is not rewired**; a `net` that never answers
   is for the cascade after 15 s, not for a watchdog (R8 is not built).
8. **Not covered:** a driver that dies during its own first `ATTACH` wait
   (30 s, N6 item 5), poison frames, real hardware (QEMU virtio-net only), a
   run of `x86-vnet-rewire` in CI's matrix list (local lines only, as for N6),
   the aarch64 kernels (no network there).

## Review follow-ups (Opus review of 40d5fed)

* **A queued `ATTACH` could end the next driver.** `vnet`'s hand-over took the
  first call on its endpoint and ended on anything but `CONFIG`. It now
  refuses any other call (`BAD`, its capabilities deleted, one log line
  `vnet: refused a call before the hand-over`) and keeps waiting for `CONFIG` until
  its deadline.
* **A lost death.** `wait_events` now takes what is pending (without blocking)
  before it decides, also at the deadline, so a `VNET_ENDED` that arrived while
  root was busy is not lost to a start of `net` against a dead driver.
* **Ready only when attached.** After every start of `net`, root asks (`ATTACHED`,
  root's badge only; answered once `net` serves, `Gone` while detached or retired)
  before it counts `net` ready or keeps it. A `net` that does not say so in 10 s is
  ended; if the driver ended meanwhile the main loop handles that death and
  restarts both. So a `net` root holds is always one that attached: a death of the
  driver finds it either attached (rewired) or already gone. Matrix line
  `x86-vnet-rewire-race` (`net-race=on`, test only): root ends the driver once more
  right after its first restart; `net`'s own `ATTACH` wait (8 s) ends in `Gone`
  before root's 15 s, the cascade runs, the driver's second death is handled, the
  services come back.
* **Decisions as a pure module** (`nacre_net::attach`, host-tested): only root's
  badge may ask (`Denied` otherwise, also for a grant derived below the root grant,
  which `netcheck` now checks); a retired device (`gone`) answers `Gone`, so the
  cascade runs; a driver whose bell still answers while `net` is not detached
  answers `Full` (Busy), which root treats as a failure (no "net rewired" line); the
  MAC of the new driver must equal the stack's.
* **State on failure.** `reattach` clears `vnet_lost` only after the new ring is
  joined and the MAC matched; every earlier error leaves `net` detached (and root runs
  the cascade). The ring is laid out only once the call is decided.
* **`net` dying on its own while root waits out the driver's backoff** is its own
  death: root calls `policy.died(NET)` (counted), not `rewire_failed`
  (host test `net_dying_while_the_driver_backs_off_is_its_own_counted_death`).
* Frames dropped while detached are counted apart from `bad_frames` and printed at
  the re-attach.
* Not changed: a failure inside `net`'s own `MAC` check or `Client::attach` is
  a host-tested decision and a code path, not a QEMU line (one NIC);
  `ATTACH` failing is run by the race line.
