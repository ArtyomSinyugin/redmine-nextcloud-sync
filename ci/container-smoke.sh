#!/usr/bin/env bash
set -euo pipefail

engine="${CONTAINER_ENGINE:-podman}"
image="${IMAGE_REF:-localhost/redmine-nextcloud-sync:smoke}"
source_url="${FORGEJO_REPOSITORY_URL:?set FORGEJO_REPOSITORY_URL}"
build_digest="${BUILD_IMAGE_DIGEST:-sha256:33b94e628d268d0987f2d6b78fbae9ffc5cdd456580f45c5381308acc147daa7}"
runtime_digest="${RUNTIME_IMAGE_DIGEST:-sha256:7d52c324e4a552452fbe16ac5c0f1400e5c531ff88920dbd60ff0c872f57d798}"

"$engine" build \
  --build-arg "VERSION=${VERSION:-dev}" \
  --build-arg "REVISION=$(git rev-parse HEAD)" \
  --build-arg "SOURCE_URL=$source_url" \
  --build-arg "BUILD_IMAGE=registry.altlinux.org/p11/base@$build_digest" \
  --build-arg "RUNTIME_IMAGE=registry.altlinux.org/p11/distroless-base@$runtime_digest" \
  --tag "$image" .

"$engine" run --rm "$image" --version
"$engine" image inspect "$image" >/dev/null
"$engine" history --no-trunc "$image"

container_id="$("$engine" create "$image")"
trap '"$engine" rm "$container_id" >/dev/null' EXIT
if "$engine" export "$container_id" | tar -tf - | \
  grep -Eq '(^|/)(\.git|src|target|cargo|rustc)(/|$)'; then
  echo "runtime image contains build sources or toolchain" >&2
  exit 1
fi
