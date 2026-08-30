# Эксплуатация на ALT Linux

## Пути

| Путь | Назначение |
| --- | --- |
| `/usr/bin/redmine-nextcloud-sync` | бинарный файл |
| `/etc/redmine-nextcloud-sync/config.toml` | конфигурация (`%config(noreplace)`) |
| `/etc/sysconfig/redmine-nextcloud-sync` | секреты, права `0600` |
| `/var/lib/redmine-nextcloud-sync/` | SQLite + instance lock (создаётся через tmpfiles.d) |

Логи пишутся в journald (JSON-формат `tracing`).

## Установка из RPM

```shell
rpm -i redmine-nextcloud-sync-0.2.0-alt1.x86_64.rpm
systemctl daemon-reload
systemd-tmpfiles --create
systemd-sysusers
```

Пакет создаёт системного пользователя `redmine-nextcloud-sync` и каталог
состояния; реальные секреты в пакет не входят.

## Начальная настройка

### Redmine

1. Создайте отдельного интеграционного пользователя с правом только на чтение
   задач нужных проектов (без права изменять задачи).
2. Получите API key этого пользователя.
3. Найдите числовые ID статусов:

   ```shell
   export REDMINE_API_KEY='...'
   redmine-nextcloud-sync --config /etc/redmine-nextcloud-sync/config.toml list-redmine-statuses
   ```

   Пример вывода (значения иллюстративные, не копируйте без проверки):

   ```text
   ID     Name                 Closing
   1      Новая                false
   3      В работе             false
   4      Обратная связь       false
   5      Решена               true
   6      Приостановлено       false
   ```

   `in_progress_status_ids` — статусы, влияющие на WIP/загрузку и просрочку.
   `additional_calendar_status_ids` — дополнительные статусы, отображаемые в
   календаре, но исключённые из WIP, загрузки и просрочки.

4. Соберите `project_ids` и идентификаторы участников команды:

   ```shell
   redmine-nextcloud-sync --config ... list-active-assignees
   ```

5. Заполните `[redmine]` (оба списка статусов) и `[[team.members]]` в `config.toml`.

### Nextcloud

1. Создайте технического пользователя (например, `redmine-sync`) и пароль
   приложения для WebDAV-клиентов.
2. Создайте отдельный календарь «Redmine — загрузка команды» под этим
   пользователем; расшарьте его команде только на чтение.
3. Скопируйте точный CalDAV URL календаря
   (`https://cloud.example.test/remote.php/dav/calendars/redmine-sync/<calendar>/`).
4. Заполните `[nextcloud]` в `config.toml`.

### Горизонт календаря

`service.calendar_days_ahead` (default `30`, диапазон `0..=366`) — число дней
в будущем, на которые рендерятся mutable MemberDay-строки. На каждой управляемой
date существует ровно одна строка на включённого участника; прошлые даты
неизменяемы. Уменьшение значения удаляет только устаревшие будущие строки,
увеличение — создаёт новые; вчерашний день никогда не затрагивается.

### Секреты

```shell
cat > /etc/sysconfig/redmine-nextcloud-sync <<'EOF'
export REDMINE_API_KEY='...'
export NEXTCLOUD_APP_PASSWORD='...'
EOF
chmod 0600 /etc/sysconfig/redmine-nextcloud-sync
```

## Проверка перед запуском

```shell
sudo -u redmine-nextcloud-sync \
  RUST_LOG=info redmine-nextcloud-sync --config /etc/redmine-nextcloud-sync/config.toml check --write-test
```

`check` проверяет конфигурацию, доступность Redmine и API-ключа, календарь
Nextcloud и SQLite. `--write-test` создаёт и сразу удаляет техническое событие,
доказывая право записи (простой PROPFIND его не доказывает).

Затем:

```shell
... sync-once --dry-run   # план изменений без записи
... sync-once             # первый реальный цикл
```

`sync-once --dry-run` показывает раздельно: `member_day_create/update/delete`,
`legacy_truncate/legacy_delete` (one-time cutover со старой моделью) и
`frozen_past_ignored` (замороженные прошлые строки). Проверьте, что в плане нет
мутаций past MemberDay, legacy delete только today/будущее, а количество
MemberDay соответствует `members × window`.

Первый реальный цикл выполняет cutover: legacy task/summary-события целиком в
прошлом замораживаются, целиком в будущем удаляются, пересекающие today —
однократно усекаются до `DTEND = today`. Второй цикл без изменений — 0
`PUT`/`DELETE` и ноль миграционных действий.

## Запуск как сервис

```shell
systemctl enable --now redmine-nextcloud-sync
journalctl -u redmine-nextcloud-sync -f
```

Перезагрузка после обновления конфигурации:

```shell
systemctl reload-or-restart redmine-nextcloud-sync   # SIGTERM, graceful shutdown
```

## Наблюдаемость

| Endpoint | Назначение |
| --- | --- |
| `GET 127.0.0.1:9187/health/live` | процесс жив и event loop не остановлен |
| `GET 127.0.0.1:9187/health/ready` | есть успешная синхронизация свежее порога |
| `GET 127.0.0.1:9187/metrics` | Prometheus text format |

HTTP слушает только loopback; адрес меняется через `service.listen_address`.

## Типовые инциденты

- **401/403 от Nextcloud** — readiness становится `not_ready`; проверьте пароль
  приложения (его можно отозвать и выпустить заново).
- **`Locked: another service instance...`** — уже запущен второй экземпляр с той
  же базой состояния; остановите дубликат.
- **`RedmineIncompleteSnapshot`** — Redmine не вернул полный снимок (таймаут,
  5xx после исчерпания повторов); удаления в этом цикле не выполнялись, данные
  предыдущего цикла сохранены; повтор произойдёт автоматически.
- **Ручное изменение управляемого события в Nextcloud** — следующий цикл
  обнаруживает дрейф ETag и перезаписывает объект желаемым содержимым
  (ручные правки не переносятся обратно в Redmine по построению).
- **Ручное удаление управляемого события** — сегодняшний/будущий MemberDay
  восстанавливается следующим циклом (live listing является источником истины
  о существовании, SQLite — только кэшем метаданных); прошлый MemberDay не
  восстанавливается никогда (frozen past).
- **`CalendarDateRolledOver`** — цикл начался в одном локальном дне и пытался
  писать после полуночи; все remote-мутации прерваны, данные Redmine и календарь
  не изменены; следующий цикл отработает с новой датой.

## Производительность и лимиты

Типовые размеры (сотни задач, десятки участников): полный снимок Redmine с
bounded-конкурентной пагинацией и один `calendar-query` REPORT за цикл —
миллисекунды–десятки миллисекунд; reconciliation 100k объектов ~0.5 c
(см. «Производительность» в README). Incremental-режимы сознательно не
включены: полный снимок намеренно выбран как защита от задач, которые
закрыли/передали/удалили вне видимости сервиса.

## Известные ограничения

- **Downtime-ограничение.** MemberDay создаются только для дат, на которые
  сервис работал: при длительном простое (больше одного дня) прошедшие даты,
  пока сервис был остановлен, остаются незаполненными — история нагрузки за
  них не реконструируется (по построению прошлое неизменяемо).
- Просрочка — независимая диагностика (`due < today` для in-progress задач):
  она видна только в метриках (`redmine_nextcloud_overdue_issues`,
  `redmine_nextcloud_member_overdue_issues`), но не меняет цвет строки и
  WIP-уровень.
