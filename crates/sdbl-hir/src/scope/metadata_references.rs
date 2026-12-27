use super::*;
use crate::hir::ResolvedTable;
use crate::metadata_reference::{
    MetadataReference, MetadataReferenceIssue, MetadataReferenceIssueKind,
};
use crate::types::MdoRef;
use bsl_metadata::declaration_identity::DeclarationSegment;
use text_size::TextRange;

impl Scope<'_> {
    /// True when the innermost frame is an inline-table scope whose table offers `column_name`.
    pub(crate) fn inline_table_has_column(&self, column_name: &str) -> bool {
        let Some(frame) = self.frames.last() else {
            return false;
        };
        if !frame.inline_table {
            return false;
        }
        frame.tables.values().any(|table| {
            table.metadata.as_ref().is_some_and(|resolved| {
                resolved.fields().iter().any(|field| field.matches_name(column_name))
            })
        })
    }

    /// Resolve the type of an unqualified multi-hop path inside an inline-table frame
    /// (e.g. `Partner.Caption` inside `З.Rows.(Partner.Caption)`), following only proven
    /// single-owner hops (stopping with `Unknown` on composite refs and characteristic values).
    pub(crate) fn resolve_inline_table_chain(&self, parts: &[crate::hir::Name]) -> SdblType {
        const MAX_DEPTH: usize = 10;
        let Some(head) = parts.first() else {
            return SdblType::Unknown;
        };
        if parts.len() > MAX_DEPTH {
            return SdblType::Unknown;
        }
        let sources = self.column_source_tables(head.as_str());
        let [table] = sources.as_slice() else {
            return SdblType::Unknown;
        };
        let Some(metadata) = &table.metadata else {
            return SdblType::Unknown;
        };
        let (mut owner_kind, mut owner_name) = match metadata {
            ResolvedTable::Metadata { mdo_type, name, .. }
            | ResolvedTable::Register { mdo_type, name, .. } => (*mdo_type, name.clone()),
            ResolvedTable::TempTable { .. } => return SdblType::Unknown,
        };
        let mut ts_name: Option<String> =
            if table.parts.len() == 3 && !matches!(metadata, ResolvedTable::Register { .. }) {
                Some(table.parts[2].to_string())
            } else {
                None
            };
        let mut owned_fields: Option<Vec<FieldDef>> = None;
        for (index, part) in parts.iter().enumerate() {
            let current_fields: &[FieldDef] = owned_fields.as_deref().unwrap_or(metadata.fields());
            let mut matched = current_fields.iter().filter(|f| f.matches_name(part.as_str()));
            let Some(field) = matched.next() else {
                return SdblType::Unknown;
            };
            if matched.next().is_some() || field.provisional {
                return SdblType::Unknown;
            }
            if index + 1 == parts.len() {
                return field.ty.clone();
            }
            let hop_ty =
                self.resolve_member_hop_type(owner_kind, &owner_name, ts_name.as_deref(), field);
            let next_fields = match hop_ty {
                SdblType::Ref(reference) => {
                    owner_kind = reference.mdo_type;
                    owner_name = reference.name.clone();
                    ts_name = None;
                    self.resolve_ref_fields(&reference)
                }
                SdblType::TabularSectionRef {
                    parent_mdo_type,
                    parent_mdo_name,
                    ts_name: next_ts,
                } => {
                    owner_kind = parent_mdo_type;
                    owner_name = parent_mdo_name.clone();
                    ts_name = Some(next_ts.clone());
                    self.resolve_tabular_section_fields(parent_mdo_type, &parent_mdo_name, &next_ts)
                }
                _ => None,
            };
            let Some(next_fields) = next_fields else {
                return SdblType::Unknown;
            };
            owned_fields = Some(next_fields);
        }
        SdblType::Unknown
    }

    pub(crate) fn column_source_tables(&self, column_name: &str) -> Vec<&TableRef> {
        for frame in self.frames.iter().rev() {
            if frame.outputs && Self::output_named(frame, column_name).is_some() {
                return Vec::new();
            }
            let mut result = frame
                .tables
                .values()
                .filter(|table| {
                    table.metadata.as_ref().is_some_and(|resolved| {
                        resolved.fields().iter().any(|field| field.matches_name(column_name))
                            && !resolved.column_is_provisional(column_name)
                    })
                })
                .collect::<Vec<_>>();
            if !result.is_empty() {
                result.sort_by_key(|table| table.effective_name().to_string());
                return result;
            }
            if frame.opaque {
                break;
            }
        }
        Vec::new()
    }

    /// Record the exact metadata path where the normal query scope resolved it.
    pub(crate) fn metadata_column_references(
        &self,
        tokens: &[(TextRange, String)],
    ) -> (Vec<MetadataReference>, Vec<MetadataReferenceIssue>) {
        let Some((_, head)) = tokens.first() else { return (Vec::new(), Vec::new()) };
        let qualified = tokens.len() > 1;
        let issue = |range, reason| (Vec::new(), vec![MetadataReferenceIssue { range, reason }]);
        let (column_index, table) = if qualified {
            if self.inline_table_has_column(head) {
                let sources = self.column_source_tables(head);
                match sources.as_slice() {
                    [table] => (0, *table),
                    [] => return issue(tokens[1].0, MetadataReferenceIssueKind::Unresolved),
                    _ => return issue(tokens[0].0, MetadataReferenceIssueKind::Ambiguous),
                }
            } else {
                if self.has_qualified_head_collision(head) {
                    return issue(tokens[1].0, MetadataReferenceIssueKind::Ambiguous);
                }
                if let Some(table) = self.find_table(head) {
                    (1, table)
                } else {
                    // Unqualified reference column followed by member hops (e.g. `Товар.Артикул` inside
                    // `З.Состав.(...)` or an unaliased single-table query).
                    let sources = self.column_source_tables(head);
                    match sources.as_slice() {
                        [table] => (0, *table),
                        [] => return issue(tokens[1].0, MetadataReferenceIssueKind::Unresolved),
                        _ => return issue(tokens[0].0, MetadataReferenceIssueKind::Ambiguous),
                    }
                }
            }
        } else {
            let sources = self.column_source_tables(head);
            match sources.as_slice() {
                [table] => (0, *table),
                [] => return issue(tokens[0].0, MetadataReferenceIssueKind::OutputAlias),
                _ => return issue(tokens[0].0, MetadataReferenceIssueKind::Ambiguous),
            }
        };
        let column_range = tokens[column_index].0;
        let Some(metadata) = &table.metadata else {
            return issue(column_range, MetadataReferenceIssueKind::Unresolved);
        };
        let owner = match metadata {
            ResolvedTable::Metadata { mdo_type, name, .. }
            | ResolvedTable::Register { mdo_type, name, .. } => MdoRef::new(*mdo_type, name),
            ResolvedTable::TempTable { .. } => {
                return issue(column_range, MetadataReferenceIssueKind::Unresolved)
            }
        };
        let mut prefix = Vec::new();
        if table.parts.len() == 3 && !matches!(metadata, ResolvedTable::Register { .. }) {
            prefix.push(DeclarationSegment {
                kind: "TabularSection".into(),
                name: table.parts[2].to_string(),
            });
        }
        self.member_chain_references(
            &tokens[column_index..],
            owner,
            prefix,
            metadata.fields(),
            Some(metadata),
        )
    }

    /// Record the names read after `ВЫРАЗИТЬ(... КАК <target>)`, from the target's own fields;
    /// an unknown target makes the first name an issue.
    pub(crate) fn metadata_cast_member_references(
        &self,
        target: Option<&MdoRef>,
        tokens: &[(TextRange, String)],
    ) -> (Vec<MetadataReference>, Vec<MetadataReferenceIssue>) {
        let Some((range, _)) = tokens.first() else { return (Vec::new(), Vec::new()) };
        let resolved =
            target.and_then(|target| Some((target.clone(), self.resolve_ref_fields(target)?)));
        let Some((owner, fields)) = resolved else {
            let reason = MetadataReferenceIssueKind::Unresolved;
            return (Vec::new(), vec![MetadataReferenceIssue { range: *range, reason }]);
        };
        self.member_chain_references(tokens, owner, Vec::new(), &fields, None)
    }

    /// Follows `members` from a `CAST` target only through single, unambiguous, non-provisional
    /// hops (never collapsing a composite type to its first branch), returning the proven target
    /// object if the chain lands on one.
    pub(crate) fn proven_cast_member_target(
        &self,
        base: &MdoRef,
        members: &[crate::hir::Name],
    ) -> Option<MdoRef> {
        if members.is_empty() {
            return Some(base.clone());
        }
        let mut owner_kind = base.mdo_type;
        let mut owner_name = base.name.clone();
        let mut ts_name: Option<String> = None;
        let mut current_fields = self.resolve_ref_fields(base)?;
        for (index, name) in members.iter().enumerate() {
            let mut matched =
                current_fields.iter().filter(|field| field.matches_name(name.as_str()));
            let field = matched.next()?;
            if matched.next().is_some() || field.provisional {
                return None;
            }
            let hop_ty =
                self.resolve_member_hop_type(owner_kind, &owner_name, ts_name.as_deref(), field);
            if index + 1 == members.len() {
                return match hop_ty {
                    SdblType::Ref(reference) => Some(reference),
                    _ => None,
                };
            }
            current_fields = match hop_ty {
                SdblType::Ref(reference) => {
                    owner_kind = reference.mdo_type;
                    owner_name = reference.name.clone();
                    ts_name = None;
                    self.resolve_ref_fields(&reference)?
                }
                SdblType::TabularSectionRef {
                    parent_mdo_type,
                    parent_mdo_name,
                    ts_name: next_ts,
                } => {
                    owner_kind = parent_mdo_type;
                    owner_name = parent_mdo_name.clone();
                    ts_name = Some(next_ts.clone());
                    self.resolve_tabular_section_fields(
                        parent_mdo_type,
                        &parent_mdo_name,
                        &next_ts,
                    )?
                }
                _ => return None,
            };
        }
        None
    }

    fn resolve_member_hop_type(
        &self,
        owner_kind: bsl_metadata::MdoType,
        owner_name: &str,
        ts_name: Option<&str>,
        field: &FieldDef,
    ) -> SdblType {
        match &field.ty {
            SdblType::DefinedType { name, .. } => {
                let Some(metadata) = self.metadata.as_ref() else {
                    return SdblType::Unknown;
                };
                let resolver = metadata.resolver();
                let mut visited = std::collections::HashSet::new();
                let mut current =
                    bsl_metadata::resolve_defined_type_terminal(resolver, name, &mut visited);
                // Unwrap only single-arm composites; multi-arm composites cannot prove a single
                // owner and must stop immediately rather than expanding shared DAG branches.
                while let Some(bsl_metadata::AttributeType::Composite { mut types }) = current {
                    if types.len() != 1 {
                        return SdblType::Unknown;
                    }
                    current = match types.pop().unwrap() {
                        bsl_metadata::AttributeType::DefinedType { name } => {
                            bsl_metadata::resolve_defined_type_terminal(
                                resolver,
                                &name,
                                &mut visited,
                            )
                        }
                        other => Some(other),
                    };
                }
                match current {
                    // Only an explicit object Ref proves a single owner; CharacteristicValue is
                    // an open value type, not a reference to the chart of characteristic types.
                    Some(bsl_metadata::AttributeType::Ref { mdo_type, name }) => {
                        SdblType::Ref(MdoRef::new(mdo_type, name))
                    }
                    _ => SdblType::Unknown,
                }
            }
            // `SdblType::from_attribute_type` lowers `AttributeType::CharacteristicValue` into
            // `SdblType::Ref(ChartOfCharacteristicTypes)`; reject that open value type here while
            // keeping genuine references to the chart itself.
            SdblType::Ref(reference)
                if reference.mdo_type == bsl_metadata::MdoType::ChartOfCharacteristicTypes
                    && self
                        .field_is_characteristic_value(owner_kind, owner_name, ts_name, field) =>
            {
                SdblType::Unknown
            }
            other => other.clone(),
        }
    }

    fn field_is_characteristic_value(
        &self,
        owner_kind: bsl_metadata::MdoType,
        owner_name: &str,
        ts_name: Option<&str>,
        field: &FieldDef,
    ) -> bool {
        let Some(metadata) = self.metadata.as_ref() else {
            return false;
        };
        let resolver = metadata.resolver();
        let matches = |name: &str, name_en: Option<&str>| {
            field.matches_name(name) || name_en.is_some_and(|en| field.matches_name(en))
        };
        if let Some(ts_name) = ts_name {
            return resolver
                .resolve_metadata_object(owner_kind, owner_name)
                .and_then(|obj| {
                    obj.find_tabular_section(ts_name).and_then(|ts| {
                        ts.attributes()
                            .iter()
                            .find(|attr| matches(attr.name(), attr.name_en()))
                            .map(|attr| is_characteristic_value(attr.attr_type()))
                    })
                })
                .unwrap_or(false);
        }
        if owner_kind.is_register() {
            let Some(reg) = resolver.resolve_register(owner_kind, owner_name) else {
                return false;
            };
            let matches_member = |name: &str, name_en: Option<&str>| {
                matches(name, name_en)
                    || field.source.as_deref().is_some_and(|src| {
                        stdx::case::eq_ignore_case(src, name)
                            || name_en.is_some_and(|en| stdx::case::eq_ignore_case(src, en))
                    })
            };
            let attr_type = reg
                .dimensions()
                .iter()
                .find(|d| matches_member(d.name(), None))
                .and_then(|d| d.attr_type())
                .or_else(|| {
                    reg.resources()
                        .iter()
                        .find(|r| matches_member(r.name(), r.name_en()))
                        .and_then(|r| r.attr_type())
                })
                .or_else(|| {
                    reg.attributes()
                        .iter()
                        .find(|a| matches_member(a.name(), a.name_en()))
                        .and_then(|a| a.attr_type())
                })
                .or_else(|| {
                    reg.common_attributes()
                        .iter()
                        .find(|c| matches_member(&c.name, None))
                        .map(|c| &c.attr_type)
                });
            return attr_type.is_some_and(is_characteristic_value);
        }
        let Some(obj) = resolver.resolve_metadata_object(owner_kind, owner_name) else {
            return false;
        };
        let attr_type = obj
            .attributes
            .iter()
            .find(|a| matches(&a.name, a.name_en.as_deref()))
            .map(|a| &a.attr_type)
            .or_else(|| {
                obj.common_attributes
                    .iter()
                    .find(|c| field.matches_name(&c.name))
                    .map(|c| &c.attr_type)
            });
        attr_type.is_some_and(is_characteristic_value)
    }

    /// `first_fields` are the fields the first name is looked up in; `source` is the table they
    /// belong to, when the chain starts from one.
    fn member_chain_references(
        &self,
        tokens: &[(TextRange, String)],
        owner: MdoRef,
        mut prefix: Vec<DeclarationSegment>,
        first_fields: &[FieldDef],
        source: Option<&ResolvedTable>,
    ) -> (Vec<MetadataReference>, Vec<MetadataReferenceIssue>) {
        let MdoRef { mdo_type: mut owner_kind, name: mut owner_name } = owner;
        // Borrow the first field list for the common 1-hop case instead of cloning every
        // metadata field on every column reference; only allocate an owned list when a
        // multi-hop chain follows a reference to another object.
        let mut owned_fields: Option<Vec<FieldDef>> = None;
        let mut references = Vec::new();
        let mut issues = Vec::new();
        for (index, (range, name)) in tokens.iter().enumerate() {
            let current_fields: &[FieldDef] = owned_fields.as_deref().unwrap_or(first_fields);
            let mut matched = current_fields.iter().filter(|field| field.matches_name(name));
            let Some(field) = matched.next() else {
                issues.push(MetadataReferenceIssue {
                    range: *range,
                    reason: MetadataReferenceIssueKind::Unresolved,
                });
                break;
            };
            if matched.next().is_some() {
                issues.push(MetadataReferenceIssue {
                    range: *range,
                    reason: MetadataReferenceIssueKind::Ambiguous,
                });
                break;
            }
            if field.provisional {
                issues.push(MetadataReferenceIssue {
                    range: *range,
                    reason: MetadataReferenceIssueKind::Unresolved,
                });
                break;
            }
            if field.source.is_some() {
                issues.push(MetadataReferenceIssue {
                    range: *range,
                    reason: MetadataReferenceIssueKind::DerivedField,
                });
            } else if !field.is_standard || matches!(field.ty, SdblType::TabularSectionRef { .. }) {
                let kind = if prefix.is_empty() {
                    match source {
                        Some(ResolvedTable::Register { dimensions, resources, .. })
                            if index == 0 =>
                        {
                            if dimensions.iter().any(|member| member.matches_name(name)) {
                                "Dimension"
                            } else if resources.iter().any(|member| member.matches_name(name)) {
                                "Resource"
                            } else {
                                "Attribute"
                            }
                        }
                        _ if matches!(field.ty, SdblType::TabularSectionRef { .. }) => {
                            "TabularSection"
                        }
                        _ => "Attribute",
                    }
                } else {
                    "Attribute"
                };
                let mut members = prefix.clone();
                members.push(DeclarationSegment { kind: kind.into(), name: field.name.clone() });
                references.push(MetadataReference {
                    range: *range,
                    owner_kind,
                    owner_name: owner_name.clone(),
                    members,
                    is_expression_object_ref: false,
                });
            }
            if index + 1 == tokens.len() {
                break;
            }
            let ts_name = prefix.first().map(|segment| segment.name.as_str());
            let next_fields =
                match self.resolve_member_hop_type(owner_kind, &owner_name, ts_name, field) {
                    SdblType::Ref(reference) => {
                        owner_kind = reference.mdo_type;
                        owner_name = reference.name.clone();
                        prefix.clear();
                        let Some(next) = self.resolve_ref_fields(&reference) else {
                            issues.push(MetadataReferenceIssue {
                                range: *range,
                                reason: MetadataReferenceIssueKind::Unresolved,
                            });
                            break;
                        };
                        next
                    }
                    SdblType::TabularSectionRef { parent_mdo_type, parent_mdo_name, ts_name } => {
                        owner_kind = parent_mdo_type;
                        owner_name = parent_mdo_name.clone();
                        prefix = vec![DeclarationSegment {
                            kind: "TabularSection".into(),
                            name: ts_name.clone(),
                        }];
                        let Some(next) = self.resolve_tabular_section_fields(
                            parent_mdo_type,
                            &parent_mdo_name,
                            &ts_name,
                        ) else {
                            issues.push(MetadataReferenceIssue {
                                range: *range,
                                reason: MetadataReferenceIssueKind::Unresolved,
                            });
                            break;
                        };
                        next
                    }
                    _ => {
                        issues.push(MetadataReferenceIssue {
                            range: tokens[index + 1].0,
                            reason: MetadataReferenceIssueKind::Unresolved,
                        });
                        break;
                    }
                };
            owned_fields = Some(next_fields);
        }
        (references, issues)
    }
}

fn is_characteristic_value(mut attr_type: &bsl_metadata::AttributeType) -> bool {
    while let bsl_metadata::AttributeType::Composite { types } = attr_type {
        let [only] = types.as_slice() else { return false };
        attr_type = only;
    }
    matches!(attr_type, bsl_metadata::AttributeType::CharacteristicValue { .. })
}
