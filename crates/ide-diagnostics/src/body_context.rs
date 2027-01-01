//! The view a check of ONE body gets.
//!
//! A body check reads the body's own lowering, syntax and dataflow, plus the
//! position-free [`AnalysisContext`]; it cannot reach the file's positional
//! state, so its result depends on the method's text and the module's
//! declarations only — the property the per-method diagnostics memo relies on.
//! Ranges are relative to the body's own root (`LocalRange`): the detached
//! method node for a method, the file root for module-level code.

use std::cell::RefCell;
use std::sync::{Arc, OnceLock};

use hir::{
    Body, BodySourceMap, DefWithBodyId, InferOwnerResult, LocalRange, LowerResult, MethodDecl,
    MethodId, ModuleId,
};
use syntax::ast::{self, AstNode};
use syntax::{NodeOrToken, SyntaxKind, SyntaxNode, SyntaxToken, WalkEvent};

use crate::AnalysisContext;

pub struct BodyContext<'a> {
    analysis: &'a AnalysisContext<'a>,
    owner: DefWithBodyId,
    root: SyntaxNode,
    lower: &'a LowerResult,
    decl: OnceLock<Option<Arc<MethodDecl>>>,
    cfg: OnceLock<Arc<hir::cfg::ControlFlowGraph>>,
    line_index: OnceLock<Arc<line_index::LineIndex>>,
    platform_global_calls: OnceLock<rustc_hash::FxHashSet<hir::ExprId>>,
    user_call_modules: OnceLock<rustc_hash::FxHashMap<LocalRange, ModuleId>>,
    replacement_applicabilities:
        RefCell<rustc_hash::FxHashMap<String, hir::ReplacementApplicability>>,
}

impl<'a> std::ops::Deref for BodyContext<'a> {
    type Target = AnalysisContext<'a>;

    fn deref(&self) -> &Self::Target {
        self.analysis
    }
}

impl<'a> BodyContext<'a> {
    /// `root` is the body's own root — the detached method node for a method,
    /// the file root for module-level code — and `lower` its lowering from
    /// that same root, so both speak `LocalRange` in the same coordinates.
    pub fn new(
        analysis: &'a AnalysisContext<'a>,
        owner: DefWithBodyId,
        root: SyntaxNode,
        lower: &'a LowerResult,
    ) -> Self {
        Self {
            analysis,
            owner,
            root,
            lower,
            decl: OnceLock::new(),
            cfg: OnceLock::new(),
            line_index: OnceLock::new(),
            platform_global_calls: OnceLock::new(),
            user_call_modules: OnceLock::new(),
            replacement_applicabilities: RefCell::new(Default::default()),
        }
    }

    pub fn owner(&self) -> DefWithBodyId {
        self.owner
    }

    pub fn module_id(&self) -> ModuleId {
        ModuleId::new(self.file_id)
    }

    /// `None` for module-level code.
    pub fn method_id(&self) -> Option<MethodId> {
        match self.owner {
            DefWithBodyId::Method(local_id) => {
                Some(MethodId { module: self.module_id(), local_id })
            }
            DefWithBodyId::ModuleCode => None,
        }
    }

    pub fn is_module_code(&self) -> bool {
        matches!(self.owner, DefWithBodyId::ModuleCode)
    }

    /// The method's declaration as its readers see it; `None` for module code.
    pub fn decl(&self) -> Option<&MethodDecl> {
        let method_id = self.method_id()?;
        self.decl.get_or_init(|| self.analysis.interface_method(method_id)).as_deref()
    }

    /// The method's name token — an identifier or the keyword standing in for
    /// one — or the whole method when the name is missing: the same choice the
    /// item tree makes for its `name_range`. `None` for module code.
    pub fn method_name_range(&self) -> Option<LocalRange> {
        if self.is_module_code() {
            return None;
        }
        let name = ast::ProcedureDef::cast(self.root.clone())
            .and_then(|def| def.name_or_keyword())
            .or_else(|| {
                ast::FunctionDef::cast(self.root.clone()).and_then(|def| def.name_or_keyword())
            })
            .map(|token| token.text_range())
            .unwrap_or_else(|| self.root.text_range());
        Some(LocalRange::of_detached_node(name))
    }

    pub fn body(&self) -> &Body {
        &self.lower.body
    }

    pub fn body_arc(&self) -> &Arc<Body> {
        &self.lower.body
    }

    pub fn source_map(&self) -> &BodySourceMap {
        &self.lower.source_map
    }

    pub fn lower(&self) -> &LowerResult {
        self.lower
    }

    /// The body's own root: every range this context hands out is relative to
    /// it, and every node it yields lies under it.
    pub fn root(&self) -> &SyntaxNode {
        &self.root
    }

    /// Positions in the body's own text. Module code speaks file coordinates,
    /// so it reuses the file's memoised index instead of materialising the
    /// whole file text; a method builds its own from the method text only —
    /// the file index would tie the per-method memo to every edit of the file.
    pub fn line_index(&self) -> &line_index::LineIndex {
        self.line_index.get_or_init(|| match self.owner {
            DefWithBodyId::ModuleCode => self.analysis.provider().line_index(self.file_id),
            DefWithBodyId::Method(local_id) => self
                .analysis
                .provider()
                .method_line_index(MethodId { module: self.module_id(), local_id }),
        })
    }

    pub fn text_of(&self, range: LocalRange) -> String {
        self.root.text().slice(range.in_root()).to_string()
    }

    pub fn range_of(&self, node: &SyntaxNode) -> LocalRange {
        LocalRange::of_detached_node(node.text_range())
    }

    pub fn token_range(&self, token: &SyntaxToken) -> LocalRange {
        LocalRange::of_detached_node(token.text_range())
    }

    /// Every node of the body, the root included. For module-level code the
    /// walk leaves method subtrees to their own bodies, so each node of the
    /// file belongs to exactly one body.
    pub fn nodes(&self) -> impl Iterator<Item = SyntaxNode> + '_ {
        let skip_methods = self.is_module_code();
        let mut preorder = self.root.preorder();
        std::iter::from_fn(move || loop {
            match preorder.next()? {
                WalkEvent::Enter(node) => {
                    if skip_methods && is_method_node(&node) {
                        preorder.skip_subtree();
                        continue;
                    }
                    return Some(node);
                }
                WalkEvent::Leave(_) => {}
            }
        })
    }

    /// Every token of the body in source order — neighbours in this stream are
    /// neighbours in the text — under the same ownership rule as
    /// [`Self::nodes`].
    pub fn tokens(&self) -> impl Iterator<Item = SyntaxToken> + '_ {
        let skip_methods = self.is_module_code();
        let mut preorder = self.root.preorder_with_tokens();
        std::iter::from_fn(move || loop {
            match preorder.next()? {
                WalkEvent::Enter(NodeOrToken::Token(token)) => return Some(token),
                WalkEvent::Enter(NodeOrToken::Node(node)) => {
                    if skip_methods && is_method_node(&node) {
                        preorder.skip_subtree();
                    }
                }
                WalkEvent::Leave(_) => {}
            }
        })
    }

    pub fn infer(&self) -> InferOwnerResult {
        self.analysis.infer_owner(self.owner)
    }

    /// Bare callee IDs with proved platform ownership, shared by body checks.
    pub fn unshadowed_platform_global_calls(&self) -> &rustc_hash::FxHashSet<hir::ExprId> {
        self.platform_global_calls.get_or_init(|| {
            self.analysis.provider().unshadowed_platform_global_calls(self.file_id, self.owner)
        })
    }

    /// Bare callee IDs owned by the platform global surface for policy checks.
    pub fn policy_platform_global_calls(&self) -> rustc_hash::FxHashSet<hir::ExprId> {
        self.analysis.provider().policy_platform_global_calls(self.file_id, self.owner)
    }

    /// Member accesses on union receivers where the member exists only in some
    /// closed variants and is proven absent in others.
    pub fn union_member_issues(&self) -> Vec<hir::UnionMemberIssue> {
        self.analysis.provider().union_member_issues(self.file_id, self.owner)
    }

    /// Index accesses `base[index]` on receivers whose type is proven not to support indexing.
    pub fn non_indexable_accesses(&self) -> Vec<hir::NonIndexableAccess> {
        self.analysis.provider().non_indexable_accesses(self.file_id, self.owner)
    }

    /// Possible desktop and mobile compilation modes for this body.
    pub fn owner_compilation_modes(&self) -> hir::execution_env::CompilationModes {
        self.analysis.provider().owner_compilation_modes(self.file_id, self.owner)
    }
    /// Callee ranges in this body resolved by inference to a user method, paired with that
    /// method's declaring module.
    pub fn user_call_modules(&self) -> &rustc_hash::FxHashMap<LocalRange, ModuleId> {
        self.user_call_modules.get_or_init(|| self.infer().user_call_modules(self.source_map()))
    }

    /// Proven value transfers keyed by the whole call expression in this body.
    pub fn platform_call_effects(
        &self,
    ) -> rustc_hash::FxHashMap<hir::ExprId, hir::dataflow::catch_outcome::CallEffect> {
        self.analysis.provider().platform_call_effects(self.file_id, self.owner)
    }

    /// One semantic verdict feeds a replacement's message and fix.
    pub fn replacement_applicability(&self, target: &str) -> hir::ReplacementApplicability {
        if let Some(result) = self.replacement_applicabilities.borrow().get(target).copied() {
            return result;
        }
        let result =
            self.analysis.provider().replacement_applicability(self.file_id, self.owner, target);
        self.replacement_applicabilities.borrow_mut().insert(target.to_owned(), result);
        result
    }

    /// Where the value of `expr` came from, proven on every path that reaches it in this body.
    pub fn value_origin(&self, expr: hir::ExprId) -> hir::ValueOrigin {
        self.analysis.provider().value_origin(self.file_id, self.owner(), expr)
    }

    /// Subset of `exprs` holding an object of the platform type with these Russian and English
    /// names, resolved once across the body.
    pub fn platform_object_exprs(
        &self,
        exprs: &[hir::ExprId],
        names: [&str; 2],
    ) -> rustc_hash::FxHashSet<hir::ExprId> {
        self.analysis.provider().platform_object_exprs(self.file_id, self.owner(), exprs, names)
    }

    /// Text facts of the requested comparison operands, proven in this body.
    pub fn text_comparison_facts(
        &self,
        operands: &[hir::ExprId],
    ) -> rustc_hash::FxHashMap<hir::ExprId, hir::TextFact> {
        self.analysis.provider().text_comparison_facts(
            self.file_id,
            self.owner(),
            self.body_arc(),
            self.unshadowed_platform_global_calls(),
            operands,
        )
    }

    /// Statically proven string and `НСтр`/`NStr` values of the requested expressions.
    pub fn static_string_values(
        &self,
        exprs: &[hir::ExprId],
    ) -> rustc_hash::FxHashMap<hir::ExprId, hir::StaticStringValue> {
        self.analysis.provider().static_string_values(
            self.file_id,
            self.owner(),
            self.body_arc(),
            exprs,
        )
    }

    /// Variables of `known_vars` handed to a project procedure proven to delete the temporary file
    /// named by that argument, keyed by call expression.
    pub fn temp_file_wrapper_deletions(
        &self,
        known_vars: &rustc_hash::FxHashSet<String>,
        is_deletion_call: &dyn Fn(&str) -> bool,
    ) -> rustc_hash::FxHashMap<hir::ExprIdx, rustc_hash::FxHashSet<String>> {
        self.analysis.provider().temp_file_wrapper_deletions(
            self.file_id,
            self.owner(),
            self.body(),
            known_vars,
            is_deletion_call,
        )
    }

    /// Whether each `Исключение` handler in `try_stmts` writes to the event log through a called
    /// project procedure (directly or transitively) or calls an unresolved procedure.
    pub fn catch_handlers_project_log(
        &self,
        try_stmts: &[hir::StmtId],
    ) -> rustc_hash::FxHashMap<hir::StmtId, hir::ProjectCatchLog> {
        let cfg = self.cfg();
        self.analysis.provider().catch_handlers_project_log(
            self.file_id,
            self.owner(),
            self.body(),
            &cfg,
            try_stmts,
        )
    }

    pub fn arg_diagnostics(&self) -> Arc<Vec<hir::InferenceDiagnostic>> {
        self.analysis.arg_diagnostics_of(self.owner)
    }

    pub fn cfg(&self) -> Arc<hir::cfg::ControlFlowGraph> {
        Arc::clone(self.cfg.get_or_init(|| match self.method_id() {
            Some(method_id) => self.analysis.method_cfg(method_id),
            None => self.analysis.module_level_cfg(),
        }))
    }

    pub fn reaching_definitions(
        &self,
    ) -> Option<Arc<hir::dataflow::reaching_defs::ReachingDefsResult>> {
        match self.method_id() {
            Some(method_id) => self.analysis.reaching_definitions(method_id),
            None => self.analysis.module_code_reaching_definitions(),
        }
    }

    /// Path termination is a question about a function's body; module code
    /// has no return to reach.
    pub fn path_terminates(
        &self,
    ) -> Option<Arc<hir::dataflow::path_terminates::PathTerminatesResult>> {
        self.method_id().and_then(|method_id| self.analysis.method_path_terminates(method_id))
    }

    pub fn hir_metrics(&self) -> Arc<hir::metrics::HirMethodMetrics> {
        match self.method_id() {
            Some(method_id) => self.analysis.method_hir_metrics(method_id),
            None => self
                .analysis
                .module_code_hir_metrics()
                .unwrap_or_else(|| Arc::new(hir::metrics::HirMethodMetrics::default())),
        }
    }

    /// `None` for module code, whose complexity no check reports.
    pub fn cyclomatic(&self) -> Option<u32> {
        self.method_id().map(|method_id| self.analysis.method_cyclomatic(method_id))
    }

    pub fn security_state(
        &self,
    ) -> Option<Arc<hir::dataflow::DataflowResult<hir::dataflow::security_state::SecurityModeState>>>
    {
        match self.method_id() {
            Some(method_id) => self.analysis.method_security_state(method_id),
            None => self.analysis.module_code_security_state(),
        }
    }

    pub fn effect_summary(&self) -> Option<Arc<hir::dataflow::effect_summary::EffectSummary>> {
        self.method_id().map(|method_id| self.analysis.method_effect_summary(method_id))
    }

    pub fn executed_query_texts(&self) -> Option<Arc<[hir::ExecutedQueryText]>> {
        self.method_id().map(|method_id| self.analysis.executed_query_texts(method_id))
    }

    pub fn executed_query_parameter_facts(
        &self,
    ) -> rustc_hash::FxHashMap<hir::ExprId, hir::ExecutedQueryParameterFacts> {
        self.analysis.provider().executed_query_parameter_facts(
            self.file_id,
            self.owner(),
            self.body_arc(),
        )
    }

    pub fn method_sdbl_hir(&self) -> Option<hir::MethodSdblHir> {
        self.method_id().map(|method_id| self.analysis.provider().method_sdbl_hir(method_id))
    }
}

pub(crate) fn is_method_node(node: &SyntaxNode) -> bool {
    matches!(node.kind(), SyntaxKind::PROCEDURE_DEF | SyntaxKind::FUNCTION_DEF)
}
