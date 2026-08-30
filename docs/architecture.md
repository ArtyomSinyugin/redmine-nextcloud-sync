# Архитектура

```text
Redmine REST API (read-only)
       │  GET /issues.json, /issue_statuses.json
       │  X-Redmine-API-Key; конкурентные запросы (project, tracked status),
       │  страницы каждого запроса — bounded concurrency
       ▼
redmine-nextcloud-sync
       ├── один WorkloadSnapshot за цикл: WIP (free/low/normal/high) только по
       │   in_progress_status_ids + просрочка (due_date < today в часовом поясе
       │   конфигурации); additional_calendar_status_ids — только отображение
       ├── desired state: EventSpec с fingerprint; ICS рендерится лениво,
       │   только для изменяемых объектов (RFC 5545 + COLOR из RFC 7986)
       ├── SQLite: managed_objects + sync_runs (rusqlite, WAL), изменения —
       │   одной транзакцией; instance lock file: только один писатель
       ├── desired-state reconciliation O(n): живой CalDAV listing — источник
       │   истины о существовании, SQLite — кэш метаданных (ETag/hash/sequence)
       └── HTTP loopback: /health/live, /health/ready, /metrics
       ▼
Nextcloud Calendar (CalDAV, только управляемые ресурсы rm-{source_id}-*)
       ▲  один calendar-query REPORT за цикл: href + ETag + полное содержимое
```

## Модули

| Модуль | Ответственность |
| --- | --- |
| `config` | строгая TOML-валидация; секреты только из окружения (`SecretString`) |
| `domain` | задачи, участники, WIP, просрочка, диагностика плохих данных |
| `redmine` | read-only REST-клиент: один tracked snapshot — конкурентные запросы `(project, status)` по объединению in-progress и additional статусов, лимит `max_parallel_requests`, пагинация, retries; канонический `issue_url(base, id)` |
| `calendar` | построитель VEVENT: all-day, `TRANSP:TRANSPARENT`, цвета, просрочка, статус и полный URL задачи в SUMMARY/DESCRIPTION/URL, экранирование, стабильный UID |
| `nextcloud` | CalDAV-клиент (PROPFIND/PUT/DELETE), типизированный разбор 207, ownership guard |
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
3. один WorkloadSnapshot: уровни (только in-progress), просрочка, диагностика
   (не пересчитывается);
4. desired state: события задач + ежедневные сводки (fingerprint до сериализации);
5. Nextcloud: один calendar-query REPORT (без N+1-запросов);
6. reconciliation O(n) по имени ресурса и ключу (kind, id): план create/update/delete;
7. SQLite: apply_batch — все изменения одной транзакцией вместе с sync_runs.
```

Повторный цикл без изменений: 0 `PUT`/`DELETE` (fingerprint не меняется,
`DTSTAMP`/`SEQUENCE` обновляются только при реальном изменении содержимого).

## Ключевые инварианты

1. **Полный снимок.** Запуск успешен только если получены все страницы всех
   запросов; при любой ошибке удаления не выполняются (`RedmineIncompleteSnapshot`).
2. **Один issue — один ресурс.** UID и имя ресурса не зависят от статуса
   (`rm-{source_id}-issue-{id}`); смена статуса — это обновление того же объекта,
   а tracked → untracked — удаление после полного снимка.
3. **WIP ≠ отображение.** `additional_calendar_status_ids` показываются в
   календаре и в сводке участника, но не влияют на WIP-уровень, просрочку и
   метрики `active_issues`; просрочка считается только для in-progress задач.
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

## Чего сервис не делает

- не пишет в Redmine;
- не создаёт `ATTENDEE`/`VALARM`/приглашения/напоминания;
- не хранит тему и описание задач (в SQLite, логах и календаре);
- не удаляет чужие события Nextcloud.
