# Testing

Run `scripts/container-core-test.sh <private-work-directory> <cargo-target-directory>` on an x86_64 Linux host with Docker, Rust, and CPUs 0 and 1 available to `taskset`. Use a dedicated Cargo target directory. The script builds the locked workspace release binaries for a fresh Debian container, checks the core workflows and runs the documented status, hold and approval recipe. It also tests aarch64 when Docker Buildx and aarch64 emulation are available, then repeats the host timing tests. The script prints the path to its results file in the private work directory.

Run `scripts/demo-rails8/run-demo.sh [TAG | --local-bin DIR] WORKDIR` on Linux
with Docker. The script defaults to the newest prerelease tag in the checkout.
Only the image build needs network access. The scenarios cover Procfile import,
HTTP and CSS serving, the Tailwind watcher with closed stdin, per-process logs,
Solid Queue job delivery and crash recovery, a targeted restart, terminal
persistence, shutdown, and project isolation. The script saves results and
timings under `WORKDIR`.

Run `scripts/container-aur-test.sh TAG WORKDIR [--assets DIR]` on Linux with
Docker and Minisign. It verifies the signed release assets, builds the Arch
package as an unprivileged user, and checks its contents, binaries, install,
upgrade, removal and source integrity in fresh offline containers. Use
`--assets DIR` to supply already downloaded release files. The script saves the
results under `WORKDIR` and uses `CARGO_TARGET_DIR` for build files when set.
The aarch64 audit runs when Buildx advertises arm64. It needs GnuPG to verify
the Arch Linux ARM base filesystem and Landlock support for pacman's package
downloads.

## Rolling reload in Docker

Run the reload test on x86_64 Linux as a regular user with Docker access and a
Rust toolchain. Give the script a private work directory and a dedicated Cargo
target directory.

```sh
scripts/container-reload-test.sh /path/to/private-work-directory /path/to/cargo-target-directory
```

The script builds the locked release binaries on the host and runs them in a
fresh Debian container with loopback networking and a separate OxidePM home
for each scenario. The cluster test sends 200 requests per second for 40 seconds
across fresh and keep-alive connections. The other checks cover successive
reloads, a readiness timeout, the single-app restart fallback, fixture cleanup
and the README example. [Reload example](../README.md#reload)

With aarch64 emulation registered, the script also builds and tests
`aarch64-unknown-linux-gnu`. Install that Rust target and point
`CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER` and `CC_aarch64_unknown_linux_gnu`
at your aarch64 GNU toolchain. For the aarch64 run, the container runs OxidePM
under emulation and runs the Python fixtures on the host architecture to sustain
the request rate. Docker needs the Python base image and access to the Debian
package repository on a cold image build.

The script prints a result for each scenario and the path to its results file.
The per-architecture logs include client and router counts and reload outcomes.

## Desktop lifecycle in Docker

Run `scripts/container-desktop-test.sh [TAG | --local-bin DIR] WORKDIR` on Linux with Docker and a systemd-capable cgroup v2 setup. The script defaults to the newest published prerelease and checks system unit installation, reboot recovery, cgroup cleanup, and daemon crash recovery. It also checks logout and linger when logind sessions are available. Systemd needs a writable cgroup mount to create its scopes. If boot fails, the script can retry with `SYS_ADMIN`, which permits remounting Docker's existing cgroup mount as writable. It refuses to remount unless it verifies that the mount is private and rooted at the container's own cgroup. The results log is saved under the private work directory.

On Debian 12 with systemd 252.39 and `KillUserProcesses=no`, ordinary logout leaves a terminal-started daemon and its apps in an abandoned session scope, even after the last login closes. Once logind marks the session closing, `loginctl terminate-user` leaves the scope running, so the test stops the scope directly, as `KillUserProcesses=yes` would at logout, and checks that a fresh login can restore saved apps with `oxidepm resurrect`.
