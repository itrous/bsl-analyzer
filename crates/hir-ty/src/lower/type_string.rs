use bsl_platform::{split_type_alternatives, PlatformData};
use bsl_types::builders::Builders;
use bsl_types::intern::TypeKernelDb;
use bsl_types::kind::TypeId;
use hir_def::path::QualifiedName;
use hir_def::ty::doc_types::{see_reference_target, strip_doc_collection_prefix};
use hir_def::type_ref::TypeRef;
use hir_def::Name;
use stdx::case::CaseExt;

use super::builtin_names::bare_name_to_typeid;
use super::{is_defined_type_prefix, metadata_kind_from_prefix, TyLoweringContext};

pub fn segment_is_valid_type(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    TypeRef::from_bare_name(s).is_some()
        || PlatformData::instance().get_type(s).is_some()
        || crate::platform_type_name::is_exact_non_corpus_type_name(s)
}

pub fn is_arbitrary_type_name(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.eq_ignore_ascii_case("Arbitrary") || trimmed.fold_lower() == "произвольный"
}

/// Types named by an ordinary word that a comment is still taken to declare. With nothing but such
/// words before ` - ` the comment is a remark: `Дата - потом исправить` is about the date.
const PLAIN_WORD_TYPES: &[&str] = &[
    "Строка",
    "Число",
    "Дата",
    "Булево",
    "Неопределено",
    "Массив",
    "Структура",
    "Соответствие",
    "String",
    "Number",
    "Date",
    "Boolean",
    "Undefined",
    "Array",
    "Structure",
    "Map",
];

/// Whether the text of a comment beside a value declares the value's type, in the notation of
/// documentation comments: `см. Модуль.Метод`, `СправочникОбъект.Валюты`, `Массив из Строка`,
/// `ТаблицаЗначений - пояснение`. A reference counts when `names_a_value` finds its target.
/// One word counts when it cannot be read as a remark: a type name of several words written
/// together, or one of [`PLAIN_WORD_TYPES`]. So `Отбор` and `Файл` are remarks.
pub fn comment_declares_a_type(
    comment: &str,
    names_a_value: &dyn Fn(&QualifiedName) -> bool,
) -> bool {
    let (declaration, has_remark) = match comment.split_once(" - ") {
        Some((declaration, _)) => (declaration, true),
        None => (comment, false),
    };
    let alternatives: Vec<&str> = declaration
        .split(',')
        .map(str::trim)
        // One full stop ends the comment, an ellipsis breaks a thought off.
        .map(|name| name.strip_suffix('.').unwrap_or(name).trim_end_matches([':', ' ']))
        .collect();
    alternatives.iter().all(|name| names_a_type(name, names_a_value))
        && !(has_remark && alternatives.iter().all(|name| PLAIN_WORD_TYPES.contains(name)))
}

fn names_a_type(mut name: &str, names_a_value: &dyn Fn(&QualifiedName) -> bool) -> bool {
    let mut in_collection = false;
    while let Some(element) = strip_doc_collection_prefix(name) {
        in_collection = true;
        name = element;
    }
    if let Some(target) = see_reference_target(name) {
        let segments: Vec<&str> = target.split('.').collect();
        if !segments.iter().all(|segment| is_identifier_shaped(segment)) {
            return false;
        }
        let path = QualifiedName::from_segments(segments.into_iter().map(Name::new));
        return names_a_value(&path);
    }
    if name.contains('.') {
        let segments: Vec<&str> = name.split('.').collect();
        if !segments.iter().all(|segment| is_identifier_shaped(segment)) {
            return false;
        }
        let (prefix, rest) = (segments[0], segments.len() - 1);
        return crate::platform_type_name::is_metadata_value_type(prefix, rest)
            || rest == 1
                && (metadata_kind_from_prefix(prefix).is_some() || is_defined_type_prefix(prefix));
    }
    if in_collection {
        // Behind `Массив из` a type name of one ordinary word is no longer a remark.
        is_known_type_name(name)
    } else {
        PLAIN_WORD_TYPES.contains(&name) || is_compound_word(name) && is_known_type_name(name)
    }
}

fn is_known_type_name(name: &str) -> bool {
    is_identifier_shaped(name)
        && (TypeRef::from_bare_name(name).is_some()
            || metadata_kind_from_prefix(name).is_some()
            || PlatformData::instance().get_type(name).is_some()
            || crate::platform_type_name::is_known_non_corpus_type_name(name))
}

/// `ТаблицаЗначений`, `HTTPЗапрос`: several words written together, each from a capital letter.
fn is_compound_word(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(char::is_uppercase)
        && chars.clone().any(char::is_uppercase)
        && chars.any(char::is_lowercase)
}

pub fn lower_param_type_string_typeid(db: &dyn TypeKernelDb, raw: &str) -> TypeId {
    let segments = split_type_alternatives(raw);
    if segments.is_empty() {
        return db.unknown();
    }
    if segments.iter().any(|s| is_arbitrary_type_name(s)) {
        return db.any();
    }
    if segments.len() == 1 {
        let builtin = bare_name_to_typeid(db, segments[0]);
        return if builtin != db.unknown() {
            builtin
        } else if crate::platform_type_name::is_tabular_row_name(segments[0]) {
            // A metadata row placeholder does not name one concrete nominal type.
            db.unknown()
        } else if let Some(platform) = PlatformData::instance().get_type(segments[0]) {
            db.platform_object(platform.name.to_string())
        } else {
            db.unknown()
        };
    }
    if segments.iter().all(|s| segment_is_valid_type(s)) {
        db.union(segments.iter().map(|s| lower_platform_type_name_typeid(db, s)).collect())
    } else {
        db.unknown()
    }
}

pub fn lower_return_type_string_typeid(db: &dyn TypeKernelDb, raw: &str) -> TypeId {
    let segments = split_type_alternatives(raw);
    if segments.is_empty() {
        return db.unknown();
    }
    // A documented «Произвольный» is a contract, not missing information:
    // it lowers to the sticky Any so signature enrichment never replaces it
    // with a body-inferred type.
    if segments.iter().any(|s| is_arbitrary_type_name(s)) {
        return db.any();
    }
    if segments.iter().all(|s| segment_is_valid_type(s)) {
        db.union(segments.iter().map(|s| lower_platform_type_name_typeid(db, s)).collect())
    } else {
        lower_platform_type_name_typeid(db, raw)
    }
}

pub fn lower_platform_type_name_typeid(db: &dyn TypeKernelDb, name: &str) -> TypeId {
    if is_arbitrary_type_name(name) {
        return db.any();
    }
    let id = bare_name_to_typeid(db, name);
    if id != db.unknown() {
        return id;
    }
    // A PlatformObject participates in nominal comparisons, so its name must be
    // a real type: doc comments and platform dumps put free prose in the type
    // position, and a prose-named phantom later contradicts the genuinely
    // inferred type in every comparison. Identifier shape keeps the common case
    // independent of registry seeding; the registry lookup admits legitimate
    // space-bearing platform names («Виртуальный каталог», «Внешний модуль»);
    // the tabular-row phrase is allowlisted separately because the row rewrite
    // in method lookup and the subtype bridge key on it while the registry does
    // not list it as a type.
    //
    // This raw-string path carries platform-corpus names and the internal
    // standard-attribute generics (`Ссылка`/SelfRef and friends), not the user
    // doc-comment typos the bare-name lowering gate degrades, so it deliberately
    // keeps the identifier-shape fallback rather than the corpus-only gate.
    if is_type_name_shaped(name)
        || crate::platform_type_name::is_tabular_row_name(name)
        || PlatformData::instance().get_type(name).is_some()
    {
        db.platform_object(name.to_string())
    } else {
        db.unknown()
    }
}

/// Имя конструируемого типа, пришедшее строковым значением: `Новый("X")`,
/// `Новый(Тип("X"))`.
///
/// В отличие от [`lower_platform_type_name_typeid`] здесь нет запасного варианта
/// «похоже на идентификатор → номинальный фантом». Имя, написанное синтаксисом
/// (`Новый X`), — утверждение автора о типе; имя, пришедшее значением, — лишь
/// гипотеза, и её цена асимметрична: в позиции аргумента `Unknown` даёт
/// неопределённость и молчание, а любой конкретный тип — несовместимость и
/// `TypeMismatch`, поскольку `PlatformObject` сравнивается номинально. Поэтому
/// нераспознанное имя остаётся `Unknown`, а не поднимается до фантома.
pub fn lower_constructed_type_name_typeid(db: &dyn TypeKernelDb, raw: &str) -> TypeId {
    let mut segments = raw.trim().split('.');
    let first = segments.next().unwrap_or_default();
    let second = segments.next();
    // Больше двух сегментов — не имя типа: так записывают идентификатор внешней
    // компоненты (`Новый("AddIn.CLON.DbControl")`), которого в корпусе нет.
    if segments.next().is_some() {
        return db.unknown();
    }

    match second {
        None if names_a_real_type(first) => {
            TyLoweringContext::new().lower_bare_name_id(db, &Name::new(first))
        }
        None => db.unknown(),
        // Обычный `QualifiedName` собирает парсер, и сегменты в нём уже
        // идентификаторы; строковый вход этот инвариант обходит, поэтому имя
        // объекта проверяется здесь. Без проверки `"СправочникСсылка."` дал бы
        // ссылку с пустым именем — номинальный тип, не совпадающий ни с чем.
        Some(object) if is_identifier_shaped(first) && is_identifier_shaped(object) => {
            TyLoweringContext::new().lower_qualified_id(
                db,
                &QualifiedName::from_segments([Name::new(first), Name::new(object)]),
            )
        }
        Some(_) => db.unknown(),
    }
}

/// Имя, за которым стоит настоящий тип: корпус, встроенные `TypeRef` и точно
/// поименованные типы, которых в корпусе нет (`УправляемаяФорма`, элементы формы,
/// строка табличной части). Без последних `Новый("УправляемаяФорма")` давал бы
/// `Unknown` там, где `Новый УправляемаяФорма` даёт номинальный тип.
///
/// Именно точная половина, а не `is_known_non_corpus_type_name` целиком: тот
/// вдобавок угадывает семейства по префиксу и суффиксу, и `"НесуществующийDOM"`
/// прошёл бы как настоящий тип — ровно тот фантом, ради отсечения которого гейт
/// и стоит.
fn names_a_real_type(name: &str) -> bool {
    segment_is_valid_type(name)
}

/// Форма идентификатора BSL — `[_\p{L}][_\p{L}0-9]*`. Цифры именно ASCII:
/// `is_alphanumeric` пропустил бы `Товар٢`, которое лексер идентификатором не
/// считает, и строка снова стала бы номинальным типом ни с чем не совпадающим.
pub(crate) fn is_identifier_shaped(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    is_identifier_start(first) && chars.all(|c| is_identifier_start(c) || c.is_ascii_digit())
}

fn is_identifier_start(c: char) -> bool {
    c == '_' || lexer::is_identifier_letter(c)
}

fn is_type_name_shaped(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_alphabetic() || first == '_')
        && chars.all(|c| c.is_alphanumeric() || c == '_' || c == '.')
}

#[cfg(test)]
mod tests {
    use super::*;
    use bsl_types::testing::InMemoryDb;

    #[test]
    fn type_string_typeid_covers_core_branches() {
        let db = InMemoryDb::new();
        assert_eq!(lower_param_type_string_typeid(&db, ""), db.unknown());
        assert_eq!(lower_param_type_string_typeid(&db, "Произвольный"), db.any());
        assert_eq!(lower_param_type_string_typeid(&db, "Число"), db.number(None, None));
        assert_eq!(lower_param_type_string_typeid(&db, "Строка табличной части"), db.unknown());
        assert_eq!(
            lower_param_type_string_typeid(&db, "Число, Строка"),
            db.union(vec![db.number(None, None), db.string(None, false)])
        );
        assert_eq!(lower_return_type_string_typeid(&db, "Ссылка на объект, либо"), db.unknown());
        assert_eq!(
            lower_platform_type_name_typeid(&db, "Запрос"),
            db.platform_object("Запрос".to_string())
        );
    }

    #[test]
    fn a_comment_declares_a_type_in_the_notation_of_documentation() {
        let declares = |comment| {
            comment_declares_a_type(comment, &|target| {
                target.last().as_str().fold_lower() == "новаятаблица"
            })
        };
        for comment in [
            "см. УправлениеДоступом.НоваяТаблица",
            "См. НоваяТаблица",
            "см.НоваяТаблица",
            "see CommonModule.НоваяТаблица.",
            "СправочникОбъект",
            "СправочникСсылка.Валюты - основная валюта",
            "СправочникТабличнаяЧастьСтрока.Валюты.Состав",
            "УдалениеОбъекта",
            "Массив из СправочникСсылка.Валюты",
            "Массив из см. НоваяТаблица",
            "Соответствие из КлючИЗначение",
            "Строка, Число",
            "Строка.",
            "Structure",
        ] {
            assert!(declares(comment), "{comment}");
        }
        for comment in [
            "",
            ".",
            "см.",
            "оставить",
            "Установка модифицированности.",
            "АПК:142",
            "Строка, оставить",
            "Строка - удалить",
            "Отбор",
            "дата",
            "Таблица.Поле",
            "СправочникСсылка.Валюты.Код",
            "Соответствие из старой версии",
            "см. ниже",
            "See below",
            "Массив из см. ДругаяТаблица",
            "Массив из см. НесуществующийXML",
            "ОбъектМетаданных не изменять",
            "Расширение Формы пока не трогать",
            "Проверить FormExtension",
            "ОбъектМетаданных...",
            "СправочникСсылка.Валюты...",
            "СправочникСсылка..Валюты",
            "ДокументТабличнаяЧастьСтрока.Заказ..Товары",
            "Массив из СправочникСсылка.Валюты...",
            "Массив из задачи",
            "Массив из роли",
            "Массив из Расширение формы старой",
            "РегистрыСведений",
            "DataProcessors",
            "РегламентныеЗадания",
            "Дата; Строка",
            "Строка;",
            ", Строка",
            "Строка, ",
            "см. ...НоваяТаблица",
            "Массив из см. .НоваяТаблица",
            "СправочникСсылка.Валюты\u{2160}",
        ] {
            assert!(!declares(comment), "{comment}");
        }
    }

    #[test]
    fn deeply_nested_collection_comment_does_not_overflow_stack() {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let ru = "Массив из ".repeat(100_000) + "Строка";
                assert!(comment_declares_a_type(&ru, &|_| false));
                let en = "Array of ".repeat(100_000) + "String";
                assert!(comment_declares_a_type(&en, &|_| false));
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn constructed_name_keeps_recognised_platform_types() {
        let db = InMemoryDb::new();
        assert_eq!(lower_constructed_type_name_typeid(&db, "Массив"), db.array(None));
        assert_eq!(lower_constructed_type_name_typeid(&db, "Число"), db.number(None, None));
        assert_eq!(lower_constructed_type_name_typeid(&db, "  Массив  "), db.array(None));
    }

    #[test]
    fn constructed_name_degrades_unrecognised_to_unknown() {
        let db = InMemoryDb::new();
        // Имя из значения — гипотеза: номинальный фантом здесь дал бы только
        // ложный `TypeMismatch`, поэтому нераспознанное остаётся Unknown.
        assert_eq!(
            lower_constructed_type_name_typeid(&db, "ЗаведомоНесуществующийТип"),
            db.unknown()
        );
        assert_eq!(lower_constructed_type_name_typeid(&db, ""), db.unknown());
        assert_eq!(lower_constructed_type_name_typeid(&db, "   "), db.unknown());
    }

    #[test]
    fn constructed_name_rejects_external_component_ids() {
        let db = InMemoryDb::new();
        // `Новый("AddIn.CLON.DbControl")` создаёт объект внешней компоненты:
        // строка — идентификатор компоненты, а не имя типа.
        assert_eq!(lower_constructed_type_name_typeid(&db, "AddIn.CLON.DbControl"), db.unknown());
        assert_eq!(lower_constructed_type_name_typeid(&db, "Addin.ЭДОNative.CryptS"), db.unknown());
        assert_eq!(lower_constructed_type_name_typeid(&db, "AddIn.Компонента"), db.unknown());
    }

    #[test]
    fn constructed_name_rejects_malformed_qualified_segments() {
        let db = InMemoryDb::new();
        // Пустое или неидентификаторное имя объекта дало бы ссылку, не совпадающую
        // ни с одним настоящим объектом, — то есть только ложный `TypeMismatch`.
        for raw in [
            "СправочникСсылка.",
            "СправочникСсылка. Товары",
            "СправочникСсылка.Това ры",
            ".Товары",
            ".",
            "СправочникСсылка.2Товары",
            // Арабо-индийская двойка: `is_alphanumeric` её принимает, лексер BSL — нет.
            "СправочникСсылка.Товар\u{0662}",
        ] {
            assert_eq!(
                lower_constructed_type_name_typeid(&db, raw),
                db.unknown(),
                "{raw:?} is not a well-formed qualified type name"
            );
        }
    }

    #[test]
    fn constructed_name_lowers_qualified_metadata_names() {
        let db = InMemoryDb::new();
        // Квалифицированное имя выразимо только строковой формой: синтаксис
        // `Новый X` принимает ровно один сегмент.
        assert!(matches!(
            db.lookup_type(lower_constructed_type_name_typeid(&db, "СправочникСсылка.Товары")),
            bsl_types::kind::TypeKind::MetadataRef(_)
        ));
        assert!(matches!(
            db.lookup_type(lower_constructed_type_name_typeid(
                &db,
                "РегистрСведенийКлючЗаписи.ЦеныНоменклатуры"
            )),
            bsl_types::kind::TypeKind::MetadataRef(_)
        ));
    }

    /// Контроль: тот же вопрос для квалифицированного пути, которым пользуются аннотации.

    #[test]
    fn split_handles_comma_semicolon_and_trailing_garbage() {
        assert_eq!(split_type_alternatives("Число"), vec!["Число"]);
        assert_eq!(split_type_alternatives("Число, Строка"), vec!["Число", "Строка"]);
        assert_eq!(split_type_alternatives("Форма ; Элемент"), vec!["Форма", "Элемент"]);
        assert_eq!(split_type_alternatives("Метаданные, Массив ;"), vec!["Метаданные", "Массив"],);
        assert!(split_type_alternatives(", ,").is_empty());
        assert!(split_type_alternatives("").is_empty());
    }

    #[test]
    fn lower_param_single_primitive() {
        let db = InMemoryDb::new();
        assert_eq!(lower_param_type_string_typeid(&db, "Число"), db.number(None, None));
        assert_eq!(lower_param_type_string_typeid(&db, "Number"), db.number(None, None));
    }

    #[test]
    fn lower_param_single_unknown_stays_unknown_for_gradual_typing() {
        let db = InMemoryDb::new();
        assert_eq!(lower_param_type_string_typeid(&db, "Строка табличной части"), db.unknown());
        assert_eq!(lower_param_type_string_typeid(&db, "НеизвестныйТип"), db.unknown());
    }

    #[test]
    fn lower_param_preserves_registered_nominal_type() {
        let db = InMemoryDb::new();
        let expected = db.platform_object("РежимТранзакцииЗаписиЖурналаРегистрации".to_owned());
        assert_eq!(
            lower_param_type_string_typeid(&db, "РежимТранзакцииЗаписиЖурналаРегистрации"),
            expected
        );
        assert_eq!(lower_param_type_string_typeid(&db, "EventLogEntryTransactionMode"), expected);
    }

    #[test]
    fn lower_param_arbitrary_collapses_to_any() {
        let db = InMemoryDb::new();
        assert_eq!(lower_param_type_string_typeid(&db, "Произвольный"), db.any());
        assert_eq!(lower_param_type_string_typeid(&db, "Произвольный, Неопределено"), db.any());
        assert_eq!(lower_param_type_string_typeid(&db, "Arbitrary, Undefined"), db.any());
    }

    #[test]
    fn lower_param_multi_with_invalid_segment_collapses() {
        let db = InMemoryDb::new();
        assert_eq!(lower_param_type_string_typeid(&db, "Ссылка на объект, либо"), db.unknown());
    }

    #[test]
    fn lower_param_multi_all_valid_lowers_to_union() {
        let db = InMemoryDb::new();
        assert_eq!(
            lower_param_type_string_typeid(&db, "Число, Строка"),
            db.union(vec![db.number(None, None), db.string(None, false)])
        );
    }

    #[test]
    fn lower_param_semicolon_separator_activates_union() {
        let db = InMemoryDb::new();
        assert_eq!(
            lower_param_type_string_typeid(&db, "Число; Строка"),
            db.union(vec![db.number(None, None), db.string(None, false)])
        );
    }

    #[test]
    fn lower_param_mixed_comma_semicolon_with_trailing_garbage() {
        let db = InMemoryDb::new();
        assert_eq!(
            lower_param_type_string_typeid(&db, "Число, Строка, Булево ;"),
            db.union(vec![db.number(None, None), db.string(None, false), db.boolean()])
        );
    }

    #[test]
    fn lower_return_single_unrecognised_lifts_to_platform_object() {
        let db = InMemoryDb::new();
        assert_eq!(
            lower_return_type_string_typeid(&db, "Запрос"),
            db.platform_object("Запрос".to_string())
        );
    }

    #[test]
    fn lower_return_multi_invalid_collapses_to_unknown() {
        let db = InMemoryDb::new();
        assert_eq!(lower_return_type_string_typeid(&db, "Ссылка на объект, либо"), db.unknown());
    }

    #[test]
    fn lower_return_mixed_separator_with_prose_segment_collapses_to_unknown() {
        let raw = "ТабличныйДокумент, ТекстовыйДокумент; другой объект";
        let db = InMemoryDb::new();
        assert_eq!(lower_return_type_string_typeid(&db, raw), db.unknown());
    }

    #[test]
    fn lower_param_mixed_separator_with_prose_segment_collapses() {
        let raw = "ТабличныйДокумент, ТекстовыйДокумент; другой объект";
        let db = InMemoryDb::new();
        assert_eq!(lower_param_type_string_typeid(&db, raw), db.unknown());
    }

    #[test]
    fn lower_return_multi_all_valid_lowers_to_union() {
        let db = InMemoryDb::new();
        assert_eq!(
            lower_return_type_string_typeid(&db, "Булево, Неопределено"),
            db.union(vec![db.boolean(), db.undefined()])
        );
    }

    #[test]
    fn lower_return_arbitrary_collapses_to_any() {
        let db = InMemoryDb::new();
        assert_eq!(lower_return_type_string_typeid(&db, "Произвольный, Неопределено"), db.any());
        assert_eq!(
            lower_return_type_string_typeid(&db, "  Произвольный  ,  Неопределено"),
            db.any()
        );
    }

    #[test]
    fn lower_platform_type_name_arbitrary_to_any() {
        let db = InMemoryDb::new();
        assert_eq!(lower_platform_type_name_typeid(&db, "Произвольный"), db.any());
        assert_eq!(lower_platform_type_name_typeid(&db, "Arbitrary"), db.any());
    }

    #[test]
    fn lower_platform_type_name_unknown_lifts_to_platform_object() {
        let db = InMemoryDb::new();
        assert_eq!(
            lower_platform_type_name_typeid(&db, "Запрос"),
            db.platform_object("Запрос".to_string())
        );
    }

    #[test]
    fn lower_platform_type_name_prose_collapses_to_unknown() {
        let db = InMemoryDb::new();
        assert_eq!(
            lower_platform_type_name_typeid(&db, "имя редактируемого регистра"),
            db.unknown()
        );
        assert_eq!(
            lower_platform_type_name_typeid(&db, "Справочник1 (Необязательный)"),
            db.unknown()
        );
        assert_eq!(
            lower_platform_type_name_typeid(&db, "Форма клиентского приложения"),
            db.unknown()
        );
    }

    #[test]
    fn lower_platform_type_name_spaced_registry_name_survives() {
        let data = PlatformData::instance();
        if data.get_type("Виртуальный каталог").is_none() {
            return;
        }
        let db = InMemoryDb::new();
        assert_eq!(
            lower_platform_type_name_typeid(&db, "Виртуальный каталог"),
            db.platform_object("Виртуальный каталог".to_string()),
            "a space-bearing name listed in the platform registry must stay representable"
        );
    }

    #[test]
    fn lower_platform_type_name_primitive_returns_canonical() {
        let db = InMemoryDb::new();
        assert_eq!(lower_platform_type_name_typeid(&db, "Число"), db.number(None, None));
    }

    #[test]
    fn semicolon_separator_activation_audit() {
        let data = PlatformData::instance();
        if data.all_types().is_empty() {
            return;
        }

        let mut total = 0_usize;
        let mut non_unknown = 0_usize;
        for ty in data.all_types() {
            for method in data.get_type_methods(&ty.name) {
                for param in &method.parameters {
                    if let Some(pt) = &param.param_type {
                        if pt.contains(';') {
                            total += 1;
                            let db = InMemoryDb::new();
                            if lower_param_type_string_typeid(&db, pt) != db.unknown() {
                                non_unknown += 1;
                            }
                        }
                    }
                }
                if let Some(ret) = &method.return_type {
                    if ret.contains(';') {
                        total += 1;
                        let db = InMemoryDb::new();
                        if lower_return_type_string_typeid(&db, ret) != db.unknown() {
                            non_unknown += 1;
                        }
                    }
                }
            }
        }

        // Runtime HBK corpora contain `;`-separated type strings (e.g. prose lists);
        // verify the splitter directly even when the bundled EDT facts use clean `, ` lists.
        let direct_db = InMemoryDb::new();
        assert_ne!(
            lower_return_type_string_typeid(&direct_db, "ТабличныйДокумент; ТекстовыйДокумент"),
            direct_db.unknown(),
            "Expected `;`-separated HBK return type string to lower to non-Unknown",
        );

        if total > 0 {
            assert!(
                non_unknown > 0,
                "Expected `;`-activation to lower at least one entry to non-Unknown — got {non_unknown}/{total}",
            );
        }
    }
}
