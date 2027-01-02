use std::sync::Arc;

use text_size::TextRange;

use crate::hir::Name;
use crate::types::SdblType;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SdblDiagnostic {
    QueryToMissingMetadata {
        table_name: String,
        range: TextRange,
    },

    JoinWithVirtualTable {
        table_name: String,
        virtual_table_type: String,
        range: TextRange,
    },

    VirtualTableCallWithoutParameters {
        table_name: String,
        expected_params: Vec<String>,
        /// Set when the virtual table has other parameters filled, its `Условие` slot is empty,
        /// and a movable top-level `WHERE` conjunct filters on this dimension.
        filter_in_where: Option<String>,
        range: TextRange,
    },

    /// A calculation-register table whose condition parameter neither narrows it to a recorder nor
    /// excludes one on purpose, so the platform builds it over every record of the register. A
    /// table reported as [`Self::VirtualTableCallWithoutParameters`] is left to that report.
    CalculationRegisterVirtualTableWithoutRecorder {
        table_name: String,
        register_name: String,
        range: TextRange,
    },

    /// A call the platform rejects with «Неверные параметры»: the argument list does not fit
    /// the table's parameter list.
    InvalidVirtualTableParameters {
        table_name: String,
        problem: VirtualTableParameterProblem,
        range: TextRange,
    },

    UnknownField {
        table_name: String,
        field_name: String,
        /// The columns of a nested query standing as the source; empty for other sources.
        available_fields: std::sync::Arc<[String]>,
        range: TextRange,
    },

    /// `Имя.Поле`, where `Имя` is neither a source of the query nor a field of one. `range` is the
    /// token of `Имя` alone.
    UnknownSource {
        name: String,
        range: TextRange,
    },

    /// `ЗНАЧЕНИЕ(Вид.Объект.Имя)` naming a value the object does not have: an enumeration value
    /// or a predefined item. The platform rejects the call with «Неверные параметры». `range`
    /// is the name token alone.
    UnknownPredefinedValue {
        object_name: String,
        value_name: String,
        is_enum: bool,
        range: TextRange,
    },

    /// A part of a `ОБЪЕДИНИТЬ` chain selecting a different number of columns than the first
    /// part, which the platform rejects with «Разное количество полей в объединяемых запросах».
    /// `range` covers the select list of the offending part. `parameters` are the parameters
    /// that stand in the select lists of the chain without an alias, each counted as one column.
    UnionFieldCountMismatch {
        expected: usize,
        actual: usize,
        parameters: Arc<[Name]>,
        range: TextRange,
    },

    /// `expr В (ВЫБРАТЬ ...)` where the subquery selects a different number of columns than
    /// the number of operands on the left-hand side of `IN`/`В`.
    InSubqueryFieldCountMismatch {
        expected: usize,
        actual: usize,
        parameters: Arc<[Name]>,
        range: TextRange,
    },

    /// `ДОБАВИТЬ <ВТ>` / `ADD <TT>` problem: unsupported in compatibility mode `< 8.3.25`,
    /// missing or unknown target column, or incompatible column type.
    TempTableAppendMismatch {
        table_name: String,
        problem: TempTableAppendProblem,
        range: TextRange,
    },

    /// Grouping / aggregate placement error: aggregate function inside `WHERE` / `JOIN ON`,
    /// or non-aggregated column reference not listed in `GROUP BY`.
    GroupingError {
        kind: GroupingErrorKind,
        range: TextRange,
    },

    AmbiguousColumnRef {
        column_name: String,
        possible_tables: Vec<String>,
        range: TextRange,
    },

    /// `Имя.Поле`, where `Имя` names both a source and a field at the same query level.
    ///
    /// A separate variant from [`Self::AmbiguousColumnRef`] because the reader's fix differs:
    /// there a qualifier must be added, here the SOURCE has to be renamed — the qualifier is
    /// already present and is itself the problem.
    AmbiguousQualifiedHead {
        head: String,
        offered_by: Vec<String>,
        range: TextRange,
    },

    TypeMismatch {
        expected: SdblType,
        actual: SdblType,
        context: String,
        range: TextRange,
    },

    UnknownFunction {
        function_name: String,
        /// Platform release that introduced this query function when the function exists
        /// in newer platforms but is unavailable in the configured compatibility mode.
        available_since: Option<&'static str>,
        range: TextRange,
    },

    InvalidArgumentCount {
        function_name: String,
        expected: String,
        actual: usize,
        range: TextRange,
    },

    AliasRequired {
        name: String,
        range: TextRange,
    },

    DuplicateAlias {
        alias: String,
        range: TextRange,
    },

    /// An alias of an enclosing query named inside a derived table, where the platform does not
    /// see it. The range is the alias token alone.
    UnavailableAlias {
        alias: String,
        range: TextRange,
    },

    FullOuterJoin {
        range: TextRange,
    },

    JoinWithSubQuery {
        range: TextRange,
    },

    AliasWithoutAsKeyword {
        field_name: Option<String>,
        raw_name: Option<String>,
        range: TextRange,
    },

    LogicalOrInWhere {
        range: TextRange,
    },

    LogicalOrInJoin {
        range: TextRange,
    },

    FieldsFromJoinWithoutNullCheck {
        join_type: crate::hir::JoinType,
        range: TextRange,
        unprotected_fields: Vec<UnprotectedFieldRef>,
    },

    /// Schedule values of a `ДанныеГрафика` source read without NULL handling. `range` is the
    /// source's table reference.
    ScheduleDataFieldWithoutNullCheck {
        range: TextRange,
        unprotected_fields: Vec<UnprotectedFieldRef>,
    },

    MultilineString {
        range: TextRange,
    },

    QueryNestedFieldsByDot {
        range: TextRange,
        parts_count: Option<u32>,
    },

    /// A path through a register's `Регистратор` that reads something other than a standard
    /// field of the document: a declared attribute, a common attribute or a tabular section.
    RegisterRecorderFieldInQuery {
        attribute: String,
        range: TextRange,
    },

    /// An `ORDER BY` key that orders by the `Дата` of a document reference field. Documents of
    /// one date come in arbitrary order, so the chronological key is `МоментВремени`.
    QueryOrderByDocumentDate {
        reference_field: String,
        range: TextRange,
    },

    /// A condition in the parameters of an accumulation register virtual table whose fields are not
    /// the leading dimensions of the register: no index of the totals table serves it (#std652).
    /// `missing_dimension` is the first dimension, in configuration order, that is absent from the
    /// condition while a later one is present.
    QueryConditionWithoutIndex {
        missing_dimension: String,
        range: TextRange,
    },

    RefOveruse {
        range: TextRange,
    },

    UnionWithoutAll {
        range: TextRange,
    },

    LikeUsage {
        range: TextRange,
        kind: LikeUsageKind,
    },

    SelectTopWithoutOrderBy {
        top_value: u32,
        in_union: bool,
        has_where: bool,
        range: TextRange,
    },

    UnlimitedStringUsage {
        field_name: Option<String>,
        context: UnlimitedStringUsageContext,
        range: TextRange,
    },

    /// `СГРУППИРОВАТЬ`, `ИМЕЮЩИЕ`, or `ДЛЯ ИЗМЕНЕНИЯ` in a statement that puts an external
    /// parameter source (`ИЗ &Параметр`) into a temporary table, which the platform rejects at
    /// run time.
    ParameterSourceForbiddenClause {
        parameter_name: String,
        clause: ForbiddenParameterSourceClause,
        source_ranges: std::sync::Arc<[TextRange]>,
        range: TextRange,
    },

    /// `СУММА` / `КОЛИЧЕСТВО` over the main table of an accumulation or accounting register
    /// instead of a totals virtual table (`Остатки`, `Обороты`, `ОстаткиИОбороты`, `ОборотыДтКт`),
    /// without a recorder filter or recorder-only fields.
    RegisterTotalsFromMainTable {
        table_name: String,
        mdo_type: bsl_metadata::MdoType,
        range: TextRange,
    },

    /// `ПОМЕСТИТЬ` creating a temporary table without `ИНДЕКСИРОВАТЬ ПО`.
    TempTableWithoutIndex {
        table_name: String,
        top: Option<u32>,
        range: TextRange,
    },

    /// A subquery inside a virtual-table parameter that uses explicit joins, a tabular-section
    /// source, or reference dereferencing (implicit join).
    ComplexSubqueryInVirtualTableParameters {
        table_name: String,
        reasons: Vec<ComplexSubqueryReason>,
        range: TextRange,
    },

    /// `В (...)`, `В ИЕРАРХИИ (...)` or `МЕЖДУ` over a positive `В (...)`: the query parses and
    /// ends with «Ошибка SDBL» when it runs. `range` covers the outer predicate.
    ChainedInPredicate {
        range: TextRange,
    },

    /// `ДЛЯ ИЗМЕНЕНИЯ` in a configuration whose data lock control mode is managed: the clause
    /// locks nothing there.
    ForUpdateUnderManagedLocks {
        range: TextRange,
    },
}

/// Clause forbidden by the platform in a query that creates a temporary table from an external
/// parameter source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForbiddenParameterSourceClause {
    GroupBy,
    Having,
    ForUpdate,
}

impl ForbiddenParameterSourceClause {
    pub fn keyword_ru(self) -> &'static str {
        match self {
            Self::GroupBy => "СГРУППИРОВАТЬ",
            Self::Having => "ИМЕЮЩИЕ",
            Self::ForUpdate => "ДЛЯ ИЗМЕНЕНИЯ",
        }
    }
}

/// Structural reason why a subquery inside a virtual-table parameter is complex.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComplexSubqueryReason {
    ExplicitJoin,
    TabularSection,
    ImplicitJoin,
}

impl ComplexSubqueryReason {
    fn describe_ru(self) -> &'static str {
        match self {
            Self::ExplicitJoin => "явное соединение таблиц",
            Self::TabularSection => "обращение к табличной части",
            Self::ImplicitJoin => "разыменование ссылочного поля через точку (неявное соединение)",
        }
    }
}

/// Позиция запроса, в которой платформа запрещает поля неограниченной длины
/// (ошибка исполнения «Нельзя сравнивать поля неограниченной длины…»).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnlimitedStringUsageContext {
    Comparison,
    In,
    Between,
    GroupBy,
    OrderBy,
    Distinct,
    TotalsBy,
    Aggregate(&'static str),
}

impl UnlimitedStringUsageContext {
    fn describe(self) -> String {
        match self {
            Self::Comparison => "в операции сравнения".to_string(),
            Self::In => "в операторе В".to_string(),
            Self::Between => "в операторе МЕЖДУ".to_string(),
            Self::GroupBy => "в предложении СГРУППИРОВАТЬ ПО".to_string(),
            Self::OrderBy => "в предложении УПОРЯДОЧИТЬ ПО".to_string(),
            Self::Distinct => "в выборке с ключевым словом РАЗЛИЧНЫЕ".to_string(),
            Self::TotalsBy => "в предложении ИТОГИ ПО".to_string(),
            Self::Aggregate(func) => format!("в агрегатной функции {func}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TempTableAppendProblem {
    UnavailableInCompatibilityMode { available_since: &'static str },
    MissingField { field_name: String },
    UnknownField { field_name: String },
    DuplicateField { field_name: String },
    TypeMismatch { field_name: String, expected: SdblType, actual: SdblType },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupingErrorKind {
    AggregateInWhere { function_name: String },
    AggregateInJoinOn { function_name: String },
    FieldNotInGroupBy { field_name: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VirtualTableParameterProblem {
    /// More arguments than the table has parameters.
    TooMany { passed: usize, allowed: Vec<String> },
    /// A condition passed in a parameter that takes a value. `position` is 1-based.
    ConditionAsValue { position: usize, slot: String },
}

/// The one wording of an unprotected `ДанныеГрафика` value, shared by the enum rendering and the
/// `ide-diagnostics` handler. It offers no inner join: the NULL comes from an unfilled schedule,
/// not from a join.
pub const SCHEDULE_DATA_NULL_MESSAGE: &str = "Поле данных графика может быть NULL, если график за период не заполнен: добавьте проверку через ЕСТЬ NULL или функцию ЕСТЬNULL";

/// The one wording of the `ORDER BY` document-date finding, shared by the enum rendering and
/// the `ide-diagnostics` handler.
pub fn query_order_by_document_date_message(reference_field: &str) -> String {
    format!(
        "Упорядочивание по «{reference_field}.Дата» не задаёт однозначного порядка: у документов с одной датой порядок произвольный. Упорядочивайте по «{reference_field}.МоментВремени»"
    )
}

/// The one wording of a parameter-list error, shared by the enum rendering and the
/// `ide-diagnostics` handler.
pub fn invalid_virtual_table_parameters_message(
    table_name: &str,
    problem: &VirtualTableParameterProblem,
) -> String {
    match problem {
        VirtualTableParameterProblem::TooMany { passed, allowed } => format!(
            "Неверные параметры виртуальной таблицы \"{table_name}\": передано {passed}, а у \
             таблицы {} ({}). Условия внутри одного параметра соединяются через И, а не запятой",
            allowed.len(),
            allowed.join(", "),
        ),
        VirtualTableParameterProblem::ConditionAsValue { position, slot } => format!(
            "Неверные параметры виртуальной таблицы \"{table_name}\": в параметр {position} \
             ({slot}) передано условие, а он принимает значение. Проверьте позицию аргумента: \
             параметры читаются строго по порядку"
        ),
    }
}

/// The one wording of an unindexed virtual-table condition, shared by the enum rendering and the
/// `ide-diagnostics` handler.
pub fn query_condition_without_index_message(missing_dimension: &str) -> String {
    format!(
        "Условие в параметрах виртуальной таблицы не опирается на индекс: поля условия должны быть начальными и идти подряд в порядке измерений регистра. Пропущено измерение «{missing_dimension}»"
    )
}

pub fn format_ru_type(ty: &SdblType) -> String {
    match ty.unwrap_aggregate() {
        SdblType::Composite { types } if types.len() > 1 => {
            types.iter().map(format_ru_type).collect::<Vec<_>>().join(" | ")
        }
        other => other.display_name(stdx::Locale::Ru),
    }
}

pub fn in_subquery_field_count_mismatch_message(expected: usize, actual: usize) -> String {
    format!(
        "Несовпадение числа полей в операторе В: слева {expected}, подзапрос возвращает {actual}"
    )
}

pub fn temp_table_append_mismatch_message(
    table_name: &str,
    problem: &TempTableAppendProblem,
) -> String {
    match problem {
        TempTableAppendProblem::UnavailableInCompatibilityMode { available_since } => format!(
            "Оператор ДОБАВИТЬ во временную таблицу \"{table_name}\" недоступен в текущем режиме совместимости (доступен с версии {available_since})"
        ),
        TempTableAppendProblem::MissingField { field_name } => format!(
            "Не заполнены все поля временной таблицы \"{table_name}\": отсутствует поле \"{field_name}\""
        ),
        TempTableAppendProblem::UnknownField { field_name } => format!(
            "Поле \"{field_name}\" отсутствует во временной таблице \"{table_name}\""
        ),
        TempTableAppendProblem::DuplicateField { field_name } => format!(
            "Поле \"{field_name}\" указано повторно при добавлении во временную таблицу \"{table_name}\""
        ),
        TempTableAppendProblem::TypeMismatch { field_name, expected, actual } => format!(
            "Несоответствие типов при добавлении во временную таблицу \"{table_name}\" в поле \"{field_name}\": ожидается {}, получен {}",
            format_ru_type(expected),
            format_ru_type(actual),
        ),
    }
}

pub fn grouping_error_message(kind: &GroupingErrorKind) -> String {
    match kind {
        GroupingErrorKind::AggregateInWhere { function_name } => format!(
            "Агрегатная функция «{function_name}» не допускается в секции ГДЕ: перенесите условие в секцию ИМЕЮЩИЕ"
        ),
        GroupingErrorKind::AggregateInJoinOn { function_name } => {
            format!("Агрегатная функция «{function_name}» не допускается в условии соединения ПО")
        }
        GroupingErrorKind::FieldNotInGroupBy { field_name } => format!(
            "Поле \"{field_name}\" не входит в группу СГРУППИРОВАТЬ ПО и не используется в агрегатной функции"
        ),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LikeUsageKind {
    Allowed,
    Incorrect,
    /// Computed or non-string pattern (portable standard warning, not a query-schema error).
    Computed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnprotectedFieldRef {
    pub table_alias: String,
    pub field_name: String,
    pub range: TextRange,
}

impl SdblDiagnostic {
    pub fn code(&self) -> Option<u32> {
        match self {
            Self::QueryToMissingMetadata { .. } => Some(122),
            Self::JoinWithVirtualTable { .. } => Some(79),
            Self::VirtualTableCallWithoutParameters { .. } => Some(174),
            Self::QueryNestedFieldsByDot { .. } => None,
            Self::RefOveruse { .. } => None,
            Self::LikeUsage { .. } => None,
            _ => None,
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::QueryToMissingMetadata { table_name, .. } => {
                format!("В конфигурации нет объекта метаданных для источника '{}'", table_name)
            }
            Self::JoinWithVirtualTable { table_name, virtual_table_type, .. } => {
                format!(
                    "Не рекомендуется использовать соединение с виртуальной таблицей '{}' ({})",
                    table_name, virtual_table_type
                )
            }
            Self::VirtualTableCallWithoutParameters {
                table_name,
                expected_params,
                filter_in_where,
                ..
            } => match filter_in_where {
                Some(dim) => format!(
                    "Условие отбора по измерению '{}' виртуальной таблицы '{}' следует перенести в параметр 'Условие'",
                    dim, table_name
                ),
                None => format!(
                    "Виртуальная таблица '{}' требует параметры: {}",
                    table_name,
                    expected_params.join(", ")
                ),
            },
            Self::CalculationRegisterVirtualTableWithoutRecorder { table_name, .. } => {
                format!("В условии виртуальной таблицы \"{}\" нет отбора по регистратору", table_name)
            }
            Self::UnknownField { table_name, field_name, available_fields, .. } => {
                format!(
                    "Поле '{}' не найдено в таблице '{}'{}",
                    field_name,
                    table_name,
                    available_fields_suffix(available_fields)
                )
            }
            Self::UnknownSource { name, .. } => unknown_source_message(name),
            Self::UnionFieldCountMismatch { expected, actual, .. } => {
                union_field_count_mismatch_message(*expected, *actual)
            }
            Self::InSubqueryFieldCountMismatch { expected, actual, .. } => {
                in_subquery_field_count_mismatch_message(*expected, *actual)
            }
            Self::TempTableAppendMismatch { table_name, problem, .. } => {
                temp_table_append_mismatch_message(table_name, problem)
            }
            Self::GroupingError { kind, .. } => grouping_error_message(kind),
            Self::UnknownPredefinedValue { object_name, value_name, is_enum, .. } => {
                unknown_predefined_value_message(object_name, value_name, *is_enum)
            }
            Self::InvalidVirtualTableParameters { table_name, problem, .. } => {
                invalid_virtual_table_parameters_message(table_name, problem)
            }
            Self::AmbiguousQualifiedHead { head, offered_by, .. } => {
                ambiguous_qualified_head_message(head, offered_by)
            }
            Self::AmbiguousColumnRef { column_name, possible_tables, .. } => {
                format!(
                    "Неоднозначная ссылка на колонку '{}'. Возможные таблицы: {}",
                    column_name,
                    possible_tables.join(", ")
                )
            }
            Self::TypeMismatch { expected, actual, context, .. } => {
                format!(
                    "Несоответствие типов в {}: ожидается {}, получен {}",
                    context,
                    format_ru_type(expected),
                    format_ru_type(actual)
                )
            }
            Self::UnknownFunction { function_name, available_since: Some(since), .. } => {
                format!(
                    "Функция '{}' языка запросов недоступна в текущем режиме совместимости (доступна с версии {})",
                    function_name, since
                )
            }
            Self::UnknownFunction { function_name, available_since: None, .. } => {
                format!("Неизвестная функция '{}'", function_name)
            }
            Self::InvalidArgumentCount { function_name, expected, actual, .. } => {
                format!(
                    "Функция '{}' ожидает {} аргументов, передано {}",
                    function_name, expected, actual
                )
            }
            Self::AliasRequired { name, .. } => {
                format!("Для поля '{}' требуется псевдоним (используйте AS)", name)
            }
            Self::DuplicateAlias { alias, .. } => {
                format!(
                    "Псевдоним '{}' уже занят другим источником запроса: ссылки по этому имени \
                     разрешаются в последний источник",
                    alias
                )
            }
            Self::UnavailableAlias { alias, .. } => {
                format!(
                    "Псевдоним \"{}\" внешнего запроса недоступен внутри производной таблицы",
                    alias
                )
            }
            Self::FullOuterJoin { .. } => {
                "Использование FULL OUTER JOIN значительно снижает производительность запроса. \
                 Рассмотрите возможность переписать с использованием UNION и LEFT JOIN"
                    .to_string()
            }
            Self::JoinWithSubQuery { .. } => "Не используйте соединение с подзапросами. \
                 Соединения с подзапросами вызывают серьезные проблемы с производительностью"
                .to_string(),
            Self::AliasWithoutAsKeyword { field_name, .. } => {
                if let Some(name) = field_name {
                    format!("Поле '{}' должно иметь явный псевдоним с ключевым словом AS/КАК", name)
                } else {
                    "Поле в подзапросе должно иметь псевдоним с ключевым словом AS/КАК".to_string()
                }
            }
            Self::LogicalOrInWhere { .. } => {
                "Использование оператора ИЛИ (OR) в условии WHERE существенно снижает производительность запроса. \
                 Рассмотрите возможность переписать с использованием UNION или изменить структуру условий"
                    .to_string()
            }
            Self::LogicalOrInJoin { .. } => {
                "Использование ИЛИ (OR) в условии соединения приводит к низкой производительности запроса"
                    .to_string()
            }
            Self::FieldsFromJoinWithoutNullCheck { join_type, .. } => {
                let join_str = match join_type {
                    crate::hir::JoinType::Left => "ЛЕВОГО СОЕДИНЕНИЯ",
                    crate::hir::JoinType::Right => "ПРАВОГО СОЕДИНЕНИЯ",
                    crate::hir::JoinType::Full => "ПОЛНОГО СОЕДИНЕНИЯ",
                    _ => "СОЕДИНЕНИЯ",
                };
                format!(
                    "Для полей из {} добавьте проверку через ЕСТЬ NULL или используйте функцию ЕСТЬNULL, либо замените на ВНУТРЕННЕЕ СОЕДИНЕНИЕ",
                    join_str
                )
            }
            Self::ScheduleDataFieldWithoutNullCheck { .. } => SCHEDULE_DATA_NULL_MESSAGE.to_string(),
            Self::MultilineString { .. } => {
                "Строковый литерал запроса может продолжаться на следующей строке: перенос \
                 строки войдёт в значение литерала"
                    .to_string()
            }
            Self::QueryNestedFieldsByDot { .. } => {
                "Поле, полученное через точку от ссылочного поля, добавляет в запрос неявное \
                 соединение с таблицей, на которую указывает ссылка"
                    .to_string()
            }
            Self::RegisterRecorderFieldInQuery { attribute, .. } => {
                format!(
                    "В запросе к регистру читается реквизит «{attribute}» документа-регистратора. \
                     Регистр должен быть самодостаточен: нужные данные хранятся его измерениями \
                     и реквизитами (#std477)"
                )
            }
            Self::QueryOrderByDocumentDate { reference_field, .. } => {
                query_order_by_document_date_message(reference_field)
            }
            Self::QueryConditionWithoutIndex { missing_dimension, .. } => {
                query_condition_without_index_message(missing_dimension)
            }
            Self::RefOveruse { .. } => {
                "Поле «Ссылка», полученное через точку от ссылочного поля, совпадает с самим \
                 этим полем: лишнее соединение можно убрать"
                    .to_string()
            }
            Self::UnionWithoutAll { .. } => {
                "Использование ключевого слова ОБЪЕДИНИТЬ без ВСЕ приводит к \
                 излишней обработке для удаления дубликатов. Используйте ОБЪЕДИНИТЬ ВСЕ"
                    .to_string()
            }
            Self::LikeUsage { kind: LikeUsageKind::Allowed, .. } => {
                "Шаблон ПОДОБНО должен одинаково работать во всех СУБД: используйте только \
                 «%» и «_», а спецсимволы искомого текста экранируйте через СПЕЦСИМВОЛ"
                    .to_string()
            }
            Self::LikeUsage { kind: LikeUsageKind::Incorrect | LikeUsageKind::Computed, .. } => {
                "Шаблон ПОДОБНО задаётся строковым литералом или параметром запроса, а не \
                 вычисляется в запросе"
                    .to_string()
            }
            Self::SelectTopWithoutOrderBy { .. } => {
                "Измените запрос, добавив сортировку".to_string()
            }
            Self::UnlimitedStringUsage { field_name, context, .. } => {
                let subject = match field_name {
                    Some(name) => format!("Поле неограниченной длины \"{}\"", name),
                    None => "Значение типа \"строка неограниченной длины\"".to_string(),
                };
                format!(
                    "{} нельзя использовать {}. Приведите значение к ограниченной длине: ВЫРАЗИТЬ(... КАК СТРОКА(N))",
                    subject,
                    context.describe()
                )
            }
            Self::ParameterSourceForbiddenClause { parameter_name, clause, .. } => {
                parameter_source_forbidden_clause_message(parameter_name, *clause)
            }
            Self::RegisterTotalsFromMainTable { table_name, mdo_type, .. } => {
                register_totals_from_main_table_message(table_name, *mdo_type)
            }
            Self::TempTableWithoutIndex { table_name, .. } => {
                temp_table_without_index_message(table_name)
            }
            Self::ComplexSubqueryInVirtualTableParameters { table_name, reasons, .. } => {
                complex_subquery_in_vt_params_message(table_name, reasons)
            }
            Self::ForUpdateUnderManagedLocks { .. } => FOR_UPDATE_UNDER_MANAGED_LOCKS_MESSAGE.to_owned(),
            Self::ChainedInPredicate { .. } => CHAINED_IN_PREDICATE_MESSAGE.to_owned(),
        }
    }

    pub fn range(&self) -> TextRange {
        match self {
            Self::QueryToMissingMetadata { range, .. } => *range,
            Self::JoinWithVirtualTable { range, .. } => *range,
            Self::VirtualTableCallWithoutParameters { range, .. } => *range,
            Self::CalculationRegisterVirtualTableWithoutRecorder { range, .. } => *range,
            Self::InvalidVirtualTableParameters { range, .. } => *range,
            Self::UnknownField { range, .. } => *range,
            Self::UnknownSource { range, .. } => *range,
            Self::UnionFieldCountMismatch { range, .. } => *range,
            Self::InSubqueryFieldCountMismatch { range, .. } => *range,
            Self::TempTableAppendMismatch { range, .. } => *range,
            Self::GroupingError { range, .. } => *range,
            Self::UnknownPredefinedValue { range, .. } => *range,
            Self::AmbiguousColumnRef { range, .. } => *range,
            Self::AmbiguousQualifiedHead { range, .. } => *range,
            Self::TypeMismatch { range, .. } => *range,
            Self::UnknownFunction { range, .. } => *range,
            Self::InvalidArgumentCount { range, .. } => *range,
            Self::AliasRequired { range, .. } => *range,
            Self::DuplicateAlias { range, .. } => *range,
            Self::UnavailableAlias { range, .. } => *range,
            Self::FullOuterJoin { range, .. } => *range,
            Self::JoinWithSubQuery { range, .. } => *range,
            Self::AliasWithoutAsKeyword { range, .. } => *range,
            Self::LogicalOrInWhere { range } => *range,
            Self::LogicalOrInJoin { range } => *range,
            Self::FieldsFromJoinWithoutNullCheck { range, .. } => *range,
            Self::ScheduleDataFieldWithoutNullCheck { range, .. } => *range,
            Self::MultilineString { range } => *range,
            Self::QueryNestedFieldsByDot { range, .. } => *range,
            Self::RegisterRecorderFieldInQuery { range, .. } => *range,
            Self::QueryOrderByDocumentDate { range, .. } => *range,
            Self::QueryConditionWithoutIndex { range, .. } => *range,
            Self::RefOveruse { range } => *range,
            Self::UnionWithoutAll { range } => *range,
            Self::LikeUsage { range, .. } => *range,
            Self::SelectTopWithoutOrderBy { range, .. } => *range,
            Self::UnlimitedStringUsage { range, .. } => *range,
            Self::ParameterSourceForbiddenClause { range, .. } => *range,
            Self::RegisterTotalsFromMainTable { range, .. } => *range,
            Self::TempTableWithoutIndex { range, .. } => *range,
            Self::ComplexSubqueryInVirtualTableParameters { range, .. } => *range,
            Self::ForUpdateUnderManagedLocks { range } => *range,
            Self::ChainedInPredicate { range } => *range,
        }
    }

    pub fn is_error(&self) -> bool {
        match self {
            Self::QueryToMissingMetadata { .. } => true,
            Self::UnknownField { .. } => true,
            Self::UnknownSource { .. } => true,
            Self::UnionFieldCountMismatch { .. } => true,
            Self::InSubqueryFieldCountMismatch { .. } => true,
            Self::TempTableAppendMismatch { .. } => true,
            Self::GroupingError { .. } => true,
            Self::UnknownPredefinedValue { .. } => true,
            Self::InvalidVirtualTableParameters { .. } => true,
            Self::AmbiguousColumnRef { .. } => true,
            Self::AmbiguousQualifiedHead { .. } => true,
            Self::TypeMismatch { .. } => true,
            Self::UnknownFunction { .. } => true,
            Self::InvalidArgumentCount { .. } => true,

            Self::JoinWithVirtualTable { .. } => false,
            Self::VirtualTableCallWithoutParameters { .. } => false,
            Self::CalculationRegisterVirtualTableWithoutRecorder { .. } => false,
            Self::AliasRequired { .. } => false,
            Self::DuplicateAlias { .. } => true,
            Self::UnavailableAlias { .. } => true,
            Self::FullOuterJoin { .. } => false,
            Self::JoinWithSubQuery { .. } => false,
            Self::AliasWithoutAsKeyword { .. } => false,
            Self::LogicalOrInWhere { .. } => false,
            Self::LogicalOrInJoin { .. } => false,
            Self::FieldsFromJoinWithoutNullCheck { .. } => false,
            Self::ScheduleDataFieldWithoutNullCheck { .. } => false,
            Self::MultilineString { .. } => false,
            Self::QueryNestedFieldsByDot { .. } => false,
            Self::RegisterRecorderFieldInQuery { .. } => false,
            Self::QueryOrderByDocumentDate { .. } => false,
            Self::QueryConditionWithoutIndex { .. } => false,
            Self::RefOveruse { .. } => false,
            Self::UnionWithoutAll { .. } => false,
            Self::LikeUsage { kind: LikeUsageKind::Allowed | LikeUsageKind::Computed, .. } => false,
            Self::LikeUsage { kind: LikeUsageKind::Incorrect, .. } => true,
            Self::SelectTopWithoutOrderBy { .. } => false,
            Self::UnlimitedStringUsage { .. } => true,
            Self::ParameterSourceForbiddenClause { .. } => true,
            Self::RegisterTotalsFromMainTable { .. } => false,
            Self::TempTableWithoutIndex { .. } => false,
            Self::ComplexSubqueryInVirtualTableParameters { .. } => false,
            Self::ForUpdateUnderManagedLocks { .. } => false,
            Self::ChainedInPredicate { .. } => true,
        }
    }
}

pub const FOR_UPDATE_UNDER_MANAGED_LOCKS_MESSAGE: &str =
    "«ДЛЯ ИЗМЕНЕНИЯ» действует только при автоматическом управлении блокировками, а у \
     конфигурации режим управляемый: установите блокировку объектом `БлокировкаДанных` до \
     выполнения запроса";

pub const CHAINED_IN_PREDICATE_MESSAGE: &str =
    "Запрос завершится ошибкой выполнения «Ошибка SDBL»: слева от предиката стоит условие \
     «В (...)». Сравните его результат через «=» или разделите условия";

pub fn parameter_source_forbidden_clause_message(
    parameter_name: &str,
    clause: ForbiddenParameterSourceClause,
) -> String {
    format!(
        "Предложение «{}» нельзя использовать в запросе, который помещает во временную таблицу \
         внешний источник &{parameter_name}: поместите данные во временную таблицу без «{}» и \
         выполните обработку следующим запросом пакета",
        clause.keyword_ru(),
        clause.keyword_ru(),
    )
}

pub fn register_totals_from_main_table_message(
    table_name: &str,
    mdo_type: bsl_metadata::MdoType,
) -> String {
    let tables = match mdo_type {
        bsl_metadata::MdoType::AccountingRegister => {
            "Остатки, Обороты, ОстаткиИОбороты или ОборотыДтКт"
        }
        _ => "Остатки, Обороты или ОстаткиИОбороты",
    };
    format!(
        "Итоги агрегируются по основной таблице регистра «{table_name}» вместо виртуальной \
         таблицы ({tables})"
    )
}

pub fn temp_table_without_index_message(table_name: &str) -> String {
    format!(
        "Временная таблица «{table_name}» создаётся без индекса: добавьте «ИНДЕКСИРОВАТЬ ПО» \
         по полям соединения и отбора"
    )
}

pub fn complex_subquery_in_vt_params_message(
    table_name: &str,
    reasons: &[ComplexSubqueryReason],
) -> String {
    let detail: Vec<&str> = reasons.iter().map(|r| r.describe_ru()).collect();
    format!(
        "Сложный подзапрос в параметрах виртуальной таблицы «{table_name}» ({}): вынесите \
         подзапрос во временную таблицу с индексом",
        detail.join(", "),
    )
}

/// The tail of an `UnknownField` message listing what the source does offer, shared by the enum
/// rendering and the `ide-diagnostics` handler. A wide projection is cut short.
pub fn available_fields_suffix(fields: &[String]) -> String {
    const SHOWN: usize = 10;
    if fields.is_empty() {
        return String::new();
    }
    let shown = fields[..fields.len().min(SHOWN)].join(", ");
    match fields.len().saturating_sub(SHOWN) {
        0 => format!(". Доступные поля: {shown}"),
        rest => format!(". Доступные поля: {shown} и ещё {rest}"),
    }
}

/// The one wording for a qualifier that names no source, shared by the enum rendering and the
/// `ide-diagnostics` handler.
pub fn unknown_source_message(name: &str) -> String {
    format!("Имя \"{name}\" не найдено ни среди источников запроса, ни среди их полей")
}

/// The one wording for a `ЗНАЧЕНИЕ` argument naming a value the object lacks, shared by the enum
/// rendering and the `ide-diagnostics` handler.
pub fn unknown_predefined_value_message(
    object_name: &str,
    value_name: &str,
    is_enum: bool,
) -> String {
    let set = if is_enum {
        "среди значений перечисления"
    } else {
        "среди предопределённых элементов"
    };
    format!("Значение \"{value_name}\" не найдено {set} \"{object_name}\"")
}

/// The one wording for a union part that selects a different number of columns, shared by the
/// enum rendering and the `ide-diagnostics` handler.
pub fn union_field_count_mismatch_message(expected: usize, actual: usize) -> String {
    format!(
        "Разное количество полей в объединяемых запросах: в первом запросе {expected}, в этом {actual}"
    )
}

/// The one wording for a colliding qualifier head, shared by the enum rendering and by the
/// `ide-diagnostics` handler: two copies of it had already drifted apart.
///
/// Names every source that offers the name, including the alias itself. A message that
/// mentioned only the self-collision hid the fact that a second, independent source carries
/// the same field.
pub fn ambiguous_qualified_head_message(head: &str, offered_by: &[String]) -> String {
    // The query language is case-insensitive, so the spelling at the reference site and the
    // spelling in `КАК ...` may differ; ASCII folding would call the same source a foreign one.
    let mut own = false;
    let mut others: Vec<&str> = Vec::new();
    for source in offered_by {
        if stdx::case::eq_ignore_case(source, head) {
            own = true;
        } else {
            others.push(source);
        }
    }
    let others = others.join(", ");

    let where_ = if own && others.is_empty() {
        "того же источника".to_string()
    } else if own {
        format!("того же источника, а также источника {others}")
    } else {
        format!("источника {others}")
    };

    format!(
        "Имя \"{head}\" — и псевдоним источника, и поле {where_}. Платформа отклонит такой \
         запрос: переименуйте источник"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_diagnostic_codes() {
        let diag = SdblDiagnostic::QueryToMissingMetadata {
            table_name: "Test".to_string(),
            range: syntax::MODULE_RANGE,
        };
        assert_eq!(diag.code(), Some(122));

        let diag = SdblDiagnostic::JoinWithVirtualTable {
            table_name: "Test".to_string(),
            virtual_table_type: "СрезПоследних".to_string(),
            range: syntax::MODULE_RANGE,
        };
        assert_eq!(diag.code(), Some(79));
    }

    #[test]
    fn test_diagnostic_messages() {
        let diag = SdblDiagnostic::UnknownField {
            table_name: "Справочник.Валюты".to_string(),
            field_name: "НесуществующееПоле".to_string(),
            available_fields: std::sync::Arc::from([]),
            range: syntax::MODULE_RANGE,
        };
        assert!(diag.message().contains("НесуществующееПоле"));
        assert!(diag.message().contains("Справочник.Валюты"));
    }

    #[test]
    fn register_recorder_message_has_single_spaces() {
        let diag = SdblDiagnostic::RegisterRecorderFieldInQuery {
            attribute: "Контрагент".to_string(),
            range: syntax::MODULE_RANGE,
        };
        assert_eq!(
            diag.message(),
            "В запросе к регистру читается реквизит «Контрагент» документа-регистратора. \
             Регистр должен быть самодостаточен: нужные данные хранятся его измерениями и \
             реквизитами (#std477)"
        );
    }
}
