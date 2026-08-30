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
- **Ручное удаление управляемого события** — объект восстанавливается
  следующим циклом (live listing является источником истины о существовании,
  SQLite — только кэшем метаданных).

## Производительность и лимиты

Типовые размеры (сотни задач, десятки участников): полный снимок Redmine с
bounded-конкурентной пагинацией и один `calendar-query` REPORT за цикл —
миллисекунды–десятки миллисекунд; reconciliation 100k объектов ~0.5 c
(см. «Производительность» в README). Incremental-режимы сознательно не
включены: полный снимок намеренно выбран как защита от задач, которые
закрыли/передали/удалили вне видимости сервиса.

## Известные ограничения

- Просрочка выделяется чёрным цветом + текстовый префикс `⚠ ПРОСРОЧЕНО` +
  категория `OVERDUE`. Если конкретная тема Nextcloud показывает `COLOR:#000000`
  недостаточно контрастно, не модифицируйте CSS: рассмотрите отдельный календарь
  просроченных задач (задел следующей версии).
- Сводные события живут на текущей дате и обновляются в place; история
  ежедневных сводок не накапливается.
