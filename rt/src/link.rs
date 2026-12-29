//! What the network client shares with `root` and `net` (the rest of the links between programs, which only
//! the system's own programs use, is `user::link`, and re-exports this).

/// How many times to look before sleeping: long enough to catch a peer that is
/// about to publish, short enough to cost little when it is not.
const POLL: u32 = 2000;

/// Polls before sleeping.
pub const fn poll() -> u32 {
    POLL
}

/// What `root`, `net` and its clients share (`docs/design-network.md` 6 and
/// 7, stage N3).
pub mod net {
    /// `net`'s slots, as `root` fills them: the endpoint it serves (unbadged:
    /// only the service can mint grants, 6.1), a send right to `vnet`'s
    /// endpoint badged `VNET_BADGE`, and the entropy capability. The argument
    /// is, from the low bit up: the static address (32 bits; 0 for an address
    /// from DHCP, stage N4), the gateway's last octet (8; the prefix is 24, so
    /// the gateway is on the address's subnet) and the instance number (24;
    /// `nacre_net::grant::MAX_INSTANCE` at most), which this program puts in
    /// every grant generation (`docs/design-restart.md` 6.2).
    pub const SERVICE: u64 = 0;
    pub const VNET: u64 = 1;
    pub const ENTROPY: u64 = 2;
    /// The argument for `net`: `ip` (0.0.0.0 for DHCP), the gateway's last
    /// octet, and the instance (`nacre_net::grant::pack_argument`).
    pub const fn argument(ip: [u8; 4], gateway_host: u8, instance: u32) -> u64 {
        nacre_net::grant::pack_argument(ip, gateway_host, instance)
    }
    /// The address, the gateway and the instance an argument carries.
    pub const fn split(argument: u64) -> ([u8; 4], [u8; 4], u32) {
        nacre_net::grant::unpack_argument(argument)
    }
    /// The badge `root` puts on `net`'s copy of `vnet`'s endpoint, and the
    /// only one `vnet` accepts an `ATTACH` through.
    pub const VNET_BADGE: u64 = 0x6e65_7401;
    /// The root grant: index 0, generation 1 (`nacre_net::grant::Tree`).
    pub const ROOT_BADGE: u64 = 1;
    /// The badge on the one capability that may `STOP` the service, which
    /// only `root` keeps. It names no grant: node 0 never has generation 2.
    pub const STOP_BADGE: u64 = 2;
    /// The badge on the one capability that may send `REATTACH`, which only
    /// `root` keeps (`docs/restart-w1.md`).
    pub const REATTACH_BADGE: u64 = 3;

    /// The program that supervises the network beside the shell
    /// (`docs/design-shell-net.md`): the root task's own, with this in its
    /// argument and the pages of the device's BAR above `PAGES_SHIFT`. Its slots
    /// are ones the root task's boot information gives no image: the function
    /// (`CONTROL`), its BAR, `vnet`'s endpoint and `net`'s.
    pub const SUPERVISOR: u64 = 1;
    pub const SUPERVISOR_FUNCTION: u64 = 1;
    pub const SUPERVISOR_BAR: u64 = 3;
    pub const SUPERVISOR_VNET: u64 = 4;
    pub const SUPERVISOR_NET: u64 = 30;

    /// Where a client program (the test, `netcheck`) finds its grant.
    pub const GRANT: u64 = 0;
    /// Where the restart test's client finds the signal that asks the root
    /// task to end a service (`net-restart-test`, `docs/restart-n6.md`).
    pub const KILL: u64 = 1;

    /// Calls on a grant. The label is the operation; the answer's label is
    /// a `nacre_net::proto::Status` code.
    pub const INFO: u32 = 1;
    pub const DERIVE: u32 = 2;
    pub const REVOKE: u32 = 3;
    pub const OPEN: u32 = 4;
    pub const CLOSE: u32 = 5;
    pub const ADD_GRANT: u32 = 6;
    pub const USAGE: u32 = 7;
    /// Stops the service (through the `STOP_BADGE` capability, which no grant
    /// holder has, the root grant's included): sessions end, the
    /// driver's memory is revoked so `vnet` resets the device, and `net` exits.
    pub const STOP: u32 = 8;
    /// Tells the service its driver was replaced (through the
    /// `REATTACH_BADGE` capability): it attaches to the new one, keeping its
    /// sockets, sessions, grants, lease and ARP cache, and answers when that
    /// is done (`docs/restart-w1.md`).
    pub const REATTACH: u32 = 9;
    /// Asks, through the `REATTACH_BADGE` capability, whether the service has
    /// a driver attached and serves: `OK` if so, `Gone` if it is detached or
    /// the device is retired. Root asks after it starts a service, before it
    /// counts it ready.
    pub const ATTACHED: u32 = 10;
    /// Tells the service, through the `REATTACH_BADGE` capability, that its
    /// driver's adapter is gone: it is detached and its link is down until a
    /// `REATTACH`.
    pub const DETACHED: u32 = 11;

    /// In the supervisor's argument: the network is a USB adapter
    /// (`docs/design-one-kernel.md` 10). There is no function and no BAR, and
    /// word 0 of the hand-over is the path of the adapter's port.
    pub const SUPERVISOR_ADAPTER: u64 = 1 << 63;
    /// The link to `usbroot`, in that case, where the function would be.
    pub const SUPERVISOR_LINK: u64 = SUPERVISOR_FUNCTION;

    /// A session's ring: 64 descriptors each way, three pages. The pool
    /// follows it in the same memory object.
    pub const SUBMIT: u32 = 64;
    pub const COMPLETE: u32 = 64;
    pub const RING_PAGES: usize = 3;
    pub const MIN_POOL_PAGES: usize = 4;
    pub const MAX_POOL_PAGES: usize = 512;
}
