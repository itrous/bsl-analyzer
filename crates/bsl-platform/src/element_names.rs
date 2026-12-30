//! Corrections of the names a corpus gives to platform elements: the
//! `element_name_corrections` and `property_name_aliases` sections of the curated
//! overlays.
//!
//! The installed help and the EDT model repeat the same misspelt names, so they are
//! corrected in every corpus. The sections are applied after all the others: those address
//! an element by the name the corpus gives it.

use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;
use smol_str::SmolStr;
use stdx::case::{eq_ignore_case, CaseExt};

use crate::overlays::{
    element_name_correction_entries, property_name_alias_entries, require_only_fields,
    required_string, ExtractedPrefixIndex, OverlayError,
};
use crate::snapshot::PlatformSnapshot;
use crate::types::{MethodParam, PlatformProperty, PlatformType};
use crate::MemberSurfaceAttestation;

/// A misspelt pair of names: `(russian_name, english_name)` as the corpus has them.
type NamePair = (String, String);

#[derive(Debug, Clone)]
struct Correction {
    russian: String,
    english: String,
}

#[derive(Debug, Clone)]
struct PropertyAlias {
    owner: String,
    russian: String,
    english_names: Vec<String>,
}

/// Parsed `element_name_corrections` and `property_name_aliases` overlay sections.
#[derive(Debug, Default)]
pub(crate) struct ElementNames {
    corrections: FxHashMap<NamePair, Correction>,
    aliases: Vec<PropertyAlias>,
    #[cfg(test)]
    correction_entry_count: usize,
}

impl ElementNames {
    pub(crate) fn parse(overlays: &str) -> Result<Self, OverlayError> {
        let correction_entries = element_name_correction_entries(overlays)?;
        let alias_entries = property_name_alias_entries(overlays)?;

        let mut corrections = FxHashMap::default();
        for (index, entry) in correction_entries.iter().enumerate() {
            let context = format!("element name correction {index}");
            let invalid = |message: String| OverlayError(format!("{context} {message}"));
            let entry = entry.as_object().ok_or_else(|| invalid("must be an object".to_owned()))?;
            require_only_fields(entry, &["elements", "evidence_source", "rationale"], &context)?;
            required_string(entry, "evidence_source", index)?;
            required_string(entry, "rationale", index)?;
            let elements = entry
                .get("elements")
                .and_then(Value::as_array)
                .filter(|elements| !elements.is_empty())
                .ok_or_else(|| invalid("elements must be a non-empty array".to_owned()))?;
            for element in elements {
                let element = element
                    .as_object()
                    .ok_or_else(|| invalid("elements must be objects".to_owned()))?;
                require_only_fields(
                    element,
                    &[
                        "russian_name",
                        "english_name",
                        "platform_russian_name",
                        "platform_english_name",
                    ],
                    &context,
                )?;
                let russian = required_string(element, "russian_name", index)?;
                let english = required_string(element, "english_name", index)?;
                let corrected = |field: &str, wrong: &str| match element.get(field) {
                    None => Ok(wrong.to_owned()),
                    Some(_) => required_string(element, field, index),
                };
                let target_ru = corrected("platform_russian_name", &russian)?;
                let target_en = corrected("platform_english_name", &english)?;
                if target_ru == russian && target_en == english {
                    return Err(invalid(format!("changes nothing in {english}")));
                }
                let pair = (russian, english);
                let correction = Correction { russian: target_ru, english: target_en };
                if corrections.insert(pair.clone(), correction).is_some() {
                    return Err(invalid(format!("repeats {}", pair.0)));
                }
            }
        }

        let mut aliases = Vec::with_capacity(alias_entries.len());
        for (index, entry) in alias_entries.iter().enumerate() {
            let context = format!("property name alias {index}");
            let entry = entry
                .as_object()
                .ok_or_else(|| OverlayError(format!("{context} must be an object")))?;
            require_only_fields(
                entry,
                &["type", "russian_name", "english_names", "evidence_source", "rationale"],
                &context,
            )?;
            required_string(entry, "evidence_source", index)?;
            required_string(entry, "rationale", index)?;
            let owner = required_string(entry, "type", index)?;
            let russian = required_string(entry, "russian_name", index)?;
            let raw_names = entry
                .get("english_names")
                .and_then(Value::as_array)
                .filter(|names| names.len() > 1)
                .ok_or_else(|| {
                    OverlayError(format!("{context} english_names must be two or more strings"))
                })?;
            let mut english_names = Vec::with_capacity(raw_names.len());
            let mut seen = FxHashSet::default();
            for raw in raw_names {
                let name =
                    raw.as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| {
                        OverlayError(format!(
                            "{context} english_names must be two or more non-empty strings"
                        ))
                    })?;
                if !seen.insert(name.fold_lower()) {
                    return Err(OverlayError(format!("{context} english_names repeats {name}")));
                }
                english_names.push(name.to_owned());
            }
            aliases.push(PropertyAlias { owner, russian, english_names });
        }

        Ok(Self {
            corrections,
            aliases,
            #[cfg(test)]
            correction_entry_count: correction_entries.len(),
        })
    }

    /// Corrects the names of a decoded `PlatformSnapshot` in place.
    ///
    /// Runs after all other overlay sections, so every earlier section addresses elements by
    /// their corpus names while attestations and ID-keyed effects follow the renamed elements.
    pub(crate) fn apply_to_snapshot(&self, snapshot: &mut PlatformSnapshot) {
        if !self.corrections.is_empty() {
            self.correct_types(snapshot);
            self.correct_methods(snapshot);
            self.correct_global_functions(snapshot);
            self.correct_properties(snapshot);
        }
        if !self.aliases.is_empty() {
            self.add_property_aliases(snapshot);
        }
    }

    /// Corrects a `(ru, en)` global catalog symbol pair if a correction matches it.
    pub(crate) fn correct_global_symbol<'a>(
        &'a self,
        ru: &'a str,
        en: &'a str,
    ) -> (&'a str, &'a str) {
        match self.corrections.get(&(ru.to_owned(), en.to_owned())) {
            Some(c) => (c.russian.as_str(), c.english.as_str()),
            None => (ru, en),
        }
    }

    /// Number of overlay entries across both sections.
    #[cfg(test)]
    pub(crate) fn entry_count(&self) -> usize {
        self.correction_entry_count + self.aliases.len()
    }

    fn correct_types(&self, snapshot: &mut PlatformSnapshot) {
        let mut source_en_counts: FxHashMap<String, usize> = FxHashMap::default();
        let mut taken: FxHashMap<String, usize> = FxHashMap::default();
        for ty in &snapshot.types {
            let ru_key = ty.name.as_str().fold_lower();
            let en_key = ty.english_name.as_str().fold_lower();
            *source_en_counts.entry(en_key.clone()).or_default() += 1;
            *taken.entry(ru_key).or_default() += 1;
            *taken.entry(en_key).or_default() += 1;
        }

        let mut owner_en_renames: FxHashMap<String, SmolStr> = FxHashMap::default();
        let mut type_refs: FxHashMap<String, SmolStr> = FxHashMap::default();
        let mut ctor_syntax_renames: FxHashMap<SmolStr, (String, String)> = FxHashMap::default();

        for ty in &mut snapshot.types {
            let pair = (ty.name.to_string(), ty.english_name.to_string());
            let Some(corrected) = self.corrections.get(&pair) else { continue };
            let old_ru_key = ty.name.as_str().fold_lower();
            let old_en_key = ty.english_name.as_str().fold_lower();
            let new_ru_key = corrected.russian.as_str().fold_lower();
            let new_en_key = corrected.english.as_str().fold_lower();

            let ru_str_changed = corrected.russian != ty.name.as_str();
            let en_str_changed = corrected.english != ty.english_name.as_str();
            let ru_key_changed = old_ru_key != new_ru_key;
            let en_key_changed = old_en_key != new_en_key;

            // Cannot safely re-parent members if two corpus types share the old English name.
            if en_str_changed && source_en_counts.get(&old_en_key).copied().unwrap_or(0) > 1 {
                continue;
            }
            if ru_key_changed && key_collides(&taken, &new_ru_key, &old_ru_key, &old_en_key) {
                continue;
            }
            if en_key_changed && key_collides(&taken, &new_en_key, &old_ru_key, &old_en_key) {
                continue;
            }

            if ru_key_changed {
                decrement_count(&mut taken, &old_ru_key);
                *taken.entry(new_ru_key).or_default() += 1;
            }
            if en_key_changed {
                decrement_count(&mut taken, &old_en_key);
                *taken.entry(new_en_key).or_default() += 1;
            }
            if ru_str_changed {
                type_refs.insert(pair.0.clone(), SmolStr::new(&corrected.russian));
            }
            if en_str_changed {
                owner_en_renames.insert(pair.1.clone(), SmolStr::new(&corrected.english));
                type_refs.insert(pair.1.clone(), SmolStr::new(&corrected.english));
            }
            let new_en = SmolStr::new(&corrected.english);
            if ru_str_changed {
                ctor_syntax_renames.insert(new_en.clone(), (pair.0, corrected.russian.clone()));
            }
            ty.name = SmolStr::new(&corrected.russian);
            ty.english_name = new_en;
        }

        if !owner_en_renames.is_empty() {
            for method in &mut snapshot.methods {
                if let Some(new_owner) = owner_en_renames.get(method.type_name.as_str()) {
                    method.type_name = new_owner.clone();
                }
            }
            for prop in &mut snapshot.properties {
                if let Some(new_owner) = owner_en_renames.get(prop.type_name.as_str()) {
                    prop.type_name = new_owner.clone();
                }
            }
            for ctor in &mut snapshot.constructors {
                if let Some(new_owner) = owner_en_renames.get(ctor.type_name.as_str()) {
                    ctor.type_name = new_owner.clone();
                }
            }
            for attestation in &mut snapshot.member_surface_attestations {
                if let Some(new_owner) = owner_en_renames.get(attestation.type_name.as_str()) {
                    attestation.type_name = new_owner.to_string();
                }
            }
        }

        if !type_refs.is_empty() {
            recompute_bare_aliases(&snapshot.types, &mut snapshot.member_surface_attestations);
            for ty in &mut snapshot.types {
                rewrite_smol_list(&mut ty.iter_element_types, &type_refs);
            }
            for method in &mut snapshot.methods {
                rewrite_opt_type(&mut method.return_type, &type_refs);
                rewrite_params(&mut method.parameters, &type_refs);
                for variant in &mut method.variants {
                    rewrite_params(&mut variant.parameters, &type_refs);
                }
            }
            for func in &mut snapshot.global_functions {
                rewrite_opt_type(&mut func.return_type, &type_refs);
                rewrite_params(&mut func.parameters, &type_refs);
                for variant in &mut func.variants {
                    rewrite_params(&mut variant.parameters, &type_refs);
                }
            }
            for prop in &mut snapshot.properties {
                rewrite_smol_list(&mut prop.property_types, &type_refs);
            }
            for ctor in &mut snapshot.constructors {
                rewrite_params(&mut ctor.parameters, &type_refs);
            }
        }

        if !ctor_syntax_renames.is_empty() {
            let ctor_owner: FxHashMap<u32, SmolStr> =
                snapshot.constructors.iter().map(|c| (c.id, c.type_name.clone())).collect();
            for docs in &mut snapshot.constructor_docs {
                let Some(owner) = ctor_owner.get(&docs.constructor_id) else { continue };
                if let Some((old_ru, new_ru)) = ctor_syntax_renames.get(owner) {
                    docs.syntax = replace_identifier_token(&docs.syntax, old_ru, new_ru);
                }
            }
        }
    }

    fn correct_methods(&self, snapshot: &mut PlatformSnapshot) {
        let mut taken: FxHashMap<(String, String), usize> = FxHashMap::default();
        for m in &snapshot.methods {
            let owner = m.type_name.as_str().fold_lower();
            *taken.entry((owner.clone(), m.name.as_str().fold_lower())).or_default() += 1;
            *taken.entry((owner, m.english_name.as_str().fold_lower())).or_default() += 1;
        }

        let mut syntax_renames: FxHashMap<u32, (String, String)> = FxHashMap::default();
        for m in &mut snapshot.methods {
            let pair = (m.name.to_string(), m.english_name.to_string());
            let Some(corrected) = self.corrections.get(&pair) else { continue };
            let owner = m.type_name.as_str().fold_lower();
            let old_ru_key = (owner.clone(), m.name.as_str().fold_lower());
            let old_en_key = (owner.clone(), m.english_name.as_str().fold_lower());
            let new_ru_key = (owner.clone(), corrected.russian.as_str().fold_lower());
            let new_en_key = (owner, corrected.english.as_str().fold_lower());

            let ru_str_changed = corrected.russian != m.name.as_str();
            let ru_key_changed = old_ru_key.1 != new_ru_key.1;
            let en_key_changed = old_en_key.1 != new_en_key.1;
            if ru_key_changed && key_collides(&taken, &new_ru_key, &old_ru_key, &old_en_key) {
                continue;
            }
            if en_key_changed && key_collides(&taken, &new_en_key, &old_ru_key, &old_en_key) {
                continue;
            }
            if ru_key_changed {
                decrement_count(&mut taken, &old_ru_key);
                *taken.entry(new_ru_key).or_default() += 1;
            }
            if en_key_changed {
                decrement_count(&mut taken, &old_en_key);
                *taken.entry(new_en_key).or_default() += 1;
            }
            if ru_str_changed {
                syntax_renames.insert(m.id, (pair.0, corrected.russian.clone()));
            }
            m.name = SmolStr::new(&corrected.russian);
            m.english_name = SmolStr::new(&corrected.english);
        }

        if !syntax_renames.is_empty() {
            for docs in &mut snapshot.method_docs {
                if let Some((old_ru, new_ru)) = syntax_renames.get(&docs.method_id) {
                    docs.syntax = replace_identifier_token(&docs.syntax, old_ru, new_ru);
                }
            }
        }
    }

    fn correct_global_functions(&self, snapshot: &mut PlatformSnapshot) {
        let mut taken: FxHashMap<String, usize> = FxHashMap::default();
        for f in &snapshot.global_functions {
            *taken.entry(f.name.as_str().fold_lower()).or_default() += 1;
            *taken.entry(f.english_name.as_str().fold_lower()).or_default() += 1;
        }

        let mut syntax_renames: FxHashMap<u32, (String, String)> = FxHashMap::default();
        let mut any_ru_changed = false;
        let mut final_ru_for_old_key: FxHashMap<String, Vec<String>> = FxHashMap::default();
        for f in &mut snapshot.global_functions {
            let old_ru_key = f.name.as_str().fold_lower();
            let pair = (f.name.to_string(), f.english_name.to_string());
            if let Some(corrected) = self.corrections.get(&pair) {
                let old_en_key = f.english_name.as_str().fold_lower();
                let new_ru_key = corrected.russian.as_str().fold_lower();
                let new_en_key = corrected.english.as_str().fold_lower();

                let ru_str_changed = corrected.russian != f.name.as_str();
                let ru_key_changed = old_ru_key != new_ru_key;
                let en_key_changed = old_en_key != new_en_key;
                let blocked = (ru_key_changed
                    && key_collides(&taken, &new_ru_key, &old_ru_key, &old_en_key))
                    || (en_key_changed
                        && key_collides(&taken, &new_en_key, &old_ru_key, &old_en_key));
                if !blocked {
                    if ru_key_changed {
                        decrement_count(&mut taken, &old_ru_key);
                        *taken.entry(new_ru_key).or_default() += 1;
                    }
                    if en_key_changed {
                        decrement_count(&mut taken, &old_en_key);
                        *taken.entry(new_en_key).or_default() += 1;
                    }
                    if ru_str_changed {
                        syntax_renames.insert(f.id, (pair.0, corrected.russian.clone()));
                        any_ru_changed = true;
                    }
                    f.name = SmolStr::new(&corrected.russian);
                    f.english_name = SmolStr::new(&corrected.english);
                }
            }
            let targets = final_ru_for_old_key.entry(old_ru_key).or_default();
            if !targets.iter().any(|t| t == f.name.as_str()) {
                targets.push(f.name.to_string());
            }
        }

        if !syntax_renames.is_empty() {
            for docs in &mut snapshot.global_function_docs {
                if let Some((old_ru, new_ru)) = syntax_renames.get(&docs.method_id) {
                    docs.syntax = replace_identifier_token(&docs.syntax, old_ru, new_ru);
                }
            }
        }
        if any_ru_changed {
            for attestation in &mut snapshot.parameter_passing_attestations {
                let mut rebuilt = Vec::with_capacity(attestation.unverified_functions.len());
                for old_name in &attestation.unverified_functions {
                    match final_ru_for_old_key.get(&old_name.as_str().fold_lower()) {
                        Some(targets) => {
                            for target in targets {
                                if !rebuilt.iter().any(|e| e == target) {
                                    rebuilt.push(target.clone());
                                }
                            }
                        }
                        None => {
                            if !rebuilt.iter().any(|e| e == old_name) {
                                rebuilt.push(old_name.clone());
                            }
                        }
                    }
                }
                attestation.unverified_functions = rebuilt;
            }
        }
    }

    fn correct_properties(&self, snapshot: &mut PlatformSnapshot) {
        let mut taken: FxHashMap<(String, String), usize> = FxHashMap::default();
        for p in &snapshot.properties {
            let owner = p.type_name.as_str().fold_lower();
            *taken.entry((owner.clone(), p.name.as_str().fold_lower())).or_default() += 1;
            *taken.entry((owner, p.english_name.as_str().fold_lower())).or_default() += 1;
        }

        for p in &mut snapshot.properties {
            let pair = (p.name.to_string(), p.english_name.to_string());
            let Some(corrected) = self.corrections.get(&pair) else { continue };
            let owner = p.type_name.as_str().fold_lower();
            let old_ru_key = (owner.clone(), p.name.as_str().fold_lower());
            let old_en_key = (owner.clone(), p.english_name.as_str().fold_lower());
            let new_ru_key = (owner.clone(), corrected.russian.as_str().fold_lower());
            let new_en_key = (owner, corrected.english.as_str().fold_lower());

            let ru_key_changed = old_ru_key.1 != new_ru_key.1;
            let en_key_changed = old_en_key.1 != new_en_key.1;
            if ru_key_changed && key_collides(&taken, &new_ru_key, &old_ru_key, &old_en_key) {
                continue;
            }
            if en_key_changed && key_collides(&taken, &new_en_key, &old_ru_key, &old_en_key) {
                continue;
            }
            if ru_key_changed {
                decrement_count(&mut taken, &old_ru_key);
                *taken.entry(new_ru_key).or_default() += 1;
            }
            if en_key_changed {
                decrement_count(&mut taken, &old_en_key);
                *taken.entry(new_en_key).or_default() += 1;
            }
            p.name = SmolStr::new(&corrected.russian);
            p.english_name = SmolStr::new(&corrected.english);
        }
    }

    /// Attaches missing English lookup aliases to the canonical property record without creating
    /// duplicate property rows or shadowing any other property of the same owner type.
    fn add_property_aliases(&self, snapshot: &mut PlatformSnapshot) {
        for alias in &self.aliases {
            let mut owner_taken: FxHashSet<String> = snapshot
                .properties
                .iter()
                .filter(|p| eq_ignore_case(p.type_name.as_str(), &alias.owner))
                .flat_map(|p| {
                    [p.name.as_str().fold_lower(), p.english_name.as_str().fold_lower()]
                        .into_iter()
                        .chain(p.english_aliases.iter().map(|a| a.as_str().fold_lower()))
                })
                .collect();

            let Some(target) = snapshot.properties.iter_mut().find(|p| {
                eq_ignore_case(p.type_name.as_str(), &alias.owner)
                    && eq_ignore_case(p.name.as_str(), &alias.russian)
            }) else {
                continue;
            };
            for name in &alias.english_names {
                if owner_taken.insert(name.fold_lower()) {
                    target.english_aliases.push(SmolStr::new(name));
                }
            }
        }
    }
}

/// Indexes additional English property aliases after primary property names so an alias never
/// shadows another property's primary name.
pub(crate) fn index_property_aliases(
    properties: &[PlatformProperty],
    type_en_to_ru: &FxHashMap<SmolStr, SmolStr>,
    properties_by_name: &mut FxHashMap<(SmolStr, SmolStr), usize>,
) {
    for (idx, prop) in properties.iter().enumerate() {
        if prop.english_aliases.is_empty() {
            continue;
        }
        let en_type_key: SmolStr = prop.type_name.fold_lower().into();
        let ru_type_key = type_en_to_ru.get(&en_type_key);
        for alias in &prop.english_aliases {
            let alias_key: SmolStr = alias.fold_lower().into();
            properties_by_name.entry((en_type_key.clone(), alias_key.clone())).or_insert(idx);
            if let Some(ru_type_key) = ru_type_key {
                properties_by_name.entry((ru_type_key.clone(), alias_key)).or_insert(idx);
            }
        }
    }
}

/// Indexes additional English aliases of global-context properties without shadowing primary names.
pub(crate) fn index_global_property_aliases(
    properties: &[PlatformProperty],
    global_owner: &str,
    global_properties_by_name: &mut FxHashMap<SmolStr, usize>,
) {
    for (idx, prop) in properties.iter().enumerate() {
        if prop.type_name.as_str() != global_owner || prop.english_aliases.is_empty() {
            continue;
        }
        for alias in &prop.english_aliases {
            let alias_key: SmolStr = alias.fold_lower().into();
            global_properties_by_name.entry(alias_key).or_insert(idx);
        }
    }
}

fn key_collides<K: Eq + std::hash::Hash>(
    taken: &FxHashMap<K, usize>,
    new_key: &K,
    old_ru_key: &K,
    old_en_key: &K,
) -> bool {
    let self_count = usize::from(new_key == old_ru_key) + usize::from(new_key == old_en_key);
    taken.get(new_key).copied().unwrap_or(0) > self_count
}

fn recompute_bare_aliases(types: &[PlatformType], attestations: &mut [MemberSurfaceAttestation]) {
    if !attestations.iter().any(|att| !att.bare_aliases.is_empty()) {
        return;
    }
    let index = ExtractedPrefixIndex::from_type_names(
        types.iter().map(|t| (t.name.as_str(), t.english_name.as_str())),
    );
    for att in attestations {
        if att.bare_aliases.is_empty() {
            continue;
        }
        let Some(ty) = types.iter().find(|t| t.english_name.as_str() == att.type_name.as_str())
        else {
            continue;
        };
        att.bare_aliases = index.bare_aliases_for(ty.name.as_str(), ty.english_name.as_str());
    }
}

fn decrement_count<K: Eq + std::hash::Hash>(map: &mut FxHashMap<K, usize>, key: &K) {
    if let Some(count) = map.get_mut(key) {
        *count = count.saturating_sub(1);
    }
}

fn rewrite_type_list(raw: &str, renames: &FxHashMap<String, SmolStr>) -> Option<SmolStr> {
    let mut changed = false;
    let mut out = String::with_capacity(raw.len());
    let mut start = 0;
    for (idx, ch) in raw.char_indices() {
        if ch == ',' || ch == ';' {
            append_rewritten_alt(&raw[start..idx], renames, &mut out, &mut changed);
            out.push(ch);
            start = idx + ch.len_utf8();
        }
    }
    append_rewritten_alt(&raw[start..], renames, &mut out, &mut changed);
    changed.then(|| SmolStr::new(out))
}

fn append_rewritten_alt(
    segment: &str,
    renames: &FxHashMap<String, SmolStr>,
    out: &mut String,
    changed: &mut bool,
) {
    let trimmed = segment.trim();
    if let Some(replacement) = renames.get(trimmed) {
        let lead = segment.find(trimmed).unwrap_or(0);
        let trail = lead + trimmed.len();
        out.push_str(&segment[..lead]);
        out.push_str(replacement);
        out.push_str(&segment[trail..]);
        *changed = true;
    } else {
        out.push_str(segment);
    }
}

fn rewrite_opt_type(slot: &mut Option<SmolStr>, renames: &FxHashMap<String, SmolStr>) {
    if let Some(current) = slot.as_deref() {
        if let Some(rewritten) = rewrite_type_list(current, renames) {
            *slot = Some(rewritten);
        }
    }
}

fn rewrite_smol_list(items: &mut [SmolStr], renames: &FxHashMap<String, SmolStr>) {
    for item in items {
        if let Some(rewritten) = rewrite_type_list(item.as_str(), renames) {
            *item = rewritten;
        }
    }
}

fn rewrite_params(params: &mut [MethodParam], renames: &FxHashMap<String, SmolStr>) {
    for param in params {
        rewrite_opt_type(&mut param.param_type, renames);
    }
}

fn is_ident_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// Replaces `old` with `new` only at identifier boundaries outside `<...>` parameter placeholders
/// in syntax templates.
fn replace_identifier_token(text: &str, old: &str, new: &str) -> String {
    if old.is_empty() || !text.contains(old) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut depth = 0usize;
    let mut pos = 0usize;
    let bytes = text.as_bytes();
    while pos < bytes.len() {
        let ch = text[pos..].chars().next().expect("valid utf-8 boundary");
        if ch == '<' {
            depth += 1;
            out.push(ch);
            pos += ch.len_utf8();
            continue;
        }
        if ch == '>' {
            depth = depth.saturating_sub(1);
            out.push(ch);
            pos += ch.len_utf8();
            continue;
        }
        if depth == 0 && text[pos..].starts_with(old) {
            let prev_is_ident = text[..pos].chars().next_back().is_some_and(is_ident_char);
            let after = pos + old.len();
            let next_is_ident = text[after..].chars().next().is_some_and(is_ident_char);
            if !prev_is_ident && !next_is_ident {
                out.push_str(new);
                pos = after;
                continue;
            }
        }
        out.push(ch);
        pos += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PlatformData;
    use serde_json::json;

    fn corpus_json() -> Vec<u8> {
        json!({
            "types": [
                {"name": "МеткаNDEF", "english_name": "TagNDEF"},
                {"name": "ВариантИспользовании", "english_name": "UseVariant"},
                {"name": "ВариантИспользованииРасширенный", "english_name": "UseVariantExt"},
                {"name": "Менеджер", "english_name": "Manager", "iter_element_types": ["ВариантИспользовании", "ВариантИспользованииРасширенный"]}
            ],
            "methods": [
                {"id": 1, "type_name": "TagNDEF", "name": "Прочесть", "english_name": "Read"},
                {
                    "id": 2, "type_name": "Manager", "name": "ПолучитьТела", "english_name": "GetTBodies",
                    "return_type": "Строка, ВариантИспользовании, ВариантИспользованииРасширенный, TagNDEF",
                    "parameters": [{"name": "ПолучитьТела", "param_type": "ВариантИспользовании"}],
                    "documentation": {"syntax": "ПолучитьТела(<ПолучитьТела>)"}
                }
            ],
            "global_functions": [
                {"id": 10, "name": "СократитьЖурналРегистрации", "english_name": "ReduceEventLog", "parameters": [{"name": "Граница"}]}
            ],
            "constructors": [
                {
                    "id": 1, "type_name": "TagNDEF",
                    "documentation": {"syntax": "Новый МеткаNDEF()"}
                },
                {
                    "id": 2, "type_name": "UseVariant",
                    "documentation": {"syntax": "Новый ВариантИспользовании(<ВариантИспользовании>)"}
                }
            ],
            "properties": [
                {"id": 7, "type_name": "Manager", "name": "Выбор", "english_name": "Multiselect"},
                {"id": 8, "type_name": "Manager", "name": "Режим", "english_name": "ExistingMode"}
            ]
        })
        .to_string()
        .into_bytes()
    }

    fn overlay_doc(elements: Value, aliases: Value) -> String {
        json!({
            "schema_version": 1,
            "method_parameter_overrides": [],
            "element_name_corrections": [
                {"elements": elements, "evidence_source": "a run", "rationale": "a wrong name"}
            ],
            "property_name_aliases": aliases
        })
        .to_string()
    }

    #[test]
    fn a_type_takes_its_members_references_by_boundaries_and_constructor_syntax() {
        let overlays = overlay_doc(
            json!([
                {"russian_name": "МеткаNDEF", "english_name": "TagNDEF", "platform_english_name": "NDEFTag"},
                {
                    "russian_name": "ВариантИспользовании", "english_name": "UseVariant",
                    "platform_russian_name": "ВариантИспользования"
                }
            ]),
            json!([]),
        );
        let snapshot =
            PlatformSnapshot::from_corpus_json_with_overlays(&corpus_json(), &overlays).unwrap();
        assert_eq!(snapshot.types[0].english_name, "NDEFTag");
        assert_eq!(snapshot.methods[0].type_name, "NDEFTag");
        assert_eq!(snapshot.constructors[0].type_name, "NDEFTag");
        assert_eq!(snapshot.types[1].name, "ВариантИспользования");
        assert_eq!(
            snapshot.types[3].iter_element_types,
            vec!["ВариантИспользования", "ВариантИспользованииРасширенный"]
        );
        assert_eq!(
            snapshot.methods[1].return_type.as_deref(),
            Some("Строка, ВариантИспользования, ВариантИспользованииРасширенный, NDEFTag")
        );
        assert_eq!(
            snapshot.methods[1].parameters[0].param_type.as_deref(),
            Some("ВариантИспользования")
        );
        assert_eq!(snapshot.methods[1].parameters[0].name, "ПолучитьТела");
        assert_eq!(
            snapshot.constructor_docs[1].syntax,
            "Новый ВариантИспользования(<ВариантИспользовании>)"
        );
    }

    #[test]
    fn member_syntax_updates_call_name_without_touching_parameter_placeholders() {
        let overlays = overlay_doc(
            json!([
                {
                    "russian_name": "ПолучитьТела", "english_name": "GetTBodies",
                    "platform_russian_name": "ПолучитьТело"
                },
                {"russian_name": "Прочесть", "english_name": "Load", "platform_english_name": "Get"}
            ]),
            json!([]),
        );
        let snapshot =
            PlatformSnapshot::from_corpus_json_with_overlays(&corpus_json(), &overlays).unwrap();
        assert_eq!(snapshot.methods[1].name, "ПолучитьТело");
        assert_eq!(snapshot.method_docs[0].syntax, "ПолучитьТело(<ПолучитьТела>)");
        assert_eq!(snapshot.methods[0].english_name, "Read", "another pair is another element");
    }

    #[test]
    fn type_collision_guards_handle_shared_russian_names_ambiguous_owners_and_two_targets() {
        let corpus = json!({
            "types": [
                {"name": "Тёзка", "english_name": "OldEn"},
                {"name": "Тёзка", "english_name": "OtherEn"},
                {"name": "Амбиг1", "english_name": "SharedEn"},
                {"name": "Амбиг2", "english_name": "SharedEn"},
                {"name": "Первый", "english_name": "First"},
                {"name": "Второй", "english_name": "Second"}
            ],
            "methods": [
                {"id": 1, "type_name": "SharedEn", "name": "М", "english_name": "M"}
            ],
            "global_functions": [],
            "constructors": [],
            "properties": []
        })
        .to_string()
        .into_bytes();

        let overlays = overlay_doc(
            json!([
                // Only English changes while Russian is shared with OtherEn: must apply.
                {"russian_name": "Тёзка", "english_name": "OldEn", "platform_english_name": "NewEn"},
                // SharedEn is ambiguous across two types: must skip so members aren't stolen.
                {"russian_name": "Амбиг1", "english_name": "SharedEn", "platform_english_name": "UniqEn"},
                // Both map to the same new name: first wins, second is skipped.
                {"russian_name": "Первый", "english_name": "First", "platform_russian_name": "Третий", "platform_english_name": "Third"},
                {"russian_name": "Второй", "english_name": "Second", "platform_russian_name": "Третий", "platform_english_name": "Third"}
            ]),
            json!([]),
        );
        let snapshot =
            PlatformSnapshot::from_corpus_json_with_overlays(&corpus, &overlays).unwrap();
        assert_eq!(snapshot.types[0].english_name, "NewEn");
        assert_eq!(snapshot.types[2].english_name, "SharedEn");
        assert_eq!(snapshot.methods[0].type_name, "SharedEn");
        assert_eq!(snapshot.types[4].name, "Третий");
        assert_eq!(snapshot.types[4].english_name, "Third");
        assert_eq!(snapshot.types[5].name, "Второй");
        assert_eq!(snapshot.types[5].english_name, "Second");
    }

    #[test]
    fn property_aliases_attach_to_single_record_and_do_not_shadow_other_properties() {
        let overlays = overlay_doc(
            json!([{"russian_name": "Нет", "english_name": "None", "platform_english_name": "No"}]),
            json!([{
                "type": "Manager",
                "russian_name": "Выбор",
                "english_names": ["Multiselect", "MultipleChoice", "ExistingMode"],
                "evidence_source": "a run",
                "rationale": "two names"
            }]),
        );
        let snapshot =
            PlatformSnapshot::from_corpus_json_with_overlays(&corpus_json(), &overlays).unwrap();
        assert_eq!(snapshot.properties.len(), 2, "must not duplicate property rows");
        assert_eq!(snapshot.properties[0].english_aliases, vec!["MultipleChoice"]);
        let data = PlatformData::from_help(crate::help::PlatformHelp {
            request: crate::help::PlatformHelpRequest::Bundled,
            snapshot,
            origin: None,
            missing_reason: None,
        });
        assert_eq!(data.get_property("Manager", "Multiselect").unwrap().id, 7);
        assert_eq!(data.get_property("Manager", "MultipleChoice").unwrap().id, 7);
        assert_eq!(data.get_property("Manager", "ExistingMode").unwrap().id, 8);
    }

    #[test]
    fn attestations_and_call_effects_follow_renamed_elements() {
        let overlays = json!({
            "schema_version": 1,
            "method_parameter_overrides": [],
            "type_member_surface_attestations": [{
                "type": "TagNDEF",
                "verified_against_version": "8.3.27",
                "evidence_source": "test",
                "rationale": "test"
            }],
            "parameter_passing_attestations": [{
                "scope": "global_context",
                "verified_against_version": "8.3.27",
                "unverified_functions": ["СократитьЖурналРегистрации"],
                "evidence_source": "test",
                "rationale": "test"
            }],
            "element_name_corrections": [{
                "elements": [
                    {"russian_name": "МеткаNDEF", "english_name": "TagNDEF", "platform_english_name": "NDEFTag"},
                    {
                        "russian_name": "СократитьЖурналРегистрации",
                        "english_name": "ReduceEventLog",
                        "platform_russian_name": "УсечьЖурналРегистрации",
                        "platform_english_name": "TruncateEventLog"
                    }
                ],
                "evidence_source": "test",
                "rationale": "test"
            }]
        })
        .to_string();

        let snapshot =
            PlatformSnapshot::from_corpus_json_with_overlays(&corpus_json(), &overlays).unwrap();
        assert_eq!(snapshot.member_surface_attestations[0].type_name, "NDEFTag");
        assert_eq!(
            snapshot.parameter_passing_attestations[0].unverified_functions,
            vec!["УсечьЖурналРегистрации"]
        );
    }

    #[test]
    fn entries_that_state_nothing_or_repeat_aliases_are_refused() {
        let pair = json!({"russian_name": "А", "english_name": "A", "platform_english_name": "B"});
        let valid_alias = json!([{
            "type": "Manager", "russian_name": "Выбор", "english_names": ["A", "B"],
            "evidence_source": "a run", "rationale": "two names"
        }]);
        let alias_with = |names: Value| {
            json!([{
                "type": "Manager", "russian_name": "Выбор", "english_names": names,
                "evidence_source": "a run", "rationale": "two names"
            }])
        };
        for (elements, aliases, message) in [
            (
                json!([]),
                valid_alias.clone(),
                "element name correction 0 elements must be a non-empty array",
            ),
            (
                json!([{"russian_name": "А", "english_name": "A"}]),
                valid_alias.clone(),
                "element name correction 0 changes nothing in A",
            ),
            (
                json!([pair.clone(), pair.clone()]),
                valid_alias,
                "element name correction 0 repeats А",
            ),
            (
                json!([pair.clone()]),
                alias_with(json!(["A"])),
                "property name alias 0 english_names must be two or more strings",
            ),
            (
                json!([pair.clone()]),
                alias_with(json!(["A", "a"])),
                "property name alias 0 english_names repeats a",
            ),
            (
                json!([pair.clone()]),
                alias_with(json!(["ОbjectEnd", "оbjectEnd"])),
                "property name alias 0 english_names repeats оbjectEnd",
            ),
            (
                json!([pair]),
                alias_with(json!(["A", "  "])),
                "property name alias 0 english_names must be two or more non-empty strings",
            ),
        ] {
            let error = ElementNames::parse(&overlay_doc(elements, aliases)).unwrap_err();
            assert_eq!(error.to_string(), message);
        }
    }

    #[test]
    fn case_only_rename_updates_member_owners_and_refs() {
        let overlays = overlay_doc(
            json!([{"russian_name": "МеткаNDEF", "english_name": "TagNDEF", "platform_english_name": "TagNdef"}]),
            json!([]),
        );
        let snapshot =
            PlatformSnapshot::from_corpus_json_with_overlays(&corpus_json(), &overlays).unwrap();
        assert_eq!(snapshot.types[0].english_name, "TagNdef");
        assert_eq!(snapshot.methods[0].type_name, "TagNdef");
        assert_eq!(snapshot.constructors[0].type_name, "TagNdef");
    }

    #[test]
    fn bilingual_collision_space_and_attestation_namesakes_and_bare_aliases_are_preserved() {
        let cross_lang = json!({
            "types": [{"name": "Менеджер", "english_name": "Manager"}],
            "properties": [
                {"id": 7, "type_name": "Manager", "name": "LeftBottom", "english_name": "Other"},
                {"id": 8, "type_name": "Manager", "name": "ЛевоНиз", "english_name": "BottomLeft"}
            ]
        });
        let overlays = overlay_doc(
            json!([{"russian_name": "ЛевоНиз", "english_name": "BottomLeft", "platform_english_name": "LeftBottom"}]),
            json!([]),
        );
        let snapshot = PlatformSnapshot::from_corpus_json_with_overlays(
            cross_lang.to_string().as_bytes(),
            &overlays,
        )
        .unwrap();
        let data = PlatformData::from_help(crate::help::PlatformHelp {
            request: crate::help::PlatformHelpRequest::Bundled,
            snapshot,
            origin: None,
            missing_reason: None,
        });
        assert_eq!(data.get_property("Manager", "LeftBottom").unwrap().id, 7);

        let namesake_corpus = json!({
            "global_functions": [
                {"id": 1, "name": "Проба", "english_name": "First"},
                {"id": 2, "name": "Проба", "english_name": "Second", "parameters": [{"name": "Х"}]}
            ]
        });
        let namesake_overlays = json!({
            "schema_version": 1,
            "method_parameter_overrides": [],
            "parameter_passing_attestations": [{
                "scope": "global_context",
                "verified_against_version": "8.3.27",
                "unverified_functions": ["Second"],
                "evidence_source": "run",
                "rationale": "test"
            }],
            "element_name_corrections": [{
                "elements": [{"russian_name": "Проба", "english_name": "First", "platform_russian_name": "Новая"}],
                "evidence_source": "run",
                "rationale": "test"
            }]
        });
        let namesake_snapshot = PlatformSnapshot::from_corpus_json_with_overlays(
            namesake_corpus.to_string().as_bytes(),
            &namesake_overlays.to_string(),
        )
        .unwrap();
        assert!(namesake_snapshot.parameter_passing_attestations[0]
            .unverified_functions
            .iter()
            .any(|n| n == "Проба"));

        let template_corpus = json!({
            "types": [{"name": "Объект.<Имя>", "english_name": "Old.<Name>"}]
        });
        let template_overlays = json!({
            "schema_version": 1,
            "method_parameter_overrides": [],
            "type_member_surface_attestations": [{
                "type": "Объект",
                "verified_against_version": "8.3.27",
                "evidence_source": "run",
                "rationale": "test"
            }],
            "element_name_corrections": [{
                "elements": [{"russian_name": "Объект.<Имя>", "english_name": "Old.<Name>", "platform_english_name": "New.<Name>"}],
                "evidence_source": "run",
                "rationale": "test"
            }]
        });
        let template_snapshot = PlatformSnapshot::from_corpus_json_with_overlays(
            template_corpus.to_string().as_bytes(),
            &template_overlays.to_string(),
        )
        .unwrap();
        assert_eq!(
            template_snapshot.member_surface_attestations[0].bare_aliases,
            ["объект", "new"]
        );

        let reused_name_corpus = json!({
            "global_functions": [
                {"id": 1, "name": "Первая", "english_name": "First"},
                {"id": 2, "name": "Вторая", "english_name": "Second", "parameters": [{"name": "Х"}]}
            ]
        });
        let reused_name_overlays = json!({
            "schema_version": 1,
            "method_parameter_overrides": [],
            "parameter_passing_attestations": [{
                "scope": "global_context",
                "verified_against_version": "8.3.27",
                "unverified_functions": ["First"],
                "evidence_source": "run",
                "rationale": "test"
            }],
            "element_name_corrections": [{
                "elements": [
                    {"russian_name": "Первая", "english_name": "First", "platform_russian_name": "Новая"},
                    {"russian_name": "Вторая", "english_name": "Second", "platform_russian_name": "Первая"}
                ],
                "evidence_source": "run",
                "rationale": "test"
            }]
        });
        let reused_snapshot = PlatformSnapshot::from_corpus_json_with_overlays(
            reused_name_corpus.to_string().as_bytes(),
            &reused_name_overlays.to_string(),
        )
        .unwrap();
        assert_eq!(
            reused_snapshot.parameter_passing_attestations[0].unverified_functions,
            ["Новая"]
        );
    }
}
