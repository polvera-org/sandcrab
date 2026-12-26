# syntax=docker/dockerfile:1
# sandcrab/general:0.1.0 — ts-dev + C toolchain, pip, uv, Chromium + Playwright, agent-browser and
# everyday tools.
#
# One image that covers most agent work without root. Left out: Docker, and toolchains whose version
# depends on the project (Rust, Go), which install into $HOME.
#
# Pinned: Node, npm, pnpm, bun and the TS tooling by ts-dev; uv 0.13.9 (image digest) as in
# python-dev; playwright 1.65.1 with its own Chromium as in render; agent-browser 0.45.1, which
# drives that same Chromium. apt packages are not pinned (see base).
#
# Python is Debian's python3. Its EXTERNALLY-MANAGED marker is removed, so a plain `pip install`
# works: without root pip installs into $HOME/.local. That bin directory is on PATH through ENV and,
# for login shells (/etc/profile resets PATH), through /etc/profile.d.
#
# openssh-server is for `sshd -i` started per connection as the sandbox user (docs/server.md). No
# daemon runs, and the host keys the package made are removed: they would be the same everywhere.
#
# PLAYWRIGHT_BROWSERS_PATH is world-writable (1777), so a project on another Playwright version can
# run `npx playwright install chromium`. See render for the choice of Chromium and its wrapper.
#
# Multi-arch (linux/amd64, linux/arm64): the uv digest is an OCI index digest, and Playwright
# downloads the target arch's Chromium. templates/build.sh sets BASE_IMAGE to the arch-suffixed
# ts-dev tag.
ARG BASE_IMAGE=sandcrab/ts-dev:0.1.0
FROM ghcr.io/astral-sh/uv:0.13.9@sha256:d3b601f0c7b118bc1753febf7c41cc80981df678445e0254284eecf84db79a7d AS uv-bin

FROM ${BASE_IMAGE}

ARG PLAYWRIGHT_VERSION=1.65.1
ARG AGENT_BROWSER_VERSION=0.45.1

ENV PATH=/home/sandcrab/.local/bin:${PATH} \
    PLAYWRIGHT_BROWSERS_PATH=/opt/ms-playwright \
    AGENT_BROWSER_EXECUTABLE_PATH=/usr/local/bin/chromium \
    UV_LINK_MODE=copy

COPY --from=uv-bin /uv /uvx /usr/local/bin/

RUN apt-get update && apt-get install -y --no-install-recommends \
        build-essential \
        ffmpeg \
        nano \
        openssh-client \
        openssh-server \
        pkg-config \
        python3-dev \
        python3-pip \
        python3-venv \
        rsync \
        sqlite3 \
        tree \
        vim \
        wget \
        zip \
    && rm /usr/lib/python3.*/EXTERNALLY-MANAGED \
    && rm -f /etc/ssh/ssh_host_* \
    && echo 'PATH="$HOME/.local/bin:$PATH"' > /etc/profile.d/home-local-bin.sh \
    && npm install -g --cache /tmp/npm-build-cache "playwright@${PLAYWRIGHT_VERSION}" \
        "agent-browser@${AGENT_BROWSER_VERSION}" \
    && playwright install --with-deps chromium \
    && rm -rf /var/lib/apt/lists/* /tmp/npm-build-cache /root/.npm \
    && chmod -R a+rX /opt/ms-playwright /usr/local/lib/node_modules \
    && chmod 1777 /opt/ms-playwright /opt/ms-playwright/.links \
    && chrome="$(ls -d /opt/ms-playwright/chromium-*/chrome-linux*/chrome | head -n1)" \
    && test -x "$chrome" \
    && printf '#!/bin/sh\nexec %s --no-sandbox "$@"\n' "$chrome" > /usr/local/bin/chromium \
    && chmod 0755 /usr/local/bin/chromium

# The socket of agent-browser is in $HOME by default. Sandboxes can share a home, and each needs its own browser.
ENV AGENT_BROWSER_SOCKET_DIR=/tmp/agent-browser

WORKDIR /workspace
