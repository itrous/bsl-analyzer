use bsl_metadata::{MdObject, MdoType, ObjectBelonging, Uuid};
use rustc_hash::FxHashMap;
use stdx::case::{fold_lower_per_char, CaseExt};
use vfs::FileId;

use crate::{configs::ConfigsDatabase, name::Name};

/// Spelling only, never a resolver. The graph ID cannot distinguish two
/// independent owners in sibling roots, even when each file sees just one.
#[derive(Default)]
pub struct DeclaredNames(FxHashMap<(MdoType, String), Name>);

#[derive(Default)]
struct Candidate {
    owner: Option<Name>,
    base_uuid: Option<Uuid>,
    adopted_target: Option<Uuid>,
    ambiguous: bool,
}

impl Candidate {
    fn observe(
        &mut self,
        name: &str,
        belonging: ObjectBelonging,
        base: bool,
        uuid: Option<Uuid>,
        extends_uuid: Option<Uuid>,
    ) {
        match belonging {
            ObjectBelonging::Own if self.owner.is_none() => {
                self.owner = Some(Name::new(name));
                self.base_uuid = base.then_some(uuid).flatten();
            }
            ObjectBelonging::Adopted => match extends_uuid {
                Some(target)
                    if self.adopted_target.is_none() || self.adopted_target == Some(target) =>
                {
                    self.adopted_target = Some(target);
                }
                _ => self.ambiguous = true,
            },
            _ => self.ambiguous = true,
        }
    }

    fn finish(self) -> Option<Name> {
        // Every adopted overlay must prove it targets the single base owner's UUID.
        if self.ambiguous
            || self.adopted_target.is_some_and(|target| self.base_uuid != Some(target))
        {
            None
        } else {
            self.owner
        }
    }
}

impl DeclaredNames {
    pub fn collect(db: &dyn ConfigsDatabase) -> Self {
        let mut candidates = FxHashMap::default();
        for visible in db.configurations_inventory() {
            let mut observe = |kind, name: &str, belonging, uuid, extends_uuid| {
                let folded = name.fold_lower();
                let ambiguous = folded != fold_lower_per_char(name);
                let entry: &mut Candidate = candidates.entry((kind, folded)).or_default();
                entry.ambiguous |= ambiguous;
                entry.observe(name, belonging, visible.name.is_none(), uuid, extends_uuid);
            };
            for obj in visible.configuration.metadata_objects() {
                observe(
                    obj.mdo_type,
                    &obj.name,
                    obj.object_belonging(),
                    obj.uuid().copied(),
                    obj.extends_uuid().copied(),
                );
            }
            for reg in visible.configuration.registers() {
                observe(
                    reg.mdo_type(),
                    reg.name(),
                    reg.object_belonging(),
                    Some(*reg.uuid()),
                    reg.extends_uuid().copied(),
                );
            }
        }
        Self(
            candidates
                .into_iter()
                .filter_map(|(key, candidate)| candidate.finish().map(|name| (key, name)))
                .collect(),
        )
    }

    pub(crate) fn get(&self, key: &(MdoType, String)) -> Option<&Name> {
        self.0.get(key)
    }

    pub fn canonical_name(&self, kind: MdoType, name: &str) -> Option<&str> {
        self.0.get(&(kind, name.fold_lower())).map(Name::as_str)
    }

    /// Exact owner segments for checking references absent from a new projection.
    pub fn owners(&self) -> impl Iterator<Item = (&'static str, &str)> {
        self.0.iter().map(|((kind, _), name)| (kind.english_name(), name.as_str()))
    }

    /// Check whether every `(english_type, name)` owner ID is still confirmed by the
    /// metadata declarations (including roles, subsystems and common modules discovered
    /// outside the object/register catalog). Enumerates each auxiliary family at most once
    /// per batch and returns the first unconfirmed owner.
    pub fn first_unconfirmed_metadata_owner<'a>(
        &self,
        db: &dyn ConfigsDatabase,
        representative: FileId,
        owners: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Option<(&'a str, &'a str)> {
        let mut roles = None;
        let mut subsystems = None;
        let mut inventory = None;
        for (english_type, name) in owners {
            let Ok(kind) = english_type.parse::<MdoType>() else {
                return Some((english_type, name));
            };
            let confirmed = match kind {
                MdoType::Role => {
                    let list = roles.get_or_insert_with(|| db.enumerate_roles(representative));
                    exact_unique_match(list.iter().map(|r| r.name()), name)
                }
                MdoType::Subsystem => {
                    let list =
                        subsystems.get_or_insert_with(|| db.enumerate_subsystems(representative));
                    let mut matched = false;
                    for s in list.iter() {
                        let addr = s.address();
                        if stdx::case::eq_ignore_case(addr, name) {
                            let tail = addr.rsplit(".Subsystem.").next().unwrap_or(addr);
                            if addr != name || tail != s.name() {
                                matched = false;
                                break;
                            }
                            matched = true;
                        }
                    }
                    matched
                }
                MdoType::CommonModule => {
                    let inv = inventory.get_or_insert_with(|| db.configurations_inventory());
                    exact_unique_match(
                        inv.iter().flat_map(|c| {
                            c.configuration.common_modules().iter().map(|m| m.name())
                        }),
                        name,
                    )
                }
                _ => self.canonical_name(kind, name) == Some(name),
            };
            if !confirmed {
                return Some((english_type, name));
            }
        }
        None
    }
}

fn exact_unique_match<'a>(names: impl IntoIterator<Item = &'a str>, target: &str) -> bool {
    let mut matched = false;
    for name in names {
        if stdx::case::eq_ignore_case(name, target) {
            if name != target {
                return false;
            }
            matched = true;
        }
    }
    matched
}

impl super::GraphBuildState {
    pub fn for_db(db: &dyn ConfigsDatabase) -> Self {
        Self { mdo_canonical: crate::queries::MdoCanonical::for_db(db), ..Self::default() }
    }

    pub fn into_declared_names(self) -> DeclaredNames {
        self.mdo_canonical.declared
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ObjectBelonging::{Adopted, Own, Unknown};

    #[test]
    fn base_spelling_survives_overlays_in_either_order() {
        let base_id = Uuid::from_u128(1);
        for reverse in [false, true] {
            let mut entries = [
                ("Номенклатура", Own, true, Some(base_id), None),
                ("НОМЕНКЛАТУРА", Adopted, false, None, Some(base_id)),
            ];
            if reverse {
                entries.reverse();
            }
            let mut candidate = Candidate::default();
            for (name, belonging, base, uuid, extends_uuid) in entries {
                candidate.observe(name, belonging, base, uuid, extends_uuid);
            }
            assert_eq!(candidate.finish().unwrap().as_str(), "Номенклатура");
        }
    }

    #[test]
    fn adopted_overlay_must_match_base_uuid() {
        let base_id = Uuid::from_u128(1);
        let other_id = Uuid::from_u128(99);
        for (base_uuid, ext_target) in
            [(Some(base_id), Some(other_id)), (None, Some(base_id)), (Some(base_id), None)]
        {
            let mut candidate = Candidate::default();
            candidate.observe("Заказ", Own, true, base_uuid, None);
            candidate.observe("ЗАКАЗ", Adopted, false, None, ext_target);
            assert!(candidate.finish().is_none());
        }
    }

    #[test]
    fn unrelated_owners_or_unproven_overlays_cannot_pin_a_graph_id() {
        let id = Uuid::from_u128(1);
        for entries in [
            vec![(Own, Some(id), None), (Own, Some(id), None)],
            vec![(Adopted, None, Some(id))],
            vec![(Own, Some(id), None), (Adopted, None, Some(id))],
            vec![(Unknown, Some(id), None)],
        ] {
            let mut candidate = Candidate::default();
            for (belonging, uuid, extends_uuid) in entries {
                candidate.observe("Goods", belonging, false, uuid, extends_uuid);
            }
            assert!(candidate.finish().is_none());
        }
    }
}
