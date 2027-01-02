mod attribute_read;
mod context_detector;
mod diagnostics;
mod hir;
mod literal;
mod lower;
pub mod metadata_reference;
mod position_detector;
mod scope;
mod source_map;
mod standard_fields;
mod types;

pub use attribute_read::AttributeRead;
pub use context_detector::{detect_context, is_mdo_type, parse_nested_column_ref};
pub use diagnostics::{
    ambiguous_qualified_head_message, available_fields_suffix,
    complex_subquery_in_vt_params_message, grouping_error_message,
    in_subquery_field_count_mismatch_message, invalid_virtual_table_parameters_message,
    parameter_source_forbidden_clause_message, query_condition_without_index_message,
    query_order_by_document_date_message, register_totals_from_main_table_message,
    temp_table_append_mismatch_message, temp_table_without_index_message,
    union_field_count_mismatch_message, unknown_predefined_value_message, unknown_source_message,
    ComplexSubqueryReason, ForbiddenParameterSourceClause, GroupingErrorKind, LikeUsageKind,
    SdblDiagnostic, TempTableAppendProblem, VirtualTableParameterProblem,
    CHAINED_IN_PREDICATE_MESSAGE, FOR_UPDATE_UNDER_MANAGED_LOCKS_MESSAGE,
    SCHEDULE_DATA_NULL_MESSAGE,
};
pub use hir::{
    ExprHir, FieldDef, FieldHir, FunctionKind, GroupByHir, InValues, JoinHir, JoinType, Name,
    OrderByHir, OrderByItem, ParameterSource, ParameterSourceUse, ResolvedTable, SdblHir,
    SdblPackage, SdblQuery, SelectHir, TableRef, UnionHir, WhenClause,
};
pub use lower::{
    chained_in_predicate_ranges, for_update_clause_range, for_update_keyword_range,
    lower_sdbl_to_hir, lower_sdbl_to_hir_for_graph, lower_sdbl_to_hir_with_resolver,
    SdblLowerResult,
};
pub use position_detector::detect_sdbl_at_position;
pub use scope::Scope;
pub use source_map::{SdblSourceMap, TokenCategory, TokenInfo};
pub use types::{MdoRef, SdblType};

use text_size::TextSize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdblQueryInfo {
    pub query_text: String,
    pub offset_in_query: TextSize,
    pub bsl_literal_range: syntax::TextRange,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SdblCompletionContext {
    AfterFromKeyword,

    InsideMdoType {
        mdo_type: bsl_metadata::MdoType,
        prefix: String,
    },

    AfterMdoObject {
        mdo_type: bsl_metadata::MdoType,
        object_name: String,
        prefix: String,
    },

    SdblKeywords {
        prefix: String,
    },

    AfterTableAlias {
        alias: String,
        prefix: String,
    },

    AfterAsKeyword {
        context: AsContext,
        suggestion: Option<String>,
    },

    JoinTypeKeyword {
        prefix: String,
    },

    AfterOnKeyword {
        prefix: String,
    },

    AfterNestedField {
        alias: String,
        field_chain: Vec<String>,
        prefix: String,
    },

    AfterCastExpression {
        mdo_type: bsl_metadata::MdoType,
        object_name: String,
        field_chain: Vec<String>,
        prefix: String,
    },

    InsideValueFunction,

    InsideValueMdoType {
        mdo_type: bsl_metadata::MdoType,
        prefix: String,
        is_russian: bool,
    },

    InsideValueMdoObject {
        mdo_type: bsl_metadata::MdoType,
        object_name: String,
        prefix: String,
        is_russian: bool,
    },

    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AsContext {
    InSelectField,

    InFromClause,

    InJoinClause,
}
