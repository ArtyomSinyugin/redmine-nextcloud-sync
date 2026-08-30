# Helm-чарт `redmine-nextcloud-sync`

Устанавливает сервис синхронизации WIP-загрузки Redmine в календарь Nextcloud.

**This chart intentionally runs exactly one application replica.** Причина:
SQLite + single-writer reconciliation (для `state.sqlite3` эксклюзивный file
lock создаётся как `state.lock` через `Path::with_extension("lock")`).
Горизонтальное масштабирование требует внешнего state
store и leader election — приложение их не поддерживает, поэтому чарт не
имеет `replicaCount`, HPA и PDB.

## Requirements

- Kubernetes >= 1.25 (используются `fsGroupChangePolicy` и standard probes).
- Образ только из `registry.altlinux.org`.
- Предварительно созданный Secret с credentials (чарт **не** создаёт секреты).
- Для `metrics.serviceMonitor.enabled=true` — Prometheus Operator CRD
  `monitoring.coreos.com/v1`.

## Installation

```shell
helm install rncs ./charts/redmine-nextcloud-sync \
  -f values.yaml \
  --set redmine.baseUrl=https://redmine.example.test \
  --set nextcloud.calendarUrl='https://cloud.example.test/remote.php/dav/calendars/redmine-sync/team/' \
  --set secrets.existingSecret=redmine-nextcloud-sync \
  --set 'teamMembers[0].redmineUserId=17' \
  --set 'teamMembers[0].displayName=Иван Иванов' \
  --set teamMembers[0].enabled=true
```

Минимальный набор обязательных values: `redmine.baseUrl`,
`nextcloud.calendarUrl`, `secrets.existingSecret`. Валидация выполняется на
этапе `helm lint`/`helm template` (см. `values.schema.json` и
`ci/render-tests.sh`).

## Required Secret

Чарт ожидает существующий Secret с двумя ключами:

```shell
kubectl create secret generic redmine-nextcloud-sync \
  --from-literal=REDMINE_API_KEY='...' \
  --from-literal=NEXTCLOUD_APP_PASSWORD='...'
```

Имена ключей настраиваются через `secrets.redmineApiKeyKey` и
`secrets.nextcloudAppPasswordKey`. Реальные значения не хранить в репозитории.

## Redmine status ids

`redmine.inProgressStatusIds` — статусы, влияющие на WIP/загрузку и
просрочку (обязательный непустой список). `redmine.additionalCalendarStatusIds`
— дополнительные статусы, отображаемые в календаре, но исключённые из WIP,
загрузки и просрочки. ID берутся из вывода
`redmine-nextcloud-sync list-redmine-statuses`. Дубликаты внутри списка и
пересечение двух списков отклоняются при `helm lint`/`helm template`.

## Minimal values

См. `ci/minimal-values.yaml` — минимальный набор, успешно рендерящийся
чарт. Дополнительные сценарии: `digest-values.yaml`,
`existing-pvc-values.yaml`, `servicemonitor-values.yaml`.

## Custom CA

Корпоративный CA подключается без пересборки образа (взаимоисключающие
источники):

```yaml
tls:
  ca:
    configMapName: company-ca   # или secretName, но не оба сразу
    key: ca.crt
```

Файл монтируется в `/etc/redmine-nextcloud-sync/ca/`, а в конфиг записывается
`service.ca_file`. System-wide CA store контейнера не изменяется.

## Persistent state

По умолчанию чарт создаёт PVC `<fullname>-state` (`ReadWriteOnce`). Для
готового claim:

```yaml
persistence:
  existingClaim: my-claim
```

В этом случае чарт PVC не рендерит. Если CSI-driver поддерживает,
рекомендуется `ReadWriteOncePod` для более строгого single-pod enforcement;
application file lock остаётся последним уровнем защиты.

Созданный чартом PVC по умолчанию имеет `helm.sh/resource-policy: keep` и
переживает `helm uninstall`. Для повторной установки укажите его имя в
`persistence.existingClaim` (или используйте то же имя release). При
`persistence.keep=false` PVC управляется Helm и может быть удалён вместе с
release. `storageClass: ""` использует default StorageClass,
`storageClass: "-"` записывает `storageClassName: ""` и отключает dynamic
provisioning.

## Image pinning

По умолчанию берётся `repository:tag`, где пустой `tag` падает на
`Chart.appVersion`. Для production GitOps зафиксировать immutable digest:

```yaml
image:
  digest: "sha256:<64 hex>"
```

Формат digest проверяется и схемой, и template-level валидацией. `latest` не
использовать как production default.

## Monitoring

Service всегда имеет безопасный внутренний тип `ClusterIP` и
`publishNotReadyAddresses: true`,
поэтому Prometheus продолжает скрапить `/metrics`, даже когда readiness
падает. ServiceMonitor опционален (`metrics.serviceMonitor.enabled=true`).
Для локального доступа используйте `kubectl port-forward`.

## Health checks

- `startupProbe`/`livenessProbe` → `/health/live` (не зависит от Redmine/Nextcloud).
- `readinessProbe` → `/health/ready` (учитывает freshness последней успешной синхронизации).

Все три — HTTP; shell в runtime отсутствует.

## Security model

- `runAsNonRoot=true`, UID/GID 65532 (совпадает с `USER` в Dockerfile).
- `allowPrivilegeEscalation=false`, `readOnlyRootFilesystem=true`,
  `capabilities.drop: [ALL]`, `seccompProfile: RuntimeDefault`.
- ServiceAccount token не монтируется (`automountServiceAccountToken=false`),
  SA по умолчанию не создаётся.
- Секреты только через env из существующего Secret; в ConfigMap и логи не
  попадают.

## Upgrades

Изменение любого values, влияющего на `config.toml`, меняет аннотацию
`checksum/config` в Pod template и перезапускает Deployment со стратегией
`Recreate` (сначала старый Pod останавливается, затем поднимается новый —
параллельных writer нет). PVC переживает upgrade.

## Secret rotation

Env-переменные не обновляются внутри запущенного Pod. После изменения Secret:

```shell
kubectl rollout restart deployment/<fullname>
```

или поменять нейтральный триггер `rolloutToken` (аннотация
`rncs.io/rollout-token`). Чарт не зависит от конкретного reloader.

## Uninstall/recovery

- При `persistence.keep=true` `helm uninstall` оставляет созданный чартом PVC;
  при `keep=false` он может быть удалён.
- SQLite — кэш метаданных; источник истины о существовании объектов — живой
  CalDAV listing. При потере `state.sqlite` reconciliation восстанавливает
  управляемый набор из календаря, чужие события не повреждаются.

## Helm tests

```shell
helm test <release>
```

Запускает тот же application image с командой `check` (валидация конфига,
Redmine и Nextcloud credentials, доступ к календарю). Команда не использует
SQLite, поэтому test Pod не монтирует ни основной PVC, ни writable state.

## NetworkPolicy

`networkPolicy.enabled=true` требует хотя бы одно ingress- или egress-правило:
пустой список незаметно превратил бы policy в deny-all. Правила передаются в
Kubernetes без изменения; стандартная NetworkPolicy не умеет FQDN, поэтому
Redmine и Nextcloud задаются через `namespaceSelector`, `podSelector` или
`ipBlock`. Для DNS обычно нужен отдельный egress rule, например:

```yaml
networkPolicy:
  enabled: true
  ingress:
    - from:
        - namespaceSelector: {}
      ports:
        - { protocol: TCP, port: 9187 }
  egress:
    - to:
        - namespaceSelector:
            matchLabels:
              kubernetes.io/metadata.name: kube-system
      ports:
        - { protocol: UDP, port: 53 }
        - { protocol: TCP, port: 53 }
    - to:
        - ipBlock: { cidr: 10.0.0.0/8 }
      ports:
        - { protocol: TCP, port: 443 }
```

## Known limitations

- Ровно один реплик; нет HPA/VPA/PDB/StatefulSet/Ingress.
- NetworkPolicy опционален и является pass-through; FQDN egress не
  поддерживается, DNS egress указывается явно.
- `developmentAllowHttp=true` разрешает plain HTTP — только для разработки.
- Multiarch/SBOM/подпись обрамления — вне текущего чарта.
