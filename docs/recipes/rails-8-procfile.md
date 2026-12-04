# Run a Rails 8 app from its Procfile.dev

OxidePM is Linux only. Start with an existing Rails 8 app with Puma, Tailwind
CSS, and Solid Queue configured for development. The [container fixture](../../scripts/demo-rails8/Dockerfile)
used Rails 8.0 and Ruby 3.4, with separate SQLite databases for app data and
the queue.

The examples use a project directory named `shop` (`/home/app/shop` in the
fixture). Work from that directory with ports 3000, 3100, and 3200 free and
without an existing `oxidepm.config.toml`. Set `OXIDEPM_HOME` to the absolute
path of a fresh, private directory with mode 700. Keep that path for the
second terminal. Clear `OXIDEPM_SOCKET` in both terminals if you have it set
so the commands use the walkthrough's daemon.

## Preview and start

Put these entries in `Procfile.dev`.

```text
web: bin/rails server
css: bin/rails tailwindcss:watch[always]
jobs: bin/jobs
```

OxidePM gives supervised commands closed stdin. The fixture verified that
`watch[always]` kept Tailwind running with stdin at `/dev/null`.

```sh
oxidepm import procfile --stdout
```

The preview prints TOML without writing `oxidepm.config.toml`. Check the names
and ports before importing. The [Procfile guide](../PROCFILE.md) documents the
default base port of 3000 for `Procfile.dev` and the increment of 100 per
entry. Each app gets its assigned port in `PORT`. Puma listens on 3000 here.
The other two values are assignments for the watcher and worker.

| App | `PORT` |
| --- | ---: |
| `shop-web` | 3000 |
| `shop-css` | 3100 |
| `shop-jobs` | 3200 |

```sh
oxidepm import procfile
oxidepm start oxidepm.config.toml
oxidepm status --json
```

Import writes the config beside the Procfile and tags all three apps `shop`.
Watch for a `state` of `running` on each app in the [JSON status](../STATUS-JSON.md).
In the fixture, `http://127.0.0.1:3000/tasks` and its linked Tailwind stylesheet
returned HTTP 200. For your app, open a route it serves on port 3000.

## Read logs and restart Solid Queue

```sh
oxidepm logs shop-jobs --lines 100 --json
```

The demo found a Solid Queue `Started Worker` line in the jobs log. Ruby can
buffer stdout when it writes to a pipe. For Ruby code that writes to stdout,
set `$stdout.sync = true` as the [fixture's development logger setup](../../scripts/demo-rails8/Dockerfile)
does.

```sh
oxidepm restart shop-jobs
oxidepm status --json
```

Each Procfile entry has its own supervision and logs. In the demo, the jobs
PID changed after the restart and the web and CSS PIDs stayed the same. A
stack that needs one process's exit to stop its peers requires coordinated
shutdown.

The demo also terminated the jobs process unexpectedly. OxidePM brought it
back to `running` with a new PID and one more restart. Puma kept its PID and
`/tasks` returned HTTP 200 after the worker recovered. The demo then confirmed
that the recovered worker processed another job. If you're using the demo's
`PingJob`, filter for its completion line.

```sh
oxidepm logs shop-jobs --lines 100 --json --grep "Performed PingJob"
```

## Reopen a terminal

Close your terminal and open another while the daemon stays running. Set
`OXIDEPM_HOME` to the same absolute path and check the apps again.

```sh
oxidepm status --json
oxidepm logs shop-jobs --lines 100 --json
```

The container demo checked two separate shell sessions. The second saw the
same app PIDs and could read their logs.

## Stop the project

```sh
oxidepm stop @shop
oxidepm status --json
```

Check for `stopped` on all three app rows. The imported config sets
`kill_timeout = 10000` per app. As documented in the [Procfile guide](../PROCFILE.md),
OxidePM sends SIGTERM and allows up to 10 seconds for each app to exit before
escalating to SIGKILL.

Stopping leaves the app registrations and the config file in place. To undo
the setup, `oxidepm delete @shop` removes the registrations. Remove the
generated `oxidepm.config.toml` separately.

The signed `v0.5.0-rc.4` run passed 10 of 11
[container scenarios](../../scripts/demo-rails8/scenarios.py). All three apps
stopped, and the cleanup check found that the autostarted daemon still held
the project's working directory. Test binaries built with the daemon
working-directory fix passed all 11 scenarios. In that run, the daemon held
no project working-directory reference after stop.
