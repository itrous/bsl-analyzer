use bsl_metadata::{MdoType, ObjectBelonging};
use rustc_hash::FxHashMap;
use stdx::case::{fold_lower_per_char, CaseExt};

use crate::{configs::ConfigsDatabase, name::Name};

/// Spelling only, never a resolver. The graph ID cannot distinguish two
/// independent owners in sibling roots, even when each file sees just one.
#[derive(Default)]
pub struct DeclaredNames(FxHashMap<(MdoType, String), Name>);

#[derive(Default)]
struct Candidate {
    owner: Option<Name>,
    base: bool,
    adopted: bool,
    ambiguous: bool,
}

impl Candidate {
    fn observe(&mut self, name: &str, belonging: ObjectBelonging, base: bool) {
        match belonging {
            ObjectBelonging::Own if self.owner.is_none() => {
                self.owner = Some(Name::new(name));
                self.base = base;
            }
            ObjectBelonging::Adopted => self.adopted = true,
            _ => self.ambiguous = true,
        }
    }

    fn finish(self) -> Option<Name> {
        // Only the base is visible to every overlay without inspecting its dependency chain.
        if self.ambiguous || (self.adopted && !self.base) {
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
            let mut observe = |kind, name: &str, belonging| {
                let folded = name.fold_lower();
                let ambiguous = folded != fold_lower_per_char(name);
                let entry: &mut Candidate = candidates.entry((kind, folded)).or_default();
                entry.ambiguous |= ambiguous;
                entry.observe(name, belonging, visible.name.is_none());
            };
            for obj in visible.configuration.metadata_objects() {
                observe(obj.mdo_type, &obj.name, obj.object_belonging());
            }
            for reg in visible.configuration.registers() {
                observe(reg.mdo_type(), reg.name(), reg.object_belonging());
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

    /// Exact owner segments for checking references absent from a new projection.
    pub fn owners(&self) -> impl Iterator<Item = (&'static str, &str)> {
        self.0.iter().map(|((kind, _), name)| (kind.english_name(), name.as_str()))
    }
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
        for reverse in [false, true] {
            let mut entries = [("Номенклатура", Own, true), ("НОМЕНКЛАТУРА", Adopted, false)];
            if reverse {
                entries.reverse();
            }
            let mut candidate = Candidate::default();
            for (name, belonging, base) in entries {
                candidate.observe(name, belonging, base);
            }
            assert_eq!(candidate.finish().unwrap().as_str(), "Номенклатура");
        }
    }

    #[test]
    fn unrelated_owners_or_unproven_overlays_cannot_pin_a_graph_id() {
        for entries in [vec![Own, Own], vec![Adopted], vec![Own, Adopted], vec![Unknown]] {
            let mut candidate = Candidate::default();
            for belonging in entries {
                candidate.observe("Goods", belonging, false);
            }
            assert!(candidate.finish().is_none());
        }
    }
}
