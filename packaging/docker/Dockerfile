# syntax=docker/dockerfile:1
#
# Build image for redmine-nextcloud-sync.
#
# The runtime image must be pulled from registry.altlinux.org (see
# chart values). This Dockerfile is the reference build; for ALT builds use
# the RPM package instead and install it into an altlinux-based image.

FROM rust:1.85 AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked

FROM debian:stable-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates tzdata \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/redmine-nextcloud-sync /usr/bin/redmine-nextcloud-sync

# Non-root service user; state directory is a volume mount.
RUN groupadd --system rncs && useradd --system --gid rncs --home-dir /var/lib/redmine-nextcloud-sync rncs \
    && mkdir -p /var/lib/redmine-nextcloud-sync \
    && chown -R rncs:rncs /var/lib/redmine-nextcloud-sync
USER rncs

ENV RUST_LOG=info
EXPOSE 9187
ENTRYPOINT ["/usr/bin/redmine-nextcloud-sync"]
CMD ["run", "--config", "/etc/redmine-nextcloud-sync/config.toml"]
