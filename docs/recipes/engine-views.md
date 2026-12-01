# Share a prebuilt engine checkout with OverlayFS

Keep one read-only Unreal Engine source checkout on Linux and give each project
its own writable view. This recipe uses a shell helper and runs without an
OxidePM adapter. The helper mounts your engine checkout read-only inside a
private mount namespace. Changes made through the merged path go into the
view's upper directory.

## Requirements

- Linux 5.11 or newer with unprivileged user namespaces and kernel OverlayFS
  with `userxattr` enabled. Run the helper as your regular user.
- Bash, GNU coreutils and findutils, and the util-linux tools `unshare`,
  `mount`, `findmnt`, and `flock`.
- A filesystem that supports `user.*` extended attributes for the upper and
  work directories. Keep both on the same filesystem, outside your engine
  checkout.
- A compatible prebuilt source distribution with the Linux editor binaries,
  UnrealBuildTool (UBT), the bundled .NET SDK, and matching build IDs.

## Create and enter a view

Protect your engine checkout on the host too, for example by keeping it on a
read-only mount. On a dedicated shared checkout you can also remove write
permissions with `chmod -R a-w`.

Run these commands from the OxidePM repository root. Replace the example
engine path with the absolute path to your engine checkout.

```sh
scripts/engine-view.sh create my-project /path/to/your-engine-checkout
scripts/engine-view.sh enter my-project
```

The helper creates `lower`, `upper`, `work`, and `merged` directories under
`$HOME/engine-views/my-project`. Set `ENGINE_VIEWS_DIR` to an absolute path to
use a different base for all view commands. The base path can contain spaces
and must be free of commas, colons, backslashes, and newlines. Keep a distinct,
stable absolute `merged` path for each project since UBT records absolute paths
in generated makefiles and action fingerprints.

Inside the shell, the working directory is the writable `merged` tree. Exit
the shell before using the view again. To run a single command, put it after
`--`. Add `--no-net` for a separate network namespace.

```sh
scripts/engine-view.sh enter --no-net my-project -- sh -c 'pwd && ls Engine'
```

The helper uses a read-only lower bind mount and mounts OverlayFS with
`userxattr,redirect_dir=nofollow,index=off,metacopy=off`. Changing a lower
file's contents or mode through `merged` can copy its data and `user.*`
attributes into the upper directory. Deleting a lower file through `merged`
hides it with a whiteout in the upper directory. The original lower file
remains in both cases. Renaming a nonempty lower directory can return
`EXDEV`. Use the device and inode numbers together when comparing file
identities across views.

## Build a project

Run the bundled UBT directly from the view and always pass `-UsePrecompiled`.
Set `dotnet_in_engine` and `ubt_in_engine` to the paths relative to your
engine root for the bundled .NET executable and `UnrealBuildTool.dll`.
Replace the example project path and target with your own. Use the same
per-view home and merged path for repeat builds.

```sh
view=$(realpath -- "${ENGINE_VIEWS_DIR:-$HOME/engine-views}/my-project")
view_home="$view/home"
dotnet_in_engine=path/to/bundled/dotnet
ubt_in_engine=path/to/UnrealBuildTool.dll
mkdir -p "$view_home/config" "$view_home/data" "$view_home/cache" "$view_home/tmp"

scripts/engine-view.sh enter --no-net my-project -- env \
    HOME="$view_home" \
    XDG_CONFIG_HOME="$view_home/config" \
    XDG_DATA_HOME="$view_home/data" \
    XDG_CACHE_HOME="$view_home/cache" \
    DOTNET_CLI_HOME="$view_home" \
    DOTNET_CLI_TELEMETRY_OPTOUT=1 \
    DOTNET_EnableDiagnostics=0 \
    TMPDIR="$view_home/tmp" \
    nice -n 19 ionice -c 3 \
    "./$dotnet_in_engine" "./$ubt_in_engine" \
    MyGameEditor Linux Development \
    "-Project=/path/to/your-project/MyGame.uproject" \
    -UsePrecompiled -MaxParallelActions=8 \
    -NoUBA -NoXGE -NoSNDBS -NoFASTBuild -NoHotReload
```

An ordinary build over a source distribution can rebuild the engine even when
the checkout already contains binaries. UBT's action fingerprints for
non-VFS compile actions and for outputs that record absolute paths include
the engine root. Moving the root to the view can invalidate those actions. In
testing, an ordinary build queued 9,004 actions and began writing compiled
engine objects and generated headers into the upper directory. That run
also used a fresh build configuration, so its result covers both changes.

Leave off `-NoEngineChanges`. Even with `-UsePrecompiled`, UBT wrote engine
module manifests and the editor version file into the upper directory. With
`-NoEngineChanges` it exited with code 5 when those writes were needed.

During a build, check free space with `df -h "$view"` and check the upper
directory with `du -sh "$view/upper"`. If the upper directory grows into
gigabytes, stop and check the precompiled flag and base compatibility before
continuing.

## What was tested

- A blank C++ project built in a kernel OverlayFS view with
  `-UsePrecompiled`. Six actions built the project module and its metadata,
  with zero engine C++ compile actions. Project outputs stayed in the project
  directory. The upper directory held engine metadata, caches, and traces.
- Repeating the build in the same view with the same home ran zero actions
  and produced the same module hash.
- Two UBT platform-validation commands in separate views did not block each
  other on UBT's top-level mutex. The absolute DLL paths gave each view a
  different mutex name, even with the same .NET shared-memory directory. A
  separate probe also acquired the Linux wrapper's `Build.sh` file lock in
  one view while it was held in the other.

## Remove a view

Exit the view and wait for its processes to finish. The helper keeps one
session per view and runs it in private mount and PID namespaces. If the
supervisor is killed, the PID namespace terminates its remaining processes.
The mounts go away with the namespace, and files already written to the
upper directory remain on disk.

```sh
scripts/engine-view.sh remove my-project
```

The helper refuses removal while the view is in use or while a mount is
visible at or under the view directory. It restores access to mode-`000`
work directories before removing the view and its build data. Your engine
checkout stays intact.

## Not tested

- FUSE overlays
- Installed builds
- Interactive editor startup
- The full `Build.sh` wrapper with concurrent compiler builds
- Privileged extended attributes
