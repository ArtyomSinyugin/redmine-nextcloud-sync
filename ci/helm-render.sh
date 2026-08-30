#!/usr/bin/env bash
set -euo pipefail

chart=charts/redmine-nextcloud-sync
output=target/helm/minimal.yaml

command -v helm >/dev/null
command -v kubeconform >/dev/null

helm lint --strict "$chart" -f "$chart/ci/minimal-values.yaml"
"$chart/ci/render-tests.sh"
mkdir -p "$(dirname "$output")"
helm template rncs "$chart" -f "$chart/ci/minimal-values.yaml" >"$output"
kubeconform -strict -summary "$output"
