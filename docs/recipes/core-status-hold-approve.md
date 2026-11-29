# Check processes, hold a start and approve an agent request

OxidePM is Linux only. This walkthrough uses a development app named `worker`
and a build app named `worker-build`. Use your own app names on a running daemon.
Run the operator commands in your terminal on the main socket. The examples use
`jq` for status and Python 3 for the agent request.

## See what is running

```sh
oxidepm status
```

```text
╭────┬────────┬──────┬─────────┬───┬────────┬──────┬──────┬────────╮
│ id │ name   │ mode │ pid     │ ↺ │ status │ cpu  │ mem  │ uptime │
├────┼────────┼──────┼─────────┼───┼────────┼──────┼──────┼────────┤
│  1 │ worker │ cmd  │ 2876765 │ 0 │ online │ 0.0% │ 2.3M │ 2s     │
╰────┴────────┴──────┴─────────┴───┴────────┴──────┴──────┴────────╯
```

```sh
oxidepm status --json
```

The snapshot begins with the schema and app rows.

```text
{
  "schema": 1,
  "apps": [
    {
      "id": 1,
      "name": "worker",
      "state": "running",
      "desired": "running",
```

For a bar widget, check the schema and display only the worker's `name` and
`state`.

```sh
oxidepm status --json | jq -r 'select(.schema == 1) | .apps[] | select(.name == "worker") | "\(.name): \(.state)"'
```

```text
worker: running
```

See [JSON process status](../STATUS-JSON.md) for the fields a widget can read.

## Clean up after a failed build

If the build for `worker-build` failed, list any processes OxidePM still tracks
from its finished jobs. Check the app name and PIDs before ending them.

```sh
oxidepm reap --list worker-build
```

```text
Reaper method: pgid/session scan
worker-build (id 2, group 2887047, session 2887047): PIDs [2887049]
```

```sh
oxidepm reap worker-build
```

```text
Reaper method: pgid/session scan
worker-build (id 2, group 2887047, session 2887047): PIDs [2887049]
  Still running: []
```

See [Reaping job survivors](../REAPER.md) for what the reaper can track.

## Park a start while you check the build

Set a 30-minute hold before bringing the development worker back up. The hold
leaves any running process in place. Here you stop the worker yourself, then
use `restart` to request a start with its saved settings.

```sh
oxidepm hold worker --reason "Checking the failed build" --for 30m
oxidepm stop worker
oxidepm restart worker
```

```text
✓ Hold set for worker
✓ Stopped 1 process(es)
✓ Restarted 1 process(es)
```

The pending launch shows as `waiting` in JSON. `hold_reason` carries your
reason and `hold_until` gives the expiry in UTC.

```sh
oxidepm status --json | jq '.apps[] | select(.name == "worker") | {state, hold_reason, hold_until}'
```

```text
{
  "state": "waiting",
  "hold_reason": "Checking the failed build",
  "hold_until": "2026-11-29T20:56:22.665590963Z"
}
```

Release the hold when you're ready. The queued launch can proceed then, or
when the hold expires.

```sh
oxidepm release worker
```

```text
✓ Hold cleared for worker
```

## Review an agent's approval request

The agent sends `approval.request` to `agent.sock` with an `ai:` actor label.
The CLI handles listing, inspection and decisions. Run this example in the
same shell to keep the returned ID in `approval_id`. If the agent runs in
another shell, use the ID it printed for the operator commands below.

```sh
approval_id=$(
    OXIDEPM_SOCKET="${OXIDEPM_HOME:-$HOME/.oxidepm}/agent.sock" \
        OXIDEPM_ACTOR=ai:example-agent python3 - <<'PY'
import json
import os
import socket

request = {
    "protocol": 2,
    "request_id": "worker-runbook",
    "actor": os.environ["OXIDEPM_ACTOR"],
    "request": {
        "type": "approval.request",
        "kind": "docs.publish",
        "subject": "worker runbook",
        "purpose": "Publish the updated worker runbook",
    },
}
with socket.socket(socket.AF_UNIX) as conn:
    conn.settimeout(5)
    conn.connect(os.environ["OXIDEPM_SOCKET"])
    conn.sendall((json.dumps(request) + "\n").encode())
    with conn.makefile("rb") as stream:
        response = json.loads(stream.readline())["response"]
if response["type"] != "approval":
    raise SystemExit(response)
print(response["approval"]["id"])
PY
)
printf '%s\n' "$approval_id"
```

```text
apr_b09c980ff22b6c2fb03d7c6f74e30246
```

In your terminal on `daemon.sock`, list the inbox and check the request's
requester, purpose and expiry before making a decision.

```sh
oxidepm approvals list
oxidepm approvals show "$approval_id"
```

```text
apr_b09c980ff22b6c2fb03d7c6f74e30246  pending  docs.publish  worker runbook
Approval:    apr_b09c980ff22b6c2fb03d7c6f74e30246
State:       pending
Requester:   ai:example-agent (via agent)
Kind:        docs.publish
Subject:     worker runbook
SHA-256:     (none)
Purpose:     Publish the updated worker runbook
Created:     2026-11-29T20:26:22.748394482Z
Expires:     2026-11-29T20:36:22.748394482Z
```

Piped input cannot confirm an approval. The CLI requires terminal input and
output. At the prompt, type `approve` and press Enter.

```sh
oxidepm approvals approve "$approval_id"
```

After displaying the request details, the terminal shows the prompt and result.

```text
Type 'approve' to confirm: approve
apr_b09c980ff22b6c2fb03d7c6f74e30246 approved
```

Approval records a single-use decision for the request. The requester still
has to consume it and carry out the action. See the [Approval inbox](../APPROVALS.md).

## Same-user limit

Approvals and holds help prevent an agent using OxidePM from overstepping its
intended role. A process running under the daemon's Linux UID can pose as a
person on the main socket, allocate a pseudoterminal and supply its own input,
or modify the local database and audit logs. The terminal checks establish
properties of the socket peer and its descriptors. They provide no proof that
a person typed the confirmation. For isolation, run agents under a separate
Linux UID or in a container that can reach only the agent socket. See
[AI-assisted process management](../AI-SAFETY.md).
