FROM debian:bookworm

RUN apt-get update && apt-get install -y --no-install-recommends \
        systemd systemd-sysv dbus dbus-user-session libpam-systemd sudo procps \
        python3 util-linux curl ca-certificates minisign && \
    rm -rf /var/lib/apt/lists/* && \
    useradd --create-home --shell /bin/bash app && \
    printf 'app ALL=(root) NOPASSWD: ALL\n' > /etc/sudoers.d/app && \
    chmod 0440 /etc/sudoers.d/app

COPY install.sh local-bin/ /tests/
ARG OXIDEPM_VERSION
ARG USE_LOCAL_BIN=false
ARG RELEASE_LOOKUP
RUN set -eu; \
    if [ "$USE_LOCAL_BIN" = true ]; then \
        install -m 0755 /tests/oxidepm* /usr/local/bin/; \
    else \
        if [ -z "$OXIDEPM_VERSION" ]; then \
            repo=$(sed -n 's/^REPO="\([^"]*\)"$/\1/p' /tests/install.sh); \
            curl -fsSL "https://api.github.com/repos/$repo/releases?per_page=100" -o /tests/releases.json; \
            OXIDEPM_VERSION=$(python3 -c 'import json; releases = json.load(open("/tests/releases.json")); print(max((r for r in releases if r["prerelease"] and not r["draft"]), key=lambda r: r["published_at"])["tag_name"])'); \
            rm /tests/releases.json; \
        fi; \
        OXIDEPM_VERSION="$OXIDEPM_VERSION" OXIDEPM_HOME=/tests/install-state sh /tests/install.sh; \
        rm -rf /tests/install-state; \
    fi; \
    rm -f /tests/install.sh /tests/oxidepm*; \
    /usr/local/bin/oxidepm --version

COPY container-desktop-scenarios.sh /tests/
ENV container=docker
STOPSIGNAL SIGRTMIN+3
CMD ["/lib/systemd/systemd"]
