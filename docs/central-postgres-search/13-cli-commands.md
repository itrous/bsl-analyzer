# CLI-операции для baseline в PostgreSQL

Для централизованного поиска BSL Analyzer предоставляет набор команд под префиксом:

```bash
bsl-analyzer search baseline ...
```

## Конфигурация

Инфраструктуру общего baseline (backend, адрес PostgreSQL, схему, роль Vault и
credential helper) можно держать в одном внешнем TOML-файле на сервере, а в
репозиториях — только выбор исходников и политику веток.

Внешний файл передаётся флагом `--baseline-config <path>` или переменной
`BSL_SEARCH_BASELINE_CONFIG` (флаг выше переменной). Путь относительный — от
текущего каталога процесса. Без обоих источников поведение прежнее: читается
только `bsl-analyzer.toml` репозитория.

<!-- external-baseline-smoke -->
```toml
[search.baseline]
backend = "postgres"

[search.baseline.postgres]
host = "pg.internal.example"
port = 5432
dbname = "bsl_search"
schema = "bsl_shared"
vault_role_base = "database/creds/bsl-search"

[search.baseline.postgres.credential_helper]
program = "/usr/local/bin/bsl-pg-credential-helper"
args = ["--vault-addr", "https://vault.internal.example"]

[search.baseline.embedding]
model = "text-embedding-3-small"
dimension = 1536
provider = "openai"
url = "https://embedding.internal.example/v1"
```

Внешний файл — это инфраструктурный patch, а не второй конфиг проекта. В нём
допустимы только `search.baseline.backend`, `search.baseline.postgres` и
`search.baseline.embedding` (листья `host`, `port`, `dbname`, `schema`,
`vault_role_base`, `credential_helper.program`, `credential_helper.args`;
`model`, `dimension`, `provider`, `url`, `queryPrefix`, `documentPrefix`,
`maxInputTokens`, `tokenizerFile`, `tokenizerSha256`). Любой другой ключ, включая
`source`, `workspace_code`, `reference`, `extends` и устаревшие URL-переменные, — ошибка запуска
`unsupported external baseline config key: <полный ключ>`. Таблица
`[search.baseline]` обязательна; пустой файл или файл только с комментариями — это
`missing required external baseline config table: search.baseline`.

Явно заданный лист внешнего файла заменяет лист проекта; отсутствующий лист
наследуется из `bsl-analyzer.toml` (включая его `extends` и legacy JSON). Пустая
строка, пустой массив и ноль — это тоже явные значения. Относительный
`tokenizerFile` во внешнем файле отсчитывается от каталога этого файла.

`credential_helper.program` и `args` не перепривязываются к каталогу внешнего файла:
программа ищется как обычно через запуск процесса — по имени из `PATH` или по
указанному пути относительно текущего каталога процесса. Поэтому лучше указывать
абсолютный путь либо имя из `PATH`; `args` — непрозрачный массив строк, а не набор
путей для rebasing.

Пример репозиторного файла — только выбор корпусов и политика:

<!-- external-baseline-smoke -->
```toml
[search.baseline.workspace_code.policy]
publish_branches = ["vendor", "develop"]

[[search.baseline.workspace_code.policy.branches]]
match = "vendor"
select_branch = "vendor"

[[search.baseline.workspace_code.policy.branches]]
match = "develop"
select_branch = "develop"
fallback_branch = "vendor"

[[search.baseline.workspace_code.policy.branches]]
match = "feature/*"
select_branch = "develop"
fallback_branch = "vendor"

[[search.baseline.workspace_code.policy.branches]]
match = "*"
select_branch = "develop"
fallback_branch = "vendor"

[search.baseline.reference]
snapshot_id = "reference:0.1.104"
```

Адрес PostgreSQL и схема берутся из конфигурации (внешней и репозиторной),
отдельных флагов для них у команд нет. Каталог проекта задаётся
`-s/--source-dir` (по умолчанию — текущий).

### Приоритет настроек

| Что | Порядок (высший → низший) |
|---|---|
| Путь внешнего файла | `--baseline-config` > `BSL_SEARCH_BASELINE_CONFIG` > нет patch |
| `backend`, `host`, `port`, `dbname`, `vault_role_base`, helper `program`/`args`, листья `embedding` | явный лист внешнего файла > итог репозитория (с `extends`) > умолчания |
| `schema` в конфиге и для CLI baseline | лист внешнего файла > репозиторий; пустая схема при PostgreSQL — ошибка |
| Фактическая схема MCP workspace | `BSL_SEARCH_BASELINE_PG_SCHEMA` > внешний файл > репозиторий |
| Фактическая схема MCP reference | `BSL_SEARCH_REFERENCE_PG_SCHEMA` > `BSL_SEARCH_BASELINE_PG_SCHEMA` > внешний файл > репозиторий |
| `source`, `workspace_code`, `reference`, политики | только репозиторий и умолчания; внешний файл их задать не может |
| Размер пула PostgreSQL | `BSL_SEARCH_PG_POOL_MAX` > `4` |

Порядок схем сохранён таким, каким он был в MCP до появления внешнего файла:
переменные схем выигрывают и у объединённого конфига, в том числе при обновлении
credentials. CLI переменные схем не читает — для него схема берётся из внешнего
файла, затем из репозитория.

### Размер пула PostgreSQL

`BSL_SEARCH_PG_POOL_MAX` задаёт максимум соединений одного адаптера корпуса
(по умолчанию `4`, допустимо `1..=16`). На сервере с большим числом контейнеров
удобно выставить `2`:

```bash
BSL_SEARCH_PG_POOL_MAX=2 bsl-analyzer search baseline inspect list-snapshots
```

Нечисловое, пустое, отрицательное значение, `0` или число больше `16` — ошибка
запуска `BSL_SEARCH_PG_POOL_MAX must be an integer in 1..=16`, без тихого отката к
умолчанию. Значение читается один раз на процесс и одинаково для всех адаптеров.
Это лимит на адаптер, а не квота на пользователя: два активных корпуса могут
держать два пула, а общий `max_connections` учитывает и другие процессы.

### Влияние на уже настроенные репозитории

Глобально выставленный `BSL_SEARCH_BASELINE_CONFIG` **переключает точку
подключения уже настроенных репозиториев** для поддержанных команд: явные
`host`/`schema`/`backend` в их `bsl-analyzer.toml` перекрываются внешним файлом.
Это осознанный override. Вводите переменную только в нужный контейнер или процесс
и начинайте с `inspect`: первый запуск после включения лучше проверить чтением, а
не публикацией.

### Отличия CLI и MCP

- **embedding**: CLI предпочитает объединённый конфиг соответствующим переменным
  `EMBEDDING_MODEL`/`EMBEDDING_PROVIDER`/`EMBEDDING_DIM`, а `EMBEDDING_URL`
  по-прежнему выше `url` из конфига. MCP берёт endpoint, model, provider и
  dimension работающего эмбеддера из `EMBEDDING_*`; объединённый конфиг влияет на
  `queryPrefix`/`documentPrefix`, token profile и identity. Настроить MCP endpoint
  только через TOML нельзя.
- **схемы**: см. таблицу приоритетов — MCP читает `BSL_SEARCH_*_PG_SCHEMA`, CLI нет.
- **daemon**: прокси `mcp serve --mode broker` передаёт выбранный абсолютный путь
  демону аргументом `--baseline-config`, а переменную из окружения демона убирает.
  Поэтому CLI и переменная дают одинаковую identity. Изменение только helper
  (program/args) или содержимого файла на диске требует остановить и перезапустить
  уже работающий демон: lifecycle для этого не автоматизирован.

## MCP serve

`mcp serve` принимает тот же внешний файл; без него читается только проектный
конфиг. Для уже установленного клиента путь можно передать через
`BSL_SEARCH_BASELINE_CONFIG`, а `--mode broker` сам передаёт выбранный абсолютный
путь демону и убирает переменную из его окружения.

<!-- external-baseline-smoke -->
```bash
bsl-analyzer mcp serve --profile reference --mode stdio \
  --baseline-config /etc/bsl-analyzer/baseline.toml
```

## Публикация снимков

### `publish`

Публикует snapshot в PostgreSQL.

<!-- external-baseline-smoke -->
```bash
bsl-analyzer search baseline publish \
  --baseline-config /etc/bsl-analyzer/baseline.toml \
  --source-dir ./my-project \
  --branch develop \
  --commit "$CI_COMMIT_SHA"
```

Для справки платформы:

<!-- external-baseline-smoke -->
```bash
BSL_SEARCH_BASELINE_CONFIG=/etc/bsl-analyzer/baseline.toml \
bsl-analyzer search baseline publish \
  --corpus reference
```

Поддерживаемые полезные флаги:

- `--baseline-config <path>` — у группы `search baseline` (до или после подкоманды)
- `--corpus workspace-code|reference`
- `--snapshot-id`
- `--branch`
- `--commit`
- `--parent-snapshot-id`
- `--allow-non-policy-branch`
- `--configuration-root`, `--extension`, `--extension-depends-on`, `--no-extensions`,
  `--external`, `--external-depends-on`, `--no-externals` — состав исходников, как у
  `mcp serve` (см. [PROJECT_CONFIGURATION.md](../configuration/PROJECT_CONFIGURATION.md)).
  Если сервер запущен с этими флагами, снимок нужно публиковать с теми же: от состава зависят
  ключи строк. Дополнительные корни (`--extension`, `--external`) должны лежать внутри
  `--source-dir`: вне каталога проекта они получают непортируемый абсолютный `root_id` и
  публикатором отклоняются (базовая конфигурация `--configuration-root` всегда имеет пустой
  `root_id` и этого ограничения не имеет).
  С `--corpus reference` флаги состава не принимаются.

## Просмотр и аудит

Команды просмотра собраны под `search baseline inspect`.

### `inspect list-snapshots`

Показать опубликованные snapshot'ы:

<!-- external-baseline-smoke -->
```bash
bsl-analyzer search baseline --baseline-config /etc/bsl-analyzer/baseline.toml \
  inspect list-snapshots --limit 20
```

Фильтры: `--corpus`, `--branch`, `--commit`.

### `inspect show-snapshot`

Показать один snapshot:

```bash
bsl-analyzer search baseline inspect show-snapshot --snapshot-id workspace-code:develop@abcdef
```

### `inspect list-file-objects`

Показать общие file objects:

```bash
bsl-analyzer search baseline inspect list-file-objects --limit 20
```

### `inspect show-file-object`

Показать один file object:

```bash
bsl-analyzer search baseline inspect show-file-object --file-object-id abcdef
```

### `inspect list-embeddings`

Показать список эмбеддингов:

```bash
bsl-analyzer search baseline inspect list-embeddings
```

### `inspect show-embedding-coverage`

Показать покрытие embeddings:

```bash
bsl-analyzer search baseline inspect show-embedding-coverage
```

## Администрирование

Команды под `search baseline admin` работают под ролью migrator.

### `admin migrate`

Создать или обновить схему хранения:

<!-- external-baseline-smoke -->
```bash
bsl-analyzer search baseline admin migrate \
  --baseline-config /etc/bsl-analyzer/baseline.toml \
  --source-dir ./my-project \
  --semantic-hnsw on
```

`--semantic-hnsw on` (значение по умолчанию) строит partial-HNSW-индекс
`idx_<schema>_serving_semantic_hnsw` для размерности из `_schema_metadata_`/конфига
эмбеддера. Пока identity не задана (до первой семантической публикации), команда
печатает `Semantic HNSW: exact-only (embedding identity is not set; run admin migrate
again after publish)` и ничего не строит — поиск в это время точный. Для размерности
выше предела pgvector (2000) печатается
`Semantic HNSW: exact-only (dimension <D> exceeds the HNSW limit 2000; managed index
removed)`, а управляемый индекс (если был) удаляется. Без расширения `vector`
команда сообщает `Semantic HNSW: skipped (vector extension is unavailable)` и
оставляет lexical-поиск рабочим.

Откат ускорителя — та же команда с `off`. Она выполняет обязательную структурную
миграцию, не трогает данные, identity и btree-индексы, удаляет только управляемый
HNSW и печатает `Semantic HNSW: off (index … dropped)` или
`Semantic HNSW: off (no managed index)`. Версия схемы при этом не понижается:
повторный `on` строит индекс заново. Чужой объект под управляемым именем не
удаляется ни в `on`, ни в `off` — команда завершается ошибкой
`semantic_hnsw_index_conflict`.

```bash
bsl-analyzer search baseline admin migrate \
  --baseline-config /etc/bsl-analyzer/baseline.toml \
  --source-dir ./my-project \
  --semantic-hnsw off
```

Ограниченное ожидание DDL задаётся `lock_timeout = '2s'`; его истечение и провал
построения индекса дают ненулевой выход с названной фазой, а чужая транзакция не
отменяется — оператор повторяет команду.

## Retention и GC

Порядок, блокировки, права и физическое освобождение места описаны в
[09-operations.md](09-operations.md#retention-компактация-и-освобождение-места).

### `inspect retention`

Проверить retention policy по всему каталогу snapshot'ов; `--limit` ограничивает
только число напечатанных снимков, сводка считается по всем:

```bash
bsl-analyzer search baseline inspect retention --source-dir ./my-project
```

### `admin prune`

Компактация цепочки и удаление просроченных snapshot'ов. Сначала dry-run — план и
оценка освобождаемого места, база не меняется:

```bash
bsl-analyzer search baseline admin prune --source-dir ./my-project
```

Затем выполнение:

```bash
bsl-analyzer search baseline admin prune --source-dir ./my-project --execute
```

### `admin gc`

Сборка осиротевших file objects, content objects и эмбеддингов. Сначала dry-run:

```bash
bsl-analyzer search baseline admin gc --source-dir ./my-project
```

Затем реальное удаление:

```bash
bsl-analyzer search baseline admin gc --source-dir ./my-project --execute
```

## Ошибки внешнего файла

Отсутствующий, нечитаемый или некорректный внешний файл — ошибка запуска до
credential helper, пула и daemon, без отката на репозиторий или SQLite. Ошибка
называет путь файла и причину. Если внешний файл включает PostgreSQL, но после
слияния не хватает обязательного поля, запуск останавливается с прежней
формулировкой `missing required PostgreSQL config field:
search.baseline.postgres.<field>` (и её вариантом для helper program). Внешний
`postgres` без `backend = "postgres"` backend не переключает: по умолчанию остаётся
SQLite.

## Проверка конфигурации

Проверить, как разбирается репозиторный конфиг и какой baseline будет выбран,
можно так:

```bash
bsl-analyzer check-config --config ./bsl-analyzer.toml
```

`check-config` проверяет проект, а не внешний runtime patch: флаг
`--baseline-config` у него отсутствует, а `BSL_SEARCH_BASELINE_CONFIG` он не
читает. Команда работает и для legacy JSON-конфига, если он ещё используется в
проекте. В выводе будет краткая сводка по:

- `source.root` и подключённым extensions;
- diagnostics / code lens / formatting;
- отключённым, явно включённым и параметризованным диагностическим правилам;
- workspace/reference baseline selection.

## Что смотреть в MCP-контуре

После настройки baseline полезно проверить `search(action=status)`:

- какой backend выбран;
- какой snapshot разрешился;
- не находится ли ветка в состоянии `stale` или `expired`;
- какие полнотекстовые и семантические источники реально используются;
- насколько готов прогрев семантического индекса и overlay.
