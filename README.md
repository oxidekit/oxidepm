<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/readme/logo-dark.svg">
  <img src="docs/assets/readme/logo-light.svg" alt="OxidePM logo" width="64" height="64">
</picture>

<h1>OxidePM</h1>

<h3>Your apps stay up. Your AI agents stay in bounds.</h3>

<p>A process manager for Linux, written in Rust, for any runtime.<br>Adapters add language runtimes, tooling, and integrations.</p>

<p>
  <a href="https://oxidepm.com/">Website</a> &nbsp;·&nbsp;
  <a href="https://oxidepm.com/docs/">Docs</a> &nbsp;·&nbsp;
  <a href="https://oxidepm.com/demos/">Demos</a> &nbsp;·&nbsp;
  <a href="https://github.com/oxidekit/oxidepm-adapters">Adapters</a> &nbsp;·&nbsp;
  <a href="SECURITY.md">Security</a>
</p>

<p>
  <a href="https://github.com/oxidekit/oxidepm/releases/latest"><img alt="Latest stable release" src="https://img.shields.io/github/v/release/oxidekit/oxidepm?label=stable"></a>
  <a href="https://github.com/oxidekit/oxidepm/releases"><img alt="Latest pre-release" src="https://img.shields.io/github/v/release/oxidekit/oxidepm?include_prereleases&label=pre-release"></a>
  <a href="https://github.com/oxidekit/oxidepm/actions/workflows/ci.yml"><img alt="CI status" src="https://img.shields.io/github/actions/workflow/status/oxidekit/oxidepm/ci.yml?branch=prod&label=CI"></a>
  <img alt="Licence: Apache-2.0" src="https://img.shields.io/badge/license-Apache--2.0-blue">
  <img alt="Linux x86_64 and aarch64" src="https://img.shields.io/badge/Linux-x86__64%20%7C%20aarch64-informational">
</p>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/readme/hero-dark.svg">
  <img src="docs/assets/readme/hero-light.svg" alt="Terminal recording: an app crashes, OxidePM restarts it, and the log shows it" width="820">
</picture>

<sub>A real terminal session showing crash recovery and the status table.</sub>

</div>

<p align="center">
  <a href="#what-it-does">What it does</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#see-it-run">See it run</a> ·
  <a href="#release-status">Release status</a> ·
  <a href="#installation">Installation</a> ·
  <a href="#runtimes">Runtimes</a> ·
  <a href="#optional-adapters">Adapters</a> ·
  <a href="#commands">Commands</a> ·
  <a href="#comparison-with-pm2">Comparison</a>
</p>

OxidePM runs on Linux only (x86_64 and aarch64, glibc). The latest release series is
[v0.6.0](https://github.com/oxidekit/oxidepm/releases/tag/v0.6.0); see
[Release status](#release-status).

## What it does

<table>
  <tr>
    <td width="33%" valign="top">
      <b>Supervises your apps</b><br>
      Daemon supervision with configurable restart policies and crash-loop protection. Apps keep running after the terminal closes.
    </td>
    <td width="33%" valign="top">
      <b>Keeps the logs</b><br>
      Per-process rotation, gzip compression, tail, follow and grep filtering.
    </td>
    <td width="33%" valign="top">
      <b>Survives a reboot</b><br>
      <code>save</code>, <code>resurrect</code> and <code>startup</code> bring the apps that should be running back after a restart.
    </td>
  </tr>
  <tr>
    <td width="33%" valign="top">
      <b>Adapters in a sandbox</b><br>
      Language runtimes and integrations are separate programs. They run under Landlock and seccomp where the kernel supports them.
    </td>
    <td width="33%" valign="top">
      <b>Agents kept in bounds</b><br>
      Agents get their own socket, where a protected app is read-only for anything but a person. An agent request can wait in the <a href="docs/APPROVALS.md">approval inbox</a> for your decision.
    </td>
    <td width="33%" valign="top">
      <b>Signed releases</b><br>
      Releases from 0.4.0-rc.4 are signed. <code>oxidepm update</code> verifies the signature and checksums before it installs.
    </td>
  </tr>
</table>

## Quick start

**1. Install**

```bash
curl -fsSL https://raw.githubusercontent.com/oxidekit/oxidepm/prod/scripts/install.sh | sh
```

**2. Start an app**

```bash
oxidepm start app.js
```

**3. Check on it**

```bash
oxidepm status
```

<details>
<summary>More start examples: Python, Go, directories, memory limits, logs, deploy</summary>

```bash
# Start a Node.js app
oxidepm start app.js

# Start a Python app (auto-detects virtualenv)
oxidepm start app.py

# Start a Go project
oxidepm start ./my-go-project

# Start from a directory (auto-detects project type)
oxidepm start ./my-project

# Start with a memory limit
oxidepm start ./my-project --max-memory 512

# Generate a config and start a project (requires the init adapter)
oxidepm init ./my-project
oxidepm start ./my-project/oxidepm.config.toml

# Clone and start from GitHub (requires the git-start adapter)
oxidepm git-start https://github.com/user/repo

# View status
oxidepm status

# Real-time resource monitor
oxidepm top

# View logs (with follow)
oxidepm logs my-app -f

# Deploy to production (requires the deploy adapter)
oxidepm deploy user@server --cwd /srv/myapp --post "npm run build"

# Stop a process
oxidepm stop my-app
```

</details>

Other install routes are under [Installation](#installation).

## See it run

<p align="center">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/readme/agent-denied-dark.svg">
  <img src="docs/assets/readme/agent-denied-light.svg" alt="Terminal recording: an AI agent asks to stop a protected app and the daemon refuses, then the audit log shows the refusal" width="820">
</picture>
</p>
<p align="center"><sub>An agent is refused when it tries to stop a protected app, and the audit log records it. More recordings: <a href="https://oxidepm.com/demos/">oxidepm.com/demos</a>.</sub></p>

Recordings of the real tool, with screens generated from it, are at
[oxidepm.com/demos](https://oxidepm.com/demos/). The [Linux install recipe](docs/recipes/install-on-linux.md)
and the [status, hold and approval recipe](docs/recipes/core-status-hold-approve.md) walk through the
same commands in text.

The status table as a text sample:

```
ID  NAME    STATUS    ↺   CPU     MEM  UPTIME    PID  MODE
 0  api     ● online  0  0.5%   24.2M   2h 0m  12345  cargo
 1  web     ● online  2  1.2%  128.5M  45m 0s  12346  npm
 2  worker  ● online  0  0.1%   45.0M   1d 0h  12347  node
```

## Release status

| | Version | Notes |
|---|---|---|
| Current | [v0.6.0](https://github.com/oxidekit/oxidepm/releases/tag/v0.6.0) | What the install script and `oxidepm update` pick by default |

The install script and GitHub's latest release never choose a pre-release. To install a specific
version or pre-release, set `OXIDEPM_VERSION` (for example `OXIDEPM_VERSION=0.6.0`) or download
it from the Releases page.

**Included in v0.6.0:** [holds](#hold-and-release) that park future launches of an app, the
[approval inbox](docs/APPROVALS.md) with terminal `approvals` commands, [`reap`](#reap-job-survivors)
for job survivors, [Procfile import](docs/PROCFILE.md), [`status --json`](docs/STATUS-JSON.md),
spawn-time secret injection via `[apps.secret_env]` and `provider.secret`, live app log
subscriptions for operator-approved adapters ([protocol](docs/ADAPTER-PROTOCOL.md)), hold/wait
notes under the status table, a [container test script](docs/TESTING.md), an offline
[benchmark harness](docs/BENCHMARKS.md), fuzz targets for the daemon socket and adapter protocol
in `fuzz/`, concurrency stress tests, and the [Linux install recipe](docs/recipes/install-on-linux.md).

## Features

<details>
<summary>All features</summary>

- **Multi-runtime support** — Node.js, Python, Go, Cargo, Rust, npm/pnpm/yarn, and any shell command; the language runtimes are [adapters](#runtimes) that a release carries
- **Daemon supervision** — Processes persist across terminal sessions
- **Auto-restart** — Configurable restart policies with crash-loop protection
- **Process dependencies** — `depends_on` waits until the apps it names are running, and fails closed when they are not
- **Cron restarts** — Schedule periodic restarts via cron expressions
- **Clustering** — Run multiple instances with automatic port assignment
- **Health checks** — HTTP, TCP and script-based health monitoring
- **Log management** — Per-process rotation, gzip compression, tail, follow, grep filtering
- **TUI dashboard** — Real-time monitoring with the `monit` command, from the `ui-tui` adapter
- **Web API + Prometheus** — REST API and WebSocket from the `ui-web` adapter; the `/metrics` endpoint for Grafana comes from the `exporter-prometheus` adapter
- **Multi-channel notifications** — Telegram, Discord, Slack, and signed HTTP webhooks, from the `notifier` adapter
- **Self-update** — `oxidepm update` verifies and installs signed releases
- **JSON output** — `--json` flag for machine-readable output on most commands; [`status --json`](docs/STATUS-JSON.md) is versioned
- **Process operations** — [Inspect status, reap job survivors, hold starts and approve agent requests](docs/recipes/core-status-hold-approve.md)
- **Procfile import** — `oxidepm import procfile` turns a `Procfile` or `Procfile.dev` into a config ([guide](docs/PROCFILE.md))
- **Approval inbox** — Agents and adapters can ask; you decide in the terminal with `oxidepm approvals` ([guide](docs/APPROVALS.md))
- **Git clone & start** — The `git-start` adapter clones and launches projects, with optional dependency installation

</details>

**Benchmarks** — Measured idle daemon with 10 apps on an 8 dedicated-vCPU AMD EPYC-Milan Linux VM (`7.0.0-44-generic`, OxidePM 0.5.0): 19.32 MiB RSS, 1.783% CPU; see [measured benchmarks and 24-hour soak results](https://oxidepm.com/benchmarks/).

**Recipes** — [Install on Linux](docs/recipes/install-on-linux.md) · [Check processes, hold a start and approve an agent request](docs/recipes/core-status-hold-approve.md) · [Share a prebuilt engine checkout with OverlayFS](docs/recipes/engine-views.md)

**More docs** — [Run a Procfile](docs/PROCFILE.md) · [Reaping job survivors](docs/REAPER.md) · [Approval inbox](docs/APPROVALS.md) · [JSON process status](docs/STATUS-JSON.md) · [AI safety](docs/AI-SAFETY.md) · [Adapter protocol](docs/ADAPTER-PROTOCOL.md) · [Testing](docs/TESTING.md) · [Benchmarks](docs/BENCHMARKS.md)

## Installation

### Quick Install

The install script installs the latest release. Have `minisign` on `PATH` to verify the
release signature before installation. Without it, the script checks SHA-256 and reports
that the signature was skipped.

```bash
curl -fsSL https://raw.githubusercontent.com/oxidekit/oxidepm/prod/scripts/install.sh | sh
```

With `minisign` present, a missing signature is allowed only for an explicitly requested
release older than 0.4.0-rc.4, and only when GitHub returns HTTP 404 for the signature.
Set `OXIDEPM_VERSION` to the version or tag, for example
`OXIDEPM_VERSION=0.3.2 sh install.sh`. The script still checks SHA-256.

<details>
<summary><b>APT (Debian/Ubuntu)</b></summary>

Download the `.deb` from the [Releases page](https://github.com/oxidekit/oxidepm/releases):

```bash
# x86_64
sudo dpkg -i oxidepm_0.6.0_amd64.deb

# ARM64
sudo dpkg -i oxidepm_0.6.0_arm64.deb
```

</details>

<details>
<summary><b>Arch Linux</b></summary>

OxidePM is not on the AUR yet, and there is no pacman repository. Each release carries a PKGBUILD rendered by `scripts/render-pkgbuild.sh`; the file under `dist/aur` is only the template, with placeholders, and does not build from a clone. On Arch, use the [install script](#quick-install) or the release tarball, or build from source as described below.

</details>

<details>
<summary><b>From source</b></summary>

Use the Rust toolchain listed under [Requirements](#requirements).

```bash
git clone https://github.com/oxidekit/oxidepm
cd oxidepm
cargo build --workspace --release --locked

# Install binaries
cargo install --locked --path crates/oxidepm
cargo install --locked --path crates/oxidepmd
cargo install --locked --path crates/oxidepm-sandbox
```

A source build supports the `cmd` runtime. To use the language runtimes, copy
`share/oxidepm/adapters` from the release archive to the same path under your installation
prefix and import them as described under [Runtimes](#runtimes).

</details>

<details>
<summary><b>Download binaries and verify a release</b></summary>

Pre-built binaries available on the [Releases page](https://github.com/oxidekit/oxidepm/releases):

| Platform | Architecture | Download |
|----------|--------------|----------|
| Linux | x86_64 | `oxidepm-x86_64-unknown-linux-gnu.tar.gz` |
| Linux | ARM64 | `oxidepm-aarch64-unknown-linux-gnu.tar.gz` |

#### Verify a release download

0.4.0-rc.4 is the first signed release. Download the exact archive for your platform,
`checksums.txt`, and `checksums.txt.minisig` from the same release tag. Verify the
signature with a public key from the [release signing policy](SECURITY.md).
For `v0.6.0`, use the current key and require this command to succeed and print
exactly `oxidepm release checksums tag=v0.6.0`.

```sh
PUBLIC_KEY='RWQMeVEZKn2/BHzgJLldWbECE2BqKV4a0rmNXEzn5N0lxrSi/dDuFjHC'
minisign -V -H -Q -P "$PUBLIC_KEY" -m checksums.txt -x checksums.txt.minisig
```

For another signed release, require the trusted comment to match its full tag, including
the `v` prefix and any release candidate suffix. Set `ARCHIVE` to the exact filename
you downloaded and compute its SHA-256.

```sh
ARCHIVE=oxidepm-x86_64-unknown-linux-gnu.tar.gz
sha256sum "$ARCHIVE"
```

Compare the digest with the entry for that exact filename in the verified `checksums.txt`
before extracting the archive.
Place `oxidepm`, `oxidepmd` and `oxidepm-sandbox` in your prefix's `bin`, and copy
`share/oxidepm/adapters` to the same path under the prefix. Import the runtimes as shown below.

Releases before 0.4.0-rc.4 are unsigned and their `oxidepm update` does not verify
signatures, so upgrade from them with the manual install and verification steps above.

Use `oxidepm update` for standalone installs, including the install script’s default
`/usr/local/bin` location. If you installed a locally built package with `makepkg`, rebuild and reinstall it.
On Debian, `sudo apt upgrade oxidepm` applies only if the .deb came from an apt repository;
a .deb installed with `dpkg -i` is upgraded by installing the newer file.

After `oxidepm update`, restart the daemon and run `oxidepm adapter update --all`
to update your installed bundled adapters from the new release.

When upgrading from 0.3.2, keep a copy of your app configuration and stop the old daemon
before installing. The new daemon uses `state.db` and a versioned `saved.json`. Start
your apps from their configs and run `oxidepm save` to record the new state.

</details>

## Runtimes

<details>
<summary>How runtimes work and how to import them</summary>

`cmd` (a program and its arguments) is the one runtime the daemon runs by itself. `node`, `npm`,
`pnpm`, `yarn`, `python`, `go`, `rust` and `cargo` are provided by adapters (`runtime-node`,
`runtime-python`, `runtime-go` and `runtime-rust`): programs of their own that tell the daemon what
to run, while the daemon starts and supervises the app. They have no network and read none of your
files.

The release archive ships all adapters under `share/oxidepm/adapters` with
`index.json` and `SHA256SUMS`. The CLI and daemon verify the catalog and selected archives
against `SHA256SUMS` on import. The release archive's digest is listed in `checksums.txt`.
Import and enable the bundled runtimes offline with:

```bash
oxidepm adapter import --bundled --tag runtime --enable --yes
```

The install script attempts this import for you. Adapters use Landlock
and seccomp where the kernel supports them.
Until a runtime is imported, `oxidepm start app.js` fails with the adapter's name and the command
that imports it, and creates nothing. `examples/*.config.toml` that use node, python or go work as
soon as the runtimes are imported.

What the adapters do differently from the runners they replaced: `npm run` gets `--` before the
arguments, so `--port 80` reaches the script; a python command of several words is split the way a
shell splits it and the interpreter is the project's `venv` or `.venv` when there is one. Copied
interpreters work, as do virtual environments linked to the Python selected by a version-manager
shim on the app's `PATH`. A runtime adapter can also select an in-project environment configured
by the app's `VIRTUAL_ENV` setting. A cargo project is built with the app's environment and a time
limit, and `cargo metadata` names the binary and the target directory, so workspaces and an
in-project `target-dir` setting work. The build shows as `building`. The daemon rechecks the
digest of a built native executable before launching it from its on-disk file. This preserves
`/proc/self/exe` and `$ORIGIN`-relative library paths. A script that does not exist is reported by
the program that runs it, in the app's log.

</details>

## Optional adapters

<details>
<summary>Import, search and update adapters</summary>

Import and enable any adapter from the installed release bundle. For example:

```bash
oxidepm adapter import --bundled watch --enable
```

The command works offline and uses the release checksums. Review the permissions and confirm
the grant at the prompt. For unattended use, `--yes` applies to pure adapters such as the
runtimes. For broader grants, import first and run the printed
`oxidepm adapter enable <name> --accept <fingerprint>` command after reviewing the permissions.

With a network connection, the CLI can also find and import adapters by name from the signed
online catalogue:

```bash
oxidepm adapter search watch
oxidepm adapter import watch --enable
```

The catalogue is published with each final release at
`https://raw.githubusercontent.com/oxidekit/oxidepm/catalogue/index.json` and signed with the
release key (see [SECURITY.md](SECURITY.md)). It carries a sequence number and an expiry date and is
renewed before it expires. The CLI and daemon refuse a catalogue that is unsigned, expired, older than
one they have already seen, or out of step with its signature, and every archive is checked against
the hash the catalogue lists before it is unpacked. Adapters imported from the release bundle keep
updating from the bundle.

`--tag dev` selects `watch`, `check`, and `init`. Use `--tag deploy` for `git-start` and
`deploy`, `--tag ui` for `ui-web` and `ui-tui`, `--tag notifier` for `notifier`, and
`--tag exporter` for `exporter-prometheus`.

If you build an archive from the [adapter sources](https://github.com/oxidekit/oxidepm-adapters),
import the file using the digest from your build's `SHA256SUMS`:

```bash
oxidepm adapter import ./watch-0.6.0.tar.gz --sha256 <digest> --allow-reserved-name --enable
```

Use `--allow-reserved-name` for locally built adapters with reserved names, as shown above.

</details>

## Commands

<details>
<summary>Full command table, dry runs and selectors</summary>

| Command | Description |
|---------|-------------|
| `start <target> [--check]` | Start a process, or every app in a config file. For a single target, `--check` runs preflight through the check adapter |
| `git-start <url>` | Clone or update a repository and start it through the git-start adapter |
| `import procfile [path] [--project NAME] [--port BASE] [--stdout] [--force]` | Convert a `Procfile` or `Procfile.dev` into `oxidepm.config.toml` ([guide](docs/PROCFILE.md)) |
| `stop <selector>` | Stop process(es) |
| `reap <app\|--all> [--list]` | End recorded job survivors, or preview them with `--list` |
| `restart <selector>` | Hard restart process(es) |
| `reload <selector>` | Replace cluster instances one at a time, with a restart fallback for other targets |
| `scale <cluster> <n>` | Add or remove instances of a cluster |
| `hold <app> --reason <text> [--for <duration>] [--allow-crash-restarts]` | Park future launches of one app or cluster |
| `release <app>` | Clear a launch hold |
| `delete <selector>` | Remove from registry |
| `status [--more\|--daemon\|--lanes]` | Show status table (`--more` adds cwd, port and the policy markers; `--daemon` shows the daemon itself: audit log state, agent socket, warnings; `--lanes` prints JSON with a lane object for each app). With `--json` it prints [versioned status](docs/STATUS-JSON.md) |
| `policy set <selector> [--protected[=bool]] [--ai-control[=bool]]` | Change the policy markers of running apps without a restart, a cluster with its instances (see [AI-SAFETY](docs/AI-SAFETY.md)) |
| `logs <name> [-f]` | View/follow logs |
| `audit [--tail N] [--actor X] [--op X] [--since T] [--security]` | Read the audit log (works with the daemon down; `--json` prints one object per line; see [AI-SAFETY](docs/AI-SAFETY.md)) |
| `audit --verify [--security] [--expect-head HEX]` | Check the retained audit chain and optionally confirm it contains a journal checkpoint |
| `approvals <list\|show\|approve\|deny>` | List, inspect and decide requests from agents and adapters ([Approval inbox](docs/APPROVALS.md)) |
| `show <name> [--reveal]` | Detailed process info (`--reveal` also prints environment values and hook scripts) |
| `monit` | Provided by the `ui-tui` adapter ([install the adapter](#optional-adapters)): the terminal dashboard (a session verb that runs on your terminal) |
| `save [--force]` | Write `saved.json` from the apps that should be running (refused when that would blank a file that lists apps, unless `--force`) |
| `resurrect` | Start the apps that should be running and are not up (an app you stopped stays stopped), and add apps from `saved.json` that were deleted since |
| `startup [systemd]` | Generate autostart script. The systemd unit sets `TimeoutStopSec` to the daemon's shutdown budget (`daemon.toml`, 120 s by default) plus 40 s, and `KillMode=mixed`, so systemd sends the stop signal to the daemon alone and leaves it time to stop the apps in order; run `startup` again to get this in an existing unit |
| `check [target] [--fix] [--strict] [--set-env KEY=VALUE]` | Check project readiness through the check adapter |
| `flush <selector>` | Truncate the active log files (rotated files stay); a file that cannot be emptied is reported for that app |
| `describe <target>` | Show command without starting |
| `web [status\|new-key]` | Provided by the `ui-web` adapter ([install the adapter](#optional-adapters)): say where the web API listens, print its access key once, or replace the key |
| `notify status\|test\|events\|severity\|telegram\|remove` | Provided by the `notifier` adapter ([install the adapter](#optional-adapters)): show, test and configure the notification channels |
| `ping` | Check daemon health |
| `update [--version X] [--force]` | Install the latest release or an explicit version such as `0.6.0`. The updater verifies the signature and release tag of `checksums.txt` and checks the SHA-256 for the exact `oxidepm-<target>.tar.gz` asset before installation. A signed downgrade requires both an explicit `--version` and `--force`. The updater stops a running daemon, keeps the old files as `.pre-update`, and restores them if the new `oxidepm --version` fails. |
| `adapter <import\|list\|search\|info\|enable\|disable\|remove\|update>` | Manage adapters, the separate programs that add features: `import` fetches and verifies one and shows what it needs, `enable` gives it the rights you accept and starts it, `disable` stops it and takes its rights away, `remove` deletes its installed files (its state directory stays unless `--purge`), `update` installs a newer release or goes back to the previous one, and `list`, `search` and `info` show what is installed or what the catalogue offers ([Optional adapters](#optional-adapters)) |
| `init [dir]` | Generate a project config through the init adapter |
| `deploy <host>` | Pull code and restart processes over SSH through the deploy adapter |
| `diff <host>` | Show recent remote commits and working-tree changes through the deploy adapter |
| `env list/set/unset` | `list` shows the keys of an app's environment; `set` and `unset` are refused (the daemon cannot change a saved environment: use `--env` or the config file) |
| `top` | Real-time process resource monitor |
| `backup [--output file]` | Back up the saved process list, state database and adapter registry to a tarball |
| `restore <file>` | Restore from backup tarball (the daemon must not be running) |
| `completions <shell>` | Generate shell completions (bash/zsh/fish/elvish/powershell) |
| `man` | Generate man page |
| `kill` | Stop daemon and all processes |

**Global flags:** `--json` for machine-readable output, `-v` for verbose logging, `--dry-run` to see what a command would do and change nothing.

**Dry run:** `--dry-run` works on `start`, `stop`, `reap`, `restart`, `reload`, `scale`, `hold`, `release`, `delete`, `flush`, `save`,
`resurrect`, `kill` and `policy set`. The daemon returns a plan with targets, order and refusals.
`startup`, `update`, `backup` and `restore` also support it. An update preview verifies and unpacks
the download in a temporary directory, then removes it. `start --check` cannot be combined with
`--dry-run`.

The `init`, `git-start`, `deploy` and `diff` adapters run their previews through a running daemon.
`check` has no dry run. Use plain `check` to report findings without making project changes.

**Selectors:** Process name, ID, `all`, or `@tag` for groups.

**Terminal output:** on a terminal, tables and messages use colour, state marks (`●` online, `✗` errored)
and dim secondary text, and a narrow terminal drops the less important columns. Pipes, files,
`NO_COLOR`, `CLICOLOR=0` and `TERM=dumb` get plain text with no escape sequences and no marks.
`COLORTERM=truecolor` selects the 24-bit palette; otherwise the 16 terminal colours are used. A locale
that is not UTF-8 gets ASCII marks. `CLICOLOR_FORCE=1` forces colour. Scripts should read `--json`.

</details>

## Start Options

<details>
<summary>Git clone, config, watch, clusters, states, holds, reaping, restarts, dependencies, limits, health checks and hooks</summary>

### Git clone and start

Start the daemon with `oxidepm resurrect` if it is down, then import and enable the [`git-start`
adapter](#optional-adapters). The adapter keeps clones in its own state
directory and prints the commit it prepared. It fetches and updates an existing checkout when
online. `--offline` uses an existing checkout. `--install` opts into npm dependency installation.
Lifecycle scripts require `--allow-scripts` as well. `--no-start` prepares the checkout without
starting an app, and `--dry-run` prints the plan without cloning, installing or starting.

```bash
oxidepm git-start https://github.com/user/repo
oxidepm git-start https://github.com/user/repo --branch develop --install --no-start
oxidepm --dry-run git-start https://github.com/user/repo
```

### Process Configuration

```bash
oxidepm start ./app \
  --name my-app \
  --env NODE_ENV=production \
  --env-file .env.production \
  --env-inherit \
  --tag api \
  --delay 5000 \
  --max-uptime 24h \
  --max-restarts 10 \
  --restart-delay 1000
```

### File watching

Import and enable the [`watch` adapter](#optional-adapters).
Opt in for each app in its config. Paths are relative to the app's working directory.

```toml
[apps.adapters.watch]
paths = ["src"]
ignore = ["generated/*"]
debounce_ms = 200
```

Omit `paths` to watch the app's working directory. The adapter adds your patterns to
its default ignores, including `.git`, `node_modules` and `target`. Replace the
legacy `--watch`, `watch` and `ignore` settings with this table.

An app does not get the daemon's environment: it gets `PATH`, `HOME`, `USER`, `LOGNAME`,
`SHELL`, `LANG`, `LC_*`, `TZ` and `TMPDIR`, then `--env` and `--env-file`, and the daemon sets
`OPM_APP_ID` and `OPM_APP_NAME` (`OPM_INSTANCE_ID` for a cluster instance). `--env-inherit` gives the
app the daemon's whole environment instead (the environment of the daemon, not of the shell
that ran `oxidepm start`). Build steps (`cargo build`, `rustc`) always get the daemon's environment.

### Clustering

```bash
# Run 4 instances with automatic port assignment
oxidepm start ./server -i 4 --port 3000
```

A cluster is a parent (`web`, no process) and one app per instance (`web-0`, `web-1`, ...); at most 256 instances and a cluster name of at most 59 characters. Instance `i` gets port `port + i`, or `port_range` start `+ i` (the range must hold every instance, and `port` and `port_range` together are refused). The cluster is created all at once: a name that is already taken (`web-1` included) refuses the start with `E_APP_EXISTS` and writes nothing, and if an instance cannot launch on that first start the whole cluster is deleted again and the instance's error is returned. Starting a cluster that exists starts only the instances that are at rest (`stop web-1`, then `start web` brings back `web-1` and leaves the others running); if one of them fails to launch it stays `errored` and the others are not touched. `start` cannot change the instance count (`E_INVALID_SPEC`; use `oxidepm scale` for a cluster, or delete and recreate to switch between a single app and a cluster). `delete` of a cluster removes the parent and all instance rows in one transaction before any instance is stopped. A tag or `all` that matches a cluster and its instances acts on the cluster once; `web-1` by name acts on that instance only.

#### Scale

```bash
oxidepm scale web 4
oxidepm scale web 2
oxidepm --dry-run scale web 4
```

`oxidepm scale <cluster> <n>` adds or removes cluster instances without deleting and recreating the cluster. Scale applies only to clusters (single apps are refused). `n` must be between `1` and `256` (instance `0` is never removed). When the cluster uses `port_range`, `n` cannot exceed the range size; when it uses a base `port`, `port + n - 1` must fit in a 16-bit port number.

- **Scale up:** Adds `<cluster>-<i>` for each new index `i` with port `port + i` (or `port_range` start `+ i`), inserts the child rows and updates the parent spec in one database transaction, and inherits the cluster's policy markers and desired state. A stopped cluster creates the new instances stopped. A running cluster starts them and waits for every new instance to reach `running` (health check passed, or started when no health check is configured) for up to `max(60 s, 2 * start_period + interval * retries)` capped at `600 s`.
- **Unhealthy or timed-out scale-up:** If a newly added instance fails its health check, exits errored, or does not reach `running` in time, OxidePM does **not** roll back automatically so an operator can inspect the failing instance. The command returns an error naming the non-running instance(s), stating that the cluster now has `n` instances of which `k` are not running, and noting that `oxidepm scale <cluster> <old>` returns to the previous count. Launch failures before the process starts (such as a name collision or unwritable log path) still roll back cleanly with no rows or processes left behind.
- **Scale down:** Removes the highest-indexed instances first (`<cluster>-(old-1)` down to `<cluster>-n`), stopping each gracefully through the normal stop path (`kill_timeout`) before deleting its row and updating the parent spec in one transaction. The response lists the removed instance names in order. If stopping an instance fails, scale-down stops immediately without removing any further instances and reports how many were already removed.
- **Holds and persistence:** An active launch hold on the cluster refuses a scale-up that would start processes, while still allowing scale-down. The new instance count is persisted in `state.db` and written by `oxidepm save`, so it survives daemon restarts and `oxidepm resurrect`.
- **Dry run:** `oxidepm --dry-run scale <cluster> <n>` previews `from` and `to`, the instance names and ports to add or the instance names to remove in order, and any refusal from a hold, port range or name collision without starting, stopping or writing anything.
- **Protocol:** Over IPC, `scale` sends `{"type":"scale","selector":...,"instances":n}` and receives `{"type":"scaled","count":...,"items":[...],"from":...,"to":...}`. Older daemons answer with an unknown-request error.

#### Reload

Rolling reload keeps the service up behind a router that honours the drain
command. The container proof ran three backends under load with the reference
router. [Container test](scripts/container-reload-test.sh) ·
[Reference router](scripts/tests/ref_router.py)

`oxidepm reload <cluster>` replaces instances one at a time in instance order.
The cluster needs at least two running
instances to begin the roll. OxidePM checks that another instance is running
before restarting each one and waits for the replacement to reach `running`.
A [health check](#health-checks) is strongly recommended for each instance. With no health
check, OxidePM considers the replacement running as soon as it starts.

Set optional commands under `[apps.reload]` to coordinate traffic with an
external router or load balancer.

- `drain_cmd` runs before OxidePM stops the old process. Have it tell the router
  to stop sending new requests to that instance and wait for in-flight work to
  finish. The router can keep sending requests to a stopping instance until it
  acts on the drain command.
- `ready_cmd` runs after the replacement reaches `running`, including its
  first successful health check if configured. Use it to return that instance
  to the router before OxidePM moves to the next one.

The external router or load balancer switches traffic. OxidePM stops the old
copy before starting the new copy of the same instance on the same port when one is configured.
Each copy opens its own listener. Port and socket handover are unsupported.

Both commands run as `sh -c` in the instance's working directory. They get the
same base environment as health scripts, the instance's configured environment
(including `PORT` when assigned), and `OPM_APP_ID` and `OPM_APP_NAME` for the
instance. OxidePM also sets the following variables.

| Variable | Value |
|----------|-------|
| `OXIDEPM_RELOAD_APP` | Cluster name |
| `OXIDEPM_RELOAD_INSTANCE` | Zero-based instance index |
| `OXIDEPM_RELOAD_PORT` | Instance port, or an empty value when no port is assigned |
| `OXIDEPM_RELOAD_PHASE` | `drain` or `ready` |

Each command must be nonblank, at most 4096 bytes and free of NUL bytes.
`drain_timeout_secs` defaults to 30. `ready_timeout_secs` defaults to 60 and
applies separately to reaching `running` and to `ready_cmd`. Both accept
1 to 600 seconds. Use `oxidepm show <app>` to see the stored settings and
`--reveal` to see the command text. Scripts must finish their work before
exiting. On exit or timeout, OxidePM sends SIGTERM to the script's process
group, allows up to 500 ms for it to exit, and kills anything left in the group.

If a drain command fails or times out, the old instance stays up and the roll
stops. If a restart fails, the instance stops while waiting for readiness, or the
readiness deadline expires, the error names that instance. A replacement that is
still alive stays under its normal supervision. If a ready command fails or
times out, OxidePM leaves the replacement running under normal supervision. Later instances are untouched by
the roll on these errors. Any earlier replacements stay in place.

A cluster with only one running instance returns a busy error before it runs
any command or restarts an instance. If an instance crashes while waiting its
turn, its normal restart policy can bring it back. The roll can continue if it
recovers before its turn. If the instance is still in backoff at its turn,
OxidePM names it in the error and leaves the automatic restart scheduled.
If no other instance is running when OxidePM checks before
a restart, the roll stops with an error that names the instance it was about
to replace. A hold stops the roll before the next restart. Stop, delete and
daemon shutdown cancel the roll and end the affected processes. A second
reload or restart of the same cluster returns a busy error while the roll runs.

For a single app, including an instance selected by its own name, or a cluster
with no running instances, reload falls back to restart with a warning.

> `Graceful reload is unavailable for '<app>' because <reason>. Restarting instead. Service may be interrupted.`

To try a rolling reload locally, copy
[`ref_router.py`](scripts/tests/ref_router.py) and
[`reload_backend.py`](scripts/tests/reload_backend.py) into a working directory.
The example uses Python 3 and `curl`. Run the reference router on
`127.0.0.1:8080` in one terminal.

```sh
printf '%s\n' 8100 8101 8102 > ports
python3 ref_router.py serve
```

In another terminal in the same directory, save this configuration as `reload.toml`.

```toml
[[apps]]
name = "app"
mode = "cmd"
binary = "python3"
args = ["reload_backend.py"]
instances = 3
port = 8100
restart = "never"

[apps.health_check]
script = 'curl --fail --silent --max-time 1 "http://127.0.0.1:$PORT/health"'
interval_secs = 1
start_period_secs = 1
retries = 1

[apps.reload]
drain_cmd = '''
touch "drain.$PORT" || exit 1
while count=$(curl -fsS --max-time 1 "http://127.0.0.1:8080/in-flight/$PORT"); do
    [ "$count" = 0 ] && exit 0
    sleep 0.02
done
exit 1
'''
ready_cmd = 'rm "drain.$PORT"'
ready_timeout_secs = 8
```

```sh
oxidepm start reload.toml
```

Once all three instances are running, send requests to the router while reloading.

```sh
oxidepm reload app
```

### Process states

`status` shows one of: `waiting` (a start is accepted and waits for a hold, `depends_on` or `startup_delay_ms`), `building`, `starting` (spawned, health check not yet passed), `online` (`running`), `unhealthy` (alive, health check failing), `backoff` (crashed, an automatic restart is scheduled), `stopping`, `stopped` and `errored` (crash loop, launch failure or an exit that is not restarted). A stop acts on every state except `stopped` and `errored`: it also cancels a pending start, a build and a pending restart. `start` of an app that is not at rest (anything but `stopped` and `errored`, `backoff` and `waiting` included) is refused with `E_APP_EXISTS` and changes nothing.

Use [`oxidepm status --json`](docs/STATUS-JSON.md) for versioned process status, tree metrics and output age in one request. `--lanes` adds a lane object to each app.

The daemon also samples each live app's process tree for total CPU, resident memory and process count. It follows parent links, the app's process group and any app-owned session, and uses a separate cgroup v2 subtree when identifiable. Sampling considers up to 32,768 processes from `/proc` per pass, includes each app's leader separately, and walks at most 64 parent links from each known member and includes up to 4,096 processes per app. Summed resident memory counts shared pages once per process. The daemon records when bytes last arrived on stdout or stderr. Output age counts from capture start until the first bytes arrive and from the latest bytes after that.

### Hold and release

```bash
oxidepm hold worker --reason "Waiting for maintenance" --for 30m
oxidepm status --json
oxidepm release worker
```

Use one app name or ID. Use the cluster name to hold all its instances.
A hold leaves any running child in place. A restart or reload of a held live app returns
`E_BUSY`, and cron skips held ticks. An accepted start waits until release or expiry.
`stop` cancels that start and keeps the hold. Deleting the app removes its hold.

Without `--for`, the hold lasts until release. Holds survive daemon restarts.
Use `--allow-crash-restarts` to allow automatic replacements allowed by the restart policy
after an ordinary exit. Replacements after health or resource enforcement still wait.
The reason appears in status for every reader. Use a short operational reason without secrets.

### Reap job survivors

`oxidepm reap worker --list` shows recorded processes still alive after an app or build job
ends. Run `oxidepm reap worker` to end them, or use `--all` to select every app. Set
`reap_on_exit = true` in an app's configuration to clean up automatically. Holds allow
cleanup to proceed. Set `reaper_cgroup = "auto"` in `daemon.toml` to discover detached
descendants through a delegated Linux cgroup. See [Reaping job survivors](docs/REAPER.md).

### Crash restarts

A crashed app waits in `backoff` and is restarted automatically unless `--no-autorestart` or the config key `restart` says otherwise. `restart` is `on-crash` (the default: a non-zero exit or death by a signal is restarted, an exit with code 0 is not and leaves the app `errored`), `always` (any exit is restarted) or `never`. A restart caused by a memory or uptime limit, by a health check with `action = "restart"` or by a launch that failed during a restart ignores both settings. The delay is `restart_delay` (default 500 ms) for the first restart and doubles for every crash in a row, up to `max_restart_delay` (default 60000 ms). A run of `stable_uptime` seconds (default 60) starts the delay over. More than `max_restarts` (default 15) restarts inside any `crash_window` seconds (default 600) are a crash loop: the app ends `errored` with `last_error = "crash loop: N exits in W s"`. A launch that fails during an automatic restart (the program is gone, a log file cannot be opened) is one more attempt with a longer delay, not the end. `start` and `restart` by hand give the app a fresh budget. The daemon's status data carries the attempt, the time of the next restart and `last_error`. In a config file the keys are `restart_delay`, `max_restart_delay` (ms), `stable_uptime` and `crash_window` (seconds).

### Dependencies

`depends_on = ["db"]` (config file) makes an app wait for the apps it names. The checks run when the app is started:

- a name that is not registered is refused at once (`E_DEPENDENCY_MISSING`), so is a cycle (`E_DEPENDENCY_CYCLE`, the message names it), and a single `start` of an app whose dependency is `stopped` or `errored` right now is refused with the remedy (`E_DEPENDENCY_FAILED`: "dependency 'db' is stopped; start it first"). This check is skipped for an app that is already up (or a cluster whose instances all are): starting it again is answered `E_APP_EXISTS` whatever its dependencies are doing, in a single start and for each app of a config file started again;
- otherwise the start is accepted and the app shows `waiting` until every dependency is `running`. The start returns at once, nothing else is blocked, and a `stop` cancels the wait.

The wait fails closed. A dependency that ends `errored` (or is deleted) fails the dependent at once, and so does `depends_timeout` (seconds, 1 to 3600, default 60): the app ends `errored` with `last_error = "dependency 'db' not running after 60s"` (`E_DEPENDENCY_TIMEOUT`) and is never launched. `depends_fail_open = true` turns that timeout into a warning and a launch; it is discouraged. Once an app is running, a later failure of its dependency does not touch it.

The wait applies to a start or restart by hand of an app that was at rest. A `restart` of an app that is up, and every automatic restart (crash, limit, cron, health), skip it: a crashed app comes back through the normal backoff even while its dependency is down. An app that waits holds no build slot; at most `launch_concurrency` apps (default 4, `daemon.toml`, 1 to 64) build and spawn at once, so a reboot does not run twenty builds together.

`oxidepm start <config file>` sends the whole file as one batch, so an app may be listed before its dependencies; each app gets its own result (an app that cannot start does not stop the others, but the apps that depend on it are refused too). `resurrect` starts the saved apps the same way. `stop all` (and a tag) stops dependents before their dependencies, layer by layer; the daemon's shutdown does the same within its time budget.

### Memory and uptime limits

`--max-memory <MB>` and `--max-uptime <duration>` (`max_memory_mb`, `max_uptime_secs` in a config file) replace a child that is over the limit: the daemon stops its process group, waits the restart delay and starts it again with the same plan. A limit restart ignores the `restart` setting and `no_autorestart`, and a run of 5 seconds or more never counts towards `max_restarts`, so a periodic restart (`--max-uptime 24h`) cannot end in a crash loop; a limit that fires within 5 seconds of every start is counted like a crash and the breaker ends it. A `stop` or `restart` by hand always wins over a limit restart that is still on its way. Memory is sampled every 2 seconds from the resident size of the app's first process (the one the daemon started): with `npm start` that is `npm`, not the `node` child under it, so give a wrapped app the limit of the wrapper or start the program directly. Uptime counts from the launch.

### Health Checks

```bash
# HTTP health check
oxidepm start ./server --health-check http://localhost:3000/health

# Script-based health check
oxidepm start ./server --health-check ./check-health.sh
```

A check runs every `interval_secs` (default 30), a probe times out after `timeout_secs` (default 5) and an HTTP check passes on status 200 unless `expected_status` lists others. An HTTP check does not follow redirects: a 301 is a failure unless it is listed in `expected_status`. In a config file a check is exactly one of `http_url`, `tcp` (`"host:port"`, healthy when the connection is accepted) or `script`.

An app with a check is `starting` until its first probe has passed; the first probe runs `start_period_secs` (default 5) after the launch, then one every `interval_secs`. After `retries` failures in a row the app is `unhealthy` (the hooks `on_error` and the `health_check` notification fire once for that streak) and goes back to `running` when a probe passes again. The child is left alone unless the check sets `action = "restart"`, which replaces it with an automatic restart.

### Event Hooks

Keep `notify.sh` in the app's working directory for this example.

```bash
oxidepm start ./app \
  --on-start "./notify.sh started" \
  --on-stop "./notify.sh stopped" \
  --on-crash "./notify.sh crashed" \
  --on-restart "./notify.sh restarted"
```

The command line has the four hooks above. A config file also has `on_error`, which runs when the app ends `errored` or turns `unhealthy`. A hook runs as `sh -c` in the app's working directory, in its own process group, with a 30-second timeout. Its output is appended to `~/.oxidepm/logs/<name>-hooks.log`. It gets `PATH`, `HOME` and a few other basics from the daemon, the app's own `env`, and `OPM_APP_ID`, `OPM_APP_NAME`, `OPM_EVENT`, `OPM_PID`, `OPM_EXIT_CODE`, `OPM_REASON` and `OPM_RESTARTS` (where they apply). The same restricted environment applies with `--env-inherit`.

If the hook shell exits on its own, any background work it started can
continue. If the hook times out, OxidePM kills its process group. On daemon
shutdown, OxidePM gives active hooks time to finish and kills the groups of
hooks that are still running when that time is up.

Script health checks use the same environment and run in the app's directory.
When a health probe shell exits or times out, OxidePM sends SIGTERM to its
process group, allows up to 500 ms for it to exit, and sends SIGKILL to any
remaining members. Wait for all work the probe starts before exiting.

</details>

## Configuration File

<details>
<summary>Config file reference</summary>

To import an existing `Procfile` or `Procfile.dev`, see [Run a Procfile with OxidePM](docs/PROCFILE.md).

Create `oxidepm.config.toml` or `ecosystem.config.toml`:

```toml
[[apps]]
name = "api"
mode = "cargo"
cwd = "./api"
env = { RUST_LOG = "info" }
tags = ["backend"]

[[apps]]
name = "web"
mode = "npm"
script = "start"
cwd = "./web"
env_file = ".env"
instances = 2
port = 3000

[[apps]]
name = "worker"
mode = "node"
script = "worker.js"
max_restarts = 5
restart_delay = 2000
depends_on = ["api"]              # Wait for API to be running first (see Dependencies)
restart_cron = "0 4 * * *"        # Restart daily at 4am

# Log rotation (optional — defaults: 10MB, 5 files, no compression)
log_max_size = "50mb"
log_max_files = 10
log_compress = true
```

Start all apps:

```bash
oxidepm start oxidepm.config.toml
```

Also supports YAML and JSON formats. Config files are checked strictly: an unknown
key, a bad cron expression or log size, an unusable health check, a missing
`env_file`, or a `script` whose runtime cannot be inferred from its extension is
reported with the app name before anything starts. Set `runtime` or its alias `mode`
when the extension is ambiguous. Cron expressions use the usual 5 fields (UTC; Sunday is 0 or 7).

The keys of an app are `name`, `runtime` (alias `mode`), `script`, `bin`, `binary`, `cwd`, `args`, `env`,
`secret_env` (mapping environment variable names to secret references; see [AI-SAFETY](docs/AI-SAFETY.md#secrets)),
`env_file`, `instances`, `port`, `port_range` (`start`, `end`), `tags`, `depends_on`,
`depends_timeout`, `depends_fail_open`, `restart` (`on-crash`, `always`, `never`),
`no_autorestart`, `max_restarts`, `restart_delay`, `max_restart_delay`, `stable_uptime`,
`crash_window`, `kill_timeout`, `reap_on_exit` (default `false`; see [Reaping job survivors](docs/REAPER.md)),
`max_memory_mb`, `max_uptime_secs`, `restart_cron`,
`log_max_size`, `log_max_files`, `log_compress`, `protected`, `ai_control` (see
[AI-SAFETY](docs/AI-SAFETY.md)), the tables `health_check` (`http_url`,
`tcp` or `script`, plus `expected_status`, `interval_secs`, `timeout_secs`, `retries`,
`start_period_secs`, `action`), `hooks` (`on_start`, `on_stop`, `on_restart`,
`on_crash`, `on_error`) and `reload` (`drain_cmd`, `ready_cmd`, `drain_timeout_secs`,
`ready_timeout_secs`), and per-app adapter options such as `[apps.adapters.watch]`.
Use a single-app `start` for `--delay` and `--env-inherit`. The top-level
`adapters` and `policy` tables are reserved and must be empty. Move legacy
`watch`, `ignore` and `ignore_patterns` to the watch adapter, and use `git-start`
for Git checkouts. For legacy `setup`, run `oxidepm check --fix` separately.
Preflight is opt-in through `start --check`, so remove old `no_check` keys.

A config file is read only by `oxidepm start <file>`. The daemon keeps the spec an app was
started with: `restart` and `reload` reuse it, and `start` of an app that is up is refused.
To apply a changed file, `stop` the app and start the file again (an app that is at rest
takes the new spec).

`daemon.toml` in the data directory holds the daemon's own settings: `shutdown_budget_secs`
(10 to 900, default 120), `launch_concurrency` (1 to 64, default 4), `agent_socket`
(default `true`, see [AI-SAFETY](docs/AI-SAFETY.md)), `reuse_plan` (default `true`),
`approval_max_ttl_secs` (1 to 3600, default 3600), `approval_allow_noninteractive` (default
`false`; allows non-interactive main-socket approval decisions when explicitly enabled), and
`reaper_cgroup` (`"off"` or `"auto"`, default `"off"`; see [Reaping job survivors](docs/REAPER.md)). On
resurrection or automatic relaunch, the daemon can reuse an adapter's saved plan when the
adapter's view of the app is unchanged, the same adapter is enabled with the same version and
executable, and the plan passes current validation. A pinned executable must still match its
saved digest. The daemon uses a valid plan with no build steps immediately. For a plan with
build steps, the daemon consults the adapter first and warns if an outage leads it to use the
saved plan. Set `reuse_plan = false` to require fresh preparation on every launch. A manual
start or restart always requests fresh preparation. An unknown key or a value out of range
keeps the daemon from starting.

</details>

## Project init

<details>
<summary>Generate a project config</summary>

Start the daemon and enable the [`init` adapter](#optional-adapters).
It detects Cargo, Node.js, Python and Go projects and writes `oxidepm.config.toml` within
the current directory or a subdirectory. An existing config is preserved.

```bash
oxidepm --dry-run init ./my-project
oxidepm init ./my-project
```

</details>

## Deploy

<details>
<summary>Deploy over SSH</summary>

Start the daemon and enable the [`deploy` adapter](#optional-adapters).
Both `deploy` and `diff` require noninteractive SSH authentication and a host key already in
`known_hosts`. If you use an SSH agent, set `SSH_AUTH_SOCK` in the daemon's environment.
An enforced pathname socket grant requires Linux Landlock ABI 9 or later and a socket owned
by the daemon user outside the OxidePM home.

```bash
oxidepm deploy user@myserver --cwd /srv/myapp
oxidepm deploy user@myserver --cwd /srv/myapp --branch main --post "npm run build" --restart api
oxidepm --dry-run deploy user@myserver --cwd /srv/myapp
```

Deploy pulls from `origin` using the current branch on the remote checkout unless
`--branch` is given. It runs the optional post-deploy command and then restarts the chosen
selector (default `all`) using `oxidepm` or the path given by `--remote-bin`. A restart
failure exits with status 3 after any successful pull and post-deploy command. A dry run
shows the SSH commands without connecting.

</details>

## Environment Management

<details>
<summary>Environment keys and values</summary>

```bash
# List environment variables for a process
oxidepm env list my-app

# Set or remove a variable: refused for now
oxidepm env set my-app NODE_ENV=production
oxidepm env unset my-app DEBUG
```

`env set` and `env unset` print an error and change nothing, because the daemon has no request that changes the environment of a saved app. Pass `--env KEY=VALUE` when starting the app, or set `env` in the config file and start the file again.

`status`, `show`, `describe` and `env list` do not show environment values: the daemon replaces every value with `<redacted>` (keys stay visible), and hook and health-check scripts show as `<set>`. `oxidepm show <name> --reveal` is the one way to see them; the daemon writes a line to its log each time it is asked to.

### Secrets

Spawn-time secret references are off by default and require enabling a secrets provider adapter (an adapter that serves `provider.secret`). Instead of placing plaintext credentials in `[apps.env]`, map environment variable names to reference names under `[apps.secret_env]`:

```toml
[[apps]]
name = "api"
binary = "./api"

[apps.secret_env]
DB_PASSWORD = "prod.db.password"
```

When a human operator starts or restarts the app, the daemon resolves each reference through the enabled provider adapter and passes the value only to the child process environment — never to `state.db`, `saved.json`, build steps, hooks, probes, audit logs, or `show --reveal`. Managed stdout/stderr logs and live log streams scrub resolved secret literals before writing to disk. See [AI safety — Secrets](docs/AI-SAFETY.md#secrets) and [Adapter protocol — Secret provider](docs/ADAPTER-PROTOCOL.md#secret-provider) for the rules and threat-model limits.

</details>

## Preflight checks

<details>
<summary>Check project readiness</summary>

Start the daemon and enable the [`check` adapter](#optional-adapters).
It checks dependencies, lockfiles and environment files, and reports configured ports.
A loopback listener is reported as a conflict. Checking other interfaces and suggesting
a free port require permission to bind test sockets. If the sandbox denies those binds,
an inconclusive check is a warning. Add `--strict` to fail on warnings.

```bash
oxidepm check ./my-app --strict
oxidepm start ./my-app --check
(cd my-app && oxidepm check --fix --set-env PORT=3000)
```

`start --check` runs preflight before starting a single target and stops if it fails.
For a config file, run `check` on the project separately. `--fix` can install Node dependencies
and create `.env` from a template. `--set-env KEY=VALUE` sets an entry in `.env`.
Run these write options from the project directory or a parent directory.

</details>

## Notifications

<details>
<summary>Telegram, Discord, Slack and webhooks</summary>

[Import and enable the `notifier` adapter](#optional-adapters) to send notifications.

It listens to the lifecycle events of the daemon (start, stop, restart, crash, crash loop, memory
limit, failed health check) and sends them to Telegram, Discord, Slack and a signed HTTP webhook.
Its configuration is `config.toml` in its own state directory (`oxidepm notify status` prints the
path), not in the home directory, and `oxidepm backup` does not include it because it holds tokens:

```toml
events = ["crash", "restart"]   # empty or absent: every event
min_severity = "warning"        # info | warning | critical

[telegram]
bot_token_env = "OXIDEPM_TELEGRAM_TOKEN"   # read from the daemon's environment; or bot_token = "..."
chat_id = "-100123456789"

[discord]
webhook_url = "https://discord.com/api/webhooks/123456/abcdef..."

[slack]
webhook_url = "https://hooks.slack.com/services/T00/B00/xxx..."

[webhook]
url = "https://your-server.com/alerts"
secret = "your-hmac-secret"   # signs every request (X-OxidePM-Signature)
```

```bash
oxidepm notify telegram --chat YOUR_CHAT_ID   # the token comes from OXIDEPM_TELEGRAM_TOKEN or bot_token; never from the command line
oxidepm notify events --set crash,restart,health_check
oxidepm notify severity warning
oxidepm notify test      # sends to every channel whatever the filters say; exits non-zero if one fails
oxidepm notify status    # the channels, the filters, and whether the file is usable
```

Without the adapter `oxidepm notify` prints how to install it and no notifications are sent.

</details>

## Web API & Prometheus

<details>
<summary>REST API, WebSocket and metrics</summary>

The REST API and the WebSocket are served by the `ui-web` adapter, a separate program that `oxidepmd` supervises. Every call it receives is passed to the daemon as the actor `adapter:ui-web`, so the daemon's policy and audit log apply to it. [Import and enable the adapter](#optional-adapters).

```bash
oxidepm web              # where it listens, and its access key (shown once)
```

* It listens on `127.0.0.1:9615`. Every request, loopback included, needs the access key (`X-API-Key` header); only `/api/health`, which answers `{"ok":true}`, needs none. The first start makes a random key in the adapter's `config.toml` (mode 0600); `oxidepm web new-key` replaces it. A browser WebSocket sends the key as the subprotocol `oxidepm-key.<key>` (offered together with `oxidepm.v1`), never in the URL.
* The `Host` header must be the bound address, and `Origin` must be absent or the one `origin` set in `config.toml`, on every request that changes something and on the WebSocket upgrade; so a web page you visit cannot drive the API, even by DNS rebinding.
* By default it works on the apps that list `ui-web` under `adapters` (the scope `opted-in`), at the `lifecycle` level: it shows every app and restarts, stops and reloads the opted-in ones, and **cannot create apps, delete them or flush logs** (`POST /api/processes` answers 403 with the reason). `DELETE /api/processes/all` needs `{"confirm":"all"}` or `?confirm=all`.
* There is no TLS: put a reverse proxy in front for anything but a trusted network, and list its host name under `allowed_hosts` in `config.toml`.
* The adapter's `/metrics` is gone from here: Prometheus metrics come from the `exporter-prometheus` adapter (below).

### Endpoints

| Endpoint | Method | Key | Description |
|----------|--------|------|-------------|
| `/api/health` | GET | No | `{"ok":true}` |
| `/api/processes` | GET | Yes | All processes status (asked of the daemon once a second at most) |
| `/api/processes` | POST | Yes | Start an app (`name`, `command`, absolute `cwd`, `runtime` (default `cmd`), `args`, `env`, `instances`, `port`). Requires `admin` (403 without it). Enabling `admin` requires an interactive terminal because it gives the adapter full control of your user account through apps that run as children of the daemon with your rights. |
| `/api/processes/:selector` | GET | Yes | Single process details |
| `/api/processes/:selector` | DELETE | Yes | Delete process (the daemon refuses it below the `admin` level) |
| `/api/processes/:selector/stop` | POST | Yes | Stop process |
| `/api/processes/:selector/restart` | POST | Yes | Restart process |
| `/api/processes/:selector/logs?lines=N` | GET | Yes | Process logs; `@tag` returns the lines of every app with the tag |
| `/api/ping` | GET | Yes | Ask the daemon whether it is alive |
| `/api/save` | POST | Yes | Save process list (the daemon refuses it below the `admin` level) |
| `/api/resurrect` | POST | Yes | Start the saved apps that are not up (the daemon refuses it below the `admin` level) |
| `/ws` | WebSocket | Yes | The daemon's lifecycle events as they happen (`{"type":"event","kind":"stopped","app":{...},...}`) |

Errors are `{"success":false,"error":"...","code":"E_..."}` with the HTTP status the code deserves (403 `E_POLICY_DENIED`, 404, 429, 503 when the daemon cannot be reached).

### Prometheus Metrics

Prometheus metrics are served by the `exporter-prometheus` adapter, a separate program that `oxidepmd` supervises. It has read access only: on each scrape it asks the daemon for the status of the apps (at most once a second) and never touches them.

[Import and enable the adapter](#optional-adapters).

It listens on `127.0.0.1:9616` and exports the Prometheus text exposition format:

```
oxidepm_up 1
oxidepm_processes_total 3
oxidepm_process_up{name="api",id="0",mode="node"} 1
oxidepm_process_uptime_seconds{name="api",id="0",mode="node"} 86400
oxidepm_process_restarts_total{name="api",id="0",mode="node"} 0
oxidepm_process_memory_bytes{name="api",id="0",mode="node"} 524288000
oxidepm_process_cpu_percent{name="api",id="0",mode="node"} 2.30
```

Label values are escaped. If the daemon cannot be asked the answer is HTTP 503 with only `oxidepm_up 0`, so a stopped daemon does not look like a healthy host with no apps. `/metrics` is the only path. An address that is not loopback needs a `key` in the adapter's `config.toml` and every request must then send `Authorization: Bearer <key>`; without a key the `Host` header must be a loopback name. Add to your `prometheus.yml`:

```yaml
scrape_configs:
  - job_name: 'oxidepm'
    static_configs:
      - targets: ['127.0.0.1:9616']
```

</details>

## VS Code Extension

<details>
<summary>Editor extension</summary>

Manage OxidePM processes directly from VS Code with the [OxidePM extension](https://github.com/oxidekit/oxidepm-vscode):

- Sidebar process explorer with status, port, CPU, memory, uptime
- Start / Stop / Restart via context menu and command palette
- Real-time log viewer via WebSocket streaming
- Status bar showing online/total process count
- Crash and restart notifications with action buttons

**Install:**
```bash
# Download .vsix from releases and install
code --install-extension oxidepm-0.1.1.vsix

# Or clone and build from source
git clone https://github.com/oxidekit/oxidepm-vscode
cd oxidepm-vscode && npm install && npm run build
npx vsce package && code --install-extension oxidepm-*.vsix
```

Requires the `ui-web` adapter to be running (`oxidepm web` shows where it listens and prints its access key once).

</details>

## TUI Dashboard

<details>
<summary>Terminal dashboard</summary>

The dashboard is the `ui-tui` adapter, a separate program that `oxidepmd` starts on your terminal for as long as the dashboard is open. It stops and restarts apps as the actor `adapter:ui-tui`, so the daemon's policy and audit log apply to it, and it asks for `y` or `n` before it does either.

[Import and enable the adapter](#optional-adapters), then run `oxidepm monit`.

Real-time monitoring dashboard with:
- Process list with CPU and memory
- Details of the selected app
- Log viewer that follows the log and scrolls (arrow keys, PageUp, PageDown, End)
- Stop and restart, each confirmed with `y`
- Errors from the daemon in the status line (a protected app, a refused request)
- Keyboard navigation: `Tab` switches the view, `q` quits

It needs a terminal for both input and output, and it takes no arguments.

</details>

## Shell Completions

<details>
<summary>Bash, Zsh and Fish completions</summary>

```bash
# Bash
oxidepm completions bash > /etc/bash_completion.d/oxidepm

# Zsh
oxidepm completions zsh > ~/.zfunc/_oxidepm

# Fish
oxidepm completions fish > ~/.config/fish/completions/oxidepm.fish
```

</details>

## Backup & Restore

<details>
<summary>Back up and restore daemon state</summary>

Migrate the saved process list, state database and adapter registry to another machine:

```bash
# Export
oxidepm backup --output my-server-backup.tar.gz

# Transfer and restore
scp my-server-backup.tar.gz user@newserver:~
ssh user@newserver "oxidepm restore my-server-backup.tar.gz && oxidepm resurrect"
```

A backup holds the adapter registry but not the adapter programs. After a restore every adapter is disabled and has no rights until you enable it again.

</details>

## Remote Diff

<details>
<summary>Compare a remote checkout</summary>

Use the enabled deploy adapter to show recent commits, status and a diff summary over SSH.

```bash
oxidepm diff user@myserver --cwd /srv/myapp --count 10
oxidepm --dry-run diff user@myserver --cwd /srv/myapp
```

</details>

## Docker

<details>
<summary>Run OxidePM in a container</summary>

```bash
docker build -t oxidepm .
docker run -d --name oxidepm-daemon oxidepm
```

For a build with the bundled runtimes, pass the release download directory as
`--build-arg ADAPTER_BUNDLE_URL=<release-download-url>` and import the runtimes inside the container.
Install the interpreters and toolchains your apps use.

</details>

## Architecture

<details>
<summary>Crates, IPC and sockets</summary>

```
oxidepm (CLI) ──IPC──> oxidepmd (daemon)
                           │
                    ┌──────┴──────┐
                    │   SQLite    │
                    │  ~/.oxidepm │
                    └─────────────┘
```

**Crates:**
- `oxidepm` - CLI binary
- `oxidepmd` - Daemon/supervisor
- `oxidepm-core` - Types, config, process spec
- `oxidepm-ipc` - Unix socket protocol (see below)
- `oxidepm-runtime` - Command execution and process groups
- `oxidepm-adapter-proto` - Adapter messages and manifests
- `oxidepm-sandbox` - Adapter launcher and sandbox profiles
- `oxidepm-logs` - Log rotation + streaming
- `oxidepm-db` - SQLite persistence
- `oxidepm-health` - Health check monitoring (HTTP, TCP, script)
- `oxidepm-fetch` - Verified downloads, safe archive extraction and atomic install (used by `update` and `adapter import`)

Use `oxidepm approvals list` to find expiring, single-use requests from agents and adapters and review them for a terminal decision. [Approval inbox](docs/APPROVALS.md)

**IPC:** the CLI and the daemon talk over the Unix socket `daemon.sock` (mode 0600; the daemon drops connections from any other user; `OXIDEPM_SOCKET` names another socket for the CLI). A request is one line of JSON in an envelope that carries the protocol version (2) and a request id, and the answer is one line; a line may be up to 10 MiB and a connection that sends nothing for 5 minutes is closed. The daemon also binds `agent.sock`, whose every connection counts as an AI agent (see [AI-SAFETY](docs/AI-SAFETY.md)); there a line may be up to 1 MiB, 32 connections are served at a time and a connection that sends nothing for 60 seconds is closed. A config file is sent as one `StartBatch` request that answers per app, so the CLI and the daemon must come from the same release for `oxidepm start <config file>`. The daemon takes an exclusive lock on `oxidepmd.lock`, so there is one daemon per home.

</details>

## Data Directory

<details>
<summary>What lives under the data directory</summary>

All data stored in `~/.oxidepm/` (the `OXIDEPM_HOME` environment variable names another directory):

```
~/.oxidepm/
├── daemon.sock     # IPC socket
├── agent.sock      # IPC socket for AI agents (every connection is class ai)
├── oxidepmd.lock   # held by the running daemon
├── daemon.toml     # optional daemon settings (shutdown_budget_secs, launch_concurrency, agent_socket, reuse_plan, approval_max_ttl_secs, approval_allow_noninteractive, reaper_cgroup)
├── state.db        # SQLite database (full app specs and the two policy markers, schema version 2; an old oxidepm.db is not migrated)
├── daemon.log      # Fatal daemon startup errors
├── daemon.log.<date>  # The daemon's log: one file a day, the last 7 are kept
├── saved.json      # Saved process list (version 1; written atomically, mode 0600; a file from an older release is refused: run `oxidepm save` again)
├── pids.json       # Live app groups and tracked descendants for the boot sweep after a daemon crash
├── adapters.db     # The installed adapters, their grants and the launch plans the daemon keeps for them (created by the first adapter import or enable)
├── adapter-pids.json  # Live adapter processes; handled like pids.json by the next daemon
├── audit/          # The audit log (`audit.jsonl`, `audit-security.jsonl`), read with `oxidepm audit`
├── adapters/state/git-start/clones/<hash>  # Git checkouts
└── logs/           # Process log files
    ├── app-out.log
    ├── app-err.log
    └── app-hooks.log   # output of the app's hooks
```

If `state.db` or `adapters.db` is empty or lacks a SQLite header, the daemon exits with status 1
and records the error in `daemon.log`. To start fresh with `state.db` and restore the apps in
`saved.json`, follow the steps in [Recovery after a crash](docs/REAPER.md#recovery-after-a-crash).

</details>

## Comparison with PM2

<details>
<summary>Feature table against PM2</summary>

### Feature Comparison

| Feature | OxidePM | PM2 | Notes |
|---------|:-------:|:---:|-------|
| **Runtime Support** |
| Node.js apps | ✅ | ✅ | OxidePM uses the runtime-node adapter |
| npm/yarn/pnpm scripts | ✅ | ✅ | Run package.json scripts |
| Python apps | ✅ | ❌ | Auto-detects virtualenv, unbuffered output |
| Go projects | ✅ | ❌ | `go run` with module detection |
| Rust/Cargo projects | ✅ | ❌ | OxidePM auto-builds and runs Cargo projects |
| Generic commands | ✅ | ✅ | Run any shell command |
| **Process Management** |
| Daemon supervision | ✅ | ✅ | Processes persist across terminal sessions |
| Auto-restart on crash | ✅ | ✅ | Configurable restart policies |
| Crash-loop protection | ✅ | ✅ | Exponential backoff on repeated crashes |
| Rolling cluster reload | ✅ | ✅ | OxidePM replaces one instance at a time. Traffic switching uses an external router |
| Clustering | ✅ | ✅ | Run multiple instances |
| **Developer Experience** |
| Watch mode | ✅ | ✅ | Opt in per app with the watch adapter |
| Port conflict detection | ✅ | ❌ | The check adapter checks loopback listeners and probes binds where permitted |
| Preflight checks | ✅ | ❌ | Use the check adapter, with optional `start --check` |
| Git clone & start | ✅ | ❌ | The git-start adapter clones and optionally installs dependencies |
| Project init | ✅ | ❌ | The init adapter scans and generates a config |
| SSH deploy | ✅ | ✅ | The deploy adapter adds `deploy` and `diff` |
| Real-time top | ✅ | ❌ | `oxidepm top` — htop for processes |
| Env management | Partial | ✅ | `oxidepm env list` (values redacted); `set` and `unset` are refused, use `--env` or the config file |
| Project setup | ✅ | ❌ | `check --fix` can install Node dependencies and create `.env` |
| Event hooks | ✅ | ✅ | Run scripts on start/stop/crash |
| **Monitoring** |
| Status table | ✅ | ✅ | CPU, memory, uptime display |
| TUI dashboard | ✅ | ✅ | Real-time terminal UI (`ui-tui` adapter) |
| Log management | ✅ | ✅ | Per-process rotation, gzip compression, follow, grep |
| Health checks (HTTP) | ✅ | 💰 | PM2 requires Plus subscription |
| Health checks (Script) | ✅ | 💰 | PM2 requires Plus subscription |
| Prometheus metrics | ✅ | 💰 | PM2 requires Plus subscription |
| **Integrations** |
| Web API / REST | ✅ | 💰 | PM2 requires Plus subscription |
| WebSocket real-time | ✅ | 💰 | PM2 requires Plus subscription |
| Telegram alerts | ✅ | ❌ | Native integration |
| Discord/Slack webhooks | ✅ | ❌ | Native webhook integration |
| Generic HTTP webhooks | ✅ | ❌ | POST JSON to any URL |
| JSON output (`--json`) | ✅ | ✅ | Machine-readable output |
| Self-update | ✅ | ✅ | `oxidepm update` |
| **Advanced** |
| Process dependencies | ✅ | ❌ | `depends_on = ["postgres"]` |
| Cron restarts | ✅ | ❌ | `restart_cron = "0 4 * * *"` |
| Systemd | ✅ | ✅ | Auto-start on boot |
| **Configuration** |
| TOML config | ✅ | ❌ | Clean, readable config format |
| YAML config | ✅ | ✅ | Ecosystem file support |
| JSON config | ✅ | ✅ | Ecosystem file support |
| Save/Resurrect | ✅ | ✅ | Save and restore process list |

The PM2 column reflects PM2's documented features as we understand them; check PM2's own documentation before you decide.

### Why Choose OxidePM?

**Choose OxidePM if you:**
- Work with Rust projects (the runtime-rust adapter handles Cargo builds)
- Want health checks and web API without a subscription
- Want opt-in project preflight checks
- Want to clone and run projects from git in one command

**Choose PM2 if you:**
- Need the PM2 ecosystem (pm2.io, container support)
- Require Windows support
- Have existing PM2 configurations you don't want to migrate
- Need PM2-specific features like the APM dashboard

</details>

## Requirements

- Linux only (x86_64 and aarch64, glibc)
- Rust 1.94 or later (only for building from source)
- Runtimes only needed for their respective app types:
  - Node.js for Node/npm/pnpm/yarn apps
  - Python 3 for Python apps
  - Go 1.21+ for Go apps

## Contributing

Contributions welcome! Please open an issue or PR.

CI checks dependencies for known security advisories.

Run `cargo test --workspace` to execute the test suite (see [Testing](docs/TESTING.md) for the container test of the core workflows); the daemon tests copy `oxidepmd` and `oxidepm-sandbox` into a private `0700` temporary directory so they pass even when the Cargo target directory is group-writable.

## License

Licensed under the [Apache License, Version 2.0](LICENSE-APACHE).

Releases up to and including 0.5.0-rc.4 were also offered under the MIT License, and that still applies to copies of those releases.
