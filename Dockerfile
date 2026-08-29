# syntax=docker/dockerfile:1.7

ARG BUILD_IMAGE=registry.altlinux.org/p11/base:latest
ARG RUNTIME_IMAGE=registry.altlinux.org/p11/distroless-base:latest

# --------------------------------------------------------------------
# Build
# --------------------------------------------------------------------
FROM ${BUILD_IMAGE} AS build

WORKDIR /work

# rust + rust-cargo are available in ALT; gcc is needed for the C code of
# bundled SQLite. ca-certificates is required by cargo for TLS to crates.io.
RUN set -eux; \
    apt-get update; \
    apt-get install -y \
        ca-certificates \
        gcc \
        rust \
        rust-cargo; \
    apt-get clean; \
    rm -rf /var/lib/apt/lists/*

# Sources are not kept in a layer. The build is deterministic because it is
# locked to Cargo.lock; incremental speed relies on BuildKit cache mounts when
# the builder supports them (fall back to plain layers otherwise).
COPY . /src

RUN set -eux; \
    cd /src; \
    cargo build --locked --release; \
    install -Dm755 \
        target/release/redmine-nextcloud-sync \
        /out/redmine-nextcloud-sync

# Keep this check at onboarding time: it documents the dynamic dependencies.
# readelf ships with glibc in the ALT base; `file` does not.
RUN readelf -d /out/redmine-nextcloud-sync | grep NEEDED

# --------------------------------------------------------------------
# Runtime
# --------------------------------------------------------------------
FROM ${RUNTIME_IMAGE} AS runtime

ARG VERSION=dev
ARG REVISION=unknown
ARG SOURCE_URL=https://github.com/ArtyomSinyugin/redmine-nextcloud-sync

LABEL org.opencontainers.image.title="redmine-nextcloud-sync" \
      org.opencontainers.image.description="Redmine to Nextcloud workload synchronizer" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${REVISION}" \
      org.opencontainers.image.source="${SOURCE_URL}" \
      org.opencontainers.image.licenses="MIT"

# distroless-base ships glibc (libm, libc) but not libgcc_s; the Rust release
# binary needs it. Copy exactly one file from the build stage.
COPY --from=build \
    --chown=65532:65532 \
    /usr/lib64/libgcc_s.so.1 \
    /lib64/libgcc_s.so.1

COPY --from=build \
    --chown=65532:65532 \
    /out/redmine-nextcloud-sync \
    /usr/bin/redmine-nextcloud-sync

USER 65532:65532

EXPOSE 9187

ENTRYPOINT ["/usr/bin/redmine-nextcloud-sync"]
CMD ["--config", "/etc/redmine-nextcloud-sync/config.toml", "run"]
