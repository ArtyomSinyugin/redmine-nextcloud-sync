#!/usr/bin/env bash
set -euo pipefail

case "$(rustc --version)" in
  "rustc 1.85."*) ;;
  *)
    echo "expected Rust 1.85.x" >&2
    exit 1
    ;;
esac

cargo check --locked --all-targets --all-features
