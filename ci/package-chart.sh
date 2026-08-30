#!/usr/bin/env bash
set -euo pipefail

rm -f dist/redmine-nextcloud-sync-*.tgz
mkdir -p dist
helm package charts/redmine-nextcloud-sync --destination dist
