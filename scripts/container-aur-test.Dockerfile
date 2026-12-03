ARG BASE_IMAGE=archlinux:base-devel
FROM ${BASE_IMAGE}
ARG TARGETARCH
ARG BUILDER_UID=1000
ARG BUILDER_GID=1000
RUN if [ "$TARGETARCH" = arm64 ]; then \
        pacman-key --init && pacman-key --populate archlinuxarm || exit; \
    fi \
    && pacman -Syu --needed --noconfirm base-devel namcap minisign rust \
    && pacman -Scc --noconfirm \
    && if ! getent group "$BUILDER_GID" >/dev/null; then groupadd -g "$BUILDER_GID" builder; fi \
    && useradd -m -u "$BUILDER_UID" -g "$BUILDER_GID" builder \
    && printf '%s\n' 'builder ALL=(root) NOPASSWD: /usr/bin/pacman' > /etc/sudoers.d/builder \
    && chmod 440 /etc/sudoers.d/builder
