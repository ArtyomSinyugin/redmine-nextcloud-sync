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

Реализован этап 4:

- каркас Rust-проекта;
- загрузка и строгая валидация TOML-конфигурации;
- получение секретов только из переменных окружения;
- минимальная приватная доменная модель задачи без темы и описания;
- расчёт WIP для всех включённых участников, включая людей без задач;
- расчёт просрочки и all-day диапазонов с исключающим `DTEND`;
- диагностика задач без дат, с неверным диапазоном, без исполнителя и вне команды;
- read-only клиент Redmine REST: полный снимок активных задач по всем
  проектам и рабочим статусам с пагинацией (`total_count`/`offset`/`limit`);
- дедупликация задач по `issue.id` (при конфликте берётся свежее `updated_on`);
- повторные попытки с экспоненциальным backoff и jitter для timeout, connect
  ошибок, `429`, `502`, `503`, `504`; без повторов для `401`/`403`;
- защита от неполного снимка: при ошибке любой страницы запуск завершается с
  `RedmineIncompleteSnapshot`, и reconciliation не должен удалять события;
- корпоративный CA-файл через `service.ca_file` (проверка сертификатов никогда
  не отключается);
- mock-тесты клиента на wiremock: API-ключ заголовком, пагинация, дедупликация,
  пустой список проектов, `401`/`403`, `5xx`, некорректный JSON и даты;
- построитель iCalendar-событий (RFC 5545) на библиотеке `icalendar`:
  - событие задачи: all-day `VEVENT` со стабильным UID
    `rm-{source_id}-issue-{id}@redmine-nextcloud-sync`, исключающим `DTEND`,
    `TRANSP:TRANSPARENT`, без `ATTENDEE`/`VALARM`/`ORGANIZER`;
  - ежедневное сводное событие участника со стабильным UID
    `rm-{source_id}-summary-{user_id}@redmine-nextcloud-sync`;
  - цвета по уровню загрузки и просрочке, настраиваемые в конфигурации;
  - просроченная задача: чёрный цвет + текстовый префикс `⚠ ПРОСРОЧЕНО ·`
    + категория `OVERDUE` + `X-REDMINE-OVERDUE:TRUE` (цвет не единственный
    способ сообщить о просрочке);
  - экранирование `,`, `;`, `\\` и переводов строк в текстовых полях;
  - CRLF, folding длинных строк, UTF-8/кириллица;
  - произвольные `X-` свойства для идентификации источника и владельца;
  - snapshot-тесты событий (task event, overdue task, free summary,
    high summary с просрочкой) зафиксированы в `tests/calendar_snapshots.rs`;
- CalDAV-клиент для Nextcloud DAV endpoint:
  - `PROPFIND` Depth 0 для проверки календаря (существование, аутентификация,
    права записи);
  - `PROPFIND` Depth 1 для перечисления объектов с ETag и content-type;
  - создание ресурса: `PUT` с `If-None-Match: *`;
  - обновление: `PUT` с `If-Match: "<etag>"`; при `412 Precondition Failed`
    повторное получение ETag и одна повторная попытка;
  - удаление: `DELETE` с `If-Match: "<etag>"`; аналогичный retry на 412;
  - разбор XML `207 Multi-Status` (quick-xml, без DOM);
  - защита владения: клиент управляет только ресурсами с префиксом
    `rm-{source_id}-`;
  - запрет redirects между origin; HTTPS по умолчанию;
  - повторные попытки для `429`, `502`, `503`, `504` и сетевых ошибок;
  - `401`/`403` → `NextcloudAuthentication` без повторов;
  - mock-тесты на wiremock: PROPFIND Depth 0/1, PUT create/update, DELETE,
    ETag conflict retry, аутентификация, 404, ownership guard.

SQLite reconciliation, демон и упаковка ALT Linux будут добавляться следующими
этапами.

## Проверка

```shell
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets
```

## Конфигурация

Скопируйте `config.example.toml`, задайте секреты через окружение и проверьте файл:

```shell
export REDMINE_API_KEY='...'
export NEXTCLOUD_APP_PASSWORD='...'
cargo run -- --config ./config.toml
```

HTTP запрещён по умолчанию. `development_allow_http = true` предназначен только для
локальных тестовых стендов.
