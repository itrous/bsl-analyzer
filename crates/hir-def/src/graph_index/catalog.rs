use bsl_metadata::MdoType;
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::CaseExt;
use vfs::FileId;

use crate::call_graph::{GraphNode, WorkspaceCallEdge};
use crate::configs::ConfigsDatabase;

use super::{contains_edge, CatalogEntry, CatalogSection, GraphBuildState};

/// One metadata object's declared structure, gathered for the catalog pass.
struct CatalogObject {
    mdo_type: MdoType,
    name: String,
    /// `true` for extension overlays adopting a base object, sorted after the defining object.
    adopted: bool,
    /// Position in `db.configurations_inventory()` (base first, then extensions in dependency
    /// order), preserving extension `dependsOn` precedence among adopted overlays.
    config_order: usize,
    /// Top-level attribute names (object attributes, or register
    /// dimensions/resources/attributes), declaration order.
    attrs: Vec<String>,
    /// Tabular sections, each with its column names. Empty for registers.
    sections: Vec<(String, Vec<String>)>,
}

/// The whole metadata catalog as `contains` edges: `mdo → attribute` (object
/// attributes + register dimensions/resources/attributes), `mdo → tabular_section`,
/// and `tabular_section → attribute` (the section column). Driven by the metadata
/// catalog — **every** object in every visible configuration, whether or not code
/// references it — so the structural node set is stable under body edits and an
/// incremental update (which never runs this pass) stays byte-identical to a full
/// rebuild. Any metadata/`.xml` change already forces a full rebuild.
///
/// Run ONCE on the driver thread after the call/query/form passes, sharing `state`
/// so an object's `mdo` node inherits the canonical spelling code sites assigned (a
/// metadata-only object is first-seen here). Objects are visited deterministically
/// (`Own` before `Adopted`, and `Adopted` overlays in `configurations_inventory()`
/// dependency order) so base / earlier-extension declarations supply the canonical
/// member spelling matching `apply_extension_overlay`. The union across base +
/// extension configurations is by node identity: a duplicated object/attribute/column
/// dedups, so an extension that adds attributes to a base object contributes only its
/// new ones.
pub fn project_workspace_catalog_edges<DB: ConfigsDatabase>(
    db: &DB,
    _representative: FileId,
    state: &mut GraphBuildState,
) -> Vec<WorkspaceCallEdge> {
    // Platform standard attributes (Ссылка/Код/Наименование/…) are synthesised onto
    // every object and carry no configuration-specific structure; exclude them so the
    // catalog covers exactly the user-declared attributes (the same standard-field
    // exclusion the query-ref pass applies). Per-MDO check preserves user attributes
    // that share a name with another kind's standard field (e.g. Document.Код).
    let is_standard = |mdo_type: MdoType, name: &str, name_en: Option<&str>| {
        bsl_metadata::is_standard_attribute_for(mdo_type, name)
            || name_en.is_some_and(|en| bsl_metadata::is_standard_attribute_for(mdo_type, en))
    };

    let mut objects: Vec<CatalogObject> = Vec::new();
    for (config_order, visible) in db.configurations_inventory().into_iter().enumerate() {
        let config = &visible.configuration;
        for mdo in config.metadata_objects() {
            objects.push(CatalogObject {
                mdo_type: mdo.mdo_type,
                name: mdo.name.clone(),
                adopted: mdo.object_belonging() == bsl_metadata::ObjectBelonging::Adopted,
                config_order,
                attrs: mdo
                    .attributes
                    .iter()
                    .filter(|a| !is_standard(mdo.mdo_type, &a.name, a.name_en.as_deref()))
                    .map(|a| a.name.clone())
                    .collect(),
                sections: mdo
                    .tabular_sections
                    .iter()
                    .map(|ts| {
                        (
                            ts.name().to_string(),
                            ts.attributes().iter().map(|c| c.name().to_string()).collect(),
                        )
                    })
                    .collect(),
            });
        }
        for reg in config.registers() {
            let mut attrs = Vec::new();
            let reg_type = reg.mdo_type();
            // Dimensions and resources are always user-declared; only the register's
            // `attributes` bucket can hold synthesised standard fields (Период, …).
            attrs.extend(reg.dimensions().iter().map(|d| d.name().to_string()));
            attrs.extend(reg.resources().iter().map(|r| r.name().to_string()));
            attrs.extend(
                reg.attributes()
                    .iter()
                    .filter(|a| !is_standard(reg_type, a.name(), a.name_en()))
                    .map(|a| a.name().to_string()),
            );
            objects.push(CatalogObject {
                mdo_type: reg_type,
                name: reg.name().to_string(),
                adopted: reg.object_belonging() == bsl_metadata::ObjectBelonging::Adopted,
                config_order,
                attrs,
                sections: Vec::new(),
            });
        }
    }
    // Deterministic visitation matching extension overlay layering: defining (`Own`)
    // objects come before `Adopted` overlays, and adopted overlays follow inventory
    // dependency order (`config_order`), so base / earlier-extension declarations supply
    // the canonical member spelling (matching `apply_extension_overlay`).
    objects.sort_by(|a, b| {
        a.mdo_type
            .english_name()
            .cmp(b.mdo_type.english_name())
            .then_with(|| {
                stdx::case::fold_lower_per_char(&a.name)
                    .cmp(&stdx::case::fold_lower_per_char(&b.name))
            })
            .then_with(|| a.adopted.cmp(&b.adopted))
            .then_with(|| {
                if a.adopted {
                    a.config_order.cmp(&b.config_order)
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .then_with(|| a.name.cmp(&b.name))
    });

    let mut edges = Vec::new();
    let mut seen_attr: FxHashSet<(MdoType, String, String)> = FxHashSet::default();
    let mut seen_ts: FxHashSet<(MdoType, String, String)> = FxHashSet::default();
    let mut seen_ts_attr: FxHashSet<(MdoType, String, String, String)> = FxHashSet::default();
    for obj in &objects {
        let object_name = state.mdo_canonical.canonical(obj.mdo_type, &obj.name);
        let key = object_name.as_str().fold_lower();
        let mdo = GraphNode::Mdo { mdo_type: obj.mdo_type, object_name: object_name.clone() };
        // Index this object for form data-binding resolution. First-wins on each
        // per-char-folded name matches `eq_ignore_case` in `apply_extension_overlay` and
        // mirrors the dedup below, so the indexed name is the one the emitted node carries.
        let entry = state.catalog_index.entry((obj.mdo_type, key.clone())).or_insert_with(|| {
            CatalogEntry {
                object_name: object_name.clone(),
                attrs: FxHashMap::default(),
                sections: FxHashMap::default(),
            }
        });
        for attr in &obj.attrs {
            let attr_lower = stdx::case::fold_lower_per_char(attr);
            let attr_name = entry
                .attrs
                .entry(attr_lower.clone())
                .or_insert_with(|| crate::name::Name::new(attr));
            if seen_attr.insert((obj.mdo_type, key.clone(), attr_lower)) {
                edges.push(contains_edge(
                    mdo.clone(),
                    GraphNode::Attribute {
                        mdo_type: obj.mdo_type,
                        object_name: object_name.clone(),
                        attr_name: attr_name.clone(),
                    },
                ));
            }
        }
        for (section, cols) in &obj.sections {
            let section_lower = stdx::case::fold_lower_per_char(section);
            let sec =
                entry.sections.entry(section_lower.clone()).or_insert_with(|| CatalogSection {
                    section_name: crate::name::Name::new(section),
                    cols: FxHashMap::default(),
                });
            let section_name = sec.section_name.clone();
            let ts = GraphNode::TabularSection {
                mdo_type: obj.mdo_type,
                object_name: object_name.clone(),
                section_name: section_name.clone(),
            };
            if seen_ts.insert((obj.mdo_type, key.clone(), section_lower.clone())) {
                edges.push(contains_edge(mdo.clone(), ts.clone()));
            }
            for col in cols {
                let col_lower = stdx::case::fold_lower_per_char(col);
                let col_name = sec
                    .cols
                    .entry(col_lower.clone())
                    .or_insert_with(|| crate::name::Name::new(col));
                if seen_ts_attr.insert((
                    obj.mdo_type,
                    key.clone(),
                    section_lower.clone(),
                    col_lower,
                )) {
                    edges.push(contains_edge(
                        ts.clone(),
                        GraphNode::TabularSectionAttribute {
                            mdo_type: obj.mdo_type,
                            object_name: object_name.clone(),
                            section_name: section_name.clone(),
                            attr_name: col_name.clone(),
                        },
                    ));
                }
            }
        }
    }
    edges
}
