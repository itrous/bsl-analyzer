use std::collections::HashMap;

use bsl_metadata::MdoType;
use stdx::case::CaseExt;

use crate::hir::{find_attr_field, FieldDef, Name, ResolvedTable};

/// A declared attribute a query reads. The section and the attribute are named as the
/// metadata declares them; the object, as the source that brought it in spells it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AttributeRead {
    pub mdo_type: MdoType,
    pub object_name: String,
    /// The tabular section the attribute is a column of. `None` for an attribute of the
    /// object itself, which may bear the same name as a column of one of its sections.
    pub section_name: Option<String>,
    pub attr_name: String,
}

impl AttributeRead {
    /// This read with its names case-folded: the identity under which two spellings of one
    /// attribute are the same read.
    pub fn case_folded(&self) -> Self {
        Self {
            mdo_type: self.mdo_type,
            object_name: self.object_name.fold_lower(),
            section_name: self.section_name.as_ref().map(|section| section.fold_lower()),
            attr_name: self.attr_name.fold_lower(),
        }
    }

    /// The key that puts reads in an order independent of how they were collected.
    pub fn sort_key(&self) -> impl Ord + '_ {
        (self.mdo_type.english_name(), &self.object_name, &self.section_name, &self.attr_name)
    }
}

/// The declared attribute behind a resolved field, or `None` for temp tables (no
/// metadata object) and standard fields. A virtual-table field names the declared
/// member it is derived from.
fn attribute_of(table: &ResolvedTable, field: &FieldDef) -> Option<AttributeRead> {
    if field.is_standard {
        return None;
    }
    let (mdo_type, name, section_name) = match table {
        ResolvedTable::Metadata { mdo_type, name, tabular_section, .. } => {
            (*mdo_type, name, tabular_section.clone())
        }
        ResolvedTable::Register { mdo_type, name, .. } => (*mdo_type, name, None),
        ResolvedTable::TempTable { .. } => return None,
    };
    Some(AttributeRead {
        mdo_type,
        object_name: name.clone(),
        section_name,
        attr_name: field.source.clone().unwrap_or_else(|| field.name.clone()),
    })
}

/// Resolve a column reference to a metadata attribute, first hop only. Qualified
/// `alias.field` binds via the alias; unqualified `field` binds only when exactly
/// one table in scope has it (ambiguity → `None`).
pub(crate) fn resolve_column_attribute(
    parts: &[Name],
    by_alias: &HashMap<String, &ResolvedTable>,
    resolved: &[&ResolvedTable],
) -> Option<AttributeRead> {
    match parts {
        [] => None,
        [field] => {
            let mut hit: Option<(&ResolvedTable, &FieldDef)> = None;
            for table in resolved {
                if let Some(f) = find_attr_field(table, field.as_str()) {
                    if hit.is_some() {
                        return None; // ambiguous across tables
                    }
                    hit = Some((table, f));
                }
            }
            let (table, f) = hit?;
            attribute_of(table, f)
        }
        [alias, field, ..] => {
            let table = by_alias.get(&alias.as_str().fold_lower())?;
            let f = find_attr_field(table, field.as_str())?;
            attribute_of(table, f)
        }
    }
}
