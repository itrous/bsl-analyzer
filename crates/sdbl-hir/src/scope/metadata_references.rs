use super::*;
use crate::hir::ResolvedTable;
use crate::metadata_reference::{
    MetadataReference, MetadataReferenceIssue, MetadataReferenceIssueKind,
};
use crate::types::MdoRef;
use bsl_metadata::declaration_identity::DeclarationSegment;
use text_size::TextRange;

impl Scope<'_> {
    pub(super) fn column_source_tables(&self, column_name: &str) -> Vec<&TableRef> {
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
        let column_index = usize::from(qualified);
        let (column_range, column) = &tokens[column_index];
        let issue =
            |reason| (Vec::new(), vec![MetadataReferenceIssue { range: *column_range, reason }]);
        let table = if qualified {
            if self.has_qualified_head_collision(head) {
                return issue(MetadataReferenceIssueKind::Ambiguous);
            }
            let Some(table) = self.find_table(head) else {
                return issue(MetadataReferenceIssueKind::Unresolved);
            };
            table
        } else {
            let sources = self.column_source_tables(column);
            match sources.as_slice() {
                [table] => *table,
                [] => return issue(MetadataReferenceIssueKind::OutputAlias),
                _ => return issue(MetadataReferenceIssueKind::Ambiguous),
            }
        };
        let Some(metadata) = &table.metadata else {
            return issue(MetadataReferenceIssueKind::Unresolved);
        };
        let owner = match metadata {
            ResolvedTable::Metadata { mdo_type, name, .. }
            | ResolvedTable::Register { mdo_type, name, .. } => MdoRef::new(*mdo_type, name),
            ResolvedTable::TempTable { .. } => {
                return issue(MetadataReferenceIssueKind::Unresolved)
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
        let mut current_fields = self.resolve_ref_fields(base)?;
        for (index, name) in members.iter().enumerate() {
            let mut matched =
                current_fields.iter().filter(|field| field.matches_name(name.as_str()));
            let field = matched.next()?;
            if matched.next().is_some() || field.provisional {
                return None;
            }
            let hop_ty = self.resolve_member_hop_type(&field.ty);
            if index + 1 == members.len() {
                return match hop_ty {
                    SdblType::Ref(reference) => Some(reference),
                    _ => None,
                };
            }
            current_fields = match hop_ty {
                SdblType::Ref(reference) => self.resolve_ref_fields(&reference)?,
                SdblType::TabularSectionRef { parent_mdo_type, parent_mdo_name, ts_name } => self
                    .resolve_tabular_section_fields(
                    parent_mdo_type,
                    &parent_mdo_name,
                    &ts_name,
                )?,
                _ => return None,
            };
        }
        None
    }

    fn resolve_member_hop_type(&self, ty: &SdblType) -> SdblType {
        let SdblType::DefinedType { name, .. } = ty else {
            return ty.clone();
        };
        let Some(metadata) = self.metadata.as_ref() else {
            return SdblType::Unknown;
        };
        let resolver = metadata.resolver();
        let mut visited = std::collections::HashSet::new();
        let mut current = bsl_metadata::resolve_defined_type_terminal(resolver, name, &mut visited);
        // Unwrap only single-arm composites; multi-arm composites cannot prove a single owner
        // and must stop immediately rather than expanding shared DAG branches.
        while let Some(bsl_metadata::AttributeType::Composite { mut types }) = current {
            if types.len() != 1 {
                return SdblType::Unknown;
            }
            current = match types.pop().unwrap() {
                bsl_metadata::AttributeType::DefinedType { name } => {
                    bsl_metadata::resolve_defined_type_terminal(resolver, &name, &mut visited)
                }
                other => Some(other),
            };
        }
        match current {
            // Only an explicit object Ref proves a single owner; CharacteristicValue is an open
            // value type, not a reference to the chart of characteristic types itself.
            Some(bsl_metadata::AttributeType::Ref { mdo_type, name }) => {
                SdblType::Ref(MdoRef::new(mdo_type, name))
            }
            _ => SdblType::Unknown,
        }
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
            } else if !field.is_standard {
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
            let next_fields = match self.resolve_member_hop_type(&field.ty) {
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
