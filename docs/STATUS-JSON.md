# JSON process status

Run `oxidepm status --json` to read process status in one request. The top-level `schema` is the integer `1`. The `apps` array has one row per registered app, ordered by app ID. An empty registry returns an empty array.

| Field | Value |
| --- | --- |
| `id`, `name` | The app's numeric ID and name. |
| `state` | The current process state. It is one of `waiting`, `building`, `starting`, `running`, `unhealthy`, `backoff`, `stopping`, `stopped` or `errored`. |
| `desired` | The requested state, `running` or `stopped`. |
| `pid` | The app's main process ID, or `null` when there is no process. |
| `tree` | The latest sampled `process_count`, `cpu_percent` and `memory_bytes` for the whole process tree. All three are zero when no sample is available. A fully occupied CPU core is 100 percent. Memory is the sum of resident bytes across the tree. |
| `open_fds` | The latest sampled sum of open file descriptors across the process tree, or `null` when no process is running or the descriptor count is unavailable. |
| `seconds_since_output` | Whole seconds since stdout or stderr last produced bytes. It counts from the start of capture until the first output arrives. It is `null` when there is no active capture. |
| `restarts` | The number of restarts tracked by the supervisor. |
| `hold_reason` | The active hold's reason, or `null`. A cluster's instances show the parent hold. |
| `hold_until` | The active hold's expiry in UTC, or `null` for an indefinite or absent hold. |
| `wait_reason` | The current dependency or startup-delay wait, or `null`. A parked hold uses `hold_reason`. |
| `health` | The boolean `healthy`, the `last_check_at` timestamp in UTC or `null`, and the number of consecutive `failures`. |
| `last_exit` | The recorded exit as an object with `code` and `signal`, or `null` when no exit is recorded. Within the object the unused field is `null`. |

`oxidepm status --lanes --json` adds a `lane` object to each row. The object is currently empty. `--lanes` also selects JSON when used on its own. It cannot be combined with `--more` or `--daemon`.

An active hold is visible even when the app is running or stopped. Keep hold reasons free of secrets and log text.

The daemon allows the `status_snapshot` request on the main and agent sockets under the read policy. The reply contains operational fields only. It omits app configuration, environment entries, scripts and log contents.

Scripts that consumed the former unversioned `status --json` array should now read `apps` after checking `schema`. `status --more --json` and `status --daemon --json` retain their respective formats.

For a bar widget example and a held start, see [Check processes, hold a start and approve an agent request](recipes/core-status-hold-approve.md).
