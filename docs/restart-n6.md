# Restart stage N6: the root task supervises `net` and `vnet`

Status: **built** (2026-12-22). Stages N6 of `docs/design-network.md` and
R6/R7 of `docs/design-restart.md` (not changed here), on R3's pattern
(`docs/restart-r3.md`).

> The `vnet` cascade below is the `net-rewire=off` behaviour; with rewire (the
> default), `net` survives a `vnet` restart: `docs/restart-w1.md`.

## What it does

`user/src/bin/root/netsup.rs` (separate from `root.rs`'s file supervision)
supervises `vnet` (service 0) and `net` (service 1, depends on 0) with
`nacre_supervise`, `DOMAIN_NOTIFY` and R1 instance numbers.

* Root keeps, for `vnet`: the claimed function (`CONTROL`) and BAR, its
  endpoint, the `VNET_BADGE` link `net` carries, the budget. Keeping the
  function means the device is never "spent" (`iommu.md` 450) while no
  driver runs. For `net`: its endpoint (with `RECEIVE`), the root grant, the
  `STOP` capability, a node for the instance's endpoint copy, a node for its
  link to `vnet`, the budget.
* `net` dies: budget `DESTROY`ed (its ring and pools go; `vnet` sees the unmap
  notice, resets the NIC, unmaps the pools, waits), nodes `REVOKE`d (every
  grant and session capability it derived answers `GONE`), policy backoff,
  new instance with `wire::argument(ip, gw, instance)` (DHCP when ip is 0).
* `vnet` dies: the cascade (decision 3, section 6.4): `net` is ended and
  reaped first, then `vnet`'s budget is destroyed (its DMA space with it),
  then `vnet` restarts (root repeats the `CONFIG` hand-over), then `net`
  (uncounted against its limit).
* `vnet` (`user/src/bin/vnet.rs`): `run` is now a hand-over once and then
  `cycle` per `ATTACH`. A stack's memory going ends the cycle, not the
  driver: device reset, pools `dma_unmap`ped, lent capabilities deleted,
  wait for the next `ATTACH`. More than 8 `ATTACH`es in 60 s
  (`nacre_virtio::net::Attaches`, host-tested) is refused and retires the
  driver. A new root call `SHUTDOWN` (unbadged) ends a waiting driver.
* DMA safety (verified in QEMU): the new `vnet` finds the NIC at its old
  status (0xb in the log), resets it before `DMA_CREATE`/`DMA_ATTACH`, and a
  new space attaches to the still-claimed function; 0 DMA faults counted.
* Give-up: 5 restarts in 10 minutes; root prints `root: net given up after N
  restarts`, deletes the endpoint, so the root grant answers `GONE`. Seen
  working once with the kill limit raised temporarily to 6 (not a matrix
  line).

## What clients see (decisions)

* Sessions and derived grants: `GONE` (`user::net::Error::Restarted`, from
  `Grant::probe`); the root grant survives, and a call through it waits for
  the next instance. A session must be dropped and reopened; nothing is
  retried. Grant generations carry the instance (`instance << 40`), which
  the client checks moves forward.
* **TCP:** no RST is sent when `net` dies; the peer's next segment to the new
  stack meets no connection and gets the stack's RST, otherwise the peer
  times out. Sockets are not restored. No quiet time is added (note open
  question 5; ISNs come from fresh secrets, `entropy::fill`).
* **DHCP:** the new instance does DISCOVER again; slirp gives 10.0.2.15
  again. ARP and DNS caches are empty. Between a DISCOVER and the ACK nothing
  but DHCP leaves (checked in the capture).

## Kill harness

Kernel feature `net-restart-test` (= `net-dhcp`, x86-64 only, `compile_error!`
with shell, scale, block, restart-test, net-tcp): the options file is a last
image `options`, as for `restart-test`. Keys: `kill-seed=N`, `service-kills=N`
(R3's parser), `net-kill=net|vnet` (`nacre_supervise::netkill`, host-tested).
`netcheck` has a restart role (argument role 3): it waits for the lease,
checks ping, UDP and a TCP echo, signals `KILL`, keeps sending until the
derived grant answers `GONE`, checks a derive through the old grant fails,
reopens through the root grant, waits for the lease again (must be the same),
checks the new instance number, and repeats. Matrix lines `x86-net-restart`
and `x86-vnet-restart` (`--service-kills`, `--seed`); the capture check
(`check_restart_pcap`) wants only DHCP, ARP, one ping, the datagram and the
TCP echo per round from our MAC and address, nothing else, one DISCOVER and
ACK per instance, only DHCP between them. CI clippy list gets the feature;
`kernel/build.rs` now reruns on changes in `supervise`.

## Review follow-ups

* The message interrupt is made once (`Fixed.interrupt`) and bound to each
  round's notification; a round never makes another (63 message lines in
  all). The matrix lines fail on any "polling every millisecond" and want one
  "RX interrupt is the device's message" per round.
* A refused call to `vnet` (bad `ATTACH`, too many, memory that will not map)
  is answered, what it lent is deleted, and the driver keeps waiting. A stack
  that breaks the ring protocol or whose ring faults without an end ends the
  round (reset, `Next::Again`), not the driver; only the device's own faults
  retire it. Nobody tells root the stack misbehaved: a stack that then never
  re-`ATTACH`es is for the watchdog (R8).
* The pools carry the unmap notice too, and the grace for a faulted access
  to be explained by one is 1 s (a slow teardown unmaps 512 pages a hold).
* Quiet NIC: the lines assert that every driver after the first finds the
  device with `DRIVER_OK` (0x4) cleared (QEMU drops it when bus mastering
  goes off with the old space) and that no DMA fault was counted.
* Root waits out a backoff (and the test's kill delay) on the events, keeping
  what arrives; a death of `vnet` during `net`'s backoff cancels the start,
  and the main loop restarts both.
* Giving up deletes the endpoints once and the function and BAR capabilities
  with them: the last capability to the function goes, so bus mastering is off
  and the NIC is not left a bus master.
* `Grant::probe` cannot tell a wrong slot from a revoked grant: the kernel
  answers a revoked capability with `Gone` and then `NoCapability`. `netcheck`
  has shown the grant live before any end.
* Non-restart matrix lines fail on `root: net|vnet restarted` or `given up`.

## Divergences and deferred

1. **Quiet NIC between instances** is by construction (reset by `vnet` before
   it waits; no queue exists) and read from the capture's ordering, not
   measured with timestamps: the guest log has none.
2. **vnet's re-ATTACH limit is 8 in 60 s, not 3**: the supervisor's own limit
   allows 5 restarts, and 3 would retire the driver under the test.
3. **Readiness:** `net` has no ready signal; root treats a successful spawn
   as ready for the policy's 60 s healthy rule.
4. Root keeps the function and BAR capabilities (decision 5 of N3 said root
   keeps none); needed for R7. Only with the `net` service kernel.
5. A `vnet` that dies during its own `ATTACH` wait (30 s with no stack)
   counts as a death and restarts both.
6. The non-restart lines run through the same supervisor; they end with
   `STOP` to `net`, then `SHUTDOWN` to `vnet`, so `vnet: stopped` now prints.
7. Not done: watchdog (R8), poison-request attribution, TCP quiet time,
   `x86-net-restart` in CI's matrix list (local lines only), the stale-session
   second client of `-stale` for the network.
8. The test client is waited for within a fixed `4 * NET_PATIENCE`. The shell
   system has the same supervisor without one (`docs/design-shell-net.md`
   section 2, `docs/design-net-supervisor.md`). R6's manifest is not built.
9. After a restart, a TCP peer's new connection can pick an ephemeral port and
   ISN that a lingering connection of the old instance used (no quiet time:
   open question 5 of the design note): a rare flake, not seen.
10. "Among a request" in the note counts ends after which the client had an
   unanswered exchange; with a dead stack that is nearly always so, so it is
   a weak measure.
