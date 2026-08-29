# Baseline (этап 0)

Зафиксировано до начала исправлений по `review.md`.

## Среда

```text
git SHA:      7d2acc264d8fab7c3489f4b8de634912f60f9619 (sisyphus)
rustc:        rustc 1.96.0 (ac68faa20 2026-05-25)
cargo:        cargo 1.96.0 (30a34c682 2026-05-25)
```

## Quality gate (до изменений)

```text
cargo fmt --all -- --check                          OK
cargo clippy --all-targets --all-features -D warnings OK
cargo test --all-targets                            OK, 101 тест (85 + 12 + 4)
cargo build --release                               OK
cargo tree -d                                       дубли: getrandom (ring/rustls vs rand/uuid), syn (v2/v3 через proc-macro) — допустимы
```

## Размеры кода

```text
production LOC (src/*.rs):    6120
test LOC (tests/*.rs):         722
release binary:                15M
```

## Известные P0-дефекты, подтверждённые чтением кода

1. `update_resource`/`delete_resource` строят запрос через `inner.http.put/delete`
   внутри closure без `basic_auth` — повторные PUT/DELETE уходят без аутентификации
   (`src/nextcloud/caldav.rs`).
2. ETag из ответа берётся через `unwrap_or_default()` — пустая строка вместо
   типизированной ошибки; runner пропускает операции с пустым ETag молча.
3. Reconciler сравнивает только payload hash: ручное изменение события в
   Nextcloud (live ETag изменился, desired hash не изменился) даёт ложный NoOp.
4. Определение управляемого имени — по префиксу и ведущим цифрам:
   `rm-alt-orchestra-issue-381-copy.ics` может быть сведён к `issue_id = 381`.
5. `--dry-run` требует существующего файла состояния (read-only open).
6. Gauge удалённого из конфигурации участника сохраняет устаревшее значение.

## Benchmarks

Добавлены harness'ы (divan, dev-dependency):

- `benches/workload.rs` — расчёт WIP: 10/100, 50/10k, 500/100k;
- `benches/reconciliation.rs` — план create/update/delete для 100/10k/100k объектов;
- `benches/calendar.rs` — fingerprint и полная ICS-сериализация события задачи.

### Результаты (rustc 1.96.0, cargo bench, профиль bench)

```text
workload            fastest       │ slowest       │ median        │ mean          │ iters
├─ workload_large   20.74 ms      │ 33.91 ms      │ 22.36 ms      │ 23.65 ms      │ 100
├─ workload_medium  1.491 ms      │ 1.867 ms      │ 1.521 ms      │ 1.547 ms      │ 100
╰─ workload_small   17.23 µs      │ 22.49 µs      │ 17.55 µs      │ 17.67 µs      │ 100

reconciliation      fastest       │ slowest       │ median        │ mean          │ iters
├─ reconciliation_large   1.725 s │ 1.932 s       │ 1.834 s       │ 1.827 s       │ 100
├─ reconciliation_medium  149.3 ms│ 170.9 ms      │ 158.3 ms      │ 157.8 ms      │ 100
╰─ reconciliation_small   1.905 ms│ 2.214 ms      │ 1.988 ms      │ 2.027 ms      │ 100

calendar            fastest       │ slowest       │ median        │ mean          │ iters
├─ fingerprint_ics    1.501 µs    │ 5.59 µs       │ 1.522 µs      │ 1.605 µs      │ 100
╰─ render_task_event  9.707 µs    │ 21.38 µs      │ 10.12 µs      │ 10.66 µs      │ 100
```

`reconciliation_large` (100k объектов) ≈ 1.8 с — подтверждает необходимость
линейного reconcile (этап 7).

## Результаты после оптимизаций (итог этапа 13)

```text
workload            fastest       │ slowest       │ median        │ mean          │ iters
├─ workload_large   21.13 ms      │ 30.89 ms      │ 21.65 ms      │ 22.28 ms      │ 100
├─ workload_medium  1.638 ms      │ 1.923 ms      │ 1.679 ms      │ 1.693 ms      │ 100
╰─ workload_small   17.87 µs      │ 22.94 µs      │ 18.22 µs      │ 18.37 µs      │ 100

reconciliation      fastest       │ slowest       │ median        │ mean          │ iters
├─ reconciliation_large   550.3 ms│ 693.7 ms      │ 563.9 ms      │ 567.1 ms      │ 100
├─ reconciliation_medium  51.49 ms│ 66.69 ms      │ 53.09 ms      │ 53.68 ms      │ 100
╰─ reconciliation_small   613 µs  │ 716.7 µs      │ 646.1 µs      │ 649.3 µs      │ 100

calendar            fastest       │ slowest       │ median        │ mean          │ iters
├─ build_task_spec    1.121 µs    │ 11.17 µs      │ 1.182 µs      │ 1.33 µs       │ 100
├─ render_task_event  7.864 µs    │ 30.8 µs       │ 8.465 µs      │ 8.88 µs       │ 100
╰─ spec_fingerprint   1.181 µs    │ 4.628 µs      │ 1.201 µs      │ 1.249 µs      │ 100
```

`reconciliation_large`: 1.834 s → 564 ms (×3.3). `calendar-query REPORT` и
bounded-конкурентная пагинация Redmine не являются узким местом на типовых
размерах, поэтому этапы 9–10 (incremental DAV / incremental Redmine)
пропущены по их же предусловию — измеренной потребности нет.
