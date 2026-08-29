# Архитектура

```text
Redmine REST API (read-only)
       │  GET /issues.json, /issue_statuses.json
       │  X-Redmine-API-Key, полная пагинация
       ▼
redmine-nextcloud-sync
       ├── расчёт WIP (free/low/normal/high) по всем проектам
       ├── просрочка: due_date < today (today — в часовом поясе конфигурации)
       ├── построение iCalendar (icalendar, RFC 5545 + COLOR из RFC 7986)
       ├── SQLite: managed_objects + sync_runs (rusqlite, WAL)
       │   └── instance lock file: только один писатель
       ├── desired-state reconciliation: живой CalDAV listing — источник
       │   истины о существовании, SQLite — кэш метаданных (ETag/hash/sequence)
       └── HTTP loopback: /health/live, /health/ready, /metrics
       ▼
Nextcloud Calendar (CalDAV, только управляемые ресурсы rm-{source_id}-*)
```

## Модули

| Модуль | Ответственность |
| --- | --- |
| `config` | строгая TOML-валидация; секреты только из окружения (`SecretString`) |
| `domain` | задачи, участники, WIP, просрочка, диагностика плохих данных |
| `redmine` | read-only REST-клиент: конкурентные запросы `(project, status)` с лимитом `max_parallel_requests`, пагинация, retries |
| `calendar` | построитель VEVENT: all-day, `TRANSP:TRANSPARENT`, цвета, просрочка, экранирование, стабильный UID |
| `nextcloud` | CalDAV-клиент (PROPFIND/PUT/DELETE), типизированный разбор 207, ownership guard |
| `state` | SQLite-репозиторий, миграции, instance lock |
| `sync` | planner (desired state + план), reconciler (сравнение O(n)), runner (применение плана) |
| `daemon` | poll loop с jitter и backoff, graceful shutdown, метрики |
| `http` | axum: liveness, readiness, Prometheus text format |
| `net` | общий транспорт: CA-файл, retryable статусы, backoff, Retry-After (seconds и HTTP-date) |

## Ключевые инварианты

1. **Полный снимок.** Запуск успешен только если получены все страницы всех
   запросов; при любой ошибке удаления не выполняются (`RedmineIncompleteSnapshot`).
2. **Идемпотентность.** Payload hash считается по нормализованному iCalendar без
   `DTSTAMP`/`LAST-MODIFIED`/`SEQUENCE`; второй запуск без изменений — 0 PUT/DELETE.
3. **Владение.** Управляются только ресурсы с префиксом `rm-{source_id}-`.
   DELETE дополнительно требует подтверждённой строки SQLite либо обоих маркеров
   в содержимом объекта (`X-SYNC-OWNER`, `X-REDMINE-SOURCE-ID`).
4. **SEQUENCE.** Вычисляется до сериализации: в тело PUT попадает
   `stored_sequence + 1`; в SQLite записывается только после успешного ответа.
5. **Один писатель SQLite.** Эксклюзивный file lock на `<state_path>.lock`
   (`std::fs::File::try_lock`, fs4 для MSRV); второй экземпляр получает понятную
   ошибку `Locked`.
6. **Транспорт.** Общая retry-политика для Redmine и CalDAV: timeout/connect,
   429/502/503/504 с backoff + jitter; без повторов для 400/401/403/404.

## Чего сервис не делает

- не пишет в Redmine;
- не создаёт `ATTENDEE`/`VALARM`/приглашения/напоминания;
- не хранит тему и описание задач (в SQLite, логах и календаре);
- не удаляет чужие события Nextcloud.
