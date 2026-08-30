#!/usr/bin/env bash
# Render matrix for the redmine-nextcloud-sync chart.
#
# Level 1: helm lint --strict per CI values file.
# Level 2: positive helm template scenarios (must render, then assert props).
# Level 3: negative scenarios (must fail with a validation error).
#
# Usage: bash ci/render-tests.sh   (from anywhere; locates the chart itself)
set -u

CHART_DIR="$(cd "$(dirname "$0")/.." && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

fail=0

render() { # name args...  -> $WORK/render-<name>.yaml / $WORK/<name>.err
  local name="$1"; shift
  helm template "test-$name" "$CHART_DIR" "$@" >"$WORK/render-$name.yaml" 2>"$WORK/$name.err"
}

expect_ok() { # name args...
  local name="$1"; shift
  if render "$name" "$@"; then
    echo "ok      $name"
  else
    echo "FAIL    $name (expected success)"
    sed 's/^/        /' "$WORK/$name.err"
    fail=1
  fi
}

expect_fail() { # name expected-substring args...
  local name="$1" want="$2"; shift 2
  if render "$name" "$@"; then
    echo "FAIL    $name (expected failure, but rendered)"
    fail=1
  elif grep -qF "$want" "$WORK/$name.err"; then
    echo "ok      $name (rejected: $want)"
  else
    echo "FAIL    $name (failed without the expected message)"
    sed 's/^/        /' "$WORK/$name.err"
    fail=1
  fi
}

check() { # name property   (reads $WORK/render-<name>.yaml)
  local name="$1" prop="$2" file="$WORK/render-$1.yaml"
  if grep -qF "$prop" "$file"; then
    echo "ok      $name contains: $prop"
  else
    echo "FAIL    $name missing: $prop"
    fail=1
  fi
}

echo "== level 1: helm lint --strict =="
for f in "$CHART_DIR"/ci/*-values.yaml; do
  if helm lint --strict "$CHART_DIR" -f "$f" >"$WORK/lint.err" 2>&1; then
    echo "ok      lint $(basename "$f")"
  else
    echo "FAIL    lint $(basename "$f")"
    sed 's/^/        /' "$WORK/lint.err"
    fail=1
  fi
done

echo "== level 2: positive render matrix =="
expect_ok minimal -f "$CHART_DIR/ci/minimal-values.yaml"
check minimal "replicas: 1"
check minimal "type: Recreate"
check minimal 'image: "registry.altlinux.org/alt/redmine-nextcloud-sync:0.2.0"'
check minimal "automountServiceAccountToken: false"
check minimal "fsGroup: 65532"
check minimal 'listen_address = "0.0.0.0:9187"'
check minimal 'shutdown_timeout_seconds = 45'
check minimal "calendar_days_ahead = 30"
check minimal "kind: PersistentVolumeClaim"
check minimal "helm.sh/resource-policy: keep"
check minimal "type: ClusterIP"
if grep -qF "emptyDir:" "$WORK/render-minimal.yaml"; then
  echo "FAIL    Helm check Pod must not mount throwaway state"; fail=1
else
  echo "ok      Helm check Pod has no throwaway state"
fi

expect_ok existing-pvc -f "$CHART_DIR/ci/existing-pvc-values.yaml"
if grep -qF "kind: PersistentVolumeClaim" "$WORK/render-existing-pvc.yaml"; then
  echo "FAIL    existing-pvc must not render a PVC"; fail=1
else
  echo "ok      existing-pvc renders no PVC"
fi
check existing-pvc "claimName: rncs-existing-state"

expect_ok digest -f "$CHART_DIR/ci/digest-values.yaml"
check digest '@sha256:1234567890abcdef'

expect_ok servicemonitor -f "$CHART_DIR/ci/servicemonitor-values.yaml"
check servicemonitor "kind: ServiceMonitor"
check servicemonitor "scrapeTimeout: 10s"

expect_ok storageclass -f "$CHART_DIR/ci/minimal-values.yaml" \
  --set persistence.storageClass=fast
check storageclass 'storageClassName: "fast"'

expect_ok no-dynamic-storage -f "$CHART_DIR/ci/minimal-values.yaml" \
  --set persistence.storageClass=-
check no-dynamic-storage 'storageClassName: ""'

expect_ok pvc-no-keep -f "$CHART_DIR/ci/minimal-values.yaml" \
  --set persistence.keep=false
if grep -qF "helm.sh/resource-policy: keep" "$WORK/render-pvc-no-keep.yaml"; then
  echo "FAIL    pvc-no-keep must not retain the PVC"; fail=1
else
  echo "ok      pvc-no-keep has no retention annotation"
fi

expect_ok ca-configmap -f "$CHART_DIR/ci/minimal-values.yaml" \
  --set tls.ca.configMapName=company-ca
check ca-configmap 'ca_file = "/etc/redmine-nextcloud-sync/ca/ca.crt"'
check ca-configmap "name: company-ca"

expect_ok ca-secret -f "$CHART_DIR/ci/minimal-values.yaml" \
  --set tls.ca.secretName=company-ca
check ca-secret "secretName: company-ca"

expect_ok image-tag -f "$CHART_DIR/ci/minimal-values.yaml" \
  --set image.tag=0.2.0
check image-tag ':0.2.0"'

expect_ok sa-create -f "$CHART_DIR/ci/minimal-values.yaml" \
  --set serviceAccount.create=true
check sa-create "kind: ServiceAccount"

expect_ok member-disabled -f "$CHART_DIR/ci/minimal-values.yaml" \
  --set teamMembers[0].enabled=false
check member-disabled "enabled = false"

expect_ok horizon -f "$CHART_DIR/ci/minimal-values.yaml" \
  --set config.calendarDaysAhead=7
check horizon "calendar_days_ahead = 7"

expect_ok dev-http -f "$CHART_DIR/ci/minimal-values.yaml" \
  --set config.developmentAllowHttp=true \
  --set redmine.baseUrl=http://redmine.example.test

# additional_calendar_status_ids: rendered TOML, not just the YAML key.
check minimal 'additional_calendar_status_ids = []'

cat >"$WORK/add-statuses-empty.values.yaml" <<'EMPTY'
redmine: { baseUrl: "https://r.example.test", additionalCalendarStatusIds: [] }
nextcloud: { calendarUrl: "https://c.example.test/dav/" }
secrets: { existingSecret: s }
EMPTY
expect_ok add-statuses-empty -f "$WORK/add-statuses-empty.values.yaml"
check add-statuses-empty 'additional_calendar_status_ids = []'

expect_ok add-statuses -f "$CHART_DIR/ci/minimal-values.yaml" \
  --set redmine.additionalCalendarStatusIds[0]=1 \
  --set redmine.additionalCalendarStatusIds[1]=4 \
  --set redmine.additionalCalendarStatusIds[2]=5 \
  --set redmine.additionalCalendarStatusIds[3]=6
check add-statuses 'additional_calendar_status_ids = [1,4,5,6]'

cat >"$WORK/escaped-name.values.yaml" <<'ESC'
redmine: { baseUrl: "https://r.example.test" }
nextcloud: { calendarUrl: "https://c.example.test/dav/" }
secrets: { existingSecret: s }
teamMembers:
  - redmineUserId: 17
    displayName: 'Иван "Ivan" \ Иванов'
    enabled: true
ESC
expect_ok escaped-name -f "$WORK/escaped-name.values.yaml"
check escaped-name '"Ivan\"'

echo "== level 3: negative tests =="
cat >"$WORK/dup-user.values.yaml" <<'DUP'
redmine: { baseUrl: "https://r.example.test" }
nextcloud: { calendarUrl: "https://c.example.test/dav/" }
secrets: { existingSecret: s }
teamMembers:
  - { redmineUserId: 17, displayName: A, enabled: true }
  - { redmineUserId: 17, displayName: B, enabled: true }
DUP
expect_fail dup-user "duplicate teamMembers.redmineUserId: 17" \
  -f "$WORK/dup-user.values.yaml"

expect_fail http-prod "does not match pattern" \
  -f "$CHART_DIR/ci/minimal-values.yaml" \
  --set redmine.baseUrl=http://redmine.example.test

expect_fail bad-sourceid "pattern" \
  -f "$CHART_DIR/ci/minimal-values.yaml" --set config.sourceId='Bad_ID'

expect_fail bad-color "pattern" \
  -f "$CHART_DIR/ci/minimal-values.yaml" --set colors.high=red

expect_fail empty-secret "secrets.existingSecret is required" \
  -f "$CHART_DIR/ci/minimal-values.yaml" --set secrets.existingSecret=''

expect_fail bad-digest "sha256" \
  -f "$CHART_DIR/ci/minimal-values.yaml" --set image.digest=sha256:abc

expect_fail horizon-negative "minimum" \
  -f "$CHART_DIR/ci/minimal-values.yaml" --set config.calendarDaysAhead=-1

expect_fail horizon-too-large "maximum" \
  -f "$CHART_DIR/ci/minimal-values.yaml" --set config.calendarDaysAhead=367

expect_fail parallel-zero "minimum" \
  -f "$CHART_DIR/ci/minimal-values.yaml" --set config.maxParallelRequests=0

expect_fail bad-status-id "minimum" \
  -f "$CHART_DIR/ci/minimal-values.yaml" --set redmine.inProgressStatusIds[0]=0

expect_fail dup-add-status "items at 0 and 1 are equal" \
  -f "$CHART_DIR/ci/minimal-values.yaml" \
  --set redmine.additionalCalendarStatusIds[0]=1 \
  --set redmine.additionalCalendarStatusIds[1]=1

cat >"$WORK/overlap-status.values.yaml" <<'OVLP'
redmine:
  baseUrl: "https://r.example.test"
  inProgressStatusIds: [3, 4]
  additionalCalendarStatusIds: [4, 5]
nextcloud: { calendarUrl: "https://c.example.test/dav/" }
secrets: { existingSecret: s }
OVLP
expect_fail overlap-status "overlaps redmine.inProgressStatusIds: 4" \
  -f "$WORK/overlap-status.values.yaml"

expect_fail zero-add-status "minimum" \
  -f "$CHART_DIR/ci/minimal-values.yaml" --set redmine.additionalCalendarStatusIds[0]=0

expect_fail both-ca "mutually exclusive" \
  -f "$CHART_DIR/ci/minimal-values.yaml" \
  --set tls.ca.configMapName=cm --set tls.ca.secretName=sec

expect_fail short-grace "shutdownTimeoutSeconds + 10" \
  -f "$CHART_DIR/ci/minimal-values.yaml" \
  --set config.shutdownTimeoutSeconds=55 --set terminationGracePeriodSeconds=60

expect_fail empty-network-policy "empty rules would deny all traffic" \
  -f "$CHART_DIR/ci/minimal-values.yaml" --set networkPolicy.enabled=true

echo
if [ "$fail" -eq 0 ]; then
  echo "all render tests passed"
else
  echo "render tests FAILED"
fi
exit "$fail"
