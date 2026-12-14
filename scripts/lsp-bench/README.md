# Локальная приёмка запуска LSP и поиска ссылок

`bench_acceptance.py` запускает отдельный сервер на каждый вызов. Он использует
тот же stdio-клиент и Linux RSS-сэмплер, что `bench_lsp.py`; прежние push/pull и
workspace-stream сценарии остаются доступны через `bench_lsp.py`.

Нужны Python 3.11+, Linux `/proc`, готовые release-бинарники и отдельные **полные
копии** выбранных конфигураций. Храните корпуса, параметры запуска и результаты
за пределами репозитория. До первого замера запишите в локальный файл аргументов
относительный путь модуля и контрольные суммы. Формат файла — один аргумент
на строку. Пример для `startup.args` (подставьте значения своего стенда):

```text
--expected-corpus-sha256
<sha256 дерева>
--did-open-file
CommonModules/Example/Ext/Module.bsl
--expected-document-sha256
<sha256 файла>
--dependent-symbol
ExampleCatalog
--dependent-line
12
--dependent-column
24
```

Драйвер проверяет закреплённые SHA-256 снимков и файла didOpen, сохраняет полный
манифест и повторно сверяет его после завершения. Алгоритм: `os.walk` сверху вниз,
сортировка каталогов/файлов, файлы каталога перед подкаталогами; исключается только
`.git`; хешируется относительный POSIX-путь, `NUL`, затем 32 байта SHA-256 содержимого.
Снимки должны содержать физические каталоги: символьные ссылки на каталоги не
обходятся. При изменении входов сначала закрепляют новый хеш и переснимают базу;
для этого есть `--expected-corpus-sha256`.

Подготовить исторические ревизии `e6faa35d`, `334a1f28`, текущий develop и кандидата
в отдельных `.worktrees/<имя>`. Сборка для каждой копии:

```bash
# SOURCE_TREE и TARGET_DIR различны для каждой ревизии, TARGET_DIR вне корпуса.
CARGO_TARGET_DIR="$TARGET_DIR" rustup run 1.98.0 cargo build \
  --manifest-path "$SOURCE_TREE/Cargo.toml" --release --locked \
  -p bsl-analyzer --bin bsl-analyzer-app
```

Зафиксировать одинаковые toolchain, release-флаги, конфигурацию платформенной
справки и число потоков. Ниже `BIN` — абсолютный путь к готовому бинарнику,
`SHA` — полный SHA его исходников, `RUN` — уникальная метка измерения.

```bash
export RAYON_NUM_THREADS=8 TOKIO_WORKER_THREADS=8 BSL_BATCH_WORKERS=2
export BSL_LOG=info
BUILD='rustup run 1.98.0 cargo build --release --locked -p bsl-analyzer --bin bsl-analyzer-app'
POLICY='manifest hashes all files before spawn; OS page cache retained; new empty XDG per PID; no separate help prewarm'

python3 scripts/lsp-bench/bench_acceptance.py --scenario startup @"$BENCH_ROOT/startup.args" \
  --binary "$BIN" --release-sha "$SHA" --release-parameters "$BUILD" \
  --workspace "$BENCH_ROOT/corpora/startup" --run-label cold --cache-policy "$POLICY" \
  --owned-xdg-root "$BENCH_ROOT/xdg/$RUN" --out "$BENCH_ROOT/results/$RUN"
```

Для отдельной серии с прогретыми дисковыми кешами перед калибровкой каждой сборки
выполнить один исключённый из статистики запуск. Кеши разных сборок разделить;
последующие измерения этой сборки используют тот же XDG-каталог и `--run-label warm`:

```bash
WARM_POLICY='manifest first; one excluded startup PID per binary warms platform XDG; reuse its XDG; new PID per sample; OS page cache retained'
python3 scripts/lsp-bench/bench_acceptance.py --scenario startup @"$BENCH_ROOT/startup.args" \
  --binary "$BIN" --release-sha "$SHA" --release-parameters "$BUILD" \
  --workspace "$BENCH_ROOT/corpora/startup" --run-label warm --cache-policy "$WARM_POLICY" \
  --owned-xdg-root "$BENCH_ROOT/xdg/warm-$SHA" \
  --out "$BENCH_ROOT/results/pregate-$SHA"
```

У прогрева тот же порядок действий и тот же первый зависимый запрос, что у замера.
Не смешивать cold и warm, разные политики справки и разные настройки между базой
и кандидатом. Подготовка манифеста сама читает все файлы, поэтому этот сценарий не
измеряет холодный дисковый кеш ОС. Обязательное отсутствие постоянной семантической
БД LSP сохраняется: каждый образец получает новый процесс.

Программа фиксирует момент отправки initialize, begin/end **одного** токена
`Loading`, затем единственное didOpen и первый publishDiagnostics нужного URI и
версии. Если версия отсутствует, доказательством служат единственное открытие и
порядок сообщений. Пустая диагностика допустима. Пик VmHWM и RSS снимаются сразу
после её получения, до любых семантических запросов.

Первый зависимый запрос — hover в открытом модуле. Строка и столбец считаются
с единицы. Драйвер проверяет символ в исходном тексте, переводит столбец в
UTF-16 и сохраняет ответ, время, RSS до и после запроса и VmHWM.

После трёх калибровочных запусков исторической базы закрепить допуск **до первого
измерения кандидата**:

```bash
python3 scripts/lsp-bench/bench_acceptance.py \
  --baseline "$BASE1/run.json" "$BASE2/run.json" "$BASE3/run.json" \
  --out "$BENCH_ROOT/frozen-baseline"
```

Допуск для каждой из трёх метрик — максимальное отклонение от медианы базы.
Если хотя бы одно отклонение превышает 5%, команда возвращает ошибку: стенд нужно
стабилизировать и повторить всю пару. После калибровки чередовать минимум три
новых запуска базы и три кандидата. Сохранить все ряды. Сравнить медианы кандидата
и чередуемой базы с неизменным допуском начальной калибровки:

```bash
python3 scripts/lsp-bench/bench_acceptance.py \
  --baseline "$BASE1/run.json" "$BASE2/run.json" "$BASE3/run.json" \
  --candidate "$CANDIDATE1/run.json" "$CANDIDATE2/run.json" "$CANDIDATE3/run.json" \
  --paired-baseline "$PAIRED_BASE1/run.json" "$PAIRED_BASE2/run.json" "$PAIRED_BASE3/run.json" \
  --frozen-baseline "$BENCH_ROOT/frozen-baseline/comparison.json" \
  --out "$BENCH_ROOT/startup-comparison"
```

Кандидат проходит только при медиане не выше медианы базы плюс заранее вычисленный
допуск, по каждой метрике отдельно. Команда проверяет неизменность файлов базы,
порядок фиксации допуска и старта кандидата, равенство корпуса, оборудования,
настроек, release-параметров и политики кешей. С `--paired-baseline` проверяются
строгое чередование base/candidate и шум повторной базы не более 5%. Сдвиг медианы
базы относительно калибровки записывается как наблюдение; порог сравнения — медиана
чередуемой базы плюс заранее закреплённый допуск. Команда не доказывает отсутствие
фоновой нагрузки. Исторические секунды другой машины не служат порогом.
Время и RSS первого зависимого запроса оцениваются отдельно по `dependent_request`.

Для устранения overlap снимков при запуске можно заранее закрепить
`BSL_LSP_WORKERS=1` на обеих сторонах и в калибровке: это последовательно исполняет
штатные задачи LSP, сохраняя их функциональность. Число workers входит в
`compatibility.environment`; его изменение требует новой полной серии. При
открытии сохраняются исходные CRLF и снимается только UTF-8 BOM, как в редакторе.

Для каждого проверяемого символа запустите отдельный процесс. В локальном файле
`references.args` задайте первые три параметра из примера выше с контрольными
суммами выбранного корпуса и файла. Добавьте `--symbol` с именем символа и
дважды `--reference-point`. У каждой точки три аргумента, каждый на своей строке:
относительный путь BSL-файла, строка и столбец. Первая точка задаёт место запроса,
вторая — другое известное употребление, которое должно попасть в ответ.

```bash
python3 scripts/lsp-bench/bench_acceptance.py --scenario references @"$BENCH_ROOT/references.args" \
  --binary "$BIN" --release-sha "$SHA" --release-parameters "$BUILD" \
  --workspace "$BENCH_ROOT/corpora/references" --cache-policy "$POLICY" \
  --owned-xdg-root "$BENCH_ROOT/xdg/$RUN" --out "$BENCH_ROOT/results/$RUN"
```

До поиска проверяются обе закреплённые позиции через hover. Первый references и
повтор выполняются в одном PID, с одинаковым includeDeclaration (по умолчанию true;
есть `--no-include-declaration`). Позиции запроса и контрольной ссылки задаются в
файле аргументов; они проверяются по текущим текстам и преобразуются в UTF-16.
Контрольная позиция должна попасть в результат. Для каждого ответа требуются
менее 120 с и менее 5 ГиБ VmHWM. Пустой ответ сохраняется и не проходит контроль.

Сначала получить известные ссылки develop, затем кандидата на том же снимке:

```bash
python3 scripts/lsp-bench/bench_acceptance.py \
  --reference-baseline "$DEVELOP_REFERENCES/run.json" \
  --reference-candidate "$CANDIDATE_REFERENCES/run.json" \
  --out "$BENCH_ROOT/reference-comparison-$SYMBOL"
```

Сравниваются полные относительные пути и диапазоны, отдельно для cold/warm.
Удалённые и новые ссылки выводятся в `comparison.json`; наличие новых ссылок
требует проверки их позиций. `baseline_preserved` показывает только сохранение
известных ссылок, `candidate_passed` — прохождение кандидатом контролей и порогов,
а общий `passed` и код выхода учитывают оба результата. Медленная историческая база
может дать проверяемое множество; протокольная ошибка базы делает сохранность
неизвестной и записывается в `errors`. Новые ссылки всё равно проверяются отдельно.

В каждом результате: `run.json`, `input-manifest.json`, `rss.csv`,
`transcript.json`, `notifications.json`, `server-stderr.log`. Уведомления сохраняются
полностью, включая предупреждения о частичном поиске. Последний файл сохраняет штатные tracing-фазы,
счётчики предварительного отбора и партий без предположений об их формате.
Сэмплер пишет RSS/VmHWM раз в секунду; отдельные снимки около диагностики и запросов
сохраняются в JSON. Эти файлы содержат локальные имена и пути и не предназначены
для публикации без очистки. Утилита не меняет конфигурацию и исходники корпуса.

Узкая проверка без реального сервера и сборок:

```bash
python3 -m unittest discover -s scripts/lsp-bench/tests
```
