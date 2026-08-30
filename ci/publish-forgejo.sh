#!/usr/bin/env bash
set -euo pipefail

: "${FORGEJO_URL:?missing FORGEJO_URL}"
: "${FORGEJO_OWNER:?missing FORGEJO_OWNER}"
: "${FORGEJO_REGISTRY:?missing FORGEJO_REGISTRY}"
: "${FORGEJO_REGISTRY_USER:?missing FORGEJO_REGISTRY_USER}"
: "${FORGEJO_REGISTRY_TOKEN:?missing FORGEJO_REGISTRY_TOKEN}"
: "${FORGEJO_PACKAGE_USER:?missing FORGEJO_PACKAGE_USER}"
: "${FORGEJO_PACKAGE_TOKEN:?missing FORGEJO_PACKAGE_TOKEN}"

./ci/verify-release-version.sh
tag="$(git describe --tags --exact-match)"
version="${tag#v}"
revision="$(git rev-parse HEAD)"
short_revision="$(git rev-parse --short=12 HEAD)"
image="$FORGEJO_REGISTRY/$FORGEJO_OWNER/redmine-nextcloud-sync"

printf '%s' "$FORGEJO_REGISTRY_TOKEN" | \
  "${CONTAINER_ENGINE:-podman}" login "$FORGEJO_REGISTRY" \
    --username "$FORGEJO_REGISTRY_USER" --password-stdin

VERSION="$version" \
IMAGE_REF="$image:$version" \
FORGEJO_REPOSITORY_URL="$FORGEJO_URL/$FORGEJO_OWNER/redmine-nextcloud-sync" \
  ./ci/container-smoke.sh

"${CONTAINER_ENGINE:-podman}" tag "$image:$version" "$image:sha-$short_revision"
"${CONTAINER_ENGINE:-podman}" push "$image:$version"
"${CONTAINER_ENGINE:-podman}" push "$image:sha-$short_revision"

./ci/package-chart.sh
chart_file="$(find dist -maxdepth 1 -name 'redmine-nextcloud-sync-*.tgz' -print -quit)"
curl --fail --show-error --silent \
  --user "$FORGEJO_PACKAGE_USER:$FORGEJO_PACKAGE_TOKEN" \
  --request POST --upload-file "$chart_file" \
  "$FORGEJO_URL/api/packages/$FORGEJO_OWNER/helm/api/charts"

echo "published $image:$version from $revision"
