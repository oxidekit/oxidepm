# Reaping job survivors

Use this when an app or build job has ended and left processes running.

```sh
oxidepm reap worker --list
oxidepm reap worker
oxidepm reap --all --list
```

An app name or ID selects one app. A cluster name includes its instances.
`--list` is read-only. `--dry-run` previews the action under the same policy as
`reap`. People and AI actors can list survivors. An AI actor can end survivors
only for a named app with `ai_control` enabled and `protected` disabled.

Set `reap_on_exit = true` under an app's `[[apps]]` configuration to run cleanup
automatically. It defaults to false. Holds allow both manual and automatic
cleanup. The daemon records the actor, app, PIDs and method in the audit log
before sending signals.

The method is **pgid/session scan**. Each app run and each build command has
its own process group and session. The daemon tracks their members and follows
parent links while it can verify them. A descendant that changes sessions and
loses every visible parent link between scans can escape tracking. The daemon
keeps up to 128 process identities per job in memory for its current lifetime.

Tracking is adaptive. The daemon looks at the children of known processes every 50 ms,
which is how a child that starts a new session is caught before its parent leaves. It reads
the whole process table every 50 ms for a new job and for two seconds after a change, every
500 ms while a job is running, and every two seconds once a running job has had no new
process for 30 seconds. On a kernel without per-process child lists it reads the whole table
every 50 ms. When a job's leader exits the table is read at once.

The reaper signals individual recorded processes with SIGTERM, waits up to
the app's `kill_timeout` (capped at five seconds), then sends SIGKILL to the
same targets that are still alive. It checks the Linux start time and ownership
before every signal. It skips PID 1, the daemon's PID, group and session, and
processes owned by another UID. Process names play no role in targeting.
Reaping requires Linux pidfd support.

For a failed build example, see [Check processes, hold a start and approve an agent request](recipes/core-status-hold-approve.md).
