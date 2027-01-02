# Настройка диагностик

Этот документ описывает только диагностики: общие флаги анализа, включение и
отключение правил, а также параметры конкретных диагностических правил.

Общая структура `bsl-analyzer.toml`, секции `source`, `formatting`,
`code_lens`, `extensions` и `search.baseline` описаны в
`docs/configuration/PROJECT_CONFIGURATION.md`.

## Базовая схема

Все настройки диагностик живут в двух местах:

- `[diagnostics]` — общие флаги подсистемы;
- `[diagnostics.parameters]` — включение, выключение и параметры отдельных правил.

Минимальный пример:

```toml
[diagnostics]
ordinaryAppSupport = false
dataflowMaxIterations = 10000

[diagnostics.parameters]
CommentedCode = false
BadWords = true

[diagnostics.parameters.CyclomaticComplexity]
complexityThreshold = 20
```

## Общие настройки `[diagnostics]`

В этом разделе поддерживаются только подтверждённые кодом поля:

```toml
[diagnostics]
ordinaryAppSupport = false
dataflowMaxIterations = 10000
```

Поддерживаемые ключи:

- `ordinaryAppSupport` — учитывать проверки для обычных форм и обычного приложения;
- `dataflowMaxIterations` — верхняя граница итераций для dataflow-анализа;
- `bsllsSuppressionCompat` — распознавать директивы подавления bsl-language-server
  (`// BSLLS:Ключ-выкл`) как алиасы наших. Включено по умолчанию; см. раздел
  «Подавление в коде».

Значение по умолчанию для `dataflowMaxIterations` — `10000`, для
`bsllsSuppressionCompat` — `true`, для `ordinaryAppSupport` — по `<DefaultRunMode>`
основной конфигурации (`OrdinaryApplication` — `true`, иначе и без конфигурации — `false`).

## Базовая линия диагностик

Базовая линия позволяет зафиксировать уже известные замечания и показывать как
активные только новые. Настройка хранится отдельно от параметров правил:

```toml
[diagnostics.baseline]
path = ".bsl-analyzer-diagnostics-baseline.json"
```

Файл версии `1` содержит область проекта и устойчивые отпечатки из относительного
пути, кода правила, нормализованной строки исходника и номера одинакового
срабатывания. Абсолютные пути и время запуска в него не записываются. Файл следует
хранить в системе контроля версий и менять только явными командами:

```bash
bsl-analyzer-app diagnostics baseline create -s .
bsl-analyzer-app diagnostics baseline check -s .
bsl-analyzer-app diagnostics baseline update -s .
```

Для машинной обработки любая из команд принимает `--format json`; результат
содержит счётчики и массив затронутых записей `diagnostics`.

`create` требует отсутствующей цели, `update` — существующего корректного файла,
а `check` никогда его не меняет. Все три команды требуют полного анализа; режимы
с `analysis.diff_base`, выбором файлов, кодов или авторов не принимаются. Обычный
`analyze`, MCP и LSP только читают файл. Отсутствующая, повреждённая или
несовместимая настроенная цель является ошибкой, а отсутствие самого раздела
означает состояние `disabled` и сохраняет прежнее поведение.

Базовая линия применяется после выключенных правил и директив подавления, поэтому
подавленные находки в неё не попадают. `UnknownSuppressionCode` и
`SuppressionWithoutCode` являются защитными и всегда остаются активными.

### Раздельные файлы для конфигурации и расширений

Чтобы большой общий файл не приходилось переписывать целиком, задайте управляемый
каталог вместо `path`:

```toml
[diagnostics.baseline]
directory = ".bsl-analyzer/diagnostics-baselines"
include = ["main", "group:vendor"]

[[diagnostics.baseline.groups]]
name = "vendor"
extensions = ["VendorCore", "VendorReports"]
```

Разделы формируются автоматически: `main`, `extension:<имя>` для каждого
негруппированного расширения и `group:<имя>`. Топология и зависимости берутся из
`[source]` и не дублируются. Все файлы применяются одновременно к одному полному
семантическому анализу; расширения не анализируются изолированно.
Вычисленный идентификатор раздела ограничен 64 байтами UTF-8.

Необязательный `include` включает подавление только для перечисленных логических
идентификаторов. Остальные владельцы по-прежнему входят в полный семантический анализ,
но их находки имеют policy `unsuppressed`, остаются активными и не читают объекты
baseline. Пустые, повторяющиеся и неизвестные идентификаторы отклоняются; без
`include` поведение полностью совпадает с прежним полным набором.

Команды без селектора работают со всем набором. `check --partition` только
проверяет выбранный раздел; `update --partition` обновляет его, сохраняя пути и
байты остальных объектов; `create --partition` допускается только как точное
восстановление отсутствующего или повреждённого объекта уже опубликованного набора:

```bash
bsl-analyzer-app diagnostics baseline check -s . --partition extension:MyExtension
bsl-analyzer-app diagnostics baseline update -s . --partition main
```

Первый набор всегда создаётся целиком. Для перехода с проверенного одиночного файла
версии 1 используется безопасная явная миграция; исходный файл не меняется и остаётся
точкой отката:

```bash
bsl-analyzer-app diagnostics baseline create -s . --from-v1 legacy-baseline.json
```

Каталог содержит атомарно заменяемый `manifest.json` и неизменяемые объекты с
адресацией по хэшу. Отсутствующий, повреждённый, несовместимый или не принадлежащий
ожидаемому разделу объект делает весь набор ошибочным. Переименование, добавление,
удаление расширения или изменение группы требует полного `update`; старые разделы
не переносятся эвристически. Все пути остаются внутри корня проекта, ссылки и `..`
запрещены.

Для постепенного включения сначала добавьте `include`, создайте baseline enabled
разделов и проверьте JSON-счётчики `partitions_enabled`,
`partitions_unsuppressed` и `unsuppressed`. Откат конфигурации — удалить `include`:
сохранённые объекты снова станут enabled. Если полный `update` после изменения
топологии уже удалил dormant metadata, отсутствующие разделы нужно явно восстановить
через полный `create`/`update` либо точный `create --partition`.

### `ordinaryAppSupport`

```toml
[diagnostics]
ordinaryAppSupport = true
```

Нужно только для части диагностик, которые учитывают поддержку обычного
приложения в общих модулях.

Если ключ не задан, значение берётся из `<DefaultRunMode>` основной
конфигурации: `OrdinaryApplication` — `true`, иначе `false`. Явное значение
главнее (подробнее — `PROJECT_CONFIGURATION.md`, раздел про `[diagnostics]`).

### `dataflowMaxIterations`

```toml
[diagnostics]
dataflowMaxIterations = 20000
```

Используется flow-sensitive диагностикой и влияет, например, на liveness и
reaching definitions. Обычно значения по умолчанию достаточно; увеличивать его
имеет смысл только для действительно тяжёлых методов со сложным CFG.

## Настройка отдельных правил: `[diagnostics.parameters]`

Для каждой диагностики поддерживаются три формы значения:

- `false` — отключить правило;
- `true` — явно включить правило, которое по умолчанию выключено;
- `{ ... }` — передать параметры конкретной диагностике.

Пример:

```toml
[diagnostics.parameters]
CommentedCode = false
BadWords = true
LineLength = { maxLineLength = 140 }
MethodSize = { maxMethodSize = 250 }
```

Если известному правилу передать число, строку, массив или `null`, загрузчик
покажет предупреждение и проигнорирует значение: правило сохранит своё значение
по умолчанию. Само значение в предупреждении не выводится. Это не меняет успешный
результат `analyze` или `check-config`. Числовые параметры задаются таблицей:

```toml
[diagnostics.parameters]
LineLength = { maxLineLength = 120 }
```

## Параметры правил

Здесь перечислены все параметры, которые читают правила. Тест
`the_documentation_lists_every_parameter` сверяет таблицу с кодом. Правило, которого
в таблице нет, параметров не принимает.

| Диагностика | Параметр | Значение по умолчанию |
|-------------|----------|-----------------------|
| `BadWords` | `badWords` | пусто |
| `BadWords` | `findInComments` | `true` |
| `CalculationRegisterVirtualTableWithoutRecorder` | `onlyInModulesWritingRegister` | `true` |
| `CognitiveComplexity` | `complexityThreshold` | `15` |
| `CommentedCode` | `exclusionPrefixes` | пусто |
| `CommentedCode` | `skipSupported` | `false` |
| `CommonModuleNameWords` | `words` | `процедуры`, `функции`, `обработчики`, `модуль`, `функциональность` и их английские имена, через `\|` |
| `ConsecutiveEmptyLines` | `allowedEmptyLinesCount` | `1` |
| `CyclomaticComplexity` | `complexityThreshold` | `20` |
| `DataExchangeLoading` | `findFirst` | `false` |
| `DataExchangeLoading` | `guardWrappers` | `["ЗарплатаКадры.ОтключитьБизнесЛогикуПриЗаписи"]` |
| `DeprecatedPlatformApi` | `exclude` | `[]` |
| `DocCommentCollectionItemType` | `collectionTypes` | `["Массив", "ФиксированныйМассив", "Соответствие", "ФиксированноеСоответствие", "СписокЗначений", "ФиксированнаяКоллекция", "Array", "FixedArray", "Map", "FixedMap", "ValueList", "FixedCollection"]` |
| `DocCommentComplexTypeWithLink` | `complexTypes` | `["Структура", "ФиксированнаяСтруктура", "Соответствие", "ФиксированноеСоответствие", "ТаблицаЗначений", "ДеревоЗначений", "СписокЗначений", "Массив", "ФиксированныйМассив", "Structure", "FixedStructure", "Map", "FixedMap", "ValueTable", "ValueTree", "ValueList", "Array", "FixedArray"]` |
| `DocCommentDescriptionEndsOnDot` | `requireTrailingEmptyLine` | `false` |
| `DocCommentFieldType` | `checkAnnotationInModuleDescription` | `false` |
| `DocCommentFieldType` | `checkReturnSection` | `true` |
| `DocCommentRefLink` | `allowSeeInDescription` | `true` |
| `DuplicateStringLiteral` | `allowedNumberCopies` | `2`, меньше `1` сбрасывается к `2` |
| `DuplicateStringLiteral` | `analyzeFile` | `false` |
| `DuplicateStringLiteral` | `caseSensitive` | `false` |
| `DuplicateStringLiteral` | `excludedMethods` | `["Тип", "Type", "ОписаниеТипов", "TypeDescription"]` |
| `DuplicateStringLiteral` | `minTextLength` | `5`, меньше не бывает |
| `DuplicatedInsertionIntoCollection` | `isAllowedMethodADD` | `true` |
| `EmptyMethod` | `allowMethodComments` | `true` |
| `EmptyMethod` | `excludeNames` | пусто |
| `FormContextShadowing` | `excludedNames` | пусто |
| `IdenticalExpressions` | `popularDivisors` | `60, 1024` |
| `IfConditionComplexity` | `maxIfConditionComplexity` | `3` |
| `IncorrectUseOfBspStrTemplate` | `templateFunctions` | `["СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку", "StringFunctionsClientServer.SubstituteParametersInString"]` |
| `LatinAndCyrillicSymbolInWord` | `allowTrailingPartsInAnotherLanguage` | `true` |
| `LatinAndCyrillicSymbolInWord` | `excludeWords` | встроенный список имён платформы (`ЧтениеXML`, `HTTPЗапрос` и другие) |
| `LineLength` | `checkMethodDescription` | `true` |
| `LineLength` | `excludeTrailingComments` | `false` |
| `LineLength` | `maxLineLength` | `120` |
| `MagicDate` | `authorizedDates` | `00010101,00010101000000,000101010000` |
| `MagicNumber` | `allowMagicIndexes` | `true` |
| `MagicNumber` | `authorizedNumbers` | `-1,0,1,24,60,3600,86400` |
| `MagicNumber` | `excludedConstructors` | `КвалификаторыЧисла,КвалификаторыСтроки,Цвет` и их английские имена |
| `MetadataObjectNameLength` | `maxMetadataObjectNameLength` | `80` |
| `MethodSize` | `maxMethodSize` | `200` |
| `MissingCodeTryCatchEx` | `commentAsCode` | `false` |
| `MissingParameterDescription` | `allowShortDescriptionParameters` | `true` |
| `MissingReturnedValueDescription` | `allowShortDescriptionReturnValues` | `true` |
| `MissingSpace` | `allowMultipleCommas` | `false` |
| `MissingSpace` | `checkSpaceToRightOfUnary` | `false` |
| `MissingSpace` | `listForCheckLeft` | пусто |
| `MissingSpace` | `listForCheckLeftAndRight` | `+ - * / = % < > <> <= >=` |
| `MissingSpace` | `listForCheckRight` | `, ;` |
| `MissingTemporaryFileDeletion` | `searchDeleteFileMethod` | `УдалитьФайлы`, `НачатьУдалениеФайлов`, `ПереместитьФайл` и их английские имена, через `\|` |
| `MultilingualStringHasAllDeclaredLanguages` | `declaredLanguages` | `ru` |
| `MultilingualStringUsingWithTemplate` | `declaredLanguages` | `ru` |
| `NestedFunctionInParameters` | `allowOneliner` | `true` |
| `NestedFunctionInParameters` | `allowedMethodNames` | `НСтр,NStr,ПредопределенноеЗначение,PredefinedValue` |
| `NestedStatements` | `maxAllowedLevel` | `4` |
| `NonExportMethodsInApiRegion` | `skipAnnotatedMethods` | `false` |
| `NonRecommendedPlatformMethod` | `nonRecommendedMethods` | `[]` |
| `NumberOfKeysInStructureConstructor` | `maxKeysCount` | `3` |
| `NumberOfOptionalParams` | `maxOptionalParamsCount` | `3` |
| `NumberOfParams` | `maxParamsCount` | `7` |
| `NumberOfValuesInStructureConstructor` | `maxValuesCount` | `3` |
| `PairingBrokenTransaction` | `maxTransactionLevel` | `32` |
| `PrivilegedModuleMethodCall` | `validateNestedCalls` | `true` |
| `PublicMethodsDescription` | `checkAllRegion` | `false` |
| `PublicMethodsDescription` | `checkEmptyPurpose` | `false` |
| `QueryComplexSubqueryInVirtualTableParameters` | `excludeTableNamePattern` | `""` |
| `QueryNestedFieldsByDot` | `minPathDepth` | `3` |
| `QueryTempTableWithoutIndex` | `excludeTableNamePattern` | `""` |
| `QueryTempTableWithoutIndex` | `maxTop` | `1000` |
| `RedundantAccessToObject` | `checkFormModule` | `true` |
| `RedundantAccessToObject` | `checkObjectModule` | `true` |
| `RedundantAccessToObject` | `checkRecordSetModule` | `true` |
| `ReservedParameterNames` | `reservedWords` | `[]` |
| `SelectTopWithoutOrderBy` | `skipSelectTopOne` | `true` |
| `SetPermissionsForNewObjects` | `namesFullAccessRole` | `FullAccess,ПолныеПрава` |
| `TimeoutsInExternalResources` | `analyzeInternetMailProfileZeroTimeout` | `true` |
| `TooManyReturns` | `maxReturnsCount` | `3` |
| `Typo` | `caseInsensitive` | `false` |
| `Typo` | `minWordLength` | `3` |
| `Typo` | `userWordsToIgnore` | пусто |
| `UnusedLocalMethod` | `attachableMethodPrefixes` | `подключаемый_,attachable_` |
| `UnusedLocalMethod` | `checkObjectModule` | `false` |
| `UnusedLocalVariable` | `analyzeForLoopVariables` | `true` |
| `UnusedLocalVariable` | `excludeNames` | пусто |
| `UnusedParameters` | `attachableMethodPrefixes` | `подключаемый_,attachable_` |
| `UsingCancelParameter` | `checkEventOnly` | по умолчанию только для `paramsToFalse` |
| `UsingCancelParameter` | `paramsToFalse` | `СтандартнаяОбработка`, `StandardProcessing`, `Выполнение`, `Perform` |
| `UsingCancelParameter` | `paramsToTrue` | `Отказ`, `Cancel` |
| `UsingHardcodeNetworkAddress` | `searchPopularVersionExclusion` | `^(1\|2\|3\|8\.3\|11)\.` |
| `UsingHardcodeNetworkAddress` | `searchWordsExclusion` | `Верси`, `ЗапуститьПриложение`, `Пространств`, `Драйвер` и их английские имена, через `\|` |
| `UsingHardcodePath` | `searchWordsStdPathsUnix` | корневые каталоги Unix (`bin`, `etc`, `home`, `tmp`, `var` и другие), через `\|` |
| `UsingHardcodeSecretInformation` | `searchWords` | `Пароль\|Password` |
| `UsingIsInRole` | `exceptionRoles` | `[]` |
| `UsingServiceTag` | `serviceTags` | встроенный набор служебных отметок |

Числа целые, от 0 до 2147483647. Списки в `[...]` пишутся массивом строк, остальные
списки одной строкой.

Если имени параметра у правила нет, значение другого типа или регулярное выражение
в `UnusedLocalVariable.excludeNames` написано с ошибкой, загрузчик покажет
предупреждение, а параметр сохранит значение по умолчанию. В массиве отбрасываются
только неподходящие элементы, остальные действуют. `check-config` тогда вместо
`Configuration is valid.` пишет, что часть записей `[diagnostics.parameters]` не
действует. Код возврата от этого не меняется.

Примеры:

```toml
[diagnostics.parameters.LineLength]
maxLineLength = 140

[diagnostics.parameters.MethodSize]
maxMethodSize = 250

[diagnostics.parameters.CognitiveComplexity]
complexityThreshold = 12

[diagnostics.parameters.MagicNumber]
authorizedNumbers = "-1,0,1,2,10,100"

[diagnostics.parameters.BadWords]
badWords = "хрень,костыль,тупой"

[diagnostics.parameters.DeprecatedPlatformApi]
exclude = ["ТекущаяДата", "КраткоеПредставлениеОшибки", "ПодробноеПредставлениеОшибки", "ПоказатьИнформациюОбОшибке"]
```

## Как включать правила, выключенные по умолчанию

Некоторые diagnostics не активны по умолчанию. Их можно явно включить через
`true` или через объект параметров:

```toml
[diagnostics.parameters]
BadWords = true
TooManyReturns = { maxReturnsCount = 5 }
```

## Подавление в коде (директивы-комментарии)

Кроме конфига, отдельные срабатывания можно подавлять прямо в коде — это нужно,
чтобы довести проект до нуля замечаний и включить строгий CI-гейт, не выключая
полезные правила целиком.

### Нативные директивы

```bsl
// bsl-analyzer:off ИмяКода1, ИмяКода2   // начать подавление диапазона
…
// bsl-analyzer:on ИмяКода1              // закончить подавление диапазона

// bsl-analyzer:disable-next-line ИмяКода   // подавить следующую строку
Значение = Функция();  // bsl-analyzer:disable-line ИмяКода   // подавить эту строку
```

- `off` без парного `on` действует до конца файла (поставьте его на первую строку —
  подавите весь файл);
- перечисляйте конкретные коды; директива **без кодов** подавляет все диагностики
  в области и сама помечается замечанием `SuppressionWithoutCode`;
- опечатка в имени кода не подавляет ничего и помечается `UnknownSuppressionCode`.

Директивы работают одинаково в LSP, MCP и CLI (`analyze`, все репортёры, включая
SARIF — подавлённые не попадают в отчёт).

`analyze` печатает, сколько находок скрыли директивы, с разбивкой по кодам:

```text
Suppressed by in-code directives: 12 (LineLength: 9, SelfAssign: 3)
```

Строки нет, если скрывать нечего, а также с `-q` и `--format jsonl`. Находки вне области
анализа и находки авторов из `ignored_authors` не считаются.

С флагом `--sarif-suppressed` отчёт SARIF содержит и скрытые находки, с полем
`suppressions` (`kind: "inSource"`). У остальных находок это поле тогда — пустой массив:
стандарт требует его у всех находок запуска или ни у одной. Другие отчёты, `jsonl` и
базовая линия от флага не меняются.

Подавление выполнения запроса в помощнике (`CreateQueryInCycle`) снимает находки
`LocalCallWithQueryInCycle` со всех цепочек, основанных только на нём: см.
[описание диагностики](../../crates/ide-diagnostics/docs/ru/CreateQueryInCycle.md#обоснованное-исключение).

### Совместимость с bsl-language-server

По умолчанию распознаются и директивы bsl-language-server, чтобы существующие
комментарии проекта продолжали работать без массовой правки:

```bsl
// BSLLS:ИмяКода-off   … // BSLLS:ИмяКода-on     // диапазон для одного правила
// BSLLS-off           … // BSLLS-on             // диапазон для всех правил
```

Поддерживаются локализованные `-выкл`/`-вкл` и trailing-форма (директива `-off`
на строке с кодом подавляет только эту строку). Отключить распознавание:

```toml
[diagnostics]
bsllsSuppressionCompat = false
```

**Важно про совпадение имён.** Директива адресует правило по имени кода. Имена
наших диагностик в основном совпадают с ключами bsl-language-server, поэтому
`// BSLLS:Ключ-off` для такого правила сработает. Если ключ bsl-language-server
называется иначе, чем наш код, подавление сработает только когда для этой пары
заведён алиас (таблица `BSLLS_KEY_ALIASES` в `crates/ide-diagnostics/src/suppression.rs`;
сейчас, например, bslls `AssignToReadOnlyProperty` → наш `ReadOnlyPropertyAssignment`).
Ключи правил, которых у анализатора нет, игнорируются молча — подавлять нечего.

## Что больше неактуально

Следующие вещи не стоит использовать в новой документации и в новых примерах:

- `validate-config` — такой команды в CLI нет;
- `skipSupport`, `computeTrigger`, `mode`, `skip` — эти поля не поддерживаются
  текущим TOML-конфигом проекта;
- примеры, где JSON выступает как основной формат конфигурации.

## Проверка diagnostic-конфига

Надёжный способ проверить разбор конфигурации — `check-config`:

```bash
bsl-analyzer check-config --config ./bsl-analyzer.toml
```

Команда печатает сводку по общим настройкам диагностик и показывает:

- `ordinaryAppSupport`;
- `dataflowMaxIterations`;
- количество правил;
- список отключённых, явно включённых и параметризованных диагностик.

Для end-to-end проверки можно запустить анализ с явным конфигом:

```bash
bsl-analyzer analyze -s ./my-project -c ./bsl-analyzer.toml
```

## Совместимость с legacy JSON

Legacy-формат всё ещё поддерживается. В нём используются camelCase-ключи:

```json
{
  "diagnostics": {
    "ordinaryAppSupport": false,
    "dataflowMaxIterations": 10000,
    "parameters": {
      "LineLength": { "maxLineLength": 120 }
    }
  }
}
```

Для новых проектов рекомендуется `bsl-analyzer.toml`.
