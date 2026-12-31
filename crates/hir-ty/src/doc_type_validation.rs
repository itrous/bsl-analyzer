//! Three-state validation of BSLDoc type names against built-in, platform, and configuration
//! metadata tables.

use bsl_metadata::MdoType;
use bsl_platform::PlatformData;
use bsl_types::kind::MetadataReferenceKind;
use hir_def::path::QualifiedName;
use hir_def::ty::doc_types::{see_reference_target, strip_doc_collection_prefix};
use hir_def::type_ref::TypeRef;
use hir_def::Name;
use stdx::case::CaseExt;
use vfs::FileId;

use crate::db::HirDatabase;
use crate::lower::type_string::{is_arbitrary_type_name, is_identifier_shaped};
use crate::lower::{is_defined_type_prefix, metadata_kind_from_prefix};
use crate::platform_type_name::{
    self, is_known_non_corpus_type_name, is_legacy_platform_type_name, metadata_value_prefix,
    name_eq_ci, MetadataValuePrefix,
};

/// Three-state resolution of a type name written in a BSLDoc comment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocTypeNameResolution {
    /// Confirmed built-in, platform, generic metadata kind, or existing configuration object.
    Resolved,
    /// Confirmed unknown or malformed type name against available platform/configuration data.
    Unresolved,
    /// Required platform help or configuration metadata is absent, so validity is undecided.
    Incomplete,
}

/// Validates a BSLDoc type name against built-in/platform data without configuration metadata
/// (used by single-file providers without a loaded configuration).
pub fn resolve_doc_type_name_without_config(raw_name: &str) -> DocTypeNameResolution {
    resolve_doc_type_name_inner(None, raw_name)
}

/// Validates a BSLDoc type name against built-in, platform, and visible configuration metadata
/// at per-MDO Salsa granularity.
pub fn resolve_doc_type_name(
    db: &dyn HirDatabase,
    file_id: FileId,
    raw_name: &str,
) -> DocTypeNameResolution {
    resolve_doc_type_name_inner(Some((db, file_id)), raw_name)
}

/// Whether a formal BSLDoc line on a module `Перем`/`Var` declares a type (e.g.
/// `Строка - имя пользователя.`, `Число, Неопределено - счетчик.`, `Массив из Строка`,
/// `см. Модуль.Функция`). Unlike `comment_declares_a_type` (which filters inline `SelfAssign`
/// remarks), simple types with prose explanations and case-insensitive spellings are accepted.
pub fn doc_variable_line_declares_type(
    line: &str,
    resolve_type: &dyn Fn(&str) -> DocTypeNameResolution,
    names_a_value: &dyn Fn(&QualifiedName) -> bool,
) -> bool {
    let declaration = split_doc_variable_type_slot(line);
    let mut count = 0usize;
    for raw_part in declaration.split(',') {
        let mut part = strip_single_sentence_dot(raw_part.trim().trim_end_matches(':').trim());
        if part.is_empty() {
            return false;
        }
        while let Some(elem) = strip_doc_collection_prefix(part) {
            part = strip_single_sentence_dot(elem.trim().trim_end_matches(':').trim());
        }
        if let Some(target) = see_reference_target(part) {
            let target = target.strip_suffix("()").unwrap_or(target);
            let segments: Vec<&str> = target.split('.').collect();
            if !segments.iter().all(|s| is_identifier_shaped(s)) {
                return false;
            }
            let path = QualifiedName::from_segments(segments.into_iter().map(Name::new));
            if !names_a_value(&path) {
                return false;
            }
        } else if resolve_type(part) == DocTypeNameResolution::Unresolved {
            return false;
        }
        count += 1;
    }
    count > 0
}

fn split_doc_variable_type_slot(line: &str) -> &str {
    for (idx, ch) in line.char_indices() {
        let is_dash = ch == '-' || hir_def::docs::is_forbidden_dash(ch);
        if !is_dash {
            continue;
        }
        let prev_ws = idx > 0 && line.as_bytes()[idx - 1].is_ascii_whitespace();
        let next_idx = idx + ch.len_utf8();
        let next_ws = next_idx < line.len() && line.as_bytes()[next_idx].is_ascii_whitespace();
        if prev_ws && (next_ws || next_idx == line.len()) {
            return line[..idx].trim_end();
        }
    }
    line.trim()
}

fn strip_single_sentence_dot(s: &str) -> &str {
    match s.strip_suffix('.') {
        Some(stripped) if !stripped.ends_with('.') => stripped.trim_end(),
        _ => s,
    }
}

fn config_ready(ctx: Option<(&dyn HirDatabase, FileId)>) -> Option<(&dyn HirDatabase, FileId)> {
    ctx.filter(|(db, fid)| db.workspace_load_complete() && db.has_config_root(*fid))
}

fn resolve_doc_type_name_inner(
    ctx: Option<(&dyn HirDatabase, FileId)>,
    raw_name: &str,
) -> DocTypeNameResolution {
    let trimmed = strip_single_sentence_dot(raw_name.trim().trim_end_matches(':').trim());
    if trimmed.is_empty() {
        return DocTypeNameResolution::Unresolved;
    }

    if !trimmed.contains('.') {
        return resolve_bare_doc_type(trimmed);
    }

    if trimmed.chars().any(char::is_whitespace) {
        return DocTypeNameResolution::Unresolved;
    }

    let segments: Vec<&str> = trimmed.split('.').collect();
    if !segments.iter().all(|s| is_identifier_shaped(s)) {
        return DocTypeNameResolution::Unresolved;
    }

    match segments.as_slice() {
        [prefix, obj_name] => resolve_two_segment_type(ctx, prefix, obj_name),
        [prefix, obj_name, sub_name] => resolve_three_segment_type(ctx, prefix, obj_name, sub_name),
        _ => DocTypeNameResolution::Unresolved,
    }
}

fn resolve_bare_doc_type(name: &str) -> DocTypeNameResolution {
    if TypeRef::from_bare_name(name).is_some()
        || is_arbitrary_type_name(name)
        || MdoType::from_plural(name).is_some()
        || MetadataReferenceKind::from_plural(name).is_some()
        || metadata_kind_from_prefix(name).is_some()
        || is_doc_builtin_extra(name)
        || PlatformData::instance().get_type(name).is_some()
        || is_known_non_corpus_type_name(name)
        || is_legacy_platform_type_name(name)
    {
        return DocTypeNameResolution::Resolved;
    }

    if !is_identifier_shaped(name) {
        return DocTypeNameResolution::Unresolved;
    }

    if !PlatformData::instance().serves_complete_type_list() {
        return DocTypeNameResolution::Incomplete;
    }

    DocTypeNameResolution::Unresolved
}

fn resolve_two_segment_type(
    ctx: Option<(&dyn HirDatabase, FileId)>,
    prefix: &str,
    obj_name: &str,
) -> DocTypeNameResolution {
    if is_defined_type_prefix(prefix) {
        let Some((db, file_id)) = config_ready(ctx) else {
            return DocTypeNameResolution::Incomplete;
        };
        return if db.resolve_defined_type(file_id, obj_name).is_some() {
            DocTypeNameResolution::Resolved
        } else {
            DocTypeNameResolution::Unresolved
        };
    }

    if name_eq_ci(
        prefix,
        MdoType::CommonModule.russian_name(),
        MdoType::CommonModule.english_name(),
    ) {
        let Some((db, file_id)) = config_ready(ctx) else {
            return DocTypeNameResolution::Incomplete;
        };
        return if db.resolve_common_module(file_id, obj_name).is_some() {
            DocTypeNameResolution::Resolved
        } else {
            DocTypeNameResolution::Unresolved
        };
    }

    if is_xdto_qualified_prefix(prefix) {
        return DocTypeNameResolution::Incomplete;
    }

    let Some(kind) = metadata_value_prefix(prefix, 1) else {
        return DocTypeNameResolution::Unresolved;
    };

    if matches!(
        kind,
        MetadataValuePrefix::Mdo(MdoType::ExternalDataProcessor | MdoType::ExternalReport)
            | MetadataValuePrefix::UnmodelledRegister
    ) {
        return DocTypeNameResolution::Incomplete;
    }

    let Some((db, file_id)) = config_ready(ctx) else {
        return DocTypeNameResolution::Incomplete;
    };

    match kind {
        MetadataValuePrefix::Mdo(mdo_type) => {
            let exists = if mdo_type.is_register() {
                db.resolve_register(file_id, mdo_type, obj_name).is_some()
            } else {
                db.resolve_metadata_object(file_id, mdo_type, obj_name).is_some()
            };
            if exists {
                DocTypeNameResolution::Resolved
            } else {
                DocTypeNameResolution::Unresolved
            }
        }
        MetadataValuePrefix::DocumentJournal => match db.document_journal_exists(file_id, obj_name)
        {
            Some(true) => DocTypeNameResolution::Resolved,
            Some(false) => DocTypeNameResolution::Unresolved,
            None => DocTypeNameResolution::Incomplete,
        },
        MetadataValuePrefix::UnmodelledRegister => DocTypeNameResolution::Incomplete,
    }
}

fn resolve_three_segment_type(
    ctx: Option<(&dyn HirDatabase, FileId)>,
    prefix: &str,
    obj_name: &str,
    sub_name: &str,
) -> DocTypeNameResolution {
    let Some(MetadataValuePrefix::Mdo(mdo_type)) = metadata_value_prefix(prefix, 2) else {
        return DocTypeNameResolution::Unresolved;
    };
    if matches!(mdo_type, MdoType::ExternalDataProcessor | MdoType::ExternalReport) {
        return DocTypeNameResolution::Incomplete;
    }
    let Some((db, file_id)) = config_ready(ctx) else {
        return DocTypeNameResolution::Incomplete;
    };
    let exists = db
        .resolve_metadata_object(file_id, mdo_type, obj_name)
        .is_some_and(|mdo| mdo.find_tabular_section(sub_name).is_some());
    if exists {
        DocTypeNameResolution::Resolved
    } else {
        DocTypeNameResolution::Unresolved
    }
}

fn is_doc_builtin_extra(name: &str) -> bool {
    matches!(
        name.fold_lower().as_str(),
        "фиксированныймассив"
            | "fixedarray"
            | "фиксированноесоответствие"
            | "fixedmap"
            | "фиксированнаяструктура"
            | "fixedstructure"
            | "фиксированнаяколлекция"
            | "fixedcollection"
            | "ключизначение"
            | "keyandvalue"
            | "деревозначений"
            | "valuetree"
            | "уникальныйидентификатор"
            | "uuid"
    ) || platform_type_name::is_tabular_row_name(name)
}

fn is_xdto_qualified_prefix(prefix: &str) -> bool {
    name_eq_ci(prefix, "ПакетXDTO", "XDTOPackage")
        || name_eq_ci(prefix, "ТипОбъектаXDTO", "XDTOObjectType")
        || name_eq_ci(prefix, "ТипЗначенияXDTO", "XDTOValueType")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_builtin_platform_and_rejects_typos() {
        assert_eq!(resolve_doc_type_name_without_config("Строка"), DocTypeNameResolution::Resolved);
        assert_eq!(
            resolve_doc_type_name_without_config("ТаблицаЗначений"),
            DocTypeNameResolution::Resolved
        );
        assert_eq!(
            resolve_doc_type_name_without_config("УправляемаяФорма"),
            DocTypeNameResolution::Resolved
        );
        assert_eq!(
            resolve_doc_type_name_without_config("Произвольный"),
            DocTypeNameResolution::Resolved
        );
        assert_eq!(
            resolve_doc_type_name_without_config("СправочникСсылка"),
            DocTypeNameResolution::Resolved
        );
        assert_eq!(
            resolve_doc_type_name_without_config("СправочникСсылка.Номенклатура"),
            DocTypeNameResolution::Incomplete
        );
        assert_eq!(
            resolve_doc_type_name_without_config("ОпределяемыйТип.Сумма"),
            DocTypeNameResolution::Incomplete
        );
        assert_eq!(
            resolve_doc_type_name_without_config("ДокументТабличнаяЧастьСтрока.Заказ.Товары"),
            DocTypeNameResolution::Incomplete
        );
        assert_eq!(
            resolve_doc_type_name_without_config("НесуществующийПрефикс.Объект"),
            DocTypeNameResolution::Unresolved
        );
        if PlatformData::instance().serves_complete_type_list() {
            assert_eq!(
                resolve_doc_type_name_without_config("СпискоЗначений"),
                DocTypeNameResolution::Unresolved
            );
        }
    }

    #[test]
    fn validates_exact_platform_facets_and_russian_route_point_name() {
        use DocTypeNameResolution::*;
        assert_eq!(
            [
                "ПеречислениеСписок.Статусы",
                "EnumList.Statuses",
                "ПеречислениеВыборка.Статусы",
                "ТочкаМаршрутаБизнесПроцессаСсылка.Заказ",
                "BusinessProcessRoutePointRef.Order",
                "БизнесПроцессТочкаМаршрутаСсылка.Заказ",
                "ВнешнийИсточникДанныхМенеджер.Склад",
                "ВнешнийИсточникДанныхКубыМенеджер.Склад",
                "ВнешнийИсточникДанныхТаблицыМенеджер.Склад",
                "ExternalDataSourceManager.Warehouse",
            ]
            .map(resolve_doc_type_name_without_config),
            [
                Incomplete, Incomplete, Unresolved, Incomplete, Incomplete, Unresolved, Incomplete,
                Incomplete, Incomplete, Incomplete,
            ]
        );
    }
}
