# Install on Linux (and what happens on other systems)

OxidePM runs on Linux, on x86_64 and aarch64 with glibc. The install script
downloads a release, checks it and installs the programs and the bundled
adapters. This page lists what the script supports. Other systems are not
supported; see the end of the page.

## Install the latest release

```sh
curl -fsSL https://raw.githubusercontent.com/oxidekit/oxidepm/prod/scripts/install.sh | sh
```

The script:

1. Picks the archive for `uname -m`: `x86_64` or `aarch64`. Any other
   architecture stops with `Unsupported architecture`.
2. Finds the latest release. GitHub's latest release is the newest stable
   release; pre-releases are never chosen this way.
3. Downloads the archive and `checksums.txt`, then checks the archive against
   the SHA-256 entry for its exact file name. A mismatch stops the install
   before anything is copied.
4. Installs `oxidepm`, `oxidepmd` and `oxidepm-sandbox` to `/usr/local/bin`,
   using `sudo` when you cannot write there and you are not root.
5. Copies the release's adapters to `share/oxidepm/adapters` next to the
   `bin` directory, then runs
   `oxidepm adapter import --bundled --tag runtime --enable --yes` to enable
   the node, npm, pnpm, yarn, python, go, rust and cargo runtimes.

When it finishes, check the install:

```sh
oxidepm --version
```

If `oxidepm` is not found, the script says so and prints the full path of the
installed program. Add the install directory to your `PATH`.

## Check the release signature

If `minisign` is on your `PATH`, the script also verifies the signature of
`checksums.txt` against the release keys built into the script, and requires
the signed tag to match the release it is installing. Without `minisign`, it
prints that the signature was not checked and continues with SHA-256 only.

On Arch, `sudo pacman -S minisign` installs it.

To verify by hand, see [Verify a release download](../../README.md#verify-a-release-download).

## Install a specific version, including a pre-release

Set `OXIDEPM_VERSION` to the version or tag. With and without the `v` prefix
both work. A pre-release is only installed when you ask for it by name.

```sh
curl -fsSL https://raw.githubusercontent.com/oxidekit/oxidepm/prod/scripts/install.sh | OXIDEPM_VERSION=0.6.0 sh
```

The variable goes on the `sh` side of the pipe, so the script sees it. A tag
that is not of the form `v1.2.3` or `v1.2.3-rc.1` is refused.

## Install to another directory

Set `INSTALL_DIR`. The adapters go to `share/oxidepm/adapters` under the parent
of that directory, so `INSTALL_DIR=$HOME/.local/bin` installs adapters to
`$HOME/.local/share/oxidepm/adapters`. No `sudo` is used when you can write to
the directory.

```sh
curl -fsSL https://raw.githubusercontent.com/oxidekit/oxidepm/prod/scripts/install.sh | INSTALL_DIR="$HOME/.local/bin" sh
```

Download the script first if you want to read it before running it:

```sh
curl -fsSLO https://raw.githubusercontent.com/oxidekit/oxidepm/prod/scripts/install.sh
less install.sh
sh install.sh
```

## If the runtimes were not imported

A failed runtime import does not undo the install. The script prints the
command to run again once the reason is dealt with:

```sh
oxidepm adapter import --bundled --tag runtime --enable --yes
```

On a machine that cannot enforce the adapters' sandbox, import them without `--enable`
and enable each with `oxidepm adapter enable <name> --allow-unenforced` only if you accept that.

## Other ways to install on Linux

The [README](../../README.md#installation) also covers the Debian package, the
AUR package, a source build and the manual download of a release archive.

## Other systems

OxidePM supports Linux only. On macOS, Windows or any other kernel, the install
script prints `OxidePM supports Linux only (x86_64 and aarch64).` and exits
with status 1 without downloading anything. There are no binaries for those
systems.
