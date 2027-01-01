# Архитектура BSL Analyzer

Этот документ описывает текущее устройство проекта на уровне слоёв, крейтов и
основных вычислительных пайплайнов. Он не дублирует внутренние детали каждой
подсистемы, а фиксирует рабочую картину проекта в актуальном состоянии.

## Краткая схема

```text
bsl-analyzer
  ├─ CLI: analyze / format / rules / search / mcp
  ├─ LSP server
  └─ MCP server
       │
       ▼
      ide
  ├─ ide-diagnostics
  ├─ ide-assists
  ├─ ide-db
  └─ formatting / hover / completion / goto / references
       │
       ▼
 hir / hir-def / hir-ty / sdbl-hir
       │
       ▼
 syntax / parser / lexer
```

## Слои системы

### 1. Интерфейсный слой

Верхний бинарник `bsl-analyzer` объединяет несколько сценариев работы:

- LSP-сервер для IDE;
- CLI-анализатор для CI и локального запуска;
- MCP-сервер для AI-инструментов;
- вспомогательные команды форматирования, экспорта правил и управления search baseline.

Этот слой отвечает за:

- разбор CLI-аргументов;
- запуск нужного runtime-профиля;
- инициализацию логирования;
- загрузку конфигурации проекта;
- сборку и публикацию результатов наружу.

### 2. IDE-слой

Крейт `ide` даёт высокоуровневый API над остальными подсистемами. Через него
реализованы hover, completion, goto definition, references, formatting и
запуск диагностик.

Сопутствующие крейты:

- `ide-diagnostics` — набор диагностик качества кода;
- `ide-assists` — code actions и quick-fix сценарии;
- `ide-db` — основная база запросов поверх Salsa.

### 3. Семантический слой

Семантика разделена на несколько крейтов:

- `hir-def` — декларации, item tree, module data, symbol tree;
- `hir-ty` — вывод типов;
- `hir` — HIR-представление и семантические операции;
- `sdbl-hir` — отдельный HIR для языка запросов SDBL.

Именно здесь строятся структуры, на которых работают большинство
диагностик, переходов по коду и подсказок.

### 4. Синтаксический слой

Нижний слой состоит из:

- `lexer` — токенизация BSL/SDBL;
- `parser` — построение синтаксического дерева;
- `syntax` — typed AST wrappers и CST на базе Rowan.

Проект использует full-fidelity CST: дерево сохраняет пробелы, комментарии и
прочие синтаксические детали, поэтому его можно использовать не только для
анализа, но и для форматирования и точных правок.

#### Норма привязки тривии

**Тривия принадлежит общему предку соседних значимых токенов.** Отсюда
свойство, на которое можно опираться: ни один узел, кроме корня, не начинается
и не кончается пробелом, переводом строки или комментарием, а
`node.text_range()` идёт ровно от первого значимого токена узла до последнего.
Корень исключён по необходимости — хвост файла держать больше негде.

Наружу уходит только краевая тривия. Внутренняя остаётся: у `Т . Поле` пробелы
стоят между значимыми токенами одного узла, и `node.text()` отдаст их вместе с
именем. Составное имя из `node.text()` собирать по-прежнему нельзя — для этого
есть `ast_utils::direct_name_tokens`.

Норма объявлена в `Sink` (`crates/parser/src/sink.rs`) и держится его
устройством, а не дисциплиной авторов правил: тривия копится в буфере и уходит
билдеру только перед значимым токеном, а открытие узла откладывается до его
первого значимого токена. Правило грамматики, съевшее пробел ради заглядывания
вперёд, на дерево не влияет — а таких вызовов `skip_trivia` в грамматике
подавляющее большинство, и `Marker::complete` закрывает узел по текущей позиции
парсера независимо от того, зачем тривия была съедена.

Что из этого следует потребителям:

- точка с запятой отделена от своего оператора тривией и НЕ является его
  непосредственным соседом; шаг к ней — `syntax::trailing_semicolon`;
- подрезать хвостовой пробел у диапазона узла не нужно;
- узел без единого значимого токена пуст, и такие узлы (обычно `ERROR`
  пропущенного элемента) стоят на краях узлов постоянно. Обход токенов rowan
  об пустой узел спотыкается — шаг назад делает
  `syntax::prev_token_past_empty`;
- курсор в хвостовой тривии файла стоит уже в корне, а не в узле, который
  печатают: конструкции без закрывающего слова кончаются на последнем
  набранном токене. Кто ищет объемлющий узел по предкам токена под курсором,
  обязан это учесть.

Гейт нормы — `crates/parser/tests/trivia_attachment.rs`. Строчная
чувствительность (может ли конструкция пересечь перевод строки) нормой
привязки не закрывается и живёт отдельно — см.
[`adr/ADR-02-line-sensitivity.md`](adr/ADR-02-line-sensitivity.md).

Тем же промежутком между словами распоряжается и третья норма — куда указывает
диагностика разбора. Она о другом: привязка тривии отвечает, какому узлу
достанется пробел, а эта — на какое место в тексте показать, когда ошибка
сообщает о токене, которого в тексте нет. См.
[`adr/ADR-03-error-range-attribution.md`](adr/ADR-03-error-range-attribution.md).

## Основные инфраструктурные крейты

| Крейты | Назначение |
|--------|------------|
| `stdx`, `intern`, `paths`, `line-index`, `bsl-conventions` | базовые утилиты, `Locale`, интернирование имён, словарь конвенционных путей 1С |
| `base-db` | базовые Salsa-input'ы, source roots, file text |
| `ide-host-core` | общий алгоритм регистрации исходников, source effects и metadata bootstrap/refresh |
| `vfs`, `vfs-notify` | виртуальная файловая система и слежение за файлами |
| `project-model`, `bsl-config` | загрузка конфигурации проекта, legacy JSON-конфигов, search-настроек и видимых корней |
| `bsl-metadata`, `bsl-platform`, `bsl-types`, `platform-help` | чтение `Configuration.xml`, модели платформенных типов/оверлеев, ядро типов и загрузка справки платформы |
| `cfg`, `cfg-types`, `dataflow` | control-flow graph, reaching definitions и liveness analysis |
| `symbol-info`, `code-chunk` | рендеринг сигнатур вызовов и чанкинг методов для поиска |
| `bsl-search`, `mcp-server`, `vcs` | индексирование/поиск по коду, MCP runtime и git-интеграция |
| `bsl-debug`, `onec-client`, `epf-carrier`, `bsl-check-executor`, `bsl-launcher`, `naparnik` | отладчик RDBG/DAP, живая ИБ 1С, носители EPF, воркер нативных проверок и вспомогательные адаптеры |

### Обновление исходников через общий алгоритм

`ide-host-core::apply_source_batch(db, source_root_id, changes)` применяет
`SourceBatchChange::Upsert` и `Remove` к существующей базе. Он устанавливает
source-root backlink и revision/text до публикации изменённого `FileSet`.
`SourceBatchEffects` сообщает об изменении состава, BSL, FileId и путей;
повтор неизменённых входов не создаёт новых effects. Алгоритм работает до
metadata bootstrap и не обращается к metadata root(1).

LSP `workspace::process_changes` выбирает overlay редактора или disk input.
При перезагрузке конфигурации исключённые файлы и удалённые source roots
проходят через VFS deletion и тот же batch: deleted text устанавливается,
пока FileId ещё присутствует в FileSet, затем обновляются metadata back-links.
Служебные inputs вне source roots сохраняются в VFS для watcher; общий `Remove`
удаляет только их лишнюю регистрацию в SourceRoot, без нового config-change event.
MCP resident использует тот же алгоритм для normal/scan/event drift, удаления
и восстановления unreadable файлов. Admission, holes, fingerprint до чтения,
mutex, generation и scope retirement остаются у MCP; buffers, initial
suppression, публикация диагностик и semantic refresh — у LSP. После bootstrap
адаптер вызывает существующий metadata refresh по затронутым путям.

`register_files_disk_backed` передаёт файлы этому алгоритму по одному, сохраняя
ошибки чтения и disk-backed inputs. Его используют CLI и MCP graph builder.
Bounded graph batch сохраняет полный контекстный SourceRoot, загружая тексты
только своей порции. Начальная MCP DB публикуется для запросов после завершения
регистрации и metadata bootstrap.

Локальный broker обслуживает совместимые LSP/MCP sessions через один disk owner
`ide-host-core::WorkspaceBackend`: один catalog, master Salsa storage, watcher
ingress и ограниченный журнал опубликованных поколений. Сначала owner применяет
source batch, затем metadata inputs и публикует поколение целиком. Disk graph/search
сохраняют собственные существующие owners, leases и только сохранённый текст.

LSP-only backend не запускает graph/search initialization или credential helper.
Workspace и reference baseline сохраняют план подключения; credentials разрешаются
в существующих фоновых workers при активации соответствующего MCP consumer.

Для первого допустимого `didOpen` создаётся независимый `EditorView`; холодные
синтаксические запросы доступны до окончания disk bootstrap. Полное заполнение
storage происходит в фоне из owner-prepared source/metadata inputs. Salsa IDs
между storages не передаются. Дельты догоняют view с сохранением его buffers;
при разрыве журнала новый storage готовится вне event loop. Последний `didClose`
освобождает editor storage. Исключённые (`[source].exclude`) документы остаются
только в MemDocs, кроме тех, что клиент открыл, пока исключение их покрывало: такой
буфер анализируется как отсоединённый член BSL root (`SourceRoot::is_detached`) —
у него есть текст и диагностики, но индекс модулей и группы тел модуля, через
которые разрешаются другие файлы, его не видят; при `didClose` он уходит из VFS.

Resident writer и admissions сериализованы FIFO; новые readers не обходят
ожидающего writer. Request-owned clones освобождаются перед передачей результата
или постановкой retry. Panic stamp принадлежит тому же Salsa storage, поэтому
одинаковые revision разных views не смешиваются. Каналы и обработка сообщений
ограничивают очереди и дают прогресс запросам и обновлениям workspace.

Верхний бинарник соединяет adapters с broker через приватный handshake и передаёт
публичные LSP/MCP frames. MCP tools/native context изолирован по session. При
validated scope retirement LSP восстанавливает buffers через private rebind с
повторным admission URI и прежними negotiated capabilities; MCP завершает
transport до reconnect. Неожиданный crash завершает обе публичные sessions без
replay. CLI, direct stdio/HTTP и reference/library callers используют тот же core
через прежние entrypoints. Уменьшение памяти или latency требует отдельного измерения.

### Владение данными и диагностиками

В проекте соблюдается строгое разделение ответственности между слоями:
- **Факты и метаданные**: Знания о платформе (включая [курируемые оверлеи](TYPE_SYSTEM.md#платформенные-оверлеи-platform-overlays) и реестр обработчиков событий `bsl-platform::event_handlers`, проецируемый через `hir::platform_facts`) и метаданных проекта принадлежат нижним слоям (`bsl-platform`, `bsl-metadata`).
- **Семантический анализ**: Логика вывода типов и разрешения имен сосредоточена в `hir-ty` и `hir-def`.
- **Диагностики**: Обнаружение семантических несоответствий происходит в `hir-ty`; оформление и выдача сообщений пользователю — в `ide-diagnostics`.

Это гарантирует, что семантический слой остается "чистым" вычислителем, а диагностический слой — тонким потребителем этих вычислений.

### Механические архитектурные гейты

Инварианты слоёв и SSOT проверяются в CI тестами крейта `bsl-conventions` (`cargo test -p bsl-conventions --test gate --test arch_gate`):

- **`gate.rs`** — полнота словаря конвенционных имён (`gate_allowlist.tsv`), храповик размера production-файлов (`file_budget_allowlist.tsv`, бюджет 1000 prod-строк) и запрет повторного разбора SDBL / CST-обходов CFG / `DataflowSolver` в хендлерах `ide-diagnostics`.
- **`arch_gate.rs`** — храповики Clean/PoEAA/SSOT (`arch_gate_allowlist.tsv`): монотонный граф слоёв всех 50 крейтов по `cargo metadata` (включая единого владельца `notify` в `vfs-notify`), структурный `syn`-разбор production-кода на `bsl_types::testing`, test-код в `stdx`, границы фасадов (`PlatformData::instance`, `RootDatabaseImpl` downcast, watcher и `platform_help`), чистоту `hir-def/body/lower`, Debug-ветвление по `locale` и `.to_lowercase()` в домене/семантике, гигиену хендлеров `ide-diagnostics` (per-method запросы в file-level `check`, `descendants()` в `single_pass`, прямые `LineIndex::new`), дубли таблиц коллекций 1С и обработчиков событий платформы, и process-ref комментарии.

## Salsa и модель вычислений

Проект построен вокруг инкрементальных вычислений на базе Salsa `0.29`
(fork `itrous/salsa`, revision зафиксирована в `Cargo.lock`).

Ключевая идея:

- исходные тексты и source roots задаются как входы;
- парсинг, HIR, metadata, CFG и dataflow вычисляются как кэшируемые запросы;
- при изменении файла пересчитываются только зависимые части графа.

На практике это позволяет:

- не перепарсивать весь проект при каждом изменении;
- кэшировать дорогостоящие этапы анализа;
- переиспользовать результаты между LSP, CLI и диагностическими проходами.

## Пайплайны данных

### Разбор исходника

```text
Текст файла
  → lexer
  → parser
  → syntax::SyntaxNode
  → AST wrappers
  → HIR / SDBL HIR
```

### Выпуск диагностик

Диагностики в проекте не сводятся к одному общему обходу дерева. Сейчас есть
несколько независимых источников:

- line-based проверки;
- syntax diagnostics;
- item tree / module bodies diagnostics;
- configuration-based diagnostics;
- SDBL HIR diagnostics;
- HIR diagnostics;
- dataflow diagnostics;
- metadata diagnostics.

Общий entrypoint — `ide::compute_diagnostics`, который собирает результаты из
этих слоёв и затем устраняет известные дубликаты.

### Dataflow-диагностики

Flow-sensitive анализ вынесен в отдельную подсистему.

Сейчас:

- `IncorrectUseOfStrTemplate` использует reaching definitions;
- `RewriteMethodParameter` использует module-level reaching definitions;
- `UnusedLocalVariable` использует module-level liveness;
- ещё несколько диагностик выполняются через flow-sensitive collector в `ide-diagnostics`.

Подробности — в `docs/architecture/DATAFLOW.md`.

### LSP-диспетчинг запросов

Структурные токены комментариев методов разбирает `hir-def::docs::doc_comment_tokens`
по общим с описаниями методов правилам разделов и ссылок. `ide::syntax_highlighting::docs`
привязывает их к соседним комментариям перед AST-узлом процедуры или функции и
преобразует роли в стандартные semantic tokens с модификатором `documentation`.
LSP-адаптер кодирует диапазоны согласно согласованному UTF-8 или UTF-16.

Для документации метода `syntax::extract_leading_comment_lines_at_offset` сохраняет
отступы и пустые строки комментариев. `hir-def::docs::fields` присоединяет
продолжения типов и описаний к полю до следующего объявления верхнего уровня,
а число маркеров `*` определяет глубину вложенных полей.
Подсветка учитывает эти же границы полей и отличает запятую между типами
от запятой в описании. `TypeDoc::type_label_and_description` отделяет полный
тип коллекции от текста описания для представления в IDE.
`ide::hover::docs` отображает готовые `MethodDocs` / `TypeDoc` вложенными списками
Markdown, не разбирая комментарии повторно.

`RequestDispatcher` (`crates/bsl-analyzer/src/handlers/dispatch.rs`)
раздаёт LSP-запросы по трём каналам:

- `on_sync_mut` — mutable-хендлеры на main thread (shutdown, reload).
- `on_sync` — read-хендлеры на main thread. Сейчас здесь живут только
  `Formatting` / `RangeFormatting` / `OnTypeFormatting`: клиенты делают
  save-and-format синхронно, а форматтер быстрый.
- `on_latency` — read-хендлеры на task pool. Все latency-чувствительные
  запросы (`textDocument/definition`, `hover`, `completion`, `references`,
  `documentSymbol`, `semanticTokens/full`, `codeAction`, `signatureHelp`)
  уходят сюда и не блокируют main loop.

До первой успешной загрузки latency-запросы получают `ContentModified`
с причиной `workspace is still loading`. Live VFS update и повторный
workspace batch не сбрасывают готовность проекта.

На main thread dispatcher создаёт logical request с поколением владельца
и номером попытки. Он клонирует Salsa DB, регистрирует cancellation token
вместе с владельцем и собирает полный `LatencyRequestContext`: Analysis,
Project, конфигурацию, baseline, открытые buffers и пути VFS. Worker читает
этот согласованный контекст, а следующая попытка получает новый целиком.

Worker через `salsa::Cancelled::catch` отделяет отмену от обычного результата,
а внешний `catch_unwind` превращает настоящий panic в `InternalError`.
Перед `Task::LatencyRequestFinished` контекст полностью освобождается,
чтобы Salsa writer мог завершить запись без ожидания повтора. Event loop
проверяет поколение и номер попытки; старое completion не снимает текущий
token и не отвечает клиенту.

`on_retryable_latency` разрешён для `hover`, `definition`, `typeDefinition`
и `completion`: максимум две дополнительные попытки с исходными id и params.
`PendingWrite` подтверждает запись; для `PropagatedPanic` дополнительно
нужны отсутствие настоящего panic в `panic_watch` и более новая опубликованная
ревизия. Повтор допустим только при сохранении исходного открытого документа
и его принадлежности проекту. Изменение или закрытие/reopen документа,
удаление пути и непригодные параметры запрещают replay старой позиции.
Остальные latency handlers автоматически не повторяются: их безопасность
для retained parameters, streaming или редактирующего результата не доказана.

Повтор поступает через прежнюю task-pool admission; pending lifecycle
учитывается при quiescence. Write cancellation без допустимого повтора или
после третьей попытки даёт один `ContentModified`. Явная отмена клиента
и `Local` дают `RequestCanceled`; настоящий panic не превращается в retry.

`$/cancelRequest` отменяет token работающей попытки и сохраняет факт отмены
в logical request. Для ожидающего повтора он сразу завершает request одним
`RequestCanceled`. Поздняя отмена после ответа остаётся no-op. Shutdown и
disconnect отменяют оставшиеся tokens и очищают lifecycle/очередь повторов.

Cancellation-карты (`diagnostics_tokens`, `preload_tokens`,
`preload_external_tokens`, `request_tokens`) живут на `GlobalState`;
каждая описывает свой owner и lifecycle в doc-комментариях.

## Конфигурация проекта

Основной формат конфигурации — `bsl-analyzer.toml`. Его загружает
`project-model`, а затем нормализованные настройки передаются в диагностики,
форматирование, code lens, поиск и разрешение source roots / extensions. `project-model` также владеет разрешением optional shared base configuration из `[source.configuration]` через `ONEC_CONFIGURATIONS_ROOT`; project-local `.env` является наблюдаемым входом проекта, чтобы LSP/MCP перестраивали модель после изменения machine-local пути.

Если TOML-файл отсутствует, проект всё ещё умеет читать legacy-файлы
`.bsl-analyzer.json` и `.bsl-language-server.json`, но в новых проектах они
рассматриваются только как слой совместимости.

Подробности по структуре файла и diagnostic-параметрам вынесены в:

- `docs/configuration/PROJECT_CONFIGURATION.md`
- `docs/configuration/DIAGNOSTICS.md`

## Поиск и MCP

Подсистема поиска обслуживает CLI и MCP-профили `workspace` / `reference`.
На архитектурном уровне важно только следующее:

- есть локальный runtime;
- есть shared baseline для PostgreSQL;
- для рабочей копии поверх baseline может накладываться локальный overlay;
- MCP-профиль определяет, с какими источниками и tools работает сервер.

Детали runtime, branch policy, merge baseline + overlay и deployment-вопросы
вынесены в отдельные документы:

- `docs/mcp/README.md`
- `docs/mcp/TOOLS_AND_EXTENSION.md`
- `docs/architecture/SEARCH_BASELINE_OVERLAY.md`
- `docs/central-postgres-search/README.md`

## Почему архитектура разделена именно так

Такое разделение даёт несколько практических преимуществ:

- синтаксис, семантика и IDE-функции можно развивать независимо;
- диагностики могут переиспользовать HIR, metadata и dataflow вместо прямого обхода AST;
- один и тот же набор вычислений обслуживает и LSP, и CLI, и MCP;
- экспериментальные search/backend-решения не требуют ломать основной анализатор.

## Полезные документы рядом

- `docs/architecture/DATAFLOW.md` — flow-sensitive анализ и текущее покрытие диагностик
- `docs/architecture/SEARCH_BASELINE_OVERLAY.md` — модель baseline + overlay в поиске
- `docs/architecture/DIAGNOSTICS_BASELINE.md` — базовая линия диагностик: отпечаток,
  партиции, публикация набора
- `docs/configuration/PROJECT_CONFIGURATION.md` — структура конфигурации проекта
- `docs/configuration/DIAGNOSTICS.md` — параметры диагностических правил
- `docs/contributing/SALSA_GUIDE.md` — практические рекомендации по работе с Salsa
