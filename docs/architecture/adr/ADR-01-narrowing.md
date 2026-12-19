# ADR-01 — Сужение типов (narrowing)

**Статус:** принято, реализовано.
**Связано с:** [`TYPE_SYSTEM.md`](../TYPE_SYSTEM.md), [`DATAFLOW.md`](../DATAFLOW.md).

## Контекст

BSL позволяет переменной содержать значения одного из нескольких типов
(`ОписаниеТипов`, XML `Composite`, JSDoc-списки через запятую — лоуверятся
в `Ty::Union`). Без сужения hover внутри `Если ТипЗнч(Х) = Тип("Массив")`
показывает исходный `Union`, а `method_lookup` / `field_lookup` на
union-receiver'e возвращают `None` — union'ы остаются трубой без
полезного сигнала.

## Принятое решение

Основное сужение — отдельный flow-sensitive анализ поверх CFG (`narrow_query`),
а не переписывание линейного `InferenceContext`. Для диагностики получателя
(`UnresolvedMethodCall` на `Х.Метод()` внутри `Если ТипЗнч(Х) = Тип("…")`),
которая формируется внутри `infer_method` и не может вызывать `db.narrow` без
цикла Salsa (`narrow_query` читает `infer_method_ref`), `InferenceContext`
использует общие парсеры гардов и `GuardToReadRegion` из `hir_ty::narrow` поверх
того же `BodyFlow` CFG и `executable_reaching_defs`.

### Архитектура

- **Solver:** `hir_ty::narrow::NarrowingTransfer` и `NarrowSolution` с конечной
  полурешёткой `NarrowValue::{Narrowed, Unknown, Base, Opaque}` поверх `cfg` +
  `dataflow` (с объединением решений по классам директив `#Если` через
  `DataflowResult::join_with`).
- **Branch-awareness:** `dataflow::Transfer::transfer_edge` со знанием
  `cfg::EdgeKind` (True/False на рёбрах условного перехода) и
  `transfer_preproc_condition` — общие хуки dataflow, reaching-defs и liveness
  берут default-impl.
- **Salsa:** отдельный запрос `narrow_query(file_id, owner)`; базовый
  `infer_query` от него не зависит и не пересчитывается при изменении
  overlay'я. Внутри `infer_method` сужение получателя `type_checked_receiver`
  читает только `BodyFlow` (`cfg` + `executable_reaching_defs`) и общие хелперы
  `narrow.rs` (`branch_guards_for_stmt`, `GuardToReadRegion`,
  `checked_type_by_name`).
- **Чтение:**
  - `Semantics::type_of_expr` / `FileSymbolCtx::type_of_expr` мерджат CFG-overlay
    `NarrowSolution` с базовым типом выражения (с сохранением `BslLiteral`
    проекций `structure_keys` и проекций `Query` на подтверждающих проверках).
  - `arg_diagnostics` применяет `NarrowSolution` плюс внутривыраженческое
    сужение `refine_by_expr_guards` через ленивые `И`/`ИЛИ` и ветви `?(Усл, А, Б)`.
- **Feature flag:** `type_narrowing` в `bsl-analyzer.toml` (по
  умолчанию включён) — off-switch для регрессий.

### Поддерживаемые формы гардов

- `ТипЗнч(Х) = Тип("…")` / `ТипЗнч(Х) <> Тип("…")` — сужение до указанного
  runtime-типа (в том числе для получателя `Х.Метод()` в `infer` и с
  сохранением `Union \ Narrowed` в else / после раннего выхода).
- `Х = Неопределено` / `Х <> Неопределено` — сужение через `Ty::Undefined`.
- `ЗначениеЗаполнено(Х)` — снятие `Undefined` / `Null` из union'а.
- Ленивые `И`, `ИЛИ`, `Не (...)` и тернарное `?(Усл, А, Б)` в проверках
  аргументов (`arg_diagnostics`) — сужение внутри выражения для правых
  операндов и веток `?`.

### Поведение

- **Then-ветка:** `Х` получает сужённый тип.
- **Else-ветка / fall-through:** точное `Union \ Narrowed` через
  `complement_of`; не-union receiver даёт `Unknown`.
- **Присваивание / мутация внутри сужённого блока:** сужение действует до
  первого переприсваивания, вызова с передачей по ссылке, записи в модульную
  `Перем` (вызовом, `Выполнить` или через `ЭтотОбъект.Х` / `ЭтотОбъект["Х"]`),
  или вывода через `Свойство`; после неё тип берётся из RHS / сбрасывается. Не
  протекает за границы блока (merge-point join с pre-state).
- **Hover на receiver'е гарда** (`Х` в `ТипЗнч(Х)`): **pre-narrow**
  тип. Внутри then / else — post-narrow.
- **`hir::Type::is_assignable_to`:** чистая на `Ty`; narrowing
  попадает в неё через callers, строящих `hir::Type` от
  `Semantics::type_of_expr`.

## Текущие ограничения

- **Составные `И`/`ИЛИ`/`Не` на рёбрах CFG и IDE `type_of_expr` внутри
  ленивых выражений**: `refine_by_expr_guards` применяет составные `И`/`ИЛИ`/
  `Не`/`?` для операндов внутри выражения в `arg_diagnostics`, а CFG-рёбра
  (`transfer_edge`) и `type_checked_receiver` в `infer` работают по одиночным
  гардам условия `Если`/`ИначеЕсли`/`Пока`.
- **Тонкое разбиение по `#Если` вне тела метода**: затенение `ТипЗнч`/`Тип`/
  `ЗначениеЗаполнено` определяется на уровне тела, модульные `VariableDecl`
  хранят только флаг противоречия (без масок сред), общие вызовы вне `#Если`
  требуют согласия `Знач`/по ссылке по всем живым объявлениям, а мобильные
  рантаймы не вынесены в маски `MethodDecl`. Во всех этих случаях анализатор
  деградирует консервативно (снимает сужение вместо ложной диагностики).
- **Cross-call narrowing** — сужение не пересекает границы вызовов;
  параметры callee'и всегда видны pre-narrowed.
- **`Х Есть Справочник`** — не сужает.
- **Cast-via-assignment** (`Х = Х КАК Строка`) — не сужает.
- **Refinement types** (dependent / index-based) — вне скоупа.
