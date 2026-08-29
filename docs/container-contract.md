# Runtime contract of `redmine-nextcloud-sync` (container)

This document fixes the runtime interface that the Dockerfile and the Helm
chart rely on. It was derived from the application at commit
`35cf93d` (branch `sisyphus`) by running the binary and reading the source;
any change to CLI, configuration, paths or probes must be reflected here
first.

## Binary

- Name: `redmine-nextcloud-sync`
- Version: `0.1.0` (see `Cargo.toml`, printed by `--version`)
- Built with stable Rust, no nightly features; `#![forbid(unsafe_code)]`.

## CLI

`--config <PATH>` is a **global** argument and comes **before** the
subcommand. Default config path: `/etc/redmine-nextcloud-sync/config.toml`.

```text
redmine-nextcloud-sync [--config PATH] <COMMAND>

Commands:
  run                     daemon; poll loop until SIGTERM/SIGINT
  sync-once [--dry-run]   one full cycle, then exit
  check [--write-test]    verify config, Redmine and Nextcloud connectivity
  list-redmine-statuses   aid for preparing configuration
  list-active-assignees   aid for preparing configuration
```

Container default command (matches the daemon mode):

```text
["--config", "/etc/redmine-nextcloud-sync/config.toml", "run"]
```

## HTTP endpoint

- Listen address: `service.listen_address` from config; in Kubernetes it must
  be `0.0.0.0:<port>` (the chart renders `listen_address = "0.0.0.0:9187"`).
- Default port: `9187`.
- Endpoints:

| Path          | Purpose                                             | Depends on       |
| ------------- | --------------------------------------------------- | ---------------- |
| `/health/live`  | liveness; process alive, event loop running         | nothing external |
| `/health/ready` | readiness; config valid, SQLite available, last successful sync fresh | last sync freshness only |
| `/metrics`    | Prometheus text format                              | none             |

All three are served while the process runs (the HTTP server starts before
the first sync cycle), so `startupProbe`/`livenessProbe` on `/health/live`
are safe.

## State

- SQLite database: `service.state_path`, default
  `/var/lib/redmine-nextcloud-sync/state.sqlite3`.
- WAL mode, so the directory must also hold `state.sqlite3-wal` and
  `state.sqlite3-shm` sidecar files — mount a writable volume on the whole
  directory, not a single file.
- **Instance lock**: an exclusive advisory lock is held on
  `<state_path>.lock` (i.e. `/var/lib/redmine-nextcloud-sync/state.lock`)
  for the lifetime of the process. A second instance with the same state
  path fails fast with a typed error. This is the single-writer guarantee;
  the chart must never run two Pods against one PVC and must use a
  `Recreate` strategy.
- The state directory is created automatically if missing (`mkdir -p`), so
  the volume does not need pre-creation, but it must be writable by the
  process user.
- The database is a cache/journal only; reconciliation recovers the managed
  object set from the live CalDAV listing if the file is lost.

## Commands and state access

| Command                     | Opens SQLite | Needs Nextcloud secret |
| --------------------------- | ------------ | ---------------------- |
| `run`                       | yes          | yes                    |
| `sync-once`                 | no (dry run semantics; opens only when writing) | yes |
| `check`                     | **yes** (read/migrate path via `StateRepository::open`) | yes |
| `list-redmine-statuses`     | no           | no                     |
| `list-active-assignees`     | no           | no                     |

Consequences for the chart:

- The main Pod mounts the state PVC.
- A Helm test pod running `check` must **not** mount the main PVC (it would
  collide with the running writer's lock); it runs `check` against an
  `emptyDir` instead. `check` never modifies CalDAV objects unless
  `--write-test` is passed.

## Temporary paths

The service does not write to `/tmp` in production code paths (tempfile is
a dev-dependency used only by tests). No `/tmp` volume is required; the
read-only root filesystem works as-is.

## Required environment variables

- `REDMINE_API_KEY` — Redmine API key (referenced by `api_key_env`).
- `NEXTCLOUD_APP_PASSWORD` — Nextcloud application password (referenced by
  `app_password_env`).
- `RUST_LOG` — optional; `tracing` EnvFilter, defaults to `info`. Logs are
  JSON on stdout.

Secrets exist only in these environment variables; they are never read from
the config file and never logged.

## Required mounts (Kubernetes)

| Mount                          | Source    | Access |
| ------------------------------ | --------- | ------ |
| `/etc/redmine-nextcloud-sync`  | ConfigMap (`config.toml`) | read-only |
| `/var/lib/redmine-nextcloud-sync` | PVC (SQLite + lock) | read-write |
| `/etc/redmine-nextcloud-sync/ca` (optional, only when a custom CA is configured) | ConfigMap or Secret | read-only |

When a custom CA is mounted, the config must set
`service.ca_file = "/etc/redmine-nextcloud-sync/ca/<key>"`; the file must
exist at start, otherwise `validate_runtime` fails.

## Shared libraries (dynamic binary)

The release binary is dynamically linked against glibc:

- `libgcc_s.so.1`
- `libm.so.6`
- `libc.so.6`
- `ld-linux-x86-64.so.2`

All are present in `registry.altlinux.org/p11/distroless-base`. The binary is
not fully static, so `distroless-static` is not applicable without a
separate musl/static build effort (out of scope).

## Termination behavior

- SIGTERM and SIGINT are both handled: the poll loop stops scheduling new
  cycles, the in-flight bounded operation finishes or is cancelled by its
  timeout, the HTTP server shuts down, SQLite transactions close, and the
  process exits with status 0.
- The daemon enforces a hard shutdown bound of 120 s; Kubernetes should set
  `terminationGracePeriodSeconds: 60` (greater than the default 20 s request
  timeout, less than the internal 120 s cap).
- No preStop sleep is needed.

## Timezone

Timezones come from the built-in `chrono-tz` crate; no OS tzdata is required
in the runtime image.

## Caches / new writable paths (post-refactor check)

- DAV sync-token cache: **not present** — every cycle performs a full
  calendar-query REPORT; nothing is cached on disk.
- Redmine issue cache: **not present** — full snapshot per cycle.
- No new writable paths beyond the state directory.

## UID/GID contract

The image runs as `USER 65532:65532` (nobody). The chart must use the same
identity consistently:

```text
Dockerfile USER          == 65532:65532
podSecurityContext       runAsUser/runAsGroup/fsGroup = 65532
```
