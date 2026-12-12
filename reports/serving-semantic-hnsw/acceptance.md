# Приёмка HNSW для `serving_semantic`: отчёт этапа кода

Дата: 2026-12-12. Worktree: `bsl-analyzer.pio-serving-semantic-hnsw-index`, база среза —
`6c9519df20cf782318a7ceb9aeb5a5284c8af723` (документы согласованных архитектуры и плана; кода
эта база не содержит).

Решения — `docs/plans/serving-semantic-hnsw-index-arch.md` @ `5149d07e` и
`docs/plans/serving-semantic-hnsw-index.md` @ `6c9519df`. Оба документа не редактировались.

## Состояние матрицы I8–I10: НЕ СНЯТА

Замеры **не выполнены**, и это сказано прямо, а не заменено малыми пробами. Причина: в этой
сессии нет доступа к изолированной копии базы `ai-01`, на которой разрешено строить индекс и
гонять нагрузку. Живые схемы `bsl_reference` и `bsl_niagara_ut` не мутировались: за весь этап
на них не выполнялось ни одного DDL/DML, только read-only `SELECT`/`SHOW` для фиксации
окружения.

Что нужно, чтобы снять матрицу (пороги и методика — в плане, раздел «Замеры и приёмка»):

1. Отдельная БД-копия baseline на `ai-01` (не мутация production) + DSN с правами migrator на
   неё. Harness отказывается работать, если целевая схема — `bsl_reference`,
   `bsl_niagara_ut` или `public`, и если copy-DSN совпадает с source-DSN.
2. Собранный бинарь этапа и внешний TOML с credential helper (как в
   `crates/bsl-analyzer/tests/search_baseline_config_cli.rs`).
3. Прогон:

```
python3 scripts/central-postgres-search/hnsw_acceptance.py load \
    --source-dsn "$PILOT_DSN" --copy-dsn "$COPY_DSN" --schema bsl_search \
    --subset 50000 --work /var/tmp/hnsw-50k
python3 scripts/central-postgres-search/hnsw_acceptance.py build \
    --copy-dsn "$COPY_DSN" --binary target/release/bsl-analyzer-app \
    --baseline-config /etc/bsl-analyzer/hnsw-acceptance.toml --work /var/tmp/hnsw-50k
python3 scripts/central-postgres-search/hnsw_acceptance.py queries \
    --copy-dsn "$COPY_DSN" --concurrency 1,12 --work /var/tmp/hnsw-50k
python3 scripts/central-postgres-search/hnsw_acceptance.py publish \
    --copy-dsn "$COPY_DSN" --binary target/release/bsl-analyzer-app \
    --baseline-config /etc/bsl-analyzer/hnsw-acceptance.toml --work /var/tmp/hnsw-50k
python3 scripts/central-postgres-search/hnsw_acceptance.py report \
    --work /var/tmp/hnsw-50k --out reports/serving-semantic-hnsw/acceptance.md
```

`load` повторяется с `--subset` без значения для полного набора 200k+. Срезы 100/10/1/0.1%,
другая модель той же D, другая D и `collection` создаются в копии; корпус и запросы
фиксируются SHA-256.

Пороги, которые должен подтвердить прогон (I8–I10 этого плана; в архитектуре I7–I9):

- recall@10: mean ≥ 0.95 в каждом срезе и p05 ≥ 0.90 (ties на границе top-10 допускаются);
- время: большие срезы 50k и 200k+ при concurrency 1 и 12 — unforced HNSW в плане,
  p50/p95 ≤ 0.5 exact; узкие срезы и фоновая публикация — p95 ≤ 1.2 exact;
- publish serving-фаза: p95 ≤ 2.0 без индекса;
- откат: после `off` в каталоге нет HNSW, exact-план и результаты возвращаются, данные и
  identity целы; повторный `on` строит индекс.

Пока матрица не снята, решение «включать на живых схемах» не принимается: `admin migrate
--semantic-hnsw on` на `bsl_reference`/`bsl_niagara_ut` не запускался.

## Наблюдённое целевое окружение (read-only)

Получено через `ssh ubuntu@ai-01 'sudo -n -u postgres psql -p 5433 -d bsl_search …'`,
только `SELECT`/`SHOW`:

- PostgreSQL 18.7, pgvector 0.8.7, `maintenance_work_mem=64MB`,
  `max_parallel_maintenance_workers=2`;
- `bsl_niagara_ut`: schema_version 3, `qwen3-embedding-8b`, D=1024, 246854 строки
  `serving_semantic`;
- `bsl_reference`: schema_version 3, та же identity, 23383 строки.

DDL на этих схемах не выполнялся, версия остаётся 3.

## Функциональная проверка кода

Функциональные live-тесты этапа прогнаны на **локальном** PostgreSQL 17.11 / pgvector 0.8.6
(образ `pgvector/pgvector:pg17`, уже имевшийся на машине; `hnsw.iterative_scan` есть с 0.8.0).
Это проверка поведения, **не** замена нагрузочной матрице на целевом PG 18.7 / 0.8.7.

```
BSL_TEST_PG_URL=… cargo test -p bsl-search --lib external_baseline::postgres -- --ignored --test-threads=1
# 69 passed, 0 failed на ревизии этапа кода b5992147e; 73 passed на проверенной R1 (87a7cc807),
# где этап тестов добавил свои live-тесты
BSL_TEST_PG_URL=… cargo test -p bsl-analyzer --test search_baseline_config_cli external_baseline_live -- --ignored --test-threads=1
# 1 passed (marked-блоки главы 13 исполняются, включая --semantic-hnsw on)
```

Чем подтверждено:

- `migrating_with_semantic_hnsw_builds_a_valid_partial_index` — в каталоге AM `hnsw`,
  opclass `vector_cosine_ops`, key-expression `embedding::vector(4)`, predicate
  `dimension = 4`, `indisvalid`/`indisready`;
- `semantic_search_uses_the_hnsw_index_without_forcing_the_planner` — `EXPLAIN (COSTS OFF)`
  нефорсированного ANN-SQL на 12 000 строк содержит `Index Scan … hnsw`;
- `semantic_search_falls_back_to_the_full_exact_result_below_k` — детерминированный недобор:
  ANN-подзапрос напрямую отдаёт < K строк при `hnsw.max_scan_tuples=1`, адаптер отдаёт K из
  полного exact-запроса;
- `semantic_search_returns_the_same_scores_and_spans_with_and_without_the_index` — score и
  source spans совпадают до/после `off`;
- `semantic_search_settings_do_not_leak_into_the_next_pooled_request` — следующий
  запрос из пула видит `hnsw.ef_search=40`/`iterative_scan=off`;
- `publishing_stays_dml_only_under_a_role_without_ddl` — publish под ролью без DDL проходит,
  а контрольный `admin migrate` под ней падает `42501`;
- `admin_migrate_stops_at_lock_timeout_and_leaves_the_holder_running` — `55P03`, держатель
  жив, повтор после `ROLLBACK` успешен;
- `admin_off_refuses_a_foreign_object_with_the_managed_name` и
  `admin_migrate_refuses_a_foreign_object_with_the_managed_name` — чужой объект под
  управляемым именем не удаляется;
- `a_version_three_schema_is_ready_and_search_stays_exact` — v3 читается и ищет exact,
  `admin migrate` пишет 4.

Юнит-часть (без БД): `accepted_schema_versions_are_three_and_four`,
`embedding_identity_pair_is_parsed_strictly`,
`semantic_search_sql_binds_everything_but_the_verified_dimension_and_limit`,
`semantic_search_sql_keeps_the_legacy_exact_shape_above_the_hnsw_limit`,
`semantic_search_rejects_a_wrong_query_vector_length`,
`semantic_hnsw_index_is_named_after_the_schema`,
`semantic_hnsw_ddl_has_a_literal_dimension_and_a_partial_predicate`,
`migrate_prints_the_semantic_hnsw_outcome`.

Арифметика harness: `cd scripts && python3 test_hnsw_acceptance.py` — 27 тестов (nearest-rank
процентили, recall с ties, разбор фаз publish, пороги, полнота отчёта, отказ на живых схемах,
свёрнутое имя индекса, `bind`).

## Отличия от буквы плана (не меняют поведение)

1. Тест недобора в плане описан как роль с `ALTER ROLE <r> SET hnsw.max_scan_tuples = 1` и
   подключение с `options=-c role=<r>`. Проверено: на PG 18/0.8.7 (и на локальном 17.11/0.8.6)
   параметр `role`, заданный через startup options, **не** применяет per-role настройки роли —
   `SHOW hnsw.max_scan_tuples` остаётся 20000. Поэтому GUC передаётся напрямую в options
   (`-c hnsw.max_scan_tuples=1`); контроль в тесте читает `SHOW` после запроса, подгрузившего
   библиотеку, и убеждается, что бюджет действительно равен 1. Свойство, которое проверяет тест
   (недобор ANN → полный exact), сохранено.
2. `migrate_prints_the_semantic_hnsw_outcome` сравнивает точные строки через `assert_eq!`, а не
   `expect-test`: `expect!` срезает общий отступ литерала, поэтому блок, у которого КАЖДАЯ
   строка по контракту начинается с двух пробелов, им не выражается. Проверяется ровно тот
   текст, который печатает `render_migrate`, включая отступ.

## Круг встроенного ревью 2412

Предмет: committed change `6c9519df2..6fe261b87`, замысел-мерка — план
`docs/plans/serving-semantic-hnsw-index.md`. `subject.head` круга
`6fe261b87115bf2b8bbd028e00e715a31578a7a9`, sha256 предмета
`2e64a9866d99d0a179c8c8abf8beeadbfbd4a9b51873d9e5c2cf948b4a464aef`. Две линзы
(«перебор», «разбор») дали 11 записей, слияние — 8 находок: 1 `high`, 7 `mid`.

`high` (подтверждена, исправлена коммитом `ee6019dbc`): порог p05 recall не мог
провалиться — `queries` передавал в `recall_verdict` одно среднее на срез. Теперь
по-запросные recalls сохраняются, p05 считается по распределению и попадает в отчёт.

`mid`, подтверждённые и исправленные `ee6019dbc`:

- имя управляемого индекса сравнивалось с каталогом без folding/усечения до 63 байт
  (схемы 38–40 байт и заглавные буквы): `on` строил индекс и рапортовал ошибку, `off`
  был тихим no-op; имя теперь то, что хранит сервер, есть live-тест на схеме 38 байт;
- `make_slices` переносил строки всех снапшотов в один id и мог нарушить первичный ключ:
  срез 100% — один (самый большой) снапшот;
- `queries` мерил только 4 процентных среза: теперь меряются также `other-model`,
  `other-dim` (со своими векторами) и `collection` (с фильтром в SQL);
- `publish_verdict` сравнивал миллисекунды с порогом `2.0` (секунды): порог в мс;
- дефолтный набор запросов дублировал self-nearest вместо сдвинутой половины: вторая
  половина детерминированно сдвигается, а `queries_source`/`recall_is_final` и отчёт
  различают корпусный и файловый (`--queries`) наборы; финальный вердикт I8 требует
  файла реальных запросов;
- `report` объявлял «пороги достигнуты» при отсутствующих `queries.json`/`publish.json`
  и пустых срезах: теперь он называет незавершённые части и не выдаёт положительное
  решение.

`mid` отклонена с основанием: guard коллизий отказывает схеме ровно из 41 байта, которая
раньше мигрировала. Отказ оставлен намеренно: на этой длине имя управляемого индекса
байт-в-байт совпадает с `idx_<schema>_serving_semantic_snapshot_model`, поэтому без
отказа `off` удалил бы существующий btree, а `on` либо упал бы на `42P07`, либо
пересоздал бы индекс с чужим определением. Это и есть защита, ради которой имя входит
в проверку коллизий (допущение 4 плана); сообщение называет выход — более короткое имя
схемы.

Действующий итог круга 2412 до исправления: `closed=false`,
`effectiveBlocking=1`, `nextAction=revise-plan`, `exitCode=1` — блокер `high` исправлен,
на исправленном HEAD запрошен новый круг с той же базой `6c9519df2`.

## Прочие ограничения прогона

- Живой `#[ignore]`-набор требует `BSL_TEST_PG_URL` и суперпользователя (создание временных
  схем/ролей); на цели он не запускался — только на локальном контейнере.
- NOTICE pgvector о `maintenance_work_mem` клиент `postgres` по умолчанию не печатает; harness
  фиксирует его отсутствие как есть и записывает размеры индекса/таблицы и WAL-дельту.
