#!/usr/bin/env bash
set -euo pipefail

tag="$(git describe --tags --exact-match)"
version="${tag#v}"
test "$tag" != "$version" || {
  echo "release tag must start with v" >&2
  exit 1
}

cargo_version="$(awk '
  /^\[package\]$/ { package = 1; next }
  /^\[/ { package = 0 }
  package && /^version = / { gsub(/[\" ]/, "", $3); print $3; exit }
' Cargo.toml)"
chart_app_version="$(awk '/^appVersion:/ { gsub(/[\" ]/, "", $2); print $2; exit }' charts/redmine-nextcloud-sync/Chart.yaml)"

test "$version" = "$cargo_version" || {
  echo "tag $version does not match Cargo.toml $cargo_version" >&2
  exit 1
}
test "$version" = "$chart_app_version" || {
  echo "tag $version does not match Chart.appVersion $chart_app_version" >&2
  exit 1
}
