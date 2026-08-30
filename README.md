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

## Модель календаря: MemberDay

Сервис больше не создаёт событий по задачам и не двигает одно сводное событие.
Вместо этого в календаре существует ровно один all-day `VEVENT` на каждого
включённого участника команды на каждую управляемую дату — «MemberDay»:

- **Окно**: `[today, today + calendar_days_ahead]` (по умолчанию 30 дней,
  максимум 366). Желаемое состояние каждого цикла = `enabled members ×
  window days` событий; на каждой управляемой дате ровно N строк.
- **Прошлое неизменяемо**: MemberDay с датой `< today` никогда не
  обновляется, не удаляется и не создаётся заново. История нагрузки в
  календаре фиксируется как факт: при переносе срока или смене статуса в
  Redmine прошедшие даты переписываются только вперёд (today/будущее).
- **Содержимое строки**: SUMMARY — `Имя — уровень (N)`; DESCRIPTION —
  задачи участника на эту дату, сгруппированные по статусам, с полными URL;
  цвет — по уровню WIP. Задача без дат учитывается с даты её создания
  (`created_on`); задача с датами — только внутри `[start|created_on,
  due_date]`; срок не учитывается на следующий день.
- **Cutover со старой моделью** (one-time): legacy task/summary-события, лежащие
  целиком в прошлом, замораживаются; целиком в будущем — удаляются;
  пересекающие today — однократно усекаются до `DTEND = today`.

Task-события и «блуждающая» сводная строка больше не генерируются; их имена
(`rm-{source_id}-issue-*`, `rm-{source_id}-summary-*`) распознаются только для
cutover.

## Состояние разработки

Все этапы плана (0–13) завершены. Реализовано:

- каркас Rust-проекта;
- загрузка и строгая валидация TOML-конфигурации;
- получение секретов только из переменных окружения;
- минимальная приватная доменная модель задачи без темы и описания;
- расчёт WIP (только по `in_progress_status_ids`) для всех включённых
  участников, включая людей без задач; дополнительные статусы отображаются,
  но не влияют на загрузку;
- дневная проекция MemberDay: WIP на каждый день окна по правилам дат задачи
  (без дат — от `created_on`; только due — от создания по сроку включительно;
  start + due — внутри диапазона; срок не учитывается на следующий день);
- расчёт просрочки (только in-progress задачи, `due < today`) как независимой
  диагностики и all-day диапазонов с исключающим `DTEND`;
- диагностика задач с неверным диапазоном, без исполнителя и вне команды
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
  - MemberDay: all-day `VEVENT` со стабильным UID
    `rm-{source_id}-member-day-{user_id}-{YYYYMMDD}@redmine-nextcloud-sync`,
    исключающим `DTEND`, `TRANSP:TRANSPARENT`, без `ATTENDEE`/`VALARM`/
    `ORGANIZER`; SUMMARY — `Имя — уровень (N)`, DESCRIPTION — задачи на дату
    по статусам с полными URL; дополнительные статусы отображаются, но не
    влияют на WIP-уровень;
  - цвета по уровню загрузки, настраиваемые в конфигурации; просрочка —
    отдельная диагностика (in-progress + `due < today`), не влияющая на цвет
    строки и WIP-уровень;
  - экранирование `,`, `;`, `\\` и переводов строк в текстовых полях;
  - CRLF, folding длинных строк, UTF-8/кириллица;
  - произвольные `X-` свойства для идентификации источника и владельца;
  - канонические тесты событий находятся рядом с построителем и не дублируются
    отдельным набором `contains`-проверок;
- CalDAV-клиент для Nextcloud DAV endpoint:
  - `PROPFIND` Depth 0 для проверки существования календаря и аутентификации;
  - CalDAV `calendar-query` REPORT с start-only time-range: за один запрос —
    href, ETag и полное содержимое (`calendar-data`) mutable-окна (today +
    будущее; прошлое не передаётся), плюс legacy-объекты для cutover
    (без N+1-запросов);
  - создание ресурса: `PUT` с `If-None-Match: *`;
  - обновление: `PUT` с `If-Match: "<etag>"`; при `412 Precondition Failed`
    повторное получение ETag и одна повторная попытка;
  - удаление: `DELETE` с `If-Match: "<etag>"`; аналогичный retry на 412;
  - типизированный разбор XML `207 Multi-Status` через Serde/quick-xml с
    декодированием entities и учётом статуса `propstat`;
  - защита владения: клиент принимает только строго канонические имена
    `rm-{source_id}-member-day-{id}-{YYYYMMDD}.ics` и legacy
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
  (MemberDay-строки mutable-окна), сравнивает его с живым календарём и SQLite
  и выводит минимальный план create/update/delete по имени ресурса —
  независимому от абсолютного DAV href; прошлые MemberDay-строки в план не
  входят никогда (frozen past);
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
  создаёт MemberDay-строки окна, повторный цикл без изменений — no-op;
  закрытая/сменённая задача переписывает строки in place (без create/delete);
  прошлые строки заморожены; чужие объекты не изменяются;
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
3. одна дневная проекция MemberDayProjection: WIP-уровень, просрочка и список
   задач каждого участника на каждый день окна [today, today +
   calendar_days_ahead]; диагностика;
4. desired state: ровно enabled members × window days MemberDay (EventSpec с
   fingerprint);
5. Nextcloud: один calendar-query REPORT со start-only time-range — href,
   ETag и полное содержимое mutable-окна (без N+1-запросов);
6. reconciliation O(n): план create/update/delete по имени ресурса
   (past MemberDay — frozen, legacy — cutover);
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
| fingerprint MemberDay | — | ~1.2 µs |
| полная ICS-сериализация MemberDay | — | ~8.5 µs |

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
