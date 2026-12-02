# syntax=docker/dockerfile:1
#
# node-terminal without installing Rust on the host. Docker or podman:
#
#   docker build -t node-terminal .                     the image (Ubuntu 24.04)
#   docker build --target artifacts --output out .      just the files:
#       out/bin/node-terminal (static), out/node-terminal-linux-<arch>.zip
#   docker compose up -d --build                        see compose.yaml
#
# Released images are made by .github/workflows/build.yml from the same stages.

ARG RUST_VERSION=1

# ---- toolchain -------------------------------------------------------------------
FROM docker.io/library/rust:${RUST_VERSION}-slim-bookworm AS toolchain
RUN apt-get update \
 && apt-get install -y --no-install-recommends musl-tools zip \
 && rm -rf /var/lib/apt/lists/*
RUN rustup target add "$(uname -m)-unknown-linux-musl"

# ---- build -----------------------------------------------------------------------
FROM toolchain AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    bash build.sh --static --zip \
 && mkdir -p /out \
 && cp -r bin out/*.zip /out/

# ---- just the files ----------------------------------------------------------------
FROM scratch AS artifacts
COPY --from=build /out/ /

# ---- what the image is made of -------------------------------------------------------
# /<arch>/node-terminal, arch as in TARGETARCH (amd64, arm64). The CI
# cross-compiles instead of building under emulation, and replaces this stage
# with a directory laid out the same way:
#   docker buildx build --build-context binaries=DIR --platform linux/amd64,linux/arm64 .
FROM scratch AS binaries
ARG TARGETARCH
COPY --from=build /out/bin/ /${TARGETARCH}/

# ---- the image -----------------------------------------------------------------------
# Shells run inside this container, so it suits an ssh jump box (ssh targets,
# uploads through rz). To hand out shells on a machine itself, run the static
# binary there instead.
FROM docker.io/library/ubuntu:24.04 AS node-terminal
ARG TARGETARCH
# Ubuntu's image comes with a user "ubuntu" at uid 1000; ours takes its place.
# ping comes with cap_net_raw "effective": where the container lacks NET_RAW
# (podman's default) the kernel then won't start it at all ("ping: Operation
# not permitted"). Made "permitted" only, it always starts, and uses an
# unprivileged ICMP socket where net.ipv4.ping_group_range allows it (see
# compose.yaml), or a raw socket where NET_RAW is there (Docker's default).
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      openssh-client lrzsz ca-certificates less vim-tiny procps iputils-ping rsync\
 && rm -rf /var/lib/apt/lists/* \
 && setcap cap_net_raw+p /usr/bin/ping \
 && (userdel -r ubuntu 2>/dev/null || true) \
 && useradd -m -u 1000 -s /bin/bash terminal \
 && mkdir -p /home/terminal/.config/node-terminal /home/terminal/.ssh \
 && chown -R terminal: /home/terminal/.config /home/terminal/.ssh \
 && chmod 700 /home/terminal/.config/node-terminal /home/terminal/.ssh
COPY --from=binaries /${TARGETARCH}/node-terminal /usr/local/bin/node-terminal
USER terminal
WORKDIR /home/terminal
ENV LANG=C.UTF-8
EXPOSE 7022
# Token and TLS certificate; keep them across upgrades.
VOLUME /home/terminal/.config/node-terminal
# Extra arguments, e.g. --name office --tls-name office.lan
ENTRYPOINT ["node-terminal", "--listen", "0.0.0.0:7022"]
