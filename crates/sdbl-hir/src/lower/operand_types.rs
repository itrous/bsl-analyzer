//! What an operand's type proves about the query.
//!
//! An inferred type is not proof by itself: `+` is typed as a number although it also joins
//! strings, `ЕСТЬNULL` takes the type of its first argument, and a column of a derived table
//! has the type of the first part of a union. The platform accepts all of these where the type
//! alone says otherwise, so the checks below look at the expression too.

use crate::diagnostics::{LikeOperand, SdblDiagnostic};
use crate::hir::{ExprHir, FunctionKind, LiteralValue, Name, ResolvedTable, TableRef};
use crate::types::SdblType;
use bsl_metadata::MdoType;
use syntax::SyntaxNode;

use super::context::LoweringContext;

impl LoweringContext<'_> {
    /// Reports an operand of `ПОДОБНО` that can never hold a string.
    pub(super) fn check_like_operand_types(
        &mut self,
        (value_node, value): (&SyntaxNode, &ExprHir),
        (pattern_node, pattern): (&SyntaxNode, &ExprHir),
    ) {
        if self.graph_only {
            return;
        }
        let (operand, node) = if self.never_yields_string(value) {
            (LikeOperand::Value, value_node)
        } else if self.never_yields_string(pattern) {
            (LikeOperand::Pattern, pattern_node)
        } else {
            return;
        };
        self.diagnostics.push(SdblDiagnostic::LikeOperandNotString {
            operand,
            value_ty: value.ty().clone(),
            pattern_ty: pattern.ty().clone(),
            range: syntax::ast_utils::tight_text_range(node),
        });
    }

    fn never_yields_string(&self, expr: &ExprHir) -> bool {
        match expr {
            ExprHir::Literal { value, ty, .. } => {
                !matches!(value, LiteralValue::String(_)) && excludes_string(ty)
            }
            ExprHir::ColumnRef { parts, ty, .. } => {
                excludes_string(ty) && self.column_type_is_declared(parts)
            }
            ExprHir::UnaryOp { op, expr, .. } => {
                *op != crate::hir::UnaryOp::Not && self.never_yields_string(expr)
            }
            ExprHir::BinaryOp { lhs, op, rhs, .. } => {
                op.is_arithmetic() && self.never_yields_string(lhs) && self.never_yields_string(rhs)
            }
            ExprHir::FunctionCall { function, args, member_access, ty, .. }
                if member_access.is_empty() =>
            {
                match function {
                    FunctionKind::Isnull => {
                        args.len() == 2 && args.iter().all(|arg| self.never_yields_string(arg))
                    }
                    FunctionKind::Min
                    | FunctionKind::Max
                    | FunctionKind::Sum
                    | FunctionKind::Avg => {
                        args.first().is_some_and(|arg| self.never_yields_string(arg))
                    }
                    _ => excludes_string(ty),
                }
            }
            _ => false,
        }
    }

    /// Whether every source in scope that offers the column takes its type from the
    /// configuration. Chains past the first field are left out: one step of them may go through
    /// a composite reference whose objects type the field differently.
    fn column_type_is_declared(&self, parts: &[Name]) -> bool {
        match parts {
            [source, column] => {
                !self.scope.inline_table_has_column(source.as_str())
                    && self
                        .scope
                        .find_table(source.as_str())
                        .is_some_and(|table| declares_type(table, column.as_str()) == Some(true))
            }
            [column] => {
                let mut offers = self
                    .scope
                    .all_tables()
                    .filter_map(|table| declares_type(table, column.as_str()))
                    .peekable();
                offers.peek().is_some() && offers.all(|declared| declared)
            }
            _ => false,
        }
    }

    /// Whether only `ВЫРАЗИТЬ(... КАК СТРОКА)` makes the value unlimited, while the value under
    /// the cast is not known to be: the platform accepts such a value left of `В (ВЫБРАТЬ ...)`,
    /// where it rejects a field declared unlimited.
    pub(super) fn unlimited_only_by_cast(&self, expr: &ExprHir) -> bool {
        unlimited_only_by_cast(expr, &|name| self.scope.find_table(name))
    }
}

/// `None` when the table does not offer the column.
fn declares_type(table: &TableRef, column: &str) -> Option<bool> {
    let resolved = table.metadata.as_ref()?;
    let field = resolved.find_field(column)?;
    Some(
        !resolved.column_is_provisional(column)
            && (field.declared_type || !matches!(resolved, ResolvedTable::TempTable { .. })),
    )
}

fn excludes_string(ty: &SdblType) -> bool {
    match ty {
        SdblType::Boolean
        | SdblType::Number { .. }
        | SdblType::Date
        | SdblType::DateTime
        | SdblType::AnyRef
        | SdblType::AnyObjectRef { .. }
        | SdblType::Uuid
        | SdblType::ValueStorage => true,
        // A characteristic value is lowered into a reference to its chart and may be a string.
        SdblType::Ref(target) => target.mdo_type != MdoType::ChartOfCharacteristicTypes,
        SdblType::Aggregate(inner) => excludes_string(inner),
        SdblType::DefinedType { underlying_type: Some(inner), .. } => excludes_string(inner),
        SdblType::Composite { types } => !types.is_empty() && types.iter().all(excludes_string),
        _ => false,
    }
}

fn unlimited_only_by_cast<'a>(
    expr: &ExprHir,
    find_table: &dyn Fn(&str) -> Option<&'a TableRef>,
) -> bool {
    match expr {
        ExprHir::FunctionCall { function: FunctionKind::Cast, args, member_access, .. }
            if member_access.is_empty() =>
        {
            args.first().is_none_or(|value| {
                !value.ty().is_unlimited_string() || unlimited_only_by_cast(value, find_table)
            })
        }
        ExprHir::FunctionCall { function: FunctionKind::Isnull, args, .. } => {
            args.first().is_some_and(|value| unlimited_only_by_cast(value, find_table))
        }
        ExprHir::ColumnRef { parts, .. } => {
            let [source, column] = parts.as_slice() else { return false };
            let Some(table) = find_table(source.as_str()) else { return false };
            let Some(resolved @ ResolvedTable::TempTable { .. }) = table.metadata.as_ref() else {
                return false;
            };
            match table.subquery.first() {
                Some(query) => query
                    .select
                    .fields
                    .iter()
                    .find(|field| {
                        field.alias_or_name().is_some_and(|name| {
                            stdx::case::eq_ignore_case(name.as_str(), column.as_str())
                        })
                    })
                    .is_some_and(|field| {
                        unlimited_only_by_cast(&field.expr, &|name| {
                            super::resolve_unique_source(query, name)
                        })
                    }),
                None => {
                    resolved.find_field(column.as_str()).is_some_and(|field| !field.declared_type)
                }
            }
        }
        _ => false,
    }
}
