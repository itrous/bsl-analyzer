use bsl_metadata::QueryMetadataResolver;
use stdx::case::CaseExt;
use syntax::{SyntaxKind, SyntaxNode, SyntaxToken};

use crate::diagnostics::SdblDiagnostic;
use crate::scope::Scope;
use crate::source_map::{SdblSourceMap, TokenCategory, TokenInfo};

pub struct LoweringContext<'a> {
    pub(super) resolver: Option<&'a dyn QueryMetadataResolver>,

    pub(super) scope: Scope<'a>,

    pub(super) diagnostics: Vec<SdblDiagnostic>,

    pub(super) source_map: SdblSourceMap,

    /// When true, skip semantic-token recording, metadata-column source-map
    /// extraction, and diagnostic-only passes: only the lowered `SdblHir`
    /// structure (tables, columns, dereference chains, referenced objects)
    /// is kept for graph construction.
    pub(super) graph_only: bool,

    /// The text parsed without errors. Rules that count the parts of a statement trust the
    /// recovered tree only when there was nothing to recover from.
    pub(super) syntax_clean: bool,

    /// Virtual-table call ranges (with their slot names) in the current query whose condition
    /// parameter slot is empty while another parameter is filled.
    pub(super) empty_condition_vt_ranges: Vec<(text_size::TextRange, Vec<String>)>,

    /// Shared column lists for nested-query `UnknownField` diagnostics, keyed by the subquery
    /// source range so repeated misses against the same wide subquery do not re-clone every name.
    pub(super) nested_available_fields:
        rustc_hash::FxHashMap<text_size::TextRange, std::sync::Arc<[String]>>,
}

pub(super) fn nested_available_fields_cached(
    cache: &mut rustc_hash::FxHashMap<text_size::TextRange, std::sync::Arc<[String]>>,
    table: &crate::hir::TableRef,
) -> std::sync::Arc<[String]> {
    let Some(crate::hir::ResolvedTable::TempTable { fields, .. }) = table.metadata.as_ref() else {
        return std::sync::Arc::from([]);
    };
    if table.subquery.is_empty() {
        return std::sync::Arc::from([]);
    }
    std::sync::Arc::clone(
        cache.entry(table.range).or_insert_with(|| fields.iter().map(|f| f.name.clone()).collect()),
    )
}

impl<'a> LoweringContext<'a> {
    pub fn new(resolver: Option<&'a dyn QueryMetadataResolver>) -> Self {
        Self::with_mode(resolver, false)
    }

    pub(super) fn new_for_graph(resolver: Option<&'a dyn QueryMetadataResolver>) -> Self {
        Self::with_mode(resolver, true)
    }

    fn with_mode(resolver: Option<&'a dyn QueryMetadataResolver>, graph_only: bool) -> Self {
        Self {
            scope: match resolver {
                Some(resolver) => Scope::new_with_resolver(resolver),
                None => Scope::new(),
            },
            resolver,
            diagnostics: Vec::new(),
            source_map: SdblSourceMap::new(),
            graph_only,
            syntax_clean: false,
            empty_condition_vt_ranges: Vec::new(),
            nested_available_fields: rustc_hash::FxHashMap::default(),
        }
    }

    pub(super) fn record_token(&mut self, token: &SyntaxToken, category: TokenCategory) {
        if self.graph_only {
            return;
        }
        let info = TokenInfo::new(token.text_range(), token.kind(), token.text().to_string());
        self.source_map.add_token(info, category);
    }

    pub(super) fn record_keyword_by_text(
        &mut self,
        node: &SyntaxNode,
        en_text: &str,
        ru_text: &str,
        category: TokenCategory,
    ) {
        if self.graph_only {
            return;
        }
        for element in node.descendants_with_tokens() {
            if let Some(token) = element.as_token() {
                if token.kind() == SyntaxKind::IDENT {
                    let text_lower = token.text().fold_lower();
                    if text_lower == en_text.fold_lower() || text_lower == ru_text.fold_lower() {
                        self.record_token(token, category);
                        return;
                    }
                }
            }
        }
    }

    pub(super) fn record_expression_metadata_object_ref(
        &mut self,
        mdo_type: bsl_metadata::MdoType,
        object_name: &str,
        range: text_size::TextRange,
    ) {
        if self.graph_only || mdo_type.is_register() {
            return;
        }
        if let Some(resolver) = self.resolver {
            if resolver.resolve_metadata_object(mdo_type, object_name).is_none() {
                return;
            }
        }
        self.source_map.record_metadata_reference(crate::metadata_reference::MetadataReference {
            range,
            owner_kind: mdo_type,
            owner_name: object_name.to_string(),
            members: Vec::new(),
            is_expression_object_ref: true,
        });
    }
}
