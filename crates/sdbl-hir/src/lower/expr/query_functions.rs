use crate::diagnostics::SdblDiagnostic;
use crate::hir::{ExprHir, Name};
use crate::types::SdblType;
use stdx::case::CaseExt;
use text_size::TextRange;

use super::super::context::LoweringContext;

impl LoweringContext<'_> {
    /// Lowers the argument of `ТИП(...)` / `TYPE(...)` without treating metadata kinds
    /// (`Справочник.Цены`) or primitive type names (`ЧИСЛО`, `СТРОКА`) as table/column refs.
    pub(super) fn lower_type_function_args(&mut self, node: &syntax::SyntaxNode) -> Vec<ExprHir> {
        let Some(col_ref) = super::plain_value_column_ref(node) else {
            return node
                .children()
                .filter(|c| {
                    matches!(
                        c.kind(),
                        syntax::SyntaxKind::SDBL_COLUMN_REF
                            | syntax::SyntaxKind::SDBL_LITERAL
                            | syntax::SyntaxKind::SDBL_MISSING_ARG
                    )
                })
                .map(|arg| self.lower_expr(&arg))
                .collect();
        };

        let ident_ranges: Vec<(TextRange, String)> =
            syntax::ast_utils::direct_name_tokens(&col_ref)
                .map(|token| (token.text_range(), token.text().to_string()))
                .collect();

        let parts: Vec<Name> =
            ident_ranges.iter().map(|(_, text)| Name::from(text.as_str())).collect();

        if ident_ranges.len() == 2 {
            if let Ok(mdo_type) = ident_ranges[0].1.parse::<bsl_metadata::MdoType>() {
                if !self.graph_only {
                    self.source_map.add_token(
                        crate::source_map::TokenInfo::new(
                            ident_ranges[0].0,
                            syntax::SyntaxKind::IDENT,
                            &ident_ranges[0].1,
                        ),
                        crate::source_map::TokenCategory::MdoType,
                    );
                    self.source_map.add_token(
                        crate::source_map::TokenInfo::new(
                            ident_ranges[1].0,
                            syntax::SyntaxKind::IDENT,
                            &ident_ranges[1].1,
                        ),
                        crate::source_map::TokenCategory::TableName,
                    );
                    self.record_expression_metadata_object_ref(
                        mdo_type,
                        &ident_ranges[1].1,
                        ident_ranges[1].0,
                    );
                }
            }
        }

        vec![ExprHir::ColumnRef { parts, ty: SdblType::Unknown, range: col_ref.text_range() }]
    }

    /// Reports a known SDBL query function when the configured compatibility mode is older
    /// than the 1C:Enterprise release that introduced it.
    pub(super) fn check_function_compatibility(
        &mut self,
        func_name: &str,
        token: &syntax::SyntaxToken,
    ) {
        if self.graph_only {
            return;
        }
        let Some((min_version, since_label)) = sdbl_function_min_version(func_name) else {
            return;
        };
        let Some(mode) = self.resolver.and_then(|r| r.compatibility_mode()) else {
            return;
        };
        let Some(target) = parse_compatibility_version(&mode) else {
            return;
        };
        if target < min_version {
            self.diagnostics.push(SdblDiagnostic::UnknownFunction {
                function_name: func_name.to_string(),
                available_since: Some(since_label),
                range: token.text_range(),
            });
        }
    }

    pub(super) fn infer_function_return_type(
        &self,
        function: &crate::hir::FunctionKind,
        args: &[ExprHir],
    ) -> SdblType {
        use crate::hir::FunctionKind;

        match function {
            FunctionKind::Sum | FunctionKind::Avg => {
                if let Some(arg) = args.first() {
                    SdblType::Aggregate(Box::new(arg.ty().clone()))
                } else {
                    SdblType::Aggregate(Box::new(SdblType::Unknown))
                }
            }
            FunctionKind::Min | FunctionKind::Max => {
                args.first().map(|a| a.ty().clone()).unwrap_or(SdblType::Unknown)
            }
            FunctionKind::Count => SdblType::number(),
            FunctionKind::Substring
            | FunctionKind::Upper
            | FunctionKind::Lower
            | FunctionKind::Ltrim
            | FunctionKind::Rtrim
            | FunctionKind::Presentation => SdblType::string(),
            FunctionKind::Year
            | FunctionKind::Month
            | FunctionKind::Day
            | FunctionKind::Hour
            | FunctionKind::Minute
            | FunctionKind::Second
            | FunctionKind::DateDiff => SdblType::number(),
            FunctionKind::DateTime | FunctionKind::BeginOfPeriod | FunctionKind::EndOfPeriod => {
                SdblType::DateTime
            }
            FunctionKind::Isnull => {
                args.first().map(|a| a.ty().clone()).unwrap_or(SdblType::Unknown)
            }
            FunctionKind::Value => SdblType::AnyRef,
            FunctionKind::Ref => SdblType::Boolean,
            FunctionKind::Cast
            | FunctionKind::Type
            | FunctionKind::ValueType
            | FunctionKind::Unknown(_) => SdblType::Unknown,
        }
    }
}

/// Minimum 1C:Enterprise platform release for SDBL query functions added in 8.3.x.
/// Functions present since 8.2 / early 8.3 return `None`.
fn sdbl_function_min_version(name: &str) -> Option<((u32, u32, u32), &'static str)> {
    match name.fold_lower().as_str() {
        // Added in 1C:Enterprise 8.3.20 (query string, math, and storage-size functions).
        "врег"
        | "upper"
        | "нрег"
        | "lower"
        | "сокрл"
        | "triml"
        | "сокрп"
        | "trimr"
        | "сокрлп"
        | "trimall"
        | "лев"
        | "left"
        | "прав"
        | "right"
        | "длинастроки"
        | "stringlength"
        | "стрнайти"
        | "strfind"
        | "стрзаменить"
        | "strreplace"
        | "строка"
        | "string"
        | "окр"
        | "round"
        | "цел"
        | "int"
        | "exp"
        | "log"
        | "log10"
        | "pow"
        | "sqrt"
        | "acos"
        | "asin"
        | "atan"
        | "cos"
        | "sin"
        | "tan"
        | "размерхранимыхданных"
        | "storeddatasize" => Some(((8, 3, 20), "8.3.20")),
        // Added in 1C:Enterprise 8.3.22.
        "уникальныйидентификатор" | "uuid" => Some(((8, 3, 22), "8.3.22")),
        _ => None,
    }
}

/// Parses `Version8_3_17`, `Версия8_3_17`, or `8.3.17` into `(8, 3, 17)`.
/// `DontUse` / `НеИспользовать` / `None` and unrecognized values return `None` (no restriction).
pub(in crate::lower) fn parse_compatibility_version(mode: &str) -> Option<(u32, u32, u32)> {
    let trimmed = mode.trim();
    if matches!(trimmed.fold_lower().as_str(), "dontuse" | "неиспользовать" | "none")
    {
        return None;
    }
    let normalized = trimmed
        .strip_prefix("Version")
        .or_else(|| trimmed.strip_prefix("Версия"))
        .map(|rest| rest.replace('_', "."));
    let raw = normalized.as_deref().unwrap_or(trimmed);
    let parse_num = |part: &str| {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        part.parse::<u32>().ok()
    };
    let mut parts = raw.split('.');
    let major = parse_num(parts.next()?)?;
    let minor = parse_num(parts.next()?)?;
    let patch = match parts.next() {
        Some(p) => parse_num(p)?,
        None => 0,
    };
    if parts.next().is_some() || major != 8 {
        return None;
    }
    Some((major, minor, patch))
}
