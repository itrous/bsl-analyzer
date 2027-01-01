use std::path::Path;

use bsl_metadata::MdoType;
use ide_db::base_db::SourceDatabase;
use ide_db::RootDatabaseImpl;
use rustc_hash::FxHashMap;
use salsa::Database;
use stdx::case::CaseExt;
use vfs::FileId;

use super::{Merge, NameCandidate, NameCategory, NamePlace, PathPlaces, ProviderId};

/// Configuration objects and common modules, from the metadata listing of every
/// registered root (base first, then extensions — the same order navigation
/// uses — then external objects, which are listed under their own kind). Every
/// collection of the vocabulary is walked: this provider answers `answered`, and
/// a kind it leaves out would turn into a proven zero.
pub(super) fn from_metadata_listing(
    db: &RootDatabaseImpl,
    merge: &Merge<'_>,
) -> Vec<NameCandidate> {
    let mut out = Vec::new();
    let paths = db.all_config_paths();
    let base_first = paths
        .iter()
        .filter(|(label, _)| label.is_none())
        .chain(paths.iter().filter(|(label, _)| label.is_some()));

    let has_dot = merge.query.text.contains('.');
    let kind_tier = |ru: &str, en: &str, name: &str| {
        if has_dot {
            merge.best_tier(&[name, &format!("{ru}.{name}"), &format!("{en}.{name}")])
        } else {
            merge.tier(name)
        }
    };
    let mdo_tier =
        |kind: MdoType, name: &str| kind_tier(kind.russian_name(), kind.english_name(), name);

    for (_label, root) in base_first {
        let root = root.to_string_lossy();
        let Some(listing) = db.metadata_listing(root.as_ref()) else { continue };

        for entry in listing.entries(db).iter() {
            db.unwind_if_revision_cancelled();
            let Some(tier) = mdo_tier(entry.kind, &entry.name) else { continue };
            out.push(
                NameCandidate::new(
                    &entry.name,
                    NameCategory::MetadataObject,
                    tier,
                    ProviderId::MetadataListing,
                )
                .with_symbol(format!("{}.{}", entry.kind.russian_name(), entry.name))
                .with_place(NamePlace::whole_file(entry.main)),
            );
        }

        for entry in listing.common_modules(db).iter() {
            db.unwind_if_revision_cancelled();
            let Some(tier) = mdo_tier(MdoType::CommonModule, &entry.name) else {
                continue;
            };
            let file_id = entry.module_file.unwrap_or(entry.main);
            let mut c = NameCandidate::new(
                &entry.name,
                NameCategory::CommonModule,
                tier,
                ProviderId::MetadataListing,
            )
            .with_place(NamePlace::whole_file(file_id));
            // Protected modules without a readable `.bsl` are findable/openable, never handed to `symbol_info`.
            if entry.module_file.is_some() {
                c = c.with_symbol(&entry.name);
            }
            out.push(c);
        }

        let metadata_file_set = db
            .try_source_root_input(ide_db::base_db::METADATA_SOURCE_ROOT)
            .map(|source| source.root(db));
        for entry in listing.subsystems(db).iter() {
            db.unwind_if_revision_cancelled();
            let qualified = metadata_file_set
                .as_ref()
                .and_then(|sr| sr.file_set().path_for_file(&entry.main))
                .and_then(|p| {
                    bsl_metadata::subsystem_address_from_path(
                        std::path::Path::new(root.as_ref()),
                        p.as_path(),
                    )
                });
            let display = qualified.as_deref().unwrap_or(&entry.name);
            let tier = if has_dot {
                let ru = hir::graph_index::mdo_qualified_name(MdoType::Subsystem, display);
                let en = format!("{}.{display}", MdoType::Subsystem.english_name());
                merge.best_tier(&[display, &entry.name, &ru, &en])
            } else {
                merge.best_tier(&[display, &entry.name])
            };
            let Some(tier) = tier else { continue };
            out.push(
                NameCandidate::new(
                    display,
                    NameCategory::MetadataObject,
                    tier,
                    ProviderId::MetadataListing,
                )
                .with_place(NamePlace::whole_file(entry.main)),
            );
        }

        type NamedGroup<'a> = (&'a str, &'a str, Vec<(&'a str, FileId)>);
        let non_data: [NamedGroup<'_>; 7] = [
            (
                MdoType::Role.russian_name(),
                MdoType::Role.english_name(),
                listing.roles(db).iter().map(|e| (e.name.as_str(), e.main)).collect(),
            ),
            (
                MdoType::EventSubscription.russian_name(),
                MdoType::EventSubscription.english_name(),
                listing.event_subscriptions(db).iter().map(|e| (e.name.as_str(), e.main)).collect(),
            ),
            (
                MdoType::ScheduledJob.russian_name(),
                MdoType::ScheduledJob.english_name(),
                listing.scheduled_jobs(db).iter().map(|e| (e.name.as_str(), e.main)).collect(),
            ),
            (
                "ОпределяемыйТип",
                "DefinedType",
                listing.defined_types(db).iter().map(|e| (e.name.as_str(), e.main)).collect(),
            ),
            (
                "HTTPСервис",
                "HTTPService",
                listing.http_services(db).iter().map(|e| (e.name.as_str(), e.main)).collect(),
            ),
            (
                "WebСервис",
                "WebService",
                listing.web_services(db).iter().map(|e| (e.name.as_str(), e.main)).collect(),
            ),
            (
                "СервисИнтеграции",
                "IntegrationService",
                listing
                    .integration_services(db)
                    .iter()
                    .map(|e| (e.name.as_str(), e.main))
                    .collect(),
            ),
        ];
        let non_data = non_data.into_iter().flat_map(|(ru, en, entries)| {
            entries
                .into_iter()
                .map(move |(name, main)| (ru, en, name, NameCategory::MetadataObject, main))
        });
        let supplemental = db.root_supplemental_listing(Path::new(root.as_ref()));
        let supplemental = supplemental.objects().map(|(collection, name, main)| {
            // The graph calls a common form a form, and one entity has one category.
            let category = match collection.xml_dir {
                COMMON_FORMS => NameCategory::Form,
                _ => NameCategory::MetadataObject,
            };
            (collection.ru_singular, collection.en_singular, name, category, main)
        });
        for (ru, en, name, category, file_id) in non_data.chain(supplemental) {
            db.unwind_if_revision_cancelled();
            let Some(tier) = kind_tier(ru, en, name) else { continue };
            out.push(
                NameCandidate::new(name, category, tier, ProviderId::MetadataListing)
                    .with_place(NamePlace::whole_file(file_id)),
            );
        }
    }
    out
}

const COMMON_FORMS: &str = "CommonForms";
const EXTERNAL_DATA_SOURCES: &str = "ExternalDataSources";
const COMMON_FORM_ID: &str = "form/common/";

/// Folded display key for deduplicating placed candidates: filesystem-derived metadata
/// categories compare under NFC equivalence so graph paths and normalized listings meet,
/// while BSL declarations keep HIR's case-folded spelling.
pub(super) fn placed_identity_key(category: NameCategory, display: &str) -> String {
    match category {
        NameCategory::Form | NameCategory::MetadataObject | NameCategory::CommonModule => {
            stdx::unicode::normalize_nfc(display).fold_lower()
        }
        _ => display.fold_lower(),
    }
}

/// Lazily indexed `(xml_dir, folded NFC object name) -> FileId` for graph nodes
/// that carry no file path (common forms, external data sources), built once per
/// lookup in base-before-extensions order.
#[derive(Default)]
pub(super) struct GraphIdPlaces {
    by_id: Option<FxHashMap<(&'static str, String), FileId>>,
}

/// Put a row of another source in the file the resident knows it by.
///
/// The graph stores no file for a common form or an external data source. Left without a
/// place, its row could not meet the listing's row, and one object would be counted twice.
pub(super) fn settle_place(placed: &mut PathPlaces<'_>, candidate: &mut NameCandidate) {
    let path = candidate.source_path.take();
    candidate.place = candidate.place.or_else(|| match path {
        Some(path) => placed.of(&path),
        None => place_by_graph_id(placed, candidate.graph_id.as_deref()?),
    });
}

fn place_by_graph_id(placed: &mut PathPlaces<'_>, id: &str) -> Option<NamePlace> {
    let (collection, name) = match id.strip_prefix(COMMON_FORM_ID) {
        Some(name) => (COMMON_FORMS, name),
        None => (EXTERNAL_DATA_SOURCES, id.strip_prefix("mdo/ExternalDataSource/")?),
    };
    let db = placed.db;
    let table = placed.graph_ids.by_id.get_or_insert_with(|| {
        let paths = db.all_config_paths();
        let (base, extensions): (Vec<_>, Vec<_>) =
            paths.iter().partition(|(label, _)| label.is_none());
        let mut map = FxHashMap::default();
        for (_, root) in base.into_iter().chain(extensions) {
            db.unwind_if_revision_cancelled();
            let supplemental = db.root_supplemental_listing(root);
            for entry in &supplemental.external_data_sources {
                let key =
                    (EXTERNAL_DATA_SOURCES, stdx::unicode::normalize_nfc(&entry.name).fold_lower());
                map.entry(key).or_insert(entry.main);
            }
            for entry in &supplemental.collection_objects {
                if entry.collection.xml_dir == COMMON_FORMS {
                    let key =
                        (COMMON_FORMS, stdx::unicode::normalize_nfc(&entry.name).fold_lower());
                    map.entry(key).or_insert(entry.main);
                }
            }
        }
        map
    });
    let key = (collection, stdx::unicode::normalize_nfc(name).fold_lower());
    table.get(&key).copied().map(NamePlace::whole_file)
}

/// Dotted Russian/English aliases of a graph node id (`Цены.Метод`, `Роль.Кладовщик`,
/// `РегламентноеЗадание.ОбменДанными`, `ОбщийМодуль.Цены`, `Подсистема.А.Подсистема.Б`,
/// `ОбщаяФорма.Вход`)
/// so qualified `graph resolve` queries match the graph node and merge `graph_id` + `location`.
pub(crate) fn qualified_id_aliases(id: &str) -> [Option<String>; 2] {
    if let Some(form) = id.strip_prefix(COMMON_FORM_ID) {
        return [Some(format!("ОбщаяФорма.{form}")), Some(format!("CommonForm.{form}"))];
    }
    if !(id.starts_with("method/") || id.starts_with("mdo/") || id.starts_with("module/")) {
        return [None, None];
    }
    match crate::graph::classify_graph_id(id) {
        Ok(crate::graph::GraphIdKind::Method { scope, name, .. }) => {
            [Some(super::method_symbol(&scope, &name)), None]
        }
        Ok(crate::graph::GraphIdKind::Mdo { mdo_type, object }) => [
            Some(hir::graph_index::mdo_qualified_name(mdo_type, &object)),
            Some(format!("{}.{object}", mdo_type.english_name())),
        ],
        Ok(crate::graph::GraphIdKind::Module {
            scope: hir::ModuleKey::Common { name }, ..
        }) => [
            Some(format!("{}.{name}", MdoType::CommonModule.russian_name())),
            Some(format!("{}.{name}", MdoType::CommonModule.english_name())),
        ],
        _ => [None, None],
    }
}

/// Match tier against a candidate whose lowercase spelling is already cached.
pub(crate) fn match_tier_folded(
    needle_raw: &str,
    needle_folded: &str,
    candidate: &str,
    candidate_folded: &str,
) -> Option<super::NameMatchTier> {
    if candidate == needle_raw {
        return Some(super::NameMatchTier::Exact);
    }
    if candidate_folded == needle_folded {
        return Some(super::NameMatchTier::CaseInsensitive);
    }
    if candidate_folded.starts_with(needle_folded) {
        return Some(super::NameMatchTier::Prefix);
    }
    if candidate_folded.contains(needle_folded) {
        return Some(super::NameMatchTier::Substring);
    }
    None
}
