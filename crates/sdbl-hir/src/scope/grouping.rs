use std::borrow::Cow;
use stdx::case::{eq_ignore_case, CaseExt};

use super::{Scope, ScopeFrame};
use crate::hir::{FieldDef, Name, TableRef};
use crate::types::SdblType;

/// True when `table` is an unaliased multi-part metadata source (`Справочник.Товары` /
/// `Catalog.Items`) and `parts` begins with that full source path followed by at least one field.
pub(crate) fn table_matches_full_path_prefix(table: &TableRef, parts: &[Name]) -> bool {
    if table.alias.is_some() || table.parts.len() < 2 || parts.len() <= table.parts.len() {
        return false;
    }
    let prefix = &parts[..table.parts.len()];
    let first_matches = eq_ignore_case(prefix[0].as_str(), table.parts[0].as_str())
        || matches!(
            (
                prefix[0].as_str().parse::<bsl_metadata::MdoType>(),
                table.parts[0].as_str().parse::<bsl_metadata::MdoType>(),
            ),
            (Ok(a), Ok(b)) if a == b
        );
    first_matches
        && prefix[1..]
            .iter()
            .zip(table.parts[1..].iter())
            .all(|(x, y)| eq_ignore_case(x.as_str(), y.as_str()))
}

impl Scope<'_> {
    /// True when `table`'s listed fields are exhaustive enough to prove that an unlisted bare
    /// column cannot come from `table`:
    /// - a derived table whose first `SELECT` projection has no `*`, parse error, or inline table
    ///   (later `UNION` branches inherit column names exclusively from the first projection);
    /// - a temporary table registered with `schema_complete`;
    /// - any resolved table with `field_model_complete()`.
    pub(crate) fn table_has_closed_fields(&self, table: &TableRef) -> bool {
        if let Some(first) = table.subquery.first() {
            let Some(resolved) = table.metadata.as_ref() else {
                return false;
            };
            if resolved.field_model_complete() {
                return true;
            }
            return self.metadata.is_none()
                && !first.select.fields.is_empty()
                && resolved.fields().len() == first.select.fields.len()
                && resolved.fields().iter().all(|f| !f.provisional);
        }
        if let Some(resolved) = table.metadata.as_ref() {
            if resolved.field_model_complete() {
                return true;
            }
            if matches!(resolved, crate::hir::ResolvedTable::TempTable { .. }) {
                return self
                    .find_temp_table(table.full_name.as_str())
                    .is_some_and(|tt| tt.schema_complete);
            }
        }
        false
    }

    /// True when `parts` resolves to a source or column belonging to an enclosing query frame
    /// (correlated subquery) rather than the current query frame — or when an unqualified column
    /// inside a correlated subquery cannot be disproven against an outer frame with an incomplete
    /// field model.
    pub(crate) fn is_outer_correlated_column(&self, parts: &[Name]) -> bool {
        let mut frames = self.alias_visible_frames();
        let Some(current) = frames.next() else {
            return false;
        };
        let outer: Vec<&ScopeFrame> = frames.collect();
        if outer.is_empty() || parts.is_empty() {
            return false;
        }

        let frame_matches_source = |frame: &ScopeFrame| -> bool {
            if parts.len() < 2 {
                return false;
            }
            let key = parts[0].as_str().fold_lower();
            if frame.tables.contains_key(&key) {
                return true;
            }
            frame.tables.values().any(|table| table_matches_full_path_prefix(table, parts))
        };

        if frame_matches_source(current) {
            return false;
        }
        if outer.iter().any(|frame| frame_matches_source(frame)) {
            return true;
        }

        // Neither frame matched `parts` as a qualified source alias/path: treat `parts[0]` as an
        // unqualified column name (possibly followed by dereferenced attributes like `Product.Price`).
        let head = parts[0].as_str();
        let in_current = current
            .tables
            .values()
            .any(|t| t.metadata.as_ref().is_some_and(|m| m.find_field(head).is_some()));
        if in_current {
            return false;
        }
        let in_outer = outer.iter().any(|frame| {
            frame
                .tables
                .values()
                .any(|t| t.metadata.as_ref().is_some_and(|m| m.find_field(head).is_some()))
        });
        if in_outer {
            return true;
        }

        // Without metadata, an outer frame's unresolved/incomplete source may own `head`, so do
        // not fabricate a grouping error on an unqualified name inside a correlated subquery.
        outer.iter().any(|frame| {
            frame
                .tables
                .values()
                .any(|t| t.metadata.as_ref().is_none_or(|m| !m.field_model_complete()))
        })
    }

    /// True when field chains `a` and `b` denote the same attribute path on `source`, matching
    /// bilingual Russian/English field synonyms (`Код`/`Code`, `Ссылка`/`Ref`) at every hop.
    ///
    /// Uses a zero-copy fast path for case-insensitive identical spellings and compares the exact
    /// set of matching `FieldDef`s at each hop so composite references never depend on branch order.
    pub(crate) fn field_chains_equivalent(
        &self,
        source: Option<&TableRef>,
        a: &[Name],
        b: &[Name],
    ) -> bool {
        if a.len() != b.len() {
            return false;
        }
        if a.iter().zip(b.iter()).all(|(x, y)| eq_ignore_case(x.as_str(), y.as_str())) {
            return true;
        }

        let mut current_fields: Option<Cow<'_, [FieldDef]>> =
            source.and_then(|s| s.metadata.as_ref()).map(|m| Cow::Borrowed(m.fields()));

        for (idx, (seg_a, seg_b)) in a.iter().zip(b.iter()).enumerate() {
            let Some(fields) = current_fields.as_deref() else {
                return eq_ignore_case(seg_a.as_str(), seg_b.as_str())
                    && a[idx + 1..]
                        .iter()
                        .zip(b[idx + 1..].iter())
                        .all(|(x, y)| eq_ignore_case(x.as_str(), y.as_str()));
            };

            let matched_types: Vec<SdblType> = if eq_ignore_case(seg_a.as_str(), seg_b.as_str()) {
                if idx + 1 == a.len() {
                    return true;
                }
                fields
                    .iter()
                    .filter(|f| f.matches_name(seg_a.as_str()))
                    .map(|f| f.ty.clone())
                    .collect()
            } else {
                let mut matched_any = false;
                let mut types = Vec::new();
                for f in fields {
                    let ma = f.matches_name(seg_a.as_str());
                    let mb = f.matches_name(seg_b.as_str());
                    if ma != mb {
                        return false;
                    }
                    if ma {
                        matched_any = true;
                        if idx + 1 < a.len() {
                            types.push(f.ty.clone());
                        }
                    }
                }
                if !matched_any {
                    return false;
                }
                if idx + 1 == a.len() {
                    return true;
                }
                types
            };

            let next_ty = if matched_types.len() == 1 {
                matched_types.into_iter().next().unwrap_or(SdblType::Unknown)
            } else {
                SdblType::merge_union(matched_types)
            };
            current_fields = match next_ty.unwrap_aggregate() {
                SdblType::Ref(mdo_ref) => self.resolve_ref_fields(mdo_ref).map(Cow::Owned),
                SdblType::Composite { types } => {
                    self.resolve_composite_fields(types).map(Cow::Owned)
                }
                SdblType::DefinedType { name, underlying_type } => {
                    self.resolve_defined_type_fields(name, underlying_type).map(Cow::Owned)
                }
                SdblType::TabularSectionRef { parent_mdo_type, parent_mdo_name, ts_name } => self
                    .resolve_tabular_section_fields(*parent_mdo_type, parent_mdo_name, ts_name)
                    .map(Cow::Owned),
                _ => None,
            };
        }
        true
    }
}
