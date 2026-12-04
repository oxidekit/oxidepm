# Run a Procfile with OxidePM

From the project directory, import the Procfile and start the apps it defines.

```sh
oxidepm import procfile
oxidepm start oxidepm.config.toml
oxidepm logs shop-web
oxidepm restart @shop
oxidepm stop @shop
```

Here `shop` is the project directory name. Each entry becomes an app such as
`shop-web` and gets the `shop` tag. Use `--project NAME` to choose a different
prefix and tag. Replace `bin/dev` or `foreman start` with the import and start
commands above.

The importer checks for `./Procfile.dev` first, then `./Procfile`. Pass a path to
pick a specific file. The importer writes `oxidepm.config.toml` beside the
Procfile and sets that directory as each app's working directory. Use `--stdout`
to preview the TOML or `--force` to replace an existing config. Importing never
starts the apps or expands shell variables. If a `.env` file is present, the
config references it by name so OxidePM can read it when you start the apps.

The default base port is `3000` for `Procfile.dev` and `5000` for other files.
`--port BASE` overrides it. Ports follow Procfile order. The first entry gets
`BASE`, the second gets `BASE + 100`, and each subsequent entry adds `100`.
Put `web` first if it should receive the base port. Every app gets its assigned
port in `PORT`. Choose base ports that keep projects' assigned ports distinct.
In a hand-written config, `port` also sets `PORT` for a single-instance app
unless `env` or `env_file` already sets `PORT`.

Each command runs through `/bin/sh -c`. Simple commands use `exec` so the app
receives signals directly. OxidePM sends `SIGTERM` and allows up to 10 seconds
for Rails, Puma, and Solid Queue to drain. It sends `SIGKILL` to processes still
running after that.

Foreman, Overmind, and Hivemind normally stop the whole stack when one process
exits. OxidePM supervises each app independently and restarts a crashed app with
backoff while the other apps keep running. The daemon keeps each app's logs and
continues running after you close the terminal. OxidePM needs no tmux session.

With mise, prefix an entry with `mise exec --` or make mise shims available on
the daemon's `PATH`. A custom Ruby script that buffers stdout can set
`$stdout.sync = true` to make lines appear promptly in `oxidepm logs`.

For day-to-day status and holds after starting your apps, see [Check processes, hold a start and approve an agent request](recipes/core-status-hold-approve.md).

See also [Run a Rails 8 app from its Procfile.dev](recipes/rails-8-procfile.md).
