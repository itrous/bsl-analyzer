//! Semantic write-effect analysis for managed form commands.
//!
//! Determines whether a form command handler (or a same-module helper it calls, either
//! directly through the form context or by passing the main attribute as an argument)
//! modifies saved data of the form's main attribute while the command's `ModifiesSavedData`
//! / `ModifiesData` metadata flag is disabled. Uses per-compilation executable CFG reaching
//! definitions with [`StatementReadIndex`], intra-expression possible-write ordering
//! ([`crate::possible_writes::defs_reaching_read_with_index`]), precomputed argument passing
//! directions, form-context directives, [`CompilationModes`] environment transitions, and
//! resolved call targets.

mod body_analysis;

use std::collections::VecDeque;
use std::sync::Arc;

use bsl_metadata::{AttributeType, FormAttribute, MdoType, ModuleType, PlatformValueType};
use cfg::{CfgVertex, ControlFlowGraph};
use dataflow::reaching_defs::{DefSite, ExecutionChoices, ReachingDefsResult, StatementReadIndex};
use hir_def::body::Body;
use hir_def::execution_env::{is_compilation_directive, CompilationModes};
use hir_def::hir::{Expr, ExprIdx, Stmt};
use hir_def::item_tree::AnnotationKind;
use hir_def::{
    BindingId, ExprId, IdConversion, LocalRange, MethodId, MethodIdInput, MethodKey, ModuleId,
    Name, StmtId,
};
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::fold_lower_per_char;
use syntax::TextRange;
use vfs::FileId;

use self::body_analysis::{
    is_container_inserting_method, is_row_array_method, method_call_target,
    record_container_mutation_origins, BodyWriteAnalyzer,
};
use crate::body_flow::BodyFlow;
use crate::call_resolution::CandidateId;
use crate::db::HirDatabase;
use crate::infer::{argument_passing_in_binding_for_db, BodyInferenceResult, TextCompilation};
use crate::method_environment::method_has_form_context;

/// A managed form command whose metadata disables `ModifiesSavedData` / `ModifiesData`
/// while its handler (directly or through a same-module helper) modifies saved data
/// rooted at the form's main attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormCommandMainAttrWrite {
    pub command_name: String,
    pub action_name: String,
    pub main_attr_name: String,
    pub handler_name_range: TextRange,
    pub write_range: TextRange,
}

/// Upper bound on `(method, masks, modes)` states explored per command handler so recursive
/// parameter-permuting helpers cannot cause exponential state blowup.
const MAX_SEARCH_STATES: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq)]
enum MainOrigin {
    /// Live reference to the main attribute, its sub-objects, tabular sections, or a row.
    Direct,
    /// Detached container whose elements are live row references (`НайтиСтроки`).
    RowArray,
}

/// Reachability node: `(method, direct_param_mask, row_array_param_mask, allowed_modes)`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct SearchState {
    method: MethodKey,
    direct_params: u64,
    array_params: u64,
    allowed_modes: Option<CompilationModes>,
}

struct StateSummary {
    direct_write: Option<TextRange>,
    callees: Vec<SearchState>,
}

/// Find all commands of the managed form module at `file_id` whose `ModifiesSavedData` /
/// `ModifiesData` flag is explicitly `false` yet whose handler modifies saved data of the
/// form's main attribute.
pub fn form_command_main_attr_writes(
    db: &dyn HirDatabase,
    file_id: FileId,
) -> Vec<FormCommandMainAttrWrite> {
    let module_id = ModuleId::new(file_id);
    let metadata = db.module_metadata(module_id);
    if metadata.module_type != ModuleType::FormModule {
        return Vec::new();
    }
    let Some(form) = metadata.form.as_deref() else {
        return Vec::new();
    };
    if !form.is_managed() {
        return Vec::new();
    }
    let Some(main_attr) = form.main_attribute() else {
        return Vec::new();
    };
    if !main_attribute_holds_saved_data(main_attr) {
        return Vec::new();
    }

    let candidate_commands: Vec<_> = form
        .commands()
        .iter()
        .filter(|cmd| cmd.modifies_data == Some(false) && !cmd.actions.is_empty())
        .collect();
    if candidate_commands.is_empty() {
        return Vec::new();
    }

    let symbol_tree = db.symbol_tree(module_id);
    let module_bodies = db.module_bodies(module_id);
    let main_lower = fold_lower_per_char(&main_attr.name);
    let mut search = CommandWriteSearch {
        db,
        module_id,
        main_lower: &main_lower,
        module_bodies: &module_bodies,
        body_cache: FxHashMap::default(),
        state_cache: FxHashMap::default(),
    };

    let mut out = Vec::new();
    for cmd in candidate_commands {
        let mut seen_actions = FxHashSet::default();
        'cmd_actions: for action in &cmd.actions {
            let action_lower = fold_lower_per_char(action);
            if action_lower.is_empty() || !seen_actions.insert(action_lower) {
                continue;
            }
            for handler in symbol_tree.find_methods(&Name::new(action)) {
                let start = SearchState {
                    method: handler.id.local_id,
                    direct_params: 0,
                    array_params: 0,
                    allowed_modes: None,
                };
                if let Some(write_range) = search.find_reachable_write(start) {
                    out.push(FormCommandMainAttrWrite {
                        command_name: cmd.name.clone(),
                        action_name: action.clone(),
                        main_attr_name: main_attr.name.clone(),
                        handler_name_range: handler.name_range,
                        write_range,
                    });
                    break 'cmd_actions;
                }
            }
        }
    }

    out
}

/// Only applied objects, record sets, record managers, and constants sets hold saved
/// database data; dynamic lists, settings composers, reports, and data processors do not.
fn main_attribute_holds_saved_data(attr: &FormAttribute) -> bool {
    match &attr.attr_type {
        AttributeType::Platform(PlatformValueType::ConstantsSet)
        | AttributeType::InformationRegisterRecordManager { .. } => true,
        AttributeType::AnyObjectRef { mdo_type } => is_saved_data_mdo_type(*mdo_type),
        other => other
            .as_reference_target()
            .is_some_and(|(mdo_type, _)| is_saved_data_mdo_type(mdo_type)),
    }
}

fn is_saved_data_mdo_type(mdo_type: MdoType) -> bool {
    matches!(
        mdo_type,
        MdoType::Catalog
            | MdoType::Document
            | MdoType::ChartOfCharacteristicTypes
            | MdoType::ChartOfAccounts
            | MdoType::ChartOfCalculationTypes
            | MdoType::BusinessProcess
            | MdoType::Task
            | MdoType::ExchangePlan
            | MdoType::Constant
            | MdoType::InformationRegister
            | MdoType::AccumulationRegister
            | MdoType::AccountingRegister
            | MdoType::CalculationRegister
    )
}

/// Whether calling `decl` from client code in a managed form performs a remote client-to-server
/// transition (`&НаСервере`, `&НаСервереБезКонтекста`, or unannotated form-module default).
/// Dual-context methods (`&НаКлиентеНаСервере*`) and `&НаКлиенте` execute locally on the client.
fn is_remote_server_form_method(decl: Option<&hir_def::MethodDecl>) -> bool {
    let Some(decl) = decl else {
        return false;
    };
    let compilation_dir = decl.directives.iter().copied().find(is_compilation_directive);
    matches!(
        compilation_dir,
        None | Some(AnnotationKind::AtServer | AnnotationKind::AtServerNoContext)
    )
}

struct CompiledFlow {
    modes: CompilationModes,
    choices: FxHashMap<LocalRange, bool>,
    excluded: FxHashSet<StmtId>,
    local_decls: FxHashSet<String>,
    has_row_array_calls: bool,
    /// Element-inserting/replacing statements (`Вставить`, `Добавить`, `Выборка[i] = ...`)
    /// keyed by the originating `RowArray` allocation or parameter `DefSite`, traced through
    /// local variable aliases so CFG order and alias mutations are both respected.
    container_mutations: FxHashMap<DefSite, FxHashSet<StmtId>>,
    reaching: Arc<ReachingDefsResult>,
    read_index: StatementReadIndex,
}

/// Reusable per-method dataflow and inference artifacts so each method in the form solves
/// compiled reaching definitions and argument directions at most once.
struct MethodFlowCache {
    has_form_context: bool,
    param_count: usize,
    inferred: Arc<BodyInferenceResult>,
    cfg: Arc<ControlFlowGraph>,
    stmt_pos_in_block: FxHashMap<StmtId, usize>,
    compilations: Vec<CompiledFlow>,
    enclosing_stmt: Box<[Option<StmtId>]>,
    param_indices: FxHashMap<BindingId, usize>,
    for_each_collections: FxHashMap<BindingId, (StmtId, ExprIdx)>,
}

impl MethodFlowCache {
    fn build(
        db: &dyn HirDatabase,
        module_id: ModuleId,
        local_id: MethodKey,
        body: &Arc<Body>,
    ) -> Option<Self> {
        let method_id = MethodId { module: module_id, local_id };
        let has_form_context = method_has_form_context(db.interface_method(method_id).as_deref());
        let method_input = MethodIdInput::new(db, method_id);
        let inferred = db.infer_method(method_input);
        if inferred.owner_is_dead {
            return None;
        }

        // Precompute once per method which bare arguments are proven non-rebinding (`ByVal`
        // parameters and `New` constructor arguments). Every surviving `DefSite::MayWrite`
        // in the compiled reaching-definitions solutions is then a genuine rebinding write,
        // avoiding repeated `call_arg_bindings` scans at read time.
        let mut non_rebinding_args: FxHashSet<ExprId> = FxHashSet::default();
        for binding in &inferred.call_arg_bindings {
            for (position, &arg) in binding.args.iter().enumerate() {
                if matches!(body.expr(arg), Expr::Path(_))
                    && matches!(
                        argument_passing_in_binding_for_db(db, binding, position),
                        Some(bsl_platform::ParamPassing::ByVal)
                    )
                {
                    non_rebinding_args.insert(arg);
                }
            }
        }
        for (_, expr) in body.exprs_iter() {
            if let Expr::New { args, .. } = expr {
                for &arg in args.iter() {
                    non_rebinding_args.insert(ExprId::from_idx(arg));
                }
            }
        }

        let enclosing_stmt = body.build_enclosing_stmt_index();
        let mut param_names = FxHashSet::default();
        let mut param_indices = FxHashMap::default();
        for (idx, param_id) in body.params().enumerate() {
            param_names.insert(fold_lower_per_char(body.binding(param_id).name.as_str()));
            param_indices.insert(param_id, idx);
        }
        let param_count = param_indices.len();

        let mut for_each_collections = FxHashMap::default();
        for (stmt_id, stmt) in body.stmts_iter() {
            if let Stmt::ForEach { var, collection, .. } = stmt {
                for_each_collections.insert(BindingId::from_idx(*var), (stmt_id, *collection));
            }
        }

        let mut raw_compilations =
            inferred.text_flow.compilations(body, inferred.owner, &inferred.implicit_locals);
        if raw_compilations.is_empty() {
            raw_compilations.push(TextCompilation::default());
        }

        let flow = BodyFlow::for_method(db, method_input, body);
        let cfg = flow.cfg(db);
        let mut stmt_pos_in_block = FxHashMap::default();
        for (_, vertex) in cfg.vertices() {
            if let CfgVertex::BasicBlock(block) = vertex {
                for (pos, &stmt_id) in block.statements().iter().enumerate() {
                    stmt_pos_in_block.insert(stmt_id, pos);
                }
            }
        }
        let dead_stmts: FxHashSet<StmtId> = inferred.dead_stmts.iter().copied().collect();
        let mut compilations = Vec::with_capacity(raw_compilations.len());
        for comp in raw_compilations {
            let modes = CompilationModes { desktop: comp.environments, mobile: comp.mobile };
            let choices_map = comp.choices;
            let choices = ExecutionChoices {
                branches: Some(choices_map.clone()),
                argument_may_write: &|arg| !non_rebinding_args.contains(&arg),
            };
            let Some(reaching) = flow.compiled_reaching_defs(db, choices) else {
                continue;
            };
            let read_index = StatementReadIndex::new(Arc::clone(&reaching));
            let mut excluded = comp.excluded;
            excluded.extend(dead_stmts.iter().copied());

            let mut local_decls = param_names.clone();
            let mut mutation_sites: Vec<(StmtId, ExprIdx)> = Vec::new();
            for (stmt_id, stmt) in body.stmts_iter() {
                if excluded.contains(&stmt_id) {
                    continue;
                }
                match stmt {
                    Stmt::VarDecl { bindings } => {
                        for &binding_id in bindings.iter() {
                            local_decls.insert(fold_lower_per_char(
                                body.binding_idx(binding_id).name.as_str(),
                            ));
                        }
                    }
                    Stmt::Assign { target, .. } => {
                        if let Expr::Index { base, .. } = body.expr_idx(*target) {
                            if !reaching.proves_unreachable(ExprId::from_idx(*target)) {
                                mutation_sites.push((stmt_id, *base));
                            }
                        }
                    }
                    _ => {}
                }
            }

            let mut has_row_array_calls = false;
            for (expr_id, _) in body.exprs_iter() {
                let Some((receiver, method)) = method_call_target(body, expr_id.to_idx()) else {
                    continue;
                };
                let stmt =
                    enclosing_stmt.get(u32::from(expr_id.into_raw()) as usize).copied().flatten();
                if stmt.is_none_or(|s| excluded.contains(&s))
                    || reaching.proves_unreachable(expr_id)
                {
                    continue;
                }
                if is_row_array_method(method) {
                    has_row_array_calls = true;
                }
                if is_container_inserting_method(method) {
                    if let Some(mut_stmt) = stmt {
                        mutation_sites.push((mut_stmt, receiver));
                    }
                }
            }

            let mut container_mutations: FxHashMap<DefSite, FxHashSet<StmtId>> =
                FxHashMap::default();
            if has_row_array_calls || param_count > 0 {
                for (mut_stmt, base_expr) in mutation_sites {
                    record_container_mutation_origins(
                        body,
                        &enclosing_stmt,
                        &excluded,
                        &reaching,
                        &read_index,
                        mut_stmt,
                        base_expr,
                        &mut container_mutations,
                    );
                }
            }

            compilations.push(CompiledFlow {
                modes,
                choices: choices_map,
                excluded,
                local_decls,
                has_row_array_calls,
                container_mutations,
                reaching,
                read_index,
            });
        }
        if compilations.is_empty() {
            return None;
        }

        Some(Self {
            has_form_context,
            param_count,
            inferred,
            cfg,
            stmt_pos_in_block,
            compilations,
            enclosing_stmt,
            param_indices,
            for_each_collections,
        })
    }
}

struct CommandWriteSearch<'a> {
    db: &'a dyn HirDatabase,
    module_id: ModuleId,
    main_lower: &'a str,
    module_bodies: &'a hir_def::ModuleBodies,
    body_cache: FxHashMap<MethodKey, Option<MethodFlowCache>>,
    state_cache: FxHashMap<SearchState, StateSummary>,
}

impl CommandWriteSearch<'_> {
    /// Bounded O(V + E) graph reachability over `(MethodKey, direct_params, array_params, modes)`
    /// states, reusing per-state summaries across diamonds, cycles, and commands.
    fn find_reachable_write(&mut self, start: SearchState) -> Option<TextRange> {
        let mut visited = FxHashSet::default();
        let mut queue = VecDeque::new();
        visited.insert(start);
        queue.push_back(start);

        while let Some(state) = queue.pop_front() {
            self.db.unwind_if_revision_cancelled();
            let summary = self.summarize_state(state);
            if let Some(range) = summary.direct_write {
                return Some(range);
            }
            for &next in &summary.callees {
                if visited.len() >= MAX_SEARCH_STATES {
                    return None;
                }
                if visited.insert(next) {
                    queue.push_back(next);
                }
            }
        }

        None
    }

    fn summarize_state(&mut self, state: SearchState) -> &StateSummary {
        if !self.state_cache.contains_key(&state) {
            let summary = self.compute_state_summary(state);
            self.state_cache.insert(state, summary);
        }
        &self.state_cache[&state]
    }

    fn compute_state_summary(&mut self, state: SearchState) -> StateSummary {
        let Some(lower) = self.module_bodies.lower_result(state.method) else {
            return StateSummary { direct_write: None, callees: Vec::new() };
        };
        let body = &lower.result.body;
        let source_map = &lower.result.source_map;
        let base = lower.base;

        let db = self.db;
        let module_id = self.module_id;
        let cached_flow = self
            .body_cache
            .entry(state.method)
            .or_insert_with(|| MethodFlowCache::build(db, module_id, state.method, body));
        let Some(flow_cache) = cached_flow.as_ref() else {
            return StateSummary { direct_write: None, callees: Vec::new() };
        };

        // Mask out bits beyond this method's declared parameter count.
        let param_mask = if flow_cache.param_count >= 64 {
            u64::MAX
        } else {
            (1u64 << flow_cache.param_count) - 1
        };
        let direct_params = state.direct_params & param_mask;
        let array_params = state.array_params & param_mask;

        if !flow_cache.has_form_context && direct_params == 0 && array_params == 0 {
            return StateSummary { direct_write: None, callees: Vec::new() };
        }

        let mut earliest_write: Option<LocalRange> = None;
        let mut seen_callees = FxHashSet::default();
        let mut callees = Vec::new();

        for compiled in &flow_cache.compilations {
            let active_modes = match state.allowed_modes {
                Some(allowed) if !compiled.modes.is_empty() => {
                    let shared = allowed.intersection(compiled.modes);
                    if shared.is_empty() {
                        continue;
                    }
                    Some(shared)
                }
                Some(allowed) => Some(allowed),
                None => (!compiled.modes.is_empty()).then_some(compiled.modes),
            };

            let analyzer = BodyWriteAnalyzer {
                body,
                cache: flow_cache,
                compiled,
                main_lower: self.main_lower,
                allow_implicit_main: flow_cache.has_form_context,
                direct_params,
                array_params,
                block_mutated_at_entry: std::cell::RefCell::new(FxHashMap::default()),
            };

            if let Some(range) = analyzer.find_earliest_write(source_map) {
                let replace = earliest_write
                    .is_none_or(|prev| range.in_root().start() < prev.in_root().start());
                if replace {
                    earliest_write = Some(range);
                }
            }

            if earliest_write.is_some() {
                continue;
            }

            for binding in &flow_cache.inferred.call_arg_bindings {
                if binding.in_dead_branch || compiled.reaching.proves_unreachable(binding.call_expr)
                {
                    continue;
                }
                let Some(call_stmt) = analyzer.enclosing_stmt(binding.call_expr) else {
                    continue;
                };
                if compiled.excluded.contains(&call_stmt) {
                    continue;
                }

                let mut direct_mask = 0u64;
                let mut array_mask = 0u64;
                for (idx, &arg_id) in binding.args.iter().enumerate() {
                    if idx >= 64 {
                        break;
                    }
                    match analyzer.arg_origin(arg_id.to_idx(), call_stmt) {
                        Some(MainOrigin::Direct) => direct_mask |= 1u64 << idx,
                        Some(MainOrigin::RowArray) => array_mask |= 1u64 << idx,
                        None => {}
                    }
                }

                let mut push_target = |callee_id: MethodId| {
                    if callee_id.module == module_id {
                        let callee_modes = active_modes.map(|caller_modes| {
                            if is_remote_server_form_method(
                                db.interface_method(callee_id).as_deref(),
                            ) {
                                caller_modes.with_remote_server_call()
                            } else {
                                caller_modes
                            }
                        });
                        let next = SearchState {
                            method: callee_id.local_id,
                            direct_params: direct_mask,
                            array_params: array_mask,
                            allowed_modes: callee_modes,
                        };
                        if seen_callees.insert(next) {
                            callees.push(next);
                        }
                    }
                };

                if let Some(targets) = flow_cache.inferred.user_call_targets.get(&binding.call_expr)
                {
                    for &callee_id in targets {
                        push_target(callee_id);
                    }
                } else {
                    for sig in binding.candidate.candidates.as_slice() {
                        if let CandidateId::User { method, .. } = sig.id {
                            push_target(MethodId::from(method));
                        }
                    }
                }
            }
        }

        StateSummary { direct_write: earliest_write.map(|r| r.lift(base)), callees }
    }
}
