//! Structural parsing of a Designer-dump module path.
//!
//! Both the workspace module index and the per-file metadata builder need to
//! read a collection and an object name out of a path, and both used to do it
//! with their own scan. Every scan variant broke on a different shape, so the
//! structure lives here once — and so does the question of which spellings name
//! a collection ([`collection_directory`]). Two tables for one question drifted
//! apart in practice: one layer gave a module its metadata while the other left
//! it out of the index.
//!
//! # The shape
//!
//! ```text
//! <any prefix>/<Collection>/<ObjectName>[/Ext]/<ModuleFile>.bsl
//! ```
//!
//! # Invariants
//!
//! 1. The object name is the segment immediately preceding the service tail;
//!    the collection is the segment immediately preceding the object name.
//! 2. Segments to the LEFT of the collection never take part. An ancestor
//!    directory named like a collection — a Windows profile's `Documents`, a
//!    checkout under `Catalogs/` — must not be mistaken for one.
//! 3. The object name may equal a COLLECTION name: `Catalogs/Constants/…` is
//!    the catalog `Constants`, not the constant collection.
//! 4. A segment named `Ext` is ALWAYS the service level, never an object name.
//!    This is a declared limitation, not an oversight: without it the path is
//!    genuinely ambiguous, because
//!    `…/Documents/Catalogs/Ext/ManagerModule.bsl` reads equally well as the
//!    document `Catalogs` under a service level and as the catalog `Ext` with
//!    none. Objects are not named `Ext` in practice — the service directory
//!    would collide with them in the dump itself — so the service reading wins
//!    and the shape stays decidable.
//! 5. The presence of the service level therefore decides which distance
//!    applies. Deciding instead by which segment merely LOOKS like a collection
//!    is what let an ancestor directory take the type.
//! 6. Form modules are NOT this shape (`…/Forms/<Form>/Ext/Form/Module.bsl`);
//!    they carry their own parser and must be matched before this one.

use crate::MdoType;
use bsl_conventions::{conventional_of, ConventionalName as Conv};
use stdx::case::CaseExt;

/// The metadata collection a dump DIRECTORY names, or `None`.
///
/// A directory name is not a name written in code, and the difference is the whole
/// reason this function exists apart from [`MdoType::from_plural`]:
///
/// * `Отчёты` and `Отчеты` are the same directory of the same dump — the exporter
///   that wrote one could have written the other — while the two spellings in BSL
///   source are two different identifiers, only one of which resolves.
/// * A filesystem may hand back `ё` decomposed (`е` + U+0308); HFS+ does. The same
///   directory must still be recognised.
///
/// What this must NOT do is fold `ё` blindly: `РегистрыСвёдений` is a misspelling,
/// not a variant, and accepting it would attach a real register's metadata to a
/// stray file. Only the words that genuinely carry `ё` have a second spelling, and
/// they are listed below.
pub fn collection_directory(segment: &str) -> Option<MdoType> {
    /// Legitimate `ё` spellings and their `е` counterparts. `счетов` is absent on
    /// purpose: «счёт» loses its `ё` in the genitive plural, so `ПланыСчётов` is a
    /// misspelling the way `РегистрыСвёдений` is.
    const YO_SPELLINGS: &[(&str, &str)] = &[
        ("отчёты", "отчеты"),
        ("регистрырасчёта", "регистрырасчета"),
        ("планывидоврасчёта", "планывидоврасчета"),
    ];

    let folded = stdx::unicode::normalize_nfc(segment).fold_lower();
    let canonical = YO_SPELLINGS
        .iter()
        .find(|(yo, _)| *yo == folded)
        .map_or(folded.as_str(), |(_, plain)| *plain);

    MdoType::from_plural(canonical)
}

/// Sub-collection directory names for calculation-register recalculations
/// (recognized as collection directories alongside top-level `mdo_collections::ALL`).
pub(crate) const RECALCULATION_DIR_NAMES: &[&str] =
    &["Recalculations", "Перерасчеты", "Перерасчёты"];

/// Canonical English directory name for any known 1C metadata collection directory
/// (including collections without an `MdoType`, such as `DocumentJournals` and `FilterCriteria`).
pub fn canonical_collection_dir(segment: &str) -> Option<&'static str> {
    let nfc = stdx::unicode::normalize_nfc(segment);
    if let Some(en) = crate::source_layout::english_collection_for_alias(&nfc) {
        return Some(en);
    }
    let folded = nfc.fold_lower();
    if RECALCULATION_DIR_NAMES.iter().any(|&name| stdx::case::eq_ignore_case(name, &folded)) {
        return Some("Recalculations");
    }
    match folded.as_str() {
        "commonmodules" | "общиемодули" => Some("CommonModules"),
        "queues" | "очереди" => Some("Queues"),
        "palettecolors" | "цветапалитры" => Some("PaletteColors"),
        "sequences" | "последовательности" => Some("Sequences"),
        _ => None,
    }
}

/// Whether `segment` names any known 1C metadata collection directory (including
/// collections that have no dedicated `MdoType` yet, such as `DocumentJournals`,
/// `FilterCriteria`, `SettingsStorages`, `Sequences`, `Recalculations`).
pub fn is_known_collection_dir(segment: &str) -> bool {
    canonical_collection_dir(segment).is_some()
}

/// Whether a normalized (`/`-separated) path is the manager module of a settings storage.
/// The collection has no `MdoType`, so the module's metadata cannot name its owner and the
/// path is the only evidence.
pub fn is_settings_storage_manager_module(normalized_path: &str) -> bool {
    split_module_path_with_edt_ext(normalized_path, |segment| {
        crate::source_layout::english_collection_for_alias(segment) == Some("SettingsStorages")
    })
    .is_some_and(|split| {
        !matches!(split.object_name, "" | "." | "..")
            && conventional_of(split.module_file) == Some(Conv::ManagerModule)
    })
}

/// A parsed form module path (Designer `…/Ext/Form/Module.bsl` or EDT `…/Module.bsl`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormModulePath<'a> {
    Common { form_name: &'a str, is_edt: bool },
    Object { collection: &'a str, object_name: &'a str, form_name: &'a str, is_edt: bool },
}

/// Whether `path` lies inside an EDT historical CFE form snapshot directory
/// (`.../<Collection>/<Obj>/Forms/<Form>/BaseForm/...` or
/// `.../CommonForms/<Form>/BaseForm/...`, including Russian `Формы`/`ОбщиеФормы`).
/// Returns `false` for a legitimate form whose own name is `BaseForm` — including
/// when its owning object happens to be named `Forms` or `CommonForms`
/// (`.../Catalogs/Forms/Forms/BaseForm/Module.bsl`).
pub fn is_edt_base_form_path(path: &std::path::Path) -> bool {
    let normalized = path.to_string_lossy().replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').collect();
    let n = parts.len();
    if n < 4 {
        return false;
    }
    let is_owner_collection_at = |idx: usize| -> bool {
        if is_known_collection_dir(parts[idx]) {
            return true;
        }
        let lower = parts[idx].fold_lower();
        if matches!(lower.as_str(), "tables" | "таблицы" | "cubes" | "кубы") {
            return idx >= 2 && is_external_data_sources_dir(parts[idx - 2]);
        }
        if matches!(lower.as_str(), "dimensiontables" | "таблицыизмерений") {
            return idx >= 4
                && is_cubes_dir(parts[idx - 2])
                && is_external_data_sources_dir(parts[idx - 4]);
        }
        false
    };
    // BaseForm is a snapshot directory directly inside `<FormName>/BaseForm/<file>`
    // (or `<FormName>/BaseForm/Help/<lang>.html`). Anchor to the tail so ancestor
    // checkout directories never hijack inner collections (Invariant 2).
    //
    // Mirroring Invariant 4 (right-anchored disambiguation for path-only callers without a
    // root): when a tail is genuinely ambiguous between a legitimate object/common-module
    // path (`Catalogs/Forms/Forms/BaseForm/Module.bsl`, `CommonModules/BaseForm/Module.bsl`)
    // and a snapshot whose own form/owner name collides with `Forms` or a substrate-listed
    // collection, the active module reading wins so `file_role` agrees with
    // `parse_module_path` and `parse_form_module_path`.
    let tail_candidates =
        [n.checked_sub(2), (n >= 5 && parts[n - 2].eq_ignore_ascii_case("Help")).then_some(n - 3)];
    tail_candidates.into_iter().flatten().any(|i| {
        if i < 2 || conventional_of(parts[i]) != Some(Conv::BaseForm) {
            return false;
        }
        // `<OwnerCollection>/<Obj>/Forms/BaseForm/<leaf>` is a legitimate form named
        // `BaseForm` (including when `<Obj>` itself is `Forms` or `CommonForms`, even if an
        // ancestor checkout directory above `<OwnerCollection>` is also named like a collection).
        if is_forms_dir(parts[i - 1]) && i >= 3 && is_owner_collection_at(i - 3) {
            return false;
        }
        if is_forms_dir(parts[i - 2]) {
            return (i >= 4 && is_owner_collection_at(i - 4)) || i == 2;
        }
        if is_common_forms_dir(parts[i - 2]) {
            // A root checkout directory named `CommonForms` holding an actual `CommonForms/BaseForm/...`
            // form must keep the active form reading so `file_role` agrees with `parse_form_module_path`.
            if is_common_forms_dir(parts[i - 1]) {
                return false;
            }
            // Only actual EDT form snapshot files (`Help/*`, `Module.bsl`, `Form.form`,
            // `Form.oform`, `Form.json`, `Form.bin`) belong in `BaseForm/`. Non-form module
            // files (`CommandModule.bsl`, `ObjectModule.bsl`, etc.) or `Module.bsl` under
            // substrate-listed collections (`CommonModules`, `HTTPServices`, `WebServices`,
            // `IntegrationServices`) belong to active metadata objects named `BaseForm`.
            let is_form_snapshot_leaf = (i + 3 == n && parts[n - 2].eq_ignore_ascii_case("Help"))
                || (i + 2 == n
                    && matches!(
                        conventional_of(parts[n - 1]),
                        Some(
                            Conv::Module
                                | Conv::FormForm
                                | Conv::FormOform
                                | Conv::FormJson
                                | Conv::FormBin
                        )
                    ));
            if !is_form_snapshot_leaf {
                return false;
            }
            let is_substrate_module = i + 2 == n
                && conventional_of(parts[n - 1]) == Some(Conv::Module)
                && is_substrate_listed_dir(parts[i - 1]);
            return !is_substrate_module;
        }
        false
    })
}

/// Parse a normalized (`/`-separated) managed/ordinary form module path in either
/// Designer (`…/Ext/Form/Module.bsl`) or EDT (`CommonForms/F/Module.bsl`,
/// `<Collection>/<Obj>/Forms/F/Module.bsl`) layout.
///
/// EDT recognition requires the full structural shape (`CommonForms` or a known
/// collection before `<Obj>/Forms/<F>/Module.bsl`) and rejects `BaseForm` paths.
pub fn parse_form_module_path<'a>(normalized_path: &'a str) -> Option<FormModulePath<'a>> {
    let parts: Vec<&str> = normalized_path.split('/').collect();
    let n = parts.len();
    if n < 3 || conventional_of(parts[n - 1]) != Some(Conv::Module) {
        return None;
    }

    // Designer layout: …/<Container>/<Form>/Ext/Form/Module.bsl
    if n >= 5
        && conventional_of(parts[n - 2]) == Some(Conv::Form)
        && conventional_of(parts[n - 3]) == Some(Conv::Ext)
    {
        let form_name = parts[n - 4];
        let container = parts[n - 5];
        if is_common_forms_dir(container) {
            return Some(FormModulePath::Common { form_name, is_edt: false });
        }
        if conventional_of(container) == Some(Conv::Forms) && n >= 7 {
            let object_name = parts[n - 6];
            let collection = parts[n - 7];
            return Some(FormModulePath::Object {
                collection,
                object_name,
                form_name,
                is_edt: false,
            });
        }
        return None;
    }

    // EDT Object Form: …/<KnownCollection>/<Obj>/Forms/<Form>/Module.bsl (or Russian Формы).
    // Checked before the `is_designer_module_service_tail` guard because an object itself may
    // be named `CommonModules` (e.g. `Catalogs/CommonModules/Forms/Ext/Module.bsl`), where
    // `parts[n - 5]` (`Catalogs`) proves the 5-segment EDT object-form structure.
    if n >= 5 && is_forms_dir(parts[n - 3]) {
        let form_name = parts[n - 2];
        let object_name = parts[n - 4];
        let collection = parts[n - 5];
        if is_known_collection_dir(collection) {
            return Some(FormModulePath::Object {
                collection,
                object_name,
                form_name,
                is_edt: true,
            });
        }
    }

    // Designer `CommonModules/CommonForms/Ext/Module.bsl` (or HTTPServices/WebServices/
    // IntegrationServices) has `Ext` as its service dir, NOT as an EDT CommonForm name.
    // All other `CommonForms/Ext/Module.bsl` paths are unambiguous EDT common forms named `Ext`.
    let is_designer_module_service_tail = conventional_of(parts[n - 2]) == Some(Conv::Ext)
        && n >= 4
        && is_substrate_listed_dir(parts[n - 4]);

    // EDT CommonForm: …/CommonForms/<Form>/Module.bsl
    if !is_designer_module_service_tail && n >= 3 && is_common_forms_dir(parts[n - 3]) {
        return Some(FormModulePath::Common { form_name: parts[n - 2], is_edt: true });
    }

    None
}

pub(crate) fn is_forms_dir(segment: &str) -> bool {
    conventional_of(segment) == Some(Conv::Forms) || segment.fold_lower() == "формы"
}

pub(crate) fn is_commands_dir(segment: &str) -> bool {
    conventional_of(segment) == Some(Conv::Commands) || segment.fold_lower() == "команды"
}

pub(crate) fn is_common_forms_dir(segment: &str) -> bool {
    segment.eq_ignore_ascii_case("CommonForms") || segment.fold_lower() == "общиеформы"
}

pub(crate) fn is_common_commands_dir(segment: &str) -> bool {
    segment.eq_ignore_ascii_case("CommonCommands") || segment.fold_lower() == "общиекоманды"
}

/// A parsed command module path (Designer `…/Ext/CommandModule.bsl` or EDT `…/CommandModule.bsl`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandModulePath<'a> {
    Common { command_name: &'a str, is_edt: bool },
    Object { collection: &'a str, object_name: &'a str, command_name: &'a str, is_edt: bool },
}

/// Parse a normalized (`/`-separated) command module path in Designer or EDT layout.
pub fn parse_command_module_path<'a>(normalized_path: &'a str) -> Option<CommandModulePath<'a>> {
    let parts: Vec<&str> = normalized_path.split('/').collect();
    let n = parts.len();
    if n < 3 || conventional_of(parts[n - 1]) != Some(Conv::CommandModule) {
        return None;
    }

    // Designer layout: …/<Container>/<Cmd>/Ext/CommandModule.bsl
    if n >= 4 && conventional_of(parts[n - 2]) == Some(Conv::Ext) {
        let command_name = parts[n - 3];
        let container = parts[n - 4];
        if is_common_commands_dir(container) {
            return Some(CommandModulePath::Common { command_name, is_edt: false });
        }
        if conventional_of(container) == Some(Conv::Commands) && n >= 6 {
            let object_name = parts[n - 5];
            let collection = parts[n - 6];
            return Some(CommandModulePath::Object {
                collection,
                object_name,
                command_name,
                is_edt: false,
            });
        }
    }

    // EDT CommonCommand: …/CommonCommands/<Cmd>/CommandModule.bsl
    if n >= 3 && is_common_commands_dir(parts[n - 3]) {
        return Some(CommandModulePath::Common { command_name: parts[n - 2], is_edt: true });
    }

    // EDT Object Command: …/<KnownCollection>/<Obj>/Commands/<Cmd>/CommandModule.bsl (or Russian Команды)
    if n >= 5 && is_commands_dir(parts[n - 3]) {
        let command_name = parts[n - 2];
        let object_name = parts[n - 4];
        let collection = parts[n - 5];
        if is_known_collection_dir(collection) {
            return Some(CommandModulePath::Object {
                collection,
                object_name,
                command_name,
                is_edt: true,
            });
        }
    }

    None
}

/// Recognize a configuration-level module (`Ext/*Module.bsl` or `Configuration/*Module.bsl`).
pub fn config_module_type(normalized_path: &str) -> Option<crate::ModuleType> {
    let parts: Vec<&str> = normalized_path.split('/').collect();
    if parts.len() < 2 {
        return None;
    }
    let parent = conventional_of(parts[parts.len() - 2]);
    if !matches!(parent, Some(Conv::Ext | Conv::Configuration)) {
        return None;
    }
    match conventional_of(parts[parts.len() - 1])? {
        Conv::ManagedApplicationModule => Some(crate::ModuleType::ManagedApplicationModule),
        Conv::OrdinaryApplicationModule => Some(crate::ModuleType::OrdinaryApplicationModule),
        Conv::ApplicationModule => Some(crate::ModuleType::ApplicationModule),
        Conv::SessionModule => Some(crate::ModuleType::SessionModule),
        Conv::ExternalConnectionModule => Some(crate::ModuleType::ExternalConnectionModule),
        _ => None,
    }
}

/// Whether `segment` names a substrate-listed module collection directory
/// (`CommonModules`, `HTTPServices`, `WebServices`, `IntegrationServices` or their Russian
/// equivalents).
pub fn is_substrate_listed_dir(segment: &str) -> bool {
    use crate::mdo_collections::CollectionKind;
    crate::mdo_collections::by_plural_name(segment).is_some_and(|info| {
        matches!(
            info.kind,
            CollectionKind::Mdo(MdoType::CommonModule)
                | CollectionKind::HttpService
                | CollectionKind::WebService
                | CollectionKind::IntegrationService
        )
    })
}

/// Return the collection directory name if `path` is a substrate-listed module body
/// (`<Family>/<Name>/Ext/Module.bsl` in Designer or `<Family>/<Name>/Module.bsl` in EDT).
pub fn substrate_listed_family(path: &std::path::Path) -> Option<&str> {
    let file = path.file_name()?.to_str()?;
    if conventional_of(file) != Some(Conv::Module) {
        return None;
    }
    let parent = path.parent()?;
    let parent_name = parent.file_name()?.to_str()?;
    if conventional_of(parent_name) == Some(Conv::Ext) {
        let grandparent = parent.parent()?;
        let great_grandparent_name =
            grandparent.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str());
        if let Some(name) = great_grandparent_name.filter(|n| is_substrate_listed_dir(n)) {
            return Some(name);
        }
        if let Some(name) =
            grandparent.file_name().and_then(|n| n.to_str()).filter(|n| is_substrate_listed_dir(n))
        {
            return Some(name);
        }
        return great_grandparent_name;
    }
    // EDT: <Family>/<Name>/Module.bsl (no Ext segment).
    parent.parent()?.file_name()?.to_str()
}

/// A module path split into its meaningful parts. Borrows from the normalized
/// path the caller passes in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModulePathParts<'a> {
    /// The collection segment, spelled as the path spells it.
    pub collection: &'a str,
    pub object_name: &'a str,
    /// The final segment, e.g. `ManagerModule.bsl`.
    pub module_file: &'a str,
}

/// Split a normalized (`/`-separated) module path per the invariants above.
///
/// `is_collection` decides whether a segment names a collection; the caller
/// supplies it so each layer keeps its own accepted spellings.
pub fn split_module_path<'a>(
    normalized_path: &'a str,
    is_collection: impl Fn(&str) -> bool,
) -> Option<ModulePathParts<'a>> {
    let parts: Vec<&str> = normalized_path.split('/').collect();
    let module_file = *parts.last()?;

    // The service level decides the distance (invariants 4-5). Trying both
    // distances and keeping whichever lands on a collection-looking segment is
    // what made an ancestor directory win.
    let has_service_level = parts.len().checked_sub(2).is_some_and(|i| {
        bsl_conventions::conventional_of(parts[i]) == Some(bsl_conventions::ConventionalName::Ext)
    });
    let distance_from_end = if has_service_level { 4 } else { 3 };
    let collection_idx = parts.len().checked_sub(distance_from_end)?;
    if !is_collection(parts[collection_idx]) {
        return None;
    }

    Some(ModulePathParts {
        collection: parts[collection_idx],
        object_name: parts[collection_idx + 1],
        module_file,
    })
}

fn is_external_data_sources_dir(segment: &str) -> bool {
    segment.eq_ignore_ascii_case("ExternalDataSources")
        || segment.fold_lower() == "внешниеисточникиданных"
}

fn is_cubes_dir(segment: &str) -> bool {
    segment.eq_ignore_ascii_case("Cubes") || segment.fold_lower() == "кубы"
}

/// Whether a Designer collection directory at `parts[idx]` can legitimately own a
/// `.../Ext/<module_file>` body (e.g. `HTTPServices` owns `Ext/Module.bsl`, while
/// `Catalogs` or `DocumentJournals` never own `Ext/Module.bsl`, and nested
/// collections like `Tables`/`Cubes`/`DimensionTables`/`Recalculations` only count
/// when preceded by their parent collection).
fn designer_collection_owns_module_file_at(parts: &[&str], idx: usize, module_file: &str) -> bool {
    let collection = parts[idx];
    let lower = collection.fold_lower();
    let is_nested_eds = matches!(lower.as_str(), "tables" | "таблицы" | "cubes" | "кубы");
    if is_nested_eds {
        let has_eds_parent = idx >= 2 && is_external_data_sources_dir(parts[idx - 2]);
        return has_eds_parent
            && matches!(
                conventional_of(module_file),
                Some(Conv::RecordSetModule | Conv::ObjectModule | Conv::ManagerModule)
            );
    }
    if matches!(lower.as_str(), "dimensiontables" | "таблицыизмерений") {
        let has_cube_parent = idx >= 4
            && is_cubes_dir(parts[idx - 2])
            && is_external_data_sources_dir(parts[idx - 4]);
        return has_cube_parent
            && matches!(
                conventional_of(module_file),
                Some(Conv::RecordSetModule | Conv::ObjectModule | Conv::ManagerModule)
            );
    }
    if matches!(lower.as_str(), "recalculations" | "перерасчеты" | "перерасчёты")
    {
        let has_calc_parent =
            idx >= 2 && collection_directory(parts[idx - 2]) == Some(MdoType::CalculationRegister);
        return has_calc_parent
            && matches!(
                conventional_of(module_file),
                Some(Conv::RecordSetModule | Conv::ManagerModule)
            );
    }
    match conventional_of(module_file) {
        Some(Conv::Module) => is_substrate_listed_dir(collection),
        Some(Conv::ValueManagerModule) => {
            collection_directory(collection) == Some(MdoType::Constant)
        }
        Some(Conv::RecordSetModule) => {
            collection_directory(collection).is_some_and(|t| t.is_register())
                || matches!(lower.as_str(), "sequences" | "последовательности")
        }
        Some(Conv::ObjectModule) => {
            collection_directory(collection).is_some_and(|t| t.object_type_prefix_ru().is_some())
        }
        Some(Conv::ManagerModule) => match collection_directory(collection) {
            Some(t) => t.manager_type_prefix().is_some(),
            None => is_known_collection_dir(collection),
        },
        _ => false,
    }
}

/// Like [`split_module_path`], also recognizing EDT module paths whose object
/// name is literally `Ext` (e.g. `src/CommonModules/Ext/Module.bsl`) when the
/// service-level reading did not find a Designer collection at `n - 4` capable
/// of owning that module file.
pub fn split_module_path_with_edt_ext<'a>(
    normalized_path: &'a str,
    is_collection: impl Fn(&str) -> bool,
) -> Option<ModulePathParts<'a>> {
    let parts: Vec<&str> = normalized_path.split('/').collect();
    let n = parts.len();
    let designer_split = split_module_path(normalized_path, &is_collection);
    let designer_owns = designer_split.is_some_and(|split| {
        let used_ext = n >= 4
            && conventional_of(parts[n - 2]) == Some(Conv::Ext)
            && parts[n - 4] == split.collection;
        !used_ext || designer_collection_owns_module_file_at(&parts, n - 4, split.module_file)
    });
    if designer_owns {
        return designer_split;
    }
    // Do not misinterpret a Designer service path like `HTTPServices/CommonModules/Ext/Module.bsl`
    // as an EDT common module named `Ext`, while still allowing an EDT root folder named like an
    // unrelated collection (e.g. `/project/Catalogs/CommonModules/Ext/Module.bsl`).
    let designer_collection_at_n4 =
        n >= 4 && designer_collection_owns_module_file_at(&parts, n - 4, parts[n - 1]);
    if !designer_collection_at_n4
        && n >= 3
        && conventional_of(parts[n - 2]) == Some(Conv::Ext)
        && is_collection(parts[n - 3])
    {
        return Some(ModulePathParts {
            collection: parts[n - 3],
            object_name: parts[n - 2],
            module_file: parts[n - 1],
        });
    }
    designer_split
}

/// `Ext/Template.Queries.bsl` and `Ext/Form.Queries.bsl` are query extracts that indexing
/// tools write next to the metadata; the real query lives in the XML, nothing compiles
/// these files, and parsing them as BSL only yields `ParseError` noise.
pub fn is_derived_queries_extract(path: &std::path::Path) -> bool {
    let Some(stem) = path.file_stem().and_then(|n| n.to_str()) else {
        return false;
    };
    stem.rsplit_once('.').is_some_and(|(_, tail)| tail.eq_ignore_ascii_case("Queries"))
}

/// Whether `path` is a compilable BSL source module (excludes EDT `BaseForm` files and
/// derived `*.Queries.bsl` extracts).
pub fn is_bsl_source_path(path: &std::path::Path) -> bool {
    !is_edt_base_form_path(path)
        && bsl_conventions::has_extension(path, bsl_conventions::BSL_EXTENSION)
        && !is_derived_queries_extract(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The spellings these tests treat as collections — deliberately a small
    /// fixed set, so a test failure means the STRUCTURE changed, not a table.
    fn is_collection(segment: &str) -> bool {
        matches!(segment, "Catalogs" | "Documents" | "Constants" | "CommonModules" | "Справочники")
    }

    fn split(path: &str) -> Option<(&str, &str, &str)> {
        split_module_path(path, is_collection).map(|p| (p.collection, p.object_name, p.module_file))
    }

    #[test]
    fn the_canonical_shapes_split() {
        assert_eq!(
            split("Catalogs/Товары/Ext/ManagerModule.bsl"),
            Some(("Catalogs", "Товары", "ManagerModule.bsl"))
        );
        assert_eq!(
            split("/CommonModules/Общий/Module.bsl"),
            Some(("CommonModules", "Общий", "Module.bsl"))
        );
        assert_eq!(
            split("src/cf/Documents/ПКО/Ext/ObjectModule.bsl"),
            Some(("Documents", "ПКО", "ObjectModule.bsl"))
        );
    }

    /// Invariant 2: an ancestor directory named like a collection is not one.
    #[test]
    fn an_ancestor_directory_never_wins() {
        assert_eq!(
            split("/home/Documents/Catalogs/Товары/ManagerModule.bsl"),
            Some(("Catalogs", "Товары", "ManagerModule.bsl"))
        );
        assert_eq!(
            split("C:/Users/Alice/Documents/Catalogs/Товары/Ext/ManagerModule.bsl"),
            Some(("Catalogs", "Товары", "ManagerModule.bsl"))
        );
        assert_eq!(
            split("/Documents/Catalogs/Товары/ManagerModule.bsl"),
            Some(("Catalogs", "Товары", "ManagerModule.bsl"))
        );
    }

    /// Invariant 3: the object name may collide with a collection name.
    #[test]
    fn an_object_may_be_named_like_a_collection() {
        assert_eq!(
            split("/Catalogs/Constants/Ext/ManagerModule.bsl"),
            Some(("Catalogs", "Constants", "ManagerModule.bsl"))
        );
        assert_eq!(
            split("/Catalogs/Documents/ManagerModule.bsl"),
            Some(("Catalogs", "Documents", "ManagerModule.bsl"))
        );
    }

    /// Invariant 4, the declared limitation. `Ext` reads as the service level
    /// even where an object could in principle carry that name, because the two
    /// readings are otherwise indistinguishable — the second case below is the
    /// same path shape as the first with one more prefix segment.
    #[test]
    fn ext_always_reads_as_the_service_level() {
        assert_eq!(split("/Catalogs/Ext/ManagerModule.bsl"), None);
        assert_eq!(
            split("/Documents/Catalogs/Ext/ManagerModule.bsl"),
            Some(("Documents", "Catalogs", "ManagerModule.bsl"))
        );
        // An object genuinely named `Ext` still parses WITH the service level,
        // which is how a dump actually stores it.
        assert_eq!(
            split("/Catalogs/Ext/Ext/ManagerModule.bsl"),
            Some(("Catalogs", "Ext", "ManagerModule.bsl"))
        );
    }

    /// Every shape × every awkward object name, so a future scan cannot pass by
    /// covering one representative.
    #[test]
    fn every_shape_survives_every_awkward_name() {
        for prefix in ["", "/", "src/cf/", "/home/Documents/", "C:/Users/Documents/"] {
            for name in ["Товары", "Catalogs", "Documents", "Constants"] {
                for tail in ["Ext/ManagerModule.bsl", "ManagerModule.bsl"] {
                    let path = format!("{prefix}Catalogs/{name}/{tail}");
                    assert_eq!(
                        split(&path),
                        Some(("Catalogs", name, "ManagerModule.bsl")),
                        "{path}"
                    );
                }
            }
        }
    }

    /// Написание каталога: обе орфографии одного слова — одна коллекция, а
    /// подстановка `ё` вместо обычной `е` коллекцией не становится.
    #[test]
    fn a_directory_spelling_names_the_same_collection() {
        for (segment, expected) in [
            ("Отчеты", MdoType::Report),
            ("Отчёты", MdoType::Report),
            ("ОТЧЁТЫ", MdoType::Report),
            ("Reports", MdoType::Report),
            ("РегистрыРасчёта", MdoType::CalculationRegister),
            ("РегистрыРасчета", MdoType::CalculationRegister),
            ("ПланыВидовРасчёта", MdoType::ChartOfCalculationTypes),
            // `ё`, разложенная файловой системой на `е` и надстрочный знак, —
            // в том числе заглавная, которая до приведения регистра выглядит иначе.
            ("РегистрыРасче\u{0308}та", MdoType::CalculationRegister),
            ("Отче\u{0308}ты", MdoType::Report),
            ("ОТЧЕ\u{0308}ТЫ", MdoType::Report),
            ("Планывидоврасче\u{0308}та", MdoType::ChartOfCalculationTypes),
            // `й` — вторая и последняя составная буква русского алфавита.
            ("РегистрыСведении\u{0306}", MdoType::InformationRegister),
            ("РЕГИСТРЫСВЕДЕНИИ\u{0306}", MdoType::InformationRegister),
        ] {
            assert_eq!(collection_directory(segment), Some(expected), "{segment}");
        }

        for segment in [
            "РегистрыСвёдений",
            "Пёречисления",
            "БизнёсПроцессы",
            "ПланыСчётов",
            "СовсемНеКоллекция",
        ] {
            assert_eq!(collection_directory(segment), None, "{segment} is a misspelling");
        }

        // Контроль: правильные написания тех же коллекций принимаются.
        assert_eq!(collection_directory("РегистрыСведений"), Some(MdoType::InformationRegister));
        assert_eq!(collection_directory("ПланыСчетов"), Some(MdoType::ChartOfAccounts));
    }

    #[test]
    fn a_path_without_a_collection_does_not_split() {
        assert_eq!(split("/home/user/notes.bsl"), None);
        assert_eq!(split("Module.bsl"), None);
        assert_eq!(split("/Unknown/Товары/Ext/ManagerModule.bsl"), None);
    }

    #[test]
    fn parses_edt_forms_commands_and_config_modules() {
        assert_eq!(
            parse_form_module_path("src/CommonForms/Main/Module.bsl"),
            Some(FormModulePath::Common { form_name: "Main", is_edt: true })
        );
        assert_eq!(
            parse_form_module_path("src/Catalogs/Товары/Forms/ФормаЭлемента/Module.bsl"),
            Some(FormModulePath::Object {
                collection: "Catalogs",
                object_name: "Товары",
                form_name: "ФормаЭлемента",
                is_edt: true,
            })
        );
        assert_eq!(
            parse_form_module_path("src/DocumentJournals/Журнал/Forms/ФормаСписка/Module.bsl"),
            Some(FormModulePath::Object {
                collection: "DocumentJournals",
                object_name: "Журнал",
                form_name: "ФормаСписка",
                is_edt: true,
            })
        );
        // Historical CFE BaseForm/Module.bsl and Designer Ext/Module.bsl must not match as EDT form,
        // while a legitimate EDT form or common module named `BaseForm` IS recognized.
        assert_eq!(
            parse_form_module_path("src/Catalogs/Товары/Forms/ФормаЭлемента/BaseForm/Module.bsl"),
            None
        );
        assert_eq!(parse_form_module_path("src/CommonForms/Main/BaseForm/Module.bsl"), None);
        assert_eq!(
            parse_form_module_path("src/CommonForms/BaseForm/Module.bsl"),
            Some(FormModulePath::Common { form_name: "BaseForm", is_edt: true })
        );
        assert_eq!(
            parse_form_module_path("src/Catalogs/Товары/Forms/BaseForm/Module.bsl"),
            Some(FormModulePath::Object {
                collection: "Catalogs",
                object_name: "Товары",
                form_name: "BaseForm",
                is_edt: true,
            })
        );
        assert_eq!(
            substrate_listed_family(std::path::Path::new("src/CommonModules/BaseForm/Module.bsl")),
            Some("CommonModules")
        );
        assert_eq!(parse_form_module_path("src/CommonModules/Tools/Ext/Module.bsl"), None);
        assert_eq!(parse_form_module_path("src/UnknownDir/X/Forms/F/Module.bsl"), None);

        assert_eq!(
            parse_command_module_path("src/CommonCommands/Печать/CommandModule.bsl"),
            Some(CommandModulePath::Common { command_name: "Печать", is_edt: true })
        );
        assert_eq!(
            parse_command_module_path("src/Catalogs/Товары/Commands/Печать/CommandModule.bsl"),
            Some(CommandModulePath::Object {
                collection: "Catalogs",
                object_name: "Товары",
                command_name: "Печать",
                is_edt: true,
            })
        );

        assert_eq!(
            config_module_type("src/Configuration/SessionModule.bsl"),
            Some(crate::ModuleType::SessionModule)
        );
        assert_eq!(
            config_module_type("src/Configuration/ManagedApplicationModule.bsl"),
            Some(crate::ModuleType::ManagedApplicationModule)
        );
        assert_eq!(
            substrate_listed_family(std::path::Path::new("src/CommonModules/Tools/Module.bsl")),
            Some("CommonModules")
        );
        assert_eq!(
            substrate_listed_family(std::path::Path::new("src/HTTPServices/Api/Module.bsl")),
            Some("HTTPServices")
        );

        // EDT objects named `Ext` parse cleanly without colliding with Designer `Ext/`.
        assert_eq!(
            parse_form_module_path("src/CommonForms/Ext/Module.bsl"),
            Some(FormModulePath::Common { form_name: "Ext", is_edt: true })
        );
        assert_eq!(
            parse_form_module_path("src/Catalogs/Товары/Forms/Ext/Module.bsl"),
            Some(FormModulePath::Object {
                collection: "Catalogs",
                object_name: "Товары",
                form_name: "Ext",
                is_edt: true,
            })
        );
        assert_eq!(parse_form_module_path("src/CommonModules/CommonForms/Ext/Module.bsl"), None);
        assert_eq!(
            parse_command_module_path("src/CommonCommands/Ext/CommandModule.bsl"),
            Some(CommandModulePath::Common { command_name: "Ext", is_edt: true })
        );
        assert_eq!(
            parse_command_module_path("src/Catalogs/Товары/Commands/Ext/CommandModule.bsl"),
            Some(CommandModulePath::Object {
                collection: "Catalogs",
                object_name: "Товары",
                command_name: "Ext",
                is_edt: true,
            })
        );
        assert_eq!(
            parse_command_module_path("Catalogs/Документы/Commands/Команды/Ext/CommandModule.bsl"),
            Some(CommandModulePath::Object {
                collection: "Catalogs",
                object_name: "Документы",
                command_name: "Команды",
                is_edt: false,
            })
        );
        assert_eq!(canonical_collection_dir("ОбщиеМодули"), Some("CommonModules"));
        assert_eq!(canonical_collection_dir("Очереди"), Some("Queues"));
        assert_eq!(canonical_collection_dir("ЦветаПалитры"), Some("PaletteColors"));
        assert_eq!(canonical_collection_dir("ЖурналыДокументов"), Some("DocumentJournals"));
        assert_eq!(canonical_collection_dir("Отче\u{0308}ты"), Some("Reports"));
        for dir in ["CommonModules", "Queues", "PaletteColors", "DocumentJournals", "Reports"] {
            assert_eq!(canonical_collection_dir(dir), Some(dir));
        }
        assert_eq!(
            substrate_listed_family(std::path::Path::new("src/CommonModules/Ext/Module.bsl")),
            Some("CommonModules")
        );
        assert_eq!(
            substrate_listed_family(std::path::Path::new("src/CommonModules/Ext/Ext/Module.bsl")),
            Some("CommonModules")
        );
        // Russian localized EDT Forms/Commands directories.
        assert_eq!(
            parse_form_module_path("src/Справочники/Товары/Формы/ФормаЭлемента/Module.bsl"),
            Some(FormModulePath::Object {
                collection: "Справочники",
                object_name: "Товары",
                form_name: "ФормаЭлемента",
                is_edt: true,
            })
        );
        assert_eq!(
            parse_command_module_path("src/Справочники/Товары/Команды/Печать/CommandModule.bsl"),
            Some(CommandModulePath::Object {
                collection: "Справочники",
                object_name: "Товары",
                command_name: "Печать",
                is_edt: true,
            })
        );
        // Object literally named `CommonModules` with an EDT form literally named `Ext`.
        assert_eq!(
            parse_form_module_path("/p/src/Catalogs/CommonModules/Forms/Ext/Module.bsl"),
            Some(FormModulePath::Object {
                collection: "Catalogs",
                object_name: "CommonModules",
                form_name: "Ext",
                is_edt: true,
            })
        );
        // Designer HTTPService named `CommonModules` must NOT be misread as an EDT CommonModule named `Ext`.
        assert_eq!(
            split_module_path_with_edt_ext("/cf/HTTPServices/CommonModules/Ext/Module.bsl", |s| {
                s == "CommonModules"
            }),
            None
        );
        // Unrelated collection-named parent folders (Catalogs, DocumentJournals) do NOT block EDT `CommonModules/Ext/Module.bsl`.
        assert_eq!(
            split_module_path_with_edt_ext("/project/Catalogs/CommonModules/Ext/Module.bsl", |s| s
                == "CommonModules"),
            Some(ModulePathParts {
                collection: "CommonModules",
                object_name: "Ext",
                module_file: "Module.bsl",
            })
        );
        assert_eq!(
            split_module_path_with_edt_ext(
                "/ws/DocumentJournals/CommonModules/Ext/Module.bsl",
                |s| s == "CommonModules"
            ),
            Some(ModulePathParts {
                collection: "CommonModules",
                object_name: "Ext",
                module_file: "Module.bsl",
            })
        );
        // Non-module collection ancestor (PaletteColors) must NOT block EDT `Catalogs/Ext/ObjectModule.bsl`.
        assert_eq!(
            split_module_path_with_edt_ext(
                "/ws/PaletteColors/Catalogs/Ext/ObjectModule.bsl",
                |s| s == "Catalogs"
            ),
            Some(ModulePathParts {
                collection: "Catalogs",
                object_name: "Ext",
                module_file: "ObjectModule.bsl",
            })
        );
        // `Sequences` with a collection-named object must stay Designer across rebase.
        assert_eq!(
            crate::source_layout::rebase_module_path_for_format(
                std::path::Path::new("Sequences/Документы/Ext/RecordSetModule.bsl"),
                crate::source_layout::SourceFormat::Edt,
            ),
            std::path::PathBuf::from("Sequences/Документы/RecordSetModule.bsl")
        );
        assert_eq!(
            crate::source_layout::rebase_module_path_for_format(
                std::path::Path::new("Sequences/Документы/Ext/RecordSetModule.bsl"),
                crate::source_layout::SourceFormat::Designer,
            ),
            std::path::PathBuf::from("Sequences/Документы/Ext/RecordSetModule.bsl")
        );
        // ExternalDataProcessors / ExternalReports are recognized as known collections for EDT forms.
        assert_eq!(
            parse_form_module_path("ExternalDataProcessors/EPF/Forms/Форма/Module.bsl"),
            Some(FormModulePath::Object {
                collection: "ExternalDataProcessors",
                object_name: "EPF",
                form_name: "Форма",
                is_edt: true,
            })
        );
        assert_eq!(
            parse_form_module_path("ExternalReports/RPT/Forms/Форма/Module.bsl"),
            Some(FormModulePath::Object {
                collection: "ExternalReports",
                object_name: "RPT",
                form_name: "Форма",
                is_edt: true,
            })
        );
        // Root dir named `Tables`/`Cubes` without ExternalDataSources must not block EDT Ext register.
        assert_eq!(
            split_module_path_with_edt_ext(
                "/ws/Tables/InformationRegisters/Ext/RecordSetModule.bsl",
                |s| s == "InformationRegisters",
            ),
            Some(ModulePathParts {
                collection: "InformationRegisters",
                object_name: "Ext",
                module_file: "RecordSetModule.bsl",
            })
        );
    }

    #[test]
    fn settings_storage_manager_module_path_matching() {
        for valid in [
            "/test/SettingsStorages/Хранилище/Ext/ManagerModule.bsl",
            "/test/ХранилищаНастроек/Хранилище/Ext/ManagerModule.bsl",
            "/test/src/SettingsStorages/Хранилище/ManagerModule.bsl",
            "/test/src/ХранилищаНастроек/Хранилище/ManagerModule.bsl",
            "/test/src/SettingsStorages/Ext/ManagerModule.bsl",
        ] {
            assert!(is_settings_storage_manager_module(valid), "expected match: {valid}");
        }

        for invalid in [
            "/test/Catalogs/SettingsStorages/Ext/ManagerModule.bsl",
            "/test/Catalogs/SettingsStorages//Ext/ManagerModule.bsl",
            "/test/Catalogs/SettingsStorages/./Ext/ManagerModule.bsl",
            "/test/Catalogs/SettingsStorages/../Ext/ManagerModule.bsl",
            "/test/SettingsStorages/Catalogs/Товары/Ext/ManagerModule.bsl",
            "/test/SettingsStorages/Хранилище/Ext/ObjectModule.bsl",
            "/test/SettingsStorages//Ext/ManagerModule.bsl",
        ] {
            assert!(!is_settings_storage_manager_module(invalid), "expected no match: {invalid}");
        }
    }
}
