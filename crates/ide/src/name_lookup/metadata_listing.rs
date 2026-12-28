use bsl_metadata::MdoType;
use ide_db::base_db::SourceDatabase;
use ide_db::RootDatabaseImpl;
use salsa::Database;
use vfs::FileId;

use super::{Merge, NameCandidate, NameCategory, NamePlace, ProviderId};

/// Configuration objects and common modules, from the metadata listing of every
/// registered root (base first, then extensions — the same order navigation
/// uses — then external objects, which are listed under their own kind).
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
        for (ru, en, entries) in non_data {
            for (name, file_id) in entries {
                db.unwind_if_revision_cancelled();
                let Some(tier) = kind_tier(ru, en, name) else { continue };
                out.push(
                    NameCandidate::new(
                        name,
                        NameCategory::MetadataObject,
                        tier,
                        ProviderId::MetadataListing,
                    )
                    .with_place(NamePlace::whole_file(file_id)),
                );
            }
        }
    }
    out
}

/// Dotted Russian/English aliases of a graph node id (`Цены.Метод`, `Роль.Кладовщик`,
/// `РегламентноеЗадание.ОбменДанными`, `ОбщийМодуль.Цены`, `Подсистема.А.Подсистема.Б`)
/// so qualified `graph resolve` queries match the graph node and merge `graph_id` + `location`.
pub(crate) fn qualified_id_aliases(id: &str) -> [Option<String>; 2] {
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
