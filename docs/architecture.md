# Архитектура

```text
Redmine REST API (read-only)
       │  GET /issues.json, /issue_statuses.json
       │  X-Redmine-API-Key; конкурентные запросы (project, tracked status),
       │  страницы каждого запроса — bounded concurrency
       ▼
redmine-nextcloud-sync
       ├── одна дневная проекция MemberDayProjection за цикл: WIP
       │   (free/low/normal/high) только по in_progress_status_ids, просрочка
       │   (due_date < today в часовом поясе конфигурации) и список задач на
       │   каждый день окна [today, today + calendar_days_ahead];
       │   additional_calendar_status_ids — только отображение
       ├── desired state: ровно enabled members × window days MemberDay;
       │   EventSpec с fingerprint; ICS рендерится лениво, только для
       │   изменяемых объектов (RFC 5545 + COLOR из RFC 7986)
       ├── SQLite: managed_objects + sync_runs (rusqlite, WAL), изменения —
       │   одной транзакцией; instance lock file: только один писатель
       ├── desired-state reconciliation O(n): живой CalDAV listing — источник
       │   истины о существовании, SQLite — кэш метаданных (ETag/hash/sequence)
       └── HTTP loopback: /health/live, /health/ready, /metrics
       ▼
Nextcloud Calendar (CalDAV, только управляемые ресурсы rm-{source_id}-*)
       ▲  один calendar-query REPORT со start-only time-range за цикл:
       │  href + ETag + полное содержимое mutable-окна (today + будущее)
```

## Модель MemberDay

В календаре ровно один all-day `VEVENT` на включённого участника на каждую
управляемую дату (`rm-{source_id}-member-day-{user_id}-{YYYYMMDD}.ics`, UID
`rm-{source_id}-member-day-{user_id}-{YYYYMMDD}@redmine-nextcloud-sync`).
Желаемое состояние цикла — `enabled members × window days`, где окно =
`[today, today + calendar_days_ahead]` (default 30, max 366).

Правила дат задачи (`IssueSchedule`): без дат — от локальной даты создания
(`created_on`); только start — от `max(start, created_on)` бесконечно; только
due — от создания по `due_date` включительно; start + due — внутри
`[start|created_on, due_date]`; `due < start` — задача исключается и считается
в диагностике `invalid_date_ranges`. Задача никогда не учитывается до своей
даты создания.

**Неизменяемое прошлое.** MemberDay с датой `< today` — frozen: reconcile его
никогда не обновляет, не удаляет и не создаёт заново (прошлые строки даже не
входят в mutable listing). Смена статуса/срока/исполнителя в Redmine
переписывает только today и будущее; история нагрузки остаётся как факт.
Ограничение: при длительном простое сервиса прошлые даты, пока он не работал,
остаются незаполненными (см. `docs/operations.md`).

**Legacy cutover (one-time).** Старые task/summary-события распознаются по
имени и классифицируются один раз: весь диапазон в прошлом → заморожено;
целиком от today → удалено (заменяется MemberDay-строками); пересекает today →
однократный `PUT` с `DTEND = today` (включительно) и bump `SEQUENCE`, остальное
содержимое сохранено.

## Модули

| Модуль | Ответственность |
| --- | --- |
| `config` | строгая TOML-валидация; секреты только из окружения (`SecretString`) |
| `domain` | задачи, участники, `IssueSchedule`, дневная проекция MemberDay (WIP, просрочка, диагностика) |
| `redmine` | read-only REST-клиент: один tracked snapshot — конкурентные запросы `(project, status)` по объединению in-progress и additional статусов, лимит `max_parallel_requests`, пагинация, retries; канонический `issue_url(base, id)` |
| `calendar` | построитель MemberDay VEVENT: all-day, `TRANSP:TRANSPARENT`, цвета по уровню, задачи по статусам с полными URL в DESCRIPTION, экранирование, стабильный UID |
| `nextcloud` | CalDAV-клиент (PROPFIND/PUT/DELETE), mutable-window calendar-query REPORT (start-only time-range), типизированный разбор 207, ownership guard |
| `state` | SQLite-репозиторий, миграции, instance lock |
| `sync` | planner (desired state + план), reconciler (сравнение O(n)), runner (применение плана) |
| `daemon` | poll loop с jitter и backoff, graceful shutdown, метрики |
| `http` | axum: liveness, readiness, Prometheus text format |
| `net` | общий транспорт: CA-файл, retryable статусы, backoff, Retry-After (seconds и HTTP-date) |

## Пайплайн цикла

```text
1. today — один раз в часовом поясе конфигурации;
2. Redmine: запросы (project, status) конкурентно — единый tracked snapshot
   по объединению in_progress_status_ids и additional_calendar_status_ids;
   страницы каждого запроса — одним bounded-concurrency-проходом;
   дедупликация по issue.id;
3. одна MemberDayProjection: уровни (только in-progress), просрочка, список
   задач на каждый день окна (не пересчитывается);
4. desired state: enabled members × window days MemberDay (fingerprint до
   сериализации);
5. Nextcloud: один calendar-query REPORT со start-only time-range (без
   N+1-запросов);
6. reconciliation O(n) по имени ресурса и ключу (kind, id): план create/update/delete;
7. SQLite: apply_batch — все изменения одной транзакцией вместе с sync_runs.
```

Повторный цикл без изменений: 0 `PUT`/`DELETE` (fingerprint не меняется,
`DTSTAMP`/`SEQUENCE` обновляются только при реальном изменении содержимого).

## Ключевые инварианты

1. **Полный снимок.** Запуск успешен только если получены все страницы всех
   запросов; при любой ошибке удаления не выполняются (`RedmineIncompleteSnapshot`).
2. **Один MemberDay — один ресурс.** Имя/UID строки определяются участником и
   датой (`rm-{source_id}-member-day-{user_id}-{YYYYMMDD}`); любое изменение
   Redmine — это in-place обновление строк today/будущего, create/delete для
   MemberDay не возникает при смене статуса/срока/исполнителя.
3. **WIP ≠ отображение.** `additional_calendar_status_ids` показываются в
   описании MemberDay, но не влияют на WIP-уровень и метрику `active_issues`.
   Просрочка — отдельная диагностика (in-progress + `due < today`), видимая
   только в метриках; она не влияет ни на цвет строки, ни на WIP.
4. **Идемпотентность.** Payload hash считается по нормализованному iCalendar без
   `DTSTAMP`/`LAST-MODIFIED`/`SEQUENCE`; второй запуск без изменений — 0 PUT/DELETE.
5. **Владение.** Управляются только ресурсы с префиксом `rm-{source_id}-`.
   DELETE дополнительно требует подтверждённой строки SQLite либо обоих маркеров
   в содержимом объекта (`X-SYNC-OWNER`, `X-REDMINE-SOURCE-ID`).
6. **SEQUENCE.** Вычисляется до сериализации: в тело PUT попадает
   `stored_sequence + 1`; в SQLite записывается только после успешного ответа.
7. **Один писатель SQLite.** Эксклюзивный file lock на `<state_path>.lock`
   (`std::fs::File::try_lock`, fs4 для MSRV); второй экземпляр получает понятную
   ошибку `Locked`.
8. **Транспорт.** Общая retry-политика для Redmine и CalDAV: timeout/connect,
   429/502/503/504 с backoff + jitter; без повторов для 400/401/403/404.
9. **Frozen past.** MemberDay с датой `< today` никогда не создаётся,
   не обновляется и не удаляется; mutable listing (start-only time-range) и
   reconcile пропускают прошлые строки до сети и в плане.
10. **Midnight guard.** Если локальная дата сменилась после начала цикла, все
    remote-мутации прерываются с `CalendarDateRolledOver`: ни одна запись не
    попадает «на вчера».

## Чего сервис не делает

- не пишет в Redmine;
- не создаёт `ATTENDEE`/`VALARM`/приглашения/напоминания;
- не хранит тему и описание задач (в SQLite, логах и календаре);
- не удаляет чужие события Nextcloud.
