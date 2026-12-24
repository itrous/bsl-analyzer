# AGENTS.md

Рабочие правила для агентов (`agy`, Codex и др.) в репозитории `bsl-analyzer`.
Каноническая справка по проекту, конвенциям коммитов, логированию (`tracing`) и тестам — в [CLAUDE.md](./CLAUDE.md), детали — в [ARCHITECTURE.md](./docs/architecture/ARCHITECTURE.md) и [DEVELOPMENT_RULES.md](./docs/contributing/DEVELOPMENT_RULES.md).

## Архитектура (Clean / слои и прагматичные границы PoEAA)

Соблюдай однонаправленную зависимость слоёв (см. диаграмму в `CLAUDE.md`):

- **Синтаксис (`lexer`, `parser`, `syntax`)** — только разбор и CST/AST без семантики и `db`.
- **Домен и семантика (`hir-def`, `hir-ty`, `hir`, `cfg`, `dataflow`, `sdbl-hir`, `bsl-metadata`)**:
  - `hir-def/body/lower` работает **без `db`** (только синтаксические решения);
  - резолв имён, вывод типов, работа с конфигурацией/приёмником — в `hir-ty` / `hir`;
  - инварианты предметной области живут в доменных крейтах, а не размазываются по адаптерам.
- **Сервисный слой и проекции (`ide`, `ide-diagnostics`, `ide-assists`, `mcp-server`)** — тонкие фасады/проекции поверх `ide-db`/`hir` без дублирования доменной логики.
- **Инфраструктура и точки входа (`base-db`, `vfs`, `project-model`, `bsl-analyzer`)** — чтение файлов, загрузка метаданных, LSP/CLI/MCP-транспорты без бизнес-логики анализа.

Перед правкой ответь на вопрос: «К какому одному слою относится решение?». Если ответ «к нескольким» — вынеси общий helper в подходящий нижний слой, не плодя лишних обёрток и абстракций сверх задачи.

## Сборка, тесты и кэш в `pio` worktree

- В worktree `pio`, где присутствует `<wt>/target/.pio-work-mount` (Btrfs + `bwrap` workspace-seed), запускай `cargo` и скрипты сборки через `pio exec -- ...` (например, `pio exec -- cargo test -p <crate>` или `pio exec -- ./scripts/test-affected.sh origin/develop --clippy`), чтобы неизменённые крейты оставались `Fresh`.
- Для быстрой проверки дельты при работе и сдвиге базы используй `./scripts/test-affected.sh origin/develop --clippy` вместо слепого полного `cargo test --workspace`.
- Полный `cargo clippy --all-targets --all-features -- -D warnings` и обязательные проверки выполняй перед сдачей; `git commit --no-verify` и `git push --no-verify` запрещены.
- `origin` — GitHub `itrous/bsl-analyzer`; ветка `develop` защищена, изменения попадают в неё только через PR (`pio_external_merge`).
- Не пиши в комментариях к коду и тестам ссылки на процессы/планы/фазы/ревью — объясняй только *почему* так устроен код.
