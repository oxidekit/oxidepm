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

`list` shows the ID, state, kind, and subject of each visible request, and a
`HANDLER` column when any of them is addressed to an adapter. `show` also shows
the requester and connection, purpose, SHA-256 digest if supplied, handler,
payload, expiry, and any recorded decision. Both commands support `--json`,
which includes `handler` and `payload`.

A payload is printed as a quoted block under a line such as
`Payload (212 characters, sha256 3263062ae1ee)`, so you can see the text you are
approving. The confirmation screen of `approve` and `deny` shows the same lines.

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
| `approval.request` | `kind`, `subject`, `purpose` and optional `subject_sha256`, `ttl_secs`, `handler` and `payload`. |
| `approval.list` | Optional `state` filter, `offset` and `handled_by_me`. Follow `next_offset` for more results. |
| `approval.show` | `id`. |
| `approval.decide` | `id`, `decision` of `approve` or `deny`, and optional `decision_note`. |
| `approval.cancel` | `id` of a pending request. |
| `approval.consume` | `id`, `kind`, `subject`, and the original `subject_sha256` if supplied. |

The daemon assigns the request ID and records the actor and connection that made
it. Agent ownership uses the connection and actor label. Socket clients can
choose their own labels, so clients sharing a socket also share access under a
given label. Agents and adapters can see and cancel only their own requests. People on
the main socket can see all requests and cancel any pending request. Only the
requester can consume an approval, except for a request addressed to an adapter
(see below).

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

## Requests addressed to an adapter

An agent or a person can address a request to the adapter that will act on it
once it is approved, for example a request of kind `ledger.move` for an adapter
that moves rows. Two optional fields of `approval.request` do this:

- `handler` is the adapter's name: 1 to 64 characters of `a-z`, `0-9`, `_` and
  `-`, not starting with `-` or `_`. The daemon does not check that the adapter
  exists. A request for an adapter that is not installed is never listed by
  anyone and expires like any other.
- `payload` is opaque text of at most 1,024 characters for the handler to act
  on, JSON by convention. OxidePM strips control and directional formatting
  characters from it as it does from the subject. A request with a `payload`
  must have a `handler`.

Only requests from agents, people and the daemon may set `handler`. An adapter
that sets it is refused with `E_POLICY_DENIED`: adapters cannot address other
adapters.

`handler` and `payload` need a daemon of this release or newer. Both fields are
left out of the request when they are not set, so a request that does not use
them is accepted by an older daemon as before. An older daemon refuses a
request that carries either field with a parse error, not a policy refusal.

### Digest

When a `payload` is given and `subject_sha256` is not, the daemon sets
`subject_sha256` to the SHA-256 of the stored payload as 64 lower-case hex digits.
When both are given they must match, or the request is refused with
`E_INVALID_SPEC`. The digest is taken over the text as stored, after control
characters were removed, so a payload with control characters needs the digest
of the cleaned text or no digest at all. Consuming compares the digest in the
claim with the stored one. An adapter that sends the digest of the payload it
read can therefore act only on exactly that payload.

### Who may do what

| Action | Allowed |
| --- | --- |
| `approval.list` with `handled_by_me` | Adapters only. Answers with the requests whose handler is that adapter, newest first, with the same paging and `state` filter. Any other caller gets `E_INVALID_SPEC`. |
| `approval.list` without it | As before: the caller's own requests, or all of them for a person on the main socket. |
| `approval.show` | The requester, the handler adapter, and a person on the main socket. Other adapters and other labels get `E_APPROVAL_NOT_FOUND`. |
| `approval.consume` | A request with a handler can be consumed by that adapter only. The requester gets `E_APPROVAL_NOT_FOUND`, the same answer as a stranger. A request without a handler can be consumed by its requester only, as before. |
| `approval.cancel` | The requester or a person on the main socket, as before. A handler adapter cannot cancel. |
| `approval.decide` | A person on the main socket with a verified terminal, as before. Neither the agent socket nor an adapter can approve a request. |

A handler has at most 16 pending requests at a time. A request beyond that is
refused with `E_RATE_LIMITED` and the text "the handler has too many pending
approvals". The inbox and requester limits above still apply.

### What the adapter does

1. List its requests with `approval.list` and `handled_by_me`, usually with the
   `approved` state, or wait for an `approval` event (below).
2. Read the request with `approval.show`.
3. Parse the payload as untrusted text. It was written by an agent. Check the
   digest against the payload it read, and check that it understands and accepts
   every part of the action.
4. Call `approval.consume` with the `id`, `kind`, `subject` and `subject_sha256`
   immediately before acting, and act only if the claim succeeds.

An adapter that cannot parse a payload leaves the request alone. It expires.

Events: an adapter subscribed to the `approval` family also receives state
changes of requests addressed to it. These events carry `handler` as well as
the usual fields, and never the payload: the adapter lists or shows the request
for it. Audit entries record the `handler` and the `payload_sha256`, never the
payload text.
