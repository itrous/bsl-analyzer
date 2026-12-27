use crate::hir::{ExprHir, FieldHir, Name, ResolvedTable, TableRef};
use crate::metadata_reference::{MetadataReferenceIssue, MetadataReferenceIssueKind};
use crate::types::SdblType;
use stdx::case::CaseExt;
use syntax::ast::AstNode;
use text_size::TextRange;

use super::super::context::LoweringContext;

impl LoweringContext<'_> {
    pub(super) fn lower_inline_table_fields(
        &mut self,
        inline_node: &syntax::SyntaxNode,
        column: ExprHir,
        range: TextRange,
    ) -> ExprHir {
        let ty = column.ty().clone();
        self.scope.push_inline_table_frame();

        let mut resolved = false;
        let mut inline_columns = Vec::new();
        if let SdblType::TabularSectionRef { parent_mdo_type, parent_mdo_name, ts_name } = &ty {
            let full_name =
                format!("{}.{}.{}", parent_mdo_type.russian_name(), parent_mdo_name, ts_name);
            let mut fields = Vec::new();
            if let Some(tabular_section) = self.add_tabular_section_fields(
                *parent_mdo_type,
                parent_mdo_name,
                ts_name,
                &full_name,
                &mut fields,
            ) {
                resolved = true;
                for f in &fields {
                    inline_columns.push(f.name.fold_lower());
                    if let Some(en) = &f.name_en {
                        inline_columns.push(en.fold_lower());
                    }
                }
                let table = TableRef {
                    parts: vec![
                        Name::from(parent_mdo_type.russian_name()),
                        Name::from(parent_mdo_name.as_str()),
                        Name::from(ts_name.as_str()),
                    ],
                    full_name,
                    alias: None,
                    metadata: Some(ResolvedTable::Metadata {
                        mdo_type: *parent_mdo_type,
                        name: parent_mdo_name.clone(),
                        tabular_section: Some(tabular_section),
                        fields,
                        field_model_complete: true,
                    }),
                    is_virtual_table: false,
                    virtual_table_params: Vec::new(),
                    subquery: Vec::new(),
                    parameter: None,
                    range: column.range(),
                };
                let _ = self.scope.add_table(table);
            }
        }
        if !resolved && !self.graph_only {
            self.source_map.record_metadata_columns(
                Vec::new(),
                vec![MetadataReferenceIssue {
                    range: inline_node.text_range(),
                    reason: MetadataReferenceIssueKind::Unresolved,
                }],
            );
        }

        let fields: Vec<FieldHir> = inline_node
            .children()
            .find_map(syntax::ast::SdblFieldList::cast)
            .map(|list| list.fields().map(|field| self.lower_selected_field(&field)).collect())
            .unwrap_or_default();

        self.scope.pop_frame();

        ExprHir::InlineTable { column: Box::new(column), fields, inline_columns, ty, range }
    }
}
