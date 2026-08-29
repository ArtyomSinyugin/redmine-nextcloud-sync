# Helm-чарт redmine-nextcloud-sync

Устанавливает сервис синхронизации WIP-загрузки Redmine в календарь Nextcloud.

## Важные ограничения

1. **Один реплик.** Сервис пишет в одну SQLite-базу с file-lock; `replicaCount`
   должен оставаться равным 1, а PVC — `ReadWriteOnce`.
2. **Образы только из registry.altlinux.org** (по умолчанию
   `registry.altlinux.org/alt/redmine-nextcloud-sync`).

## Секреты

Секреты создаются заранее (не чартом):

```shell
kubectl create secret generic redmine-nextcloud-sync-secrets \
  --from-literal=REDMINE_API_KEY='...' \
  --from-literal=NEXTCLOUD_APP_PASSWORD='...'
```

Или укажите готовый `existingSecret`.

## Установка

```shell
helm install rncs ./chart \
  --set redmine.baseUrl=https://redmine.example.test \
  --set 'redmine.projectIds={12}' \
  --set nextcloud.calendarUrl='https://cloud.example.test/remote.php/dav/calendars/redmine-sync/team/' \
  --set 'teamMembers[0].redmineUserId=17' \
  --set 'teamMembers[0].displayName=Иван Иванов'
```

Перед включением в прод прогоните `sync-once --dry-run` и `check --write-test`
(см. `docs/operations.md`).

## Переход на внешнюю базу данных (план)

Текущая модель хранит состояние в SQLite на PVC — это кэш метаданных, а не
источник истины (живой CalDAV listing остаётся источником истины о
существовании объектов). Ограничения для k8s:

- `ReadWriteOnce` + один реплик: нет горизонтального масштабирования и нет
  быстрой миграции подов между узлами;
- локальный файл не переживает потерю узла, если PVC недоступен.

План перехода (по шагам):

1. **Вынести состояние в PostgreSQL/MySQL** через `sqlx` (уже в списке
   зависимостей ТЗ): заменить `rusqlite` на sqlx с тем же набором таблиц
   `managed_objects` / `sync_runs`; миграции — те же, но для SQL-движка.
2. **Добавить advisory lock** (`pg_advisory_lock`) вместо file-lock для
   гарантии одного писателя; тогда допустимо держать 1 реплик с fast restart.
3. **Опционально**: разнести «писатель» и «health/metrics» на отдельные
   поды, если появятся измеренные contention-проблемы (на текущий объём
   данных не требуется).

До внедрения шага 1 чарт продолжает работать с SQLite на PVC.
