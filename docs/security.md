# Безопасность

## Секреты

- API-ключ Redmine и пароль приложения Nextcloud читаются **только** из
  переменных окружения, имён задаёт конфигурация (`api_key_env`,
  `app_password_env`); в TOML секреты не поддерживаются.
- В памяти хранятся как `secrecy::SecretString`; `Debug` выводит
  `[REDACTED]` (покрыто тестом: `Debug` клиента не содержит пароль).
- Файл `/etc/sysconfig/redmine-nextcloud-sync` имеет права `0600`.

## Сеть и TLS

- HTTPS обязателен; HTTP допускается только с явным
  `development_allow_http = true` (тестовые стенды).
- Проверка сертификатов никогда не отключается (`danger_accept_invalid_certs`
  отсутствует); поддерживается корпоративный CA-файл через `service.ca_file`.
- Redirects между origin не выполняются; Basic Auth не пересылается на другой
  origin.

## Права доступа

- Отдельный read-only пользователь Redmine: сервис **не пишет** в Redmine,
  API-ключ передаётся только заголовком `X-Redmine-API-Key` (никогда не query).
- Отдельный технический пользователь Nextcloud с паролем приложения, который
  можно отозвать; календарь расшарен команде только на чтение.
- Сервис не добавляет участников в события: нет `ATTENDEE`, `ORGANIZER`,
  `VALARM` — Nextcloud не рассылает приглашения и уведомления.

## systemd hardening

```ini
NoNewPrivileges=true
PrivateTmp=true
PrivateDevices=true
ProtectSystem=strict
ProtectHome=true
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectControlGroups=true
RestrictSUIDSGID=true
LockPersonality=true
CapabilityBoundingSet=
UMask=0077
ReadWritePaths=/var/lib/redmine-nextcloud-sync
```

## Данные и приватность

- В календарь попадают только номер задачи, исполнитель, даты, статус и WIP.
  Название (`subject`), описание и комментарии не запрашиваются, не хранятся и
  не логируются — общий календарь не раскрывает содержание закрытых задач.
- SQLite хранит только техническое состояние (href, UID, ETag, payload hash,
  SEQUENCE); ни секретов, ни содержимого задач.
- Логи структурированные JSON; в них не пишутся API-ключ, пароль, заголовок
  `Authorization`, cookies и полные тела ответов.

## Код

- `#![forbid(unsafe_code)]` на уровне бинарного файла.
- Все iCalendar-значения экранируются (`\`, `,`, `;`, переводы строк), что
  исключает внедрение дополнительных полей через отображаемые имена.
- HTTP-endpoint слушает только loopback по умолчанию.
