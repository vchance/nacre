# Linking nodes (idea)

Status: an idea, not a design or a decision (owner, 2026-12-14). Revisit after
networking.

A node's programs could use services, devices and processing power on another
Nacre node, with a test runner as the example: it talks to one run service,
which places each test on a node.

- The kernel stays one per machine. A user-space proxy links nodes; no threads
  migrate and no memory is shared across them.
- Placement: simplest is each node asking for work when it has a free core.
  Later, queue length, past run time, where the data already is, and needed
  devices or architecture.
- A remote program gets only the capabilities handed to it.
- Same architecture is needed only to send compiled programs.

Keep these true meanwhile, so a proxy stays possible:

- A program cannot tell whether an endpoint leads to the service or a stand-in.
- Messages carry what a service needs; where shared memory is used for speed,
  note that it cannot be stood in for.
- Every call can fail (`GONE`) and callers can give up after a deadline.

Open: authenticating the other node, passing capabilities between nodes,
revoking across a lost link (remote grants probably have to expire).
