# Testing

Run `scripts/container-core-test.sh <private-work-directory> <cargo-target-directory>` on an x86_64 Linux host with Docker, Rust, and CPUs 0 and 1 available to `taskset`. Use a dedicated Cargo target directory. The script builds the locked workspace release binaries for a fresh Debian container, checks the core workflows and runs the documented status, hold and approval recipe. It also tests aarch64 when Docker Buildx and aarch64 emulation are available, then repeats the host timing tests. The script prints the path to its results file in the private work directory.
