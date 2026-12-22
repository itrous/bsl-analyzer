# Архитектура поддержки формата 1C:EDT в bsl-analyzer

## 1. Задача и рамки

Реализовать полное чтение проектов 1C:EDT (целевой диалект **EDT 2026.2.2+21**, обратно совместимо со старыми диалектами по XML-структуре) во всех поверхностях `bsl-analyzer` (CLI, LSP, MCP) без промежуточной конвертации в Designer XML, без подавления диагностик и без запуска Java/EDT CLI в рантайме.

- Связано: GitHub Issue #900, `card:#370`, срезы `E1–E6` (`card:#562`..`#567`).
- Источники истины схемы: официальные EMF Xcore-модели EDT 2026.2.2+21 (`MdClass.xcore`, `Common.xcore`, `MdClassExtension.xcore`, `ExtensionType.xcore`, `Form.xcore`, `Mcore.xcore`, `Rights.xcore`, `DistributionSupport.xcore`, `Cmi.xcore`, `dcs/*.xcore`, `Moxel.xcore` — сами файлы 1С в репозиторий не коммитятся; для воспроизводимой сверки используется оффлайн-скрипт `scripts/extract-edt-xcore-spec.py`).
- Локальный оракул паритета одной ревизии: `~/src/pt/erp` (Designer XML, ERP 2.5.27.82 + 4 CFE) ↔ `~/src/pt/erp-edt` (EDT 2026.2.2+21).

### Вне рамок
- Запись/мутация EDT-метаданных, `metadata_rename` для EDT (обычный рефакторинг BSL работает; попытка переименования метаданных в EDT-корне или смешанной цепочке с EDT возвращает явный отказ `unsupported: EDT metadata rename`).
- Декодирование бинарного диалога `Form.oform`, генерация sidecar, бинарные `.cf`/`.cfe`/`.epf`/`.erf`.
- `bsl-check-executor` (работает со своей выгрузкой Designer) и `bsl-debug`.

## 2. Архитектура парсера (Clean Architecture + PEAA Data Mapper)

Ключевой принцип: **доменные модели `bsl-metadata` остаются на 100% формат-агностичными**, а внешний код (`project-model`, `hir-def`, `hir-ty`, `sdbl-hir`, `ide-db`, `ide-host-core`, `ide-diagnostics`, `ide`, `mcp-server`, `bsl-analyzer`) **не содержит веток `if is_edt`**.

Внутри `bsl-metadata` вводятся два компактных внутренних слоя (в стиле `ponytail` — без лишних фабрик и трейт-объектов):

```text
Внешние крейты (CLI / Project / LSP / MCP / Salsa)
   │  вызывают единый фасад, не зная о формате
   ▼
bsl-metadata::source_layout (Layout Gateway) + module_path
   │  SourceFormat::{Designer, Edt} на корень (не на доменный объект)
   │  • проба дескриптора корня (Designer выигрывает при коллизии)
   │  • discovery файлов (Discovered*, read_metadata, inspection_sources)
   │  • пути форм, команд, прав, vendor_support, внешних объектов
   │  • единая грамматика путей модулей (с Ext и без Ext)
   │  • классификация ролей файлов (MetadataWatched vs Source)
   ▼
bsl-metadata::xml_parser (PEAA Data Mapper)
   │  один проход roxmltree::Document → диспетч по root XML namespace:
   │  • http://v8.1c.ru/8.3/MDClasses              → Designer mapper
   │  • http://g5.1c.ru/v8/dt/metadata/mdclass     → EDT MDO mapper
   │  • http://g5.1c.ru/v8/dt/form                 → EDT Form mapper
   │  • http://g5.1c.ru/v8/dt/distribution/model   → EDT Distr mapper
   │  • http://g5.1c.ru/v8/dt/rights               → Rights mapper
   ▼
Общие доменные модели и билдеры (Configuration, MetadataObject, Register, Form, …)
```

### Граница раскладки (Designer vs EDT)

| Сущность | Designer от корня | EDT от корня (`src/`) |
|---|---|---|
| Корень, модули приложения, поддержка | `Configuration.xml`, `Ext/*Module.bsl`, `Ext/ParentConfigurations.bin` | `Configuration/Configuration.mdo`, `Configuration/*Module.bsl`, `Configuration/Configuration.distr` |
| Объект и тело модуля | `F/N.xml`, `F/N/Ext/<T>.bsl` | `F/N/N.mdo`, `F/N/<T>.bsl` |
| Форма объекта / общая | `B/V.xml`, `B/V/Ext/Form.xml`, `B/V/Ext/Form/Module.bsl` | `forms` внутри `F/N/N.mdo` (или `CommonForms/V/V.mdo`), `B/V/{Form.form,Form.oform,Module.bsl}` |
| Историческая форма CFE | inline `<BaseForm>` в `Form.xml` | отдельный файл `B/V/BaseForm/Form.form` (игнорируется как актуальный диалог) |
| Команда объекта / общая | `B/V.xml`, `B/V/Ext/CommandModule.bsl` | `commands` внутри родителя (или `CommonCommands/V/V.mdo`), `B/V/CommandModule.bsl` |
| Права и подсистемы | `Roles/R/Ext/Rights.xml`, `Subsystems/A/Subsystems/B.xml` | `Roles/R/Rights.rights`, `Subsystems/A/Subsystems/B/B.mdo` |
| Инспекция и макеты | `Ext/{Predefined,Content,CommandInterface,Template}.xml` | inline `predefined`/`content`, `CommandInterface.cmi`, `Templates/V/Template.{dcs,mxlx}` |
| Внешние EPF / ERF | `<Name>.xml` + `<Name>/Ext/ObjectModule.bsl` | `ExternalDataProcessors/<Name>/<Name>.mdo` (или `ExternalReports/...`) + `ObjectModule.bsl` + `Forms/<F>/{Form.form,Module.bsl}` |

## 3. Ключевые инварианты и правила из `.xcore`

1. **Приоритет корня и коллизия двух маркеров.**
   - Проба корня: сначала `Configuration.xml`, затем `Configuration/Configuration.mdo`. Для явного пути (`--configuration-root`, `bsl-analyzer.toml`, shared dependency) если маркера нет в корне, допускается ровно один шаг в `src/Configuration/Configuration.mdo` с нормализацией корня к `.../src`.
   - Если в одном корне присутствуют оба маркера, побеждает Designer; общий фильтр коллизии (`project-model::source_set::CollidingEdtFilter`) отфильтровывает дублирующие EDT-тела BSL этого корня единообразно на всех поверхностях (`SourceSet`, CLI `analyze`, LSP VFS и MCP `scan`), не трогая свободные BSL, тела Designer и вложенные самостоятельные корни.
2. **EMF-дефолты при пропуске тегов/атрибутов (по `.xcore`).**
   - EMF опускает значения по умолчанию при XMI/XML-сериализации: `boolean` → `false`, `int` → `0`, `enum` → литерал с кодом `0` (если в `.xcore` нет явного `= "..."`).
   - Проверенные критичные дефолты:
     - `CommonModule`: все булевы флаги = `false`, `returnValuesReuse = DontUse` (0).
     - `Document`: `posting = Allow` (0).
     - `Form`: `formType = "Managed"` (явный override в `MdClass.xcore`).
     - `AccumulationRegister`: `registerType = Balance` (0).
     - `InformationRegister`: `writeMode = Independent` (0), `informationRegisterPeriodicity = Nonperiodical` (0).
     - `Configuration.distr` (`DistributionSupport.xcore`): `ParentConfigurationInfoItem.used = "true"` (в EDT 2026.2.2 атрибут `used` опускается для `true`!), `userMode` по умолчанию `ChangesNotAllowed = 0` (`SupportMode::Locked`), `ChangesAllowed = 1` (`SupportMode::Editable`), `Cancelled = 2` или `used="false"` (`SupportMode::Removed`), `parentMode = "FreeMode"`. Ключ объекта — `userId`, не `parentId`.
     - В заимствованных объектах CFE (`objectBelonging = Adopted`) отсутствие поля не трактуется как перезапись свойства базы — применяются только явно заданные overlay-свойства согласно `MdClassExtension` (`MdPropertyState::Extended`/`Notify`).
3. **Грамматика путей и VFS/Salsa/LSP/MCP.**
   - `bsl_metadata::module_path` распознаёт EDT-формы только по полной структуре (`CommonForms/V/Module.bsl`, `<Collection>/N/Forms/V/Module.bsl`, включая `DocumentJournals`/`FilterCriteria`/`SettingsStorages`) и НЕ принимает `Forms/V/BaseForm/...` за модуль/форму.
   - `project-model::file_role` относит `.mdo`, `.form`, `.oform`, `.rights`, `.distr`, `.cmi`, `.dcs`, `.mxlx`, `.pmf` (`DT-INF/PROJECT.PMF`) к `MetadataWatched` (не `Source`!). В `mcp-server` бинарные `Form.oform` и `Template.bin` никогда не читаются как UTF-8.
   - В `ide-host-core` / `ide-db` запросы форм и команд зависят не только от BSL, но и от `Form.form`, `.mdo` родителя (для inline-дескрипторов `forms`/`commands`) и common-дескриптора. При удалении каталога в LSP пересчитывается членство под префиксом, вытесненные входы снимаются и помечаются unread.
4. **Барьер записи.**
   - Любой preview/план `metadata_rename`, затрагивающий EDT-корень (на чтение или запись, включая старт из BSL и смешанную цепочку CFE), завершается явной ошибкой `unsupported: EDT metadata rename` до создания плана. Обычный рефакторинг BSL-кода не ограничивается.
5. **Оффлайн-сверка `.xcore`.**
   - `scripts/extract-edt-xcore-spec.py` извлекает структурную сводку (классы, поля, enum-литералы с кодом 0, явные дефолты) из локальных JAR-ов EDT 2026.2.2+21 без включения текстов 1С в репозиторий.

## 4. Срезы реализации и приёмка (E1–E6)

Каждый срез ведётся отдельной карточкой `pio` (`dispatch: "external"`) в изолированном worktree (`pio_external_worktree`), с обязательным прохождением `pio_checks_run`, многолинзового `pio review --mode change` (`closed: true, nextAction: ready`) и слиянием через `pio_external_merge`.

| Срез | Карточка | Зависит от | Содержание | Приёмка |
|---|---|---|---|---|
| **E1** | `#562` | — | `scripts/extract-edt-xcore-spec.py`, `bsl-conventions` (+gate), `bsl-metadata::{source_layout,module_path,configuration,loader}` discovery, фасад в `project-model`/`ide-host-core`/`ide-db`/`hir-def`/`ide-diagnostics`/`mcp-server`/`bsl-analyzer`, LSP/MCP watcher, барьер `metadata_rename` | EDT-корень и модули определяются без утечек `if is_edt`, коллизия маркеров фильтрует EDT BSL в `SourceSet`/CLI/LSP/MCP, preview `metadata_rename` (вкл. старт из BSL Designer в смешанной цепочке с EDT) явно отказывает `unsupported: EDT metadata rename` до построения плана, в прогретом LSP удаление каталога снимает потомков и помечает прежние metadata `FileId` как unread, `gate` и тесты зелёные |
| **E2** | `#563` | E1 | Namespace-диспетчер `xml_parser/helpers.rs`, `type_parser`, `standard_attributes`, Data Mapper для `CommonModule`, всех `MdoType` (`Catalog`..`PaletteColor`), `Predefined`, `ExchangePlan.content`, `Enum`, `Constant`, полный `Form.form`, классификация и фингерпринт бинарного `Form.oform` (как обычной формы без декодирования бинарного диалога), `Command`, VFS-зависимости форм | Demo из #900 совпадает с Designer (0 ложных `Unused*`/`Unresolved*` на связанных обработчиках + положительный контроль настоящей диагностики `UnusedParameters` на несвязанном методе в обоих форматах), паритетные тесты CLI/LSP на малых парах и обновление прогретого LSP по правке только метаданных |
| **E3** | `#564` | E2 | Data Mapper для 4 видов регистров, `DefinedType`, `CommonAttribute`, `EventSubscription`, `ScheduledJob`, `Role`+`Rights.rights`, `Subsystem`, `HTTP`/`Web`/`IntegrationService`, `VendorSupport` (`Configuration.distr` по `DistributionSupport.xcore`), навигация | Регистры, семейства и `skipSupported` (в т.ч. опущенный `used="true"` и `userMode` по умолчанию) паритетны Designer |
| **E4** | `#565` | E3 | `inspection_sources`, `ReadObject`, `read_properties`, `form_inspection`, `content_inspection` (`Template.dcs`/`Template.mxlx`), `declaration_identity`, read-only `XmlMetadataReferences` по байтовым диапазонам `.mdo`/`.form`, `mcp-server` граф/drift/карточки | MCP граф, резидент, карточки инспекции и поиск ссылок работают на EDT без конвертации; preview `metadata_rename` на EDT продолжает явно отказывать `unsupported: EDT metadata rename` до построения плана |
| **E5** | `#566` | E4 | `MdClassExtension` (`objectBelonging`, `extendedConfigurationObject`, `MdPropertyState`, `typeExtension`), `DT-INF/PROJECT.PMF`, игнорирование `BaseForm/Form.form`, pairing и наложение в смешанных цепочках `Designer ↔ EDT` | Паритет CFE во всех 4 комбинациях форматов + проверка на `erp` + 4 CFE (`РасширениеКонтурЛогистика` и др.) |
| **E6** | `#567` | E5 | Внешние `ExternalDataProcessors`/`ExternalReports` без `Configuration.mdo`, финальный parity-прогон `bsl-analyzer analyze` и прямое сравнение загруженных моделей метаданных на синхронной паре `~/src/pt/erp` ↔ `~/src/pt/erp-edt` (27k модулей + 4 CFE) | EPF/ERF работают; перед сравнением диагностик подтверждено совпадение логического состава модулей и `failed_files == 0` с обеих сторон; загруженные модели метаданных (объекты, реквизиты, ТЧ, формы, регистры, роли/права) и диагностики на ERP-паре (база + 4 CFE) паритетны (все обоснованные отличия задокументированы) |
