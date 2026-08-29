# Second review baseline

Recorded before applying `review.md` on 2026-08-30.

## Environment

- Commit: `61a3d3d933b8823fcff6ad107f09c688a0ed2965`
- `rustc 1.96.0 (ac68faa20 2026-05-25) (built from source tarball)`
- `cargo 1.96.0 (30a34c682 2026-05-25)`
- Helm `v4.2`
- Podman `5.7.1`
- Rust 1.85 is not installed in the local environment; the declared MSRV is `1.85`.

## Baseline gates

- `cargo fmt --all -- --check`: pass
- `cargo clippy --all-targets --all-features -- -D warnings`: pass
- `cargo test --all-targets`: pass, 127 tests
- `cargo build --release`: pass
- `charts/redmine-nextcloud-sync/ci/render-tests.sh`: pass
- `helm lint --strict charts/redmine-nextcloud-sync -f charts/redmine-nextcloud-sync/ci/minimal-values.yaml`: pass
- `kubeconform`: unavailable in the local environment

## Size and benchmarks

- Production Rust: 7,102 lines (`src/**/*.rs`)
- Test and benchmark Rust: 1,542 lines (`tests/**/*.rs`, `benches/**/*.rs`)
- Release binary: 15,923,384 bytes
- Calendar median: build spec 1.161 us; render 8.320 us; fingerprint 1.181 us
- Reconciliation median: small 648.3 us; medium 54.66 ms; large 574.4 ms
- Workload median: small 21.97 us; medium 1.698 ms; large 22.37 ms

The CalDAV listing path is one `REPORT`; unchanged reconciliation should need no
additional CalDAV request, while each changed object requires one `PUT` or
`DELETE`. Redmine snapshot tests expect one request for a single page and one
request per reported page for a multi-page result.

## Known failures at baseline

- `sync-once` does not open SQLite and therefore fails before reconciliation;
  `check` opens and locks SQLite although it does not use state.
- Dry-run has no explicit read-only/empty-state behavior.
- Planner silently discards calendar construction errors.
- iCalendar output can end in `LF CRLF` instead of exactly one `CRLF`.
- The CalDAV `calendar-query` body is not semantically validated by tests.
- Ownership parsing is line-based and does not unfold iCalendar content lines;
  stale deletion does not carry the verified UID through the plan.
- Retry handling can lose `Retry-After`; response-body read errors can be hidden.
- Multi-Status parsing does not merge all successful `propstat` blocks strictly.
- Redmine base URLs with a path prefix, global request limiting, and pagination
  envelopes require stricter coverage.
- The state lock contains an MSRV suppression; corrupt persisted ETags and
  sequences are not rejected strictly.
- Readiness labels, shutdown timing, Helm persistence semantics, and several
  unused chart values are inconsistent.
- Automation is GitHub-specific and the release workflow makes Trivy blocking.

