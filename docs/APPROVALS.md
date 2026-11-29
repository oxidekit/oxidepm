# Approval inbox

Approvals help prevent an agent from overstepping its intended role. A process
running under the daemon's Linux UID can pose as a person on the main socket,
allocate a pseudoterminal and supply its own input, or modify the local database
and audit logs. The terminal checks establish properties of the socket peer and
its descriptors. They provide no proof that a person typed the confirmation.
For isolation, run agents under a separate Linux UID or in a container that can
reach only the agent socket.

The daemon stores approvals in `state.db`. Each approval covers one kind, one
subject, and one use. An adapter that acts on a payload should include its SHA-256
digest and atomically consume the approval immediately before acting. OxidePM
records the decision and the claim. The calling adapter carries out the action.

## CLI

```sh
oxidepm approvals list
oxidepm approvals show <id>
oxidepm approvals approve <id> [--reason "<reason>"]
oxidepm approvals deny <id> [--reason "<reason>"]
```

`list` shows the ID, state, kind, and subject of each visible request. `show`
also shows the requester and connection, purpose, SHA-256 digest if supplied,
expiry, and any recorded decision. Both commands support `--json`.

Use `approve` or `deny` from a terminal. The CLI requires terminal input and
output, displays the full request, and asks you to type `approve` or `deny` to
match the command. Any other answer or end of input cancels the decision. The
CLI strips control and directional formatting characters from displayed fields.

The daemon accepts decisions from a human actor on `daemon.sock`. It checks the
socket peer's UID against its own effective UID using `SO_PEERCRED`. At
connection acceptance it identifies peers in recorded adapter process trees
and denies them the human decision path. By default, it checks the peer's
`/proc/<pid>/stat` for a nonzero controlling-terminal field (`tty_nr`) and
inspects `/proc/<pid>/fd/0` for a terminal character device under
`/dev/pts/<number>` or `/dev/tty*`. It uses Linux `isatty` to verify the device
and recognizes the kernel's `/dev/tty` alias by its device number. An
unsuccessful terminal check refuses the decision.

For a trusted automation client using IPC directly, set
`approval_allow_noninteractive = true` in `daemon.toml` and restart the daemon.
The default is `false`. This setting skips the daemon's terminal check. The
same-UID, main-socket human actor requirement still applies. The CLI still
requires an interactive confirmation.

For an agent request and a terminal approval, see [Check processes, hold a start and approve an agent request](recipes/core-status-hold-approve.md).

## Requests

Use these request objects in the IPC envelope. Enabled adapters can send the same
objects through `host.request`.

| Type | Fields |
| --- | --- |
| `approval.request` | `kind`, `subject`, `purpose` and optional `subject_sha256` and `ttl_secs`. |
| `approval.list` | Optional `state` filter and `offset`. Follow `next_offset` for more results. |
| `approval.show` | `id`. |
| `approval.decide` | `id`, `decision` of `approve` or `deny`, and optional `decision_note`. |
| `approval.cancel` | `id` of a pending request. |
| `approval.consume` | `id`, `kind`, `subject`, and the original `subject_sha256` if supplied. |

The daemon assigns the request ID and records the actor and connection that made
it. Agent ownership uses the connection and actor label. Socket clients can
choose their own labels, so clients sharing a socket also share access under a
given label. Agents and adapters can see and cancel only their own requests. People on
the main socket can see all requests and cancel any pending request. Only the
requester can consume an approval.

Use a lowercase namespace like `repo.publish` for `kind`. The subject, purpose,
and decision note are limited to 256, 512, and 256 characters respectively.
OxidePM strips control and directional formatting characters. Use descriptive
text without secrets or full command lines. The digest, when supplied, is exactly
64 hex digits. Display the requester and connection separately from the request
text so readers can see who supplied it.

Requests expire after 10 minutes by default. Set `approval_max_ttl_secs` in
`daemon.toml` to set the maximum for new requests, up to 3,600 seconds. Pending
requests and unused approvals survive a daemon restart until they expire.
An actor can have up to 16 pending requests, and the inbox can have up to 64.
Creation is limited to five requests per minute with a burst of ten. All labels
on `agent.sock` share one allowance.

Both audit logs record state changes. Decisions and claims require an
acknowledged audit entry before the daemon changes state. An adapter subscribed
to the `approval` event family receives state changes for its own requests while connected. Each
notification carries the ID, kind, requester, state, and expiry.
