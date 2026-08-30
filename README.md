# redmine-nextcloud-sync

Односторонний сервис синхронизации активных задач Redmine с общим календарём
Nextcloud. Redmine остаётся единственным источником истины.

Сервис показывает WIP — число одновременно активных задач. Это не учёт часов и не
процент занятости:

| Активных задач | Уровень |
| ---: | --- |
| 0 | `free` |
| 1 | `low` |
| 2 | `normal` |
| 3 и более | `high` |

## Состояние разработки

Все этапы плана (0–13, `review.md`) завершены. Реализовано:

- каркас Rust-проекта;
- загрузка и строгая валидация TOML-конфигурации;
- получение секретов только из переменных окружения;
- минимальная приватная доменная модель задачи без темы и описания;
- расчёт WIP (только по `in_progress_status_ids`) для всех включённых
  участников, включая людей без задач; дополнительные статусы отображаются,
  но не влияют на загрузку;
- расчёт просрочки (только in-progress задачи) и all-day диапазонов с исключающим `DTEND`;
- диагностика задач без дат, с неверным диапазоном, без исполнителя и вне команды;
- read-only клиент Redmine REST: единый tracked snapshot по всем проектам и
  отслеживаемым статусам (`in_progress_status_ids` + `additional_calendar_status_ids`)
  с пагинацией (`total_count`/`offset`/`limit`); запросы `(project, status)`
  выполняются конкурентно, страницы каждого запроса — одним bounded-concurrency-
  проходом под общим лимитом `max_parallel_requests`;
- дедупликация задач по `issue.id` (при конфликте берётся свежее `updated_on`);
- повторные попытки с экспоненциальным backoff и jitter для timeout, connect
  ошибок, `429`, `502`, `503`, `504`; без повторов для `401`/`403`;
- защита от неполного снимка: любая ошибка страницы прерывает полный снимок;
  нарушения pagination envelope возвращают `RedmineIncompleteSnapshot`;
- корпоративный CA-файл через `service.ca_file` (проверка сертификатов никогда
  не отключается);
- mock-тесты клиента на wiremock: API-ключ заголовком, пагинация, дедупликация,
  пустой список проектов, `401`/`403`, `5xx`, некорректный JSON и даты;
- построитель iCalendar-событий (RFC 5545) на библиотеке `icalendar`:
  - событие задачи: all-day `VEVENT` со стабильным UID
    `rm-{source_id}-issue-{id}@redmine-nextcloud-sync`, исключающим `DTEND`,
    `TRANSP:TRANSPARENT`, без `ATTENDEE`/`VALARM`/`ORGANIZER`; SUMMARY содержит
    исполнителя, статус и полный URL задачи (например,
    `[Иван Иванов] В работе · https://redmine.example.test/issues/4352 · нормальная загрузка (2)`);
    дополнительные статусы отображаются без формулировки о загрузке;
  - ежедневное сводное событие участника со стабильным UID
    `rm-{source_id}-summary-{user_id}@redmine-nextcloud-sync`: в описании — все
    отслеживаемые задачи (статус + полный URL) и отдельно число задач «в работе»;
  - цвета по уровню загрузки и просрочке, настраиваемые в конфигурации;
  - просроченная задача: чёрный цвет + текстовый префикс `⚠ ПРОСРОЧЕНО ·`
    + категория `OVERDUE` + `X-REDMINE-OVERDUE:TRUE` (цвет не единственный
    способ сообщить о просрочке);
  - экранирование `,`, `;`, `\\` и переводов строк в текстовых полях;
  - CRLF, folding длинных строк, UTF-8/кириллица;
  - произвольные `X-` свойства для идентификации источника и владельца;
  - канонические тесты событий находятся рядом с построителем и не дублируются
    отдельным набором `contains`-проверок;
- CalDAV-клиент для Nextcloud DAV endpoint:
  - `PROPFIND` Depth 0 для проверки существования календаря и аутентификации;
  - CalDAV `calendar-query` REPORT: за один запрос — href, ETag и полное
    содержимое (`calendar-data`) всех объектов календаря (без N+1-запросов);
  - создание ресурса: `PUT` с `If-None-Match: *`;
  - обновление: `PUT` с `If-Match: "<etag>"`; при `412 Precondition Failed`
    повторное получение ETag и одна повторная попытка;
  - удаление: `DELETE` с `If-Match: "<etag>"`; аналогичный retry на 412;
  - типизированный разбор XML `207 Multi-Status` через Serde/quick-xml с
    декодированием entities и учётом статуса `propstat`;
  - защита владения: клиент принимает только строго канонические имена
    `rm-{source_id}-{issue|summary}-{id}.ics` (хвосты вроде `-copy.ics`
    отклоняются), PUT/DELETE требуют UID и оба внутренних маркера владельца;
    ручное изменение своего события (дрейф ETag) обнаруживается и объект
    перезаписывается, чужие объекты не изменяются никогда;
  - запрет redirects между origin; HTTPS по умолчанию;
  - повторные попытки для `429`, `502`, `503`, `504` и сетевых ошибок;
  - `401`/`403` → `NextcloudAuthentication` без повторов;
  - mock-тесты на wiremock: PROPFIND Depth 0, calendar-query REPORT,
    PUT create/update, DELETE, ETag conflict retry, аутентификация, 404,
    ownership guard;
- локальное состояние в SQLite (`rusqlite`, встроенные миграции по
  `PRAGMA user_version`): таблица управляемых объектов с payload hash, ETag и
  SEQUENCE, журнал запусков `sync_runs`; WAL, `busy_timeout`, создание каталога
  состояния;
- desired-state reconciliation: каждый цикл строит полное желаемое состояние
  (события задач + ежедневные сводки), сравнивает его с живым календарём и
  SQLite и выводит минимальный план create/update/delete по имени ресурса —
  независимому от абсолютного DAV href;
- идемпотентность: payload hash считается по нормализованному iCalendar без
  `DTSTAMP`/`LAST-MODIFIED`/`SEQUENCE`, поэтому второй запуск без изменений не
  выполняет ни одного `PUT`/`DELETE`;
- безопасность удаления: устаревшие объекты удаляются только после полного
  успешного снимка Redmine и только если владение подтверждено строкой SQLite
  или содержимым объекта (оба маркера `X-SYNC-OWNER` и `X-REDMINE-SOURCE-ID`);
  чужие события, встречи и объекты других интеграций не трогаются никогда;
- восстановление после потери состояния: объект, известный только календарю
  (без надёжного payload hash), перезаписывается обновлением, а не удаляется;
- журнал запусков: каждый цикл регистрируется с номером, статусом и счётчиками
  (получено/создано/обновлено/удалено) для готовности к readiness-check;
- end-to-end reconciliation-тесты на wiremock + реальном SQLite: первый запуск
  создаёт события, второй — no-op; закрытая задача удаляется вместе со строкой
  состояния; чужие объекты не изменяются;
- демон: poll loop с jitter и exponential backoff, graceful shutdown по
  SIGTERM/SIGINT, HTTP loopback `/health/live`, `/health/ready`, `/metrics`
  (Prometheus text format), структурированные JSON-логи через `tracing`;
- CLI: `run`, `sync-once [--dry-run]`, `check [--write-test]`,
  `list-redmine-statuses`, `list-active-assignees`;
- защита единственного писателя SQLite: эксклюзивный file lock на
  `<state_path>.lock`; второй экземпляр завершается понятной ошибкой;
- упаковка для ALT Linux: systemd unit с hardening, sysusers.d, tmpfiles.d,
  пример `/etc/sysconfig` (секреты, `0600`), RPM spec; документация в `docs/`.

Dockerfile (multi-stage на ALT p11: builder + distroless-base runtime,
non-root UID 65532) находится в корне репозитория; runtime-контракт зафиксирован
в `docs/container-contract.md`. Helm-чарт для Kubernetes — в каталоге
`charts/redmine-nextcloud-sync/` (singleton Deployment со стратегией Recreate,
ConfigMap, existing Secret, PVC, probes, ServiceMonitor, NetworkPolicy, render-
tесты; образы берутся исключительно из `registry.altlinux.org`).

## Пайплайн синхронизации

Каждый цикл — один полный проход по данным:

```text
1. today фиксируется в часовом поясе конфигурации (один раз за цикл);
2. Redmine: конкурентные запросы (project, status) → страницы каждого запроса
   одним bounded-concurrency-проходом → дедупликация по issue.id;
3. один WorkloadSnapshot: WIP-уровень и просрочка каждого участника, диагностика;
4. desired state: события задач + ежедневные сводки (EventSpec с fingerprint);
5. Nextcloud: один calendar-query REPORT — href, ETag и полное содержимое
   всех объектов календаря (без N+1-запросов);
6. reconciliation O(n): план create/update/delete по имени ресурса;
   PUT/DELETE только для изменённых управляемых объектов;
7. SQLite: все изменения состояния — одной транзакцией вместе с записью sync_runs.
```

`DTSTAMP`/`SEQUENCE` обновляются только при реальном изменении содержимого,
поэтому повторный цикл без изменений не выполняет ни одного `PUT`/`DELETE`.

## Производительность

Результаты `cargo bench` (divan; до/после оптимизаций, median):

| Бенчмарк | До | После |
| --- | ---: | ---: |
| reconciliation 100k объектов | 1.834 s | 564 ms |
| reconciliation 10k объектов | 158.3 ms | 53.1 ms |
| workload 500 участников / 100k задач | 22.36 ms | 21.7 ms |
| fingerprint события задачи | — | ~1.2 µs |
| полная ICS-сериализация события | — | ~8.5 µs |

Полный снимок Redmine и `calendar-query` REPORT не являются узким местом на
типовых размерах (сотни задач, десятки участников), поэтому incremental-режимы
(`sync-collection`, hybrid issue cache) сознательно не реализованы; полный
снимок намеренно выбран как защита от «пропавших» задач.

## Проверка

```shell
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets
cargo bench          # опционально, divan
```

CI (`.github/workflows/ci.yml`) выполняет те же проверки при push/PR.
Для Forgejo эквивалентный pipeline: шаги `fmt` → `clippy` → `test` из блока выше.

## Конфигурация

Скопируйте `config.example.toml`, задайте секреты через окружение и проверьте файл:

```shell
export REDMINE_API_KEY='...'
export NEXTCLOUD_APP_PASSWORD='...'
cargo run -- --config ./config.toml check --write-test
cargo run -- --config ./config.toml sync-once --dry-run
cargo run -- --config ./config.toml sync-once
```

HTTP запрещён по умолчанию. `development_allow_http = true` предназначен только для
локальных тестовых стендов.

## Документация

- [`docs/architecture.md`](docs/architecture.md) — модули и инварианты;
- [`docs/operations.md`](docs/operations.md) — установка, настройка Redmine/Nextcloud,
  systemd, наблюдаемость, типовые инциденты;
- [`docs/security.md`](docs/security.md) — секреты, TLS, hardening, приватность;
- [`docs/decisions/`](docs/decisions/) — архитектурные решения (ADR);
- [`packaging/alt/`](packaging/alt/) — systemd unit, sysusers.d, tmpfiles.d, RPM spec.
