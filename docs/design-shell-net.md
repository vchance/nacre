# The network in the shell

Status: built. The fourth of the features approved on 2026-12-24.

## 1. What it does

The kernel `full` (x86-64; the former `shell-net`, `docs/design-one-kernel.md`
8.1) is that of `docs/design-shell-files.md` with a network driver and the
network service as well. The shell has four commands more:

| Command | Does |
|---|---|
| `network` | the address DHCP gave, the router, the name servers |
| `lookup <name>` | the addresses of a name |
| `ping <host>` | four echo requests, a second apart |
| `fetch <url> <file>` | gets a file over HTTP |

`<host>` is a name or an address. Ctrl-C stops all of them within a moment, also
while the service is being started.

There is no TLS. What `fetch` saves is what somebody on the way chose to send:
nothing here says who that was.

## 2. Two supervisors

Whoever supervises a service holds its endpoints, its device, its programs'
images and its budgets. The disk's and the network's together do not fit in the
32 capability slots of one program. So `root` starts its own program a second time
(`netroot`), with an argument that says what it is, and hands it the network
function, its BAR, the two endpoints, the images of `vnet` and `net`, the boot
information and the entropy. It gets no device control and can claim nothing else.
It supervises as `docs/restart-n6.md` has it, with no test client and no end.

`root` keeps none of this but the root grant, which goes to the shell. When the
supervisor gives the network up its endpoint closes, and the shell's next command
says that the network is gone. If the supervisor itself ends, the driver and the
service run on, since they hold what they need, but nothing starts them again.

Either service is restarted if it crashes (`docs/design-net-supervisor.md`).
After a restart of `vnet` a command goes on. After one of `net` the command in
progress ends with "the network service was restarted; the command did not
finish", a half-fetched file is removed, and the next command opens a new
session. Nothing is sent again.

Without a network card the shell starts without a network and says so when asked.

## 3. Choices

- **What the shell runs gets neither grant.** As for files.
- **A session for each command**, closed after it, as for files.
- **HTTP/1.0 with `Connection: close`**, so that an answer is not in chunks and
  ends with the connection. The parser (`net/src/http.rs`) does no I/O and is
  tested on the host.
- **The request says nothing of who sends it**: `GET`, `Host`, `User-Agent: fetch`, `Accept-Encoding:
  identity`, `Connection: close`, and no other header.
- **An answer that can be read in two ways is refused**: two lengths that differ, a
  length that is not digits, a continued header line, anything before the status
  line. So is one in a transfer or content encoding, which was not asked for.
- **Only status 200 is saved.** Over `http://` a redirect is reported and not followed: the new
  place would be the choice of whoever sat on the way. Over `https://` it is followed to `https`
  only, at most 5 times, never from a public address into the local network, each hop checked as the first (`docs/design-tls.md`, "Redirects as built").
- **A path is at most 2 048 bytes**; a typed line is at most 256, so a longer address comes only
  from a redirect.
- **Limits**: 32 KiB before the content, 16 MiB of content, 15 s to connect, 20 s
  of silence, 10 minutes in all (redirects included).
- **A file is replaced whole or not at all.** The content goes to
  `.incoming-<name>` beside it, in transactions of 512 KiB (the service takes 2 MiB
  at most). The last one, which is durable, removes the old file and renames the
  new one. A fetch that fails removes what it wrote. A power cut can leave
  `.incoming-<name>`; the next fetch to that name replaces it, and names that
  begin so are refused as a target. With an answer that
  gives no length, a connection closed early looks like the end, as HTTP/1.0 has
  it.
- **The server cannot drive the terminal**: nothing it sends is printed but the
  number of its status and, for a redirect over `http://`, an `https` address or a path of visible
  ASCII, at most 200 bytes; over `https://`, the host name of each hop, which has been checked to be
  one.

## 4. Tests

- Host (`net/tests/http.rs`): URLs, requests, answers in pieces of any size,
  hostile answers, any bytes.
- QEMU (`x86-full-shell-net`): a server on the host sends files of several
  sizes and nine hostile or unwanted answers over a file that is there, which must
  not change; one that falls silent is stopped with Ctrl-C, and so is a long
  `show`. The host then reads the files from the disk and compares them with what
  was sent. A second boot has no network card.
- QEMU (`x86-full-net-restart`, `-vnet-restart`, `-net-giveup`): restarts and
  the give-up under commands, on a test kernel
  (`docs/design-net-supervisor.md` section 7).
- `netcheck` opens and closes more sessions than it has capability slots.

Not tested by a line of the matrix: a name that resolves (it would need a name
server everywhere the tests run; tried by hand), a disk that fills
up in the last step of a fetch (tried by hand, as it takes minutes), and a fetch that a power cut
ends. A request to the file service cannot be stopped with Ctrl-C
(`docs/design-shell-files.md`).
