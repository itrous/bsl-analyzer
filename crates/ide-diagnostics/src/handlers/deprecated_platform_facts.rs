use crate::{AnalysisContext, BodyContext};
use hir::platform_facts::{
    CompatibilityBucket, DeprecationEntry, DisplayKind, ElementKind, LifecycleGroup, Lookup,
};
use hir::DeprecatedKind8312;
use stdx::case::CaseExt;

pub(crate) fn global_function_fact(
    name: &str,
    group: LifecycleGroup,
) -> Option<&'static DeprecationEntry> {
    let entry = hir::platform_facts::deprecated_entry(Lookup::global_method(name))?;
    if entry.element_kind == ElementKind::GlobalMethod
        && entry.display == DisplayKind::Function
        && entry.group == group
    {
        Some(entry)
    } else {
        None
    }
}

pub(crate) fn managed_form_type_fact(name: &str) -> Option<&'static DeprecationEntry> {
    let entry = hir::platform_facts::deprecated_entry(Lookup::type_(name))?;
    if entry.element_kind == ElementKind::Type
        && entry.display == DisplayKind::Type
        && entry.group == LifecycleGroup::ManagedForm
        && entry.compatibility == CompatibilityBucket::CompatibilityMode8_3_14
    {
        Some(entry)
    } else {
        None
    }
}

pub(crate) fn deprecated_method_fact(name: &str) -> Option<&'static DeprecationEntry> {
    let entry = hir::platform_facts::deprecated_entry(Lookup::global_method(name))?;
    if entry.element_kind != ElementKind::GlobalMethod || entry.display != DisplayKind::Method {
        return None;
    }

    match entry.compatibility {
        CompatibilityBucket::CompatibilityMode8_3_10
        | CompatibilityBucket::CompatibilityMode8_3_17 => Some(entry),
        CompatibilityBucket::Any
        | CompatibilityBucket::CompatibilityMode8_3_6
        | CompatibilityBucket::CompatibilityMode8_3_12
        | CompatibilityBucket::CompatibilityMode8_3_14 => None,
    }
}

pub(crate) fn canonical_name_for(
    entry: &DeprecationEntry,
    input_name: &str,
) -> Option<&'static str> {
    let lower = input_name.fold_lower();
    if lower == entry.ru.fold_lower() {
        return Some(entry.ru);
    }
    if !entry.en.is_empty() && lower == entry.en.fold_lower() {
        return Some(entry.en);
    }
    None
}

pub(crate) fn replacement_for_name(
    entry: &DeprecationEntry,
    input_name: &str,
) -> Option<&'static str> {
    let replacement = entry.replacement?;
    let lower = input_name.fold_lower();
    if lower == entry.ru.fold_lower() {
        return Some(replacement.ru);
    }
    if !entry.en.is_empty() && lower == entry.en.fold_lower() {
        return Some(replacement.en);
    }
    None
}

pub(crate) fn is_russian_alias(entry: &DeprecationEntry, input_name: &str) -> bool {
    input_name.fold_lower() == entry.ru.fold_lower()
}

pub(crate) fn applicable_replacement(
    entry: &DeprecationEntry,
    name: &str,
    ctx: &BodyContext,
) -> Option<&'static str> {
    let replacement = replacement_for_name(entry, name)?;
    (ctx.replacement_applicability(replacement) == hir::ReplacementApplicability::Applicable)
        .then_some(replacement)
}

pub(crate) fn global_function_message(
    name: &str,
    entry: &DeprecationEntry,
    replacement: Option<&str>,
) -> Option<String> {
    let deprecated = canonical_name_for(entry, name)?;
    Some(match (is_russian_alias(entry, name), replacement) {
        (true, Some(replacement)) => {
            format!("Используйте \"{}\" вместо устаревшего \"{}\"", replacement, deprecated)
        }
        (false, Some(replacement)) => {
            format!("Use \"{}\" instead of deprecated \"{}\"", replacement, deprecated)
        }
        (true, None) => format!("Устаревший API \"{}\"", deprecated),
        (false, None) => format!("Deprecated API \"{}\"", deprecated),
    })
}

/// Whether `replacement` is spelled `Receiver.Member`, a common module of THIS
/// configuration is named `Receiver`, and that module provably exports no `Member`.
///
/// A library (BSP) replacement's home moves between library releases, so naming a
/// method the module lacks trades a warning for a run-time error ("method not
/// found"). The gate acts only where the replacement names a common module of this
/// configuration: a receiver that is not one — every platform-spelled replacement,
/// chart property paths included — is left alone precisely because its absence
/// cannot be proven. Nor is the name withheld for a spelling without exactly one
/// `.`, for a method that is there, or for `Unread`, a module body that could not
/// be read: absence of data is not evidence of absence.
pub(crate) fn replacement_absent_from_configuration(
    replacement: &str,
    ctx: &AnalysisContext,
) -> bool {
    let Some((receiver, member)) = replacement.split_once('.') else {
        return false;
    };
    if member.contains('.') {
        return false;
    }
    let bodies = ctx.common_module_bodies(receiver);
    if bodies.is_empty() {
        return false;
    }
    let member_name = hir::Name::new(member);
    matches!(
        bodies.search_merged_surface(|file_id| {
            let tree = ctx.symbol_tree_for(hir::ModuleId::new(file_id));
            let method = tree.find_method(&member_name)?;
            method.is_export.then_some(())
        }),
        hir::BodySearch::Absent
    )
}

/// A method of this module named `name` owns a bare call of that spelling, ahead
/// of any platform global. True for the call's current name (the call is not the
/// global) and for the replacement (the renamed call would land on the method).
pub(crate) fn module_owns_bare_call(name: &str, ctx: &BodyContext) -> bool {
    ctx.interface_method_named(&hir::Name::new(name)).is_some()
}

pub(crate) fn deprecated_8312_replacement(name: &str, kind: DeprecatedKind8312) -> &'static str {
    let lower = name.fold_lower();
    hir::platform_facts::deprecated_entries()
        .iter()
        .find(|entry| is_8312_kind(entry, kind) && matches_entry_name(entry, &lower))
        .and_then(|entry| replacement_for_name(entry, name))
        .unwrap_or("")
}

fn is_8312_kind(entry: &DeprecationEntry, kind: DeprecatedKind8312) -> bool {
    if entry.compatibility != CompatibilityBucket::CompatibilityMode8_3_12 {
        return false;
    }

    match kind {
        DeprecatedKind8312::Attribute => {
            entry.element_kind == ElementKind::Attribute && entry.display == DisplayKind::Attribute
        }
        DeprecatedKind8312::Method => {
            entry.element_kind == ElementKind::Method && entry.display == DisplayKind::Method
        }
        DeprecatedKind8312::GlobalMethod => {
            entry.element_kind == ElementKind::GlobalMethod
                && entry.display == DisplayKind::GlobalMethod
        }
        DeprecatedKind8312::EnumName => {
            entry.element_kind == ElementKind::EnumName && entry.display == DisplayKind::EnumName
        }
        DeprecatedKind8312::EnumValue => {
            entry.element_kind == ElementKind::EnumValue && entry.display == DisplayKind::EnumValue
        }
    }
}

fn matches_entry_name(entry: &DeprecationEntry, lower_name: &str) -> bool {
    lower_name == entry.ru.fold_lower()
        || (!entry.en.is_empty() && lower_name == entry.en.fold_lower())
}
