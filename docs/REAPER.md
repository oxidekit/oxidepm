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

The default method is **pgid/session scan**. Each app run and each build command has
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

## Cgroup mode

Set `reaper_cgroup = "auto"` in `daemon.toml` to also discover descendants through
cgroup v2. This can find processes that change sessions and lose their parent
links before the scan sees them. Each app run and build command joins a separate
job cgroup before it executes, and its descendants inherit that membership.

The daemon needs a writable delegated cgroup, such as a systemd user service or
scope with `Delegate=yes`. If the startup probe fails, the daemon logs one warning
and uses the process-group and session scan. If a job cannot join its cgroup,
it still starts and the scan tracks it. The default setting is `reaper_cgroup = "off"`.

`oxidepm reap --all --list --json` shows `via` on each entry in `processes`.
It is `scan` or `cgroup` and records how the daemon first found that PID.
The audit record lists the discovery sources in the same order as its `pids`.
Ending survivors still sends signals to individual checked processes after
recording the audit entry.

For a failed build example, see [Check processes, hold a start and approve an agent request](recipes/core-status-hold-approve.md).

## Recovery after a crash

After `SIGKILL`, the next daemon sweeps recorded survivors before starting apps.
With an intact database, apps marked to run come back with their configured
instance count. Stopped apps stay stopped. Holds keep their expiry time, and
holds that expired while the daemon was down are cleared. A new daemon starts
with fresh crash counters and applies the configured restart delays. An
explicit `oxidepm resurrect` after startup leaves the restored apps running
without starting duplicates.

The boot sweep also ends recorded app descendants that left their process
group. The old daemon tracks up to 128 members per run and keeps the newest
4,096 in `pids.json`. Descendants that escaped tracking or were awaiting a
write when the daemon crashed can survive.

The reboot tests kill the daemon and its children while leaving the filesystem
intact. Durability across a power loss remains unverified.

If the SQLite write-ahead log is missing, the checkpointed registry can still
load. With a truncated log, SQLite replays complete transactions before the
truncation. A database with a missing final page causes the daemon to exit with
an error. An exclusive SQLite lock also prevents startup until it is released.

If `state.db` is empty or lacks a SQLite header, the daemon exits with status 1
and names the file. To start fresh, move it aside in the data directory with
`mv state.db state.db.broken`. Move aside `state.db-wal` and `state.db-shm` if
present. The next start creates an empty database and resurrects the apps in
`saved.json`. Stopped apps stored only in the database are lost.
