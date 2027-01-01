//! The types a module variable takes from the assignments in every body of its module.
//!
//! A body reads a variable another body assigned, so the type at the read is what all the
//! assignments of the module agree on. The summary is acyclic by construction: a body is
//! inferred for it apart from its ordinary inference, reads no summary itself and takes the
//! result of a user call from documentation alone. A value that needs more than that, like any
//! other value whose type is not proven on every path, leaves the variable with no type.

use super::*;
use bsl_types::facet::TableSource;
use hir_def::item_tree::AnnotationKind;
use hir_def::ModuleNameInput;

/// What one body does to the variables of its module.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BodyVariableWrites {
    /// `Выполнить` may assign any variable.
    assigns_any: bool,
    /// A syntax error lost statements of the body, and an assignment may be among them.
    writes_lost: bool,
    /// Each write with the types its value can have, `None` when they are not all known.
    writes: Vec<(NormName, Option<Vec<TypeId>>)>,
}

/// Every type a module variable can hold after an assignment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModuleVariableTypes {
    /// Empty when the types are not all known. `Неопределено` is left out: a variable holds it
    /// before the first assignment in any case.
    pub(super) types: Vec<TypeId>,
    /// Some body of the module could not be read whole. The types still serve the reader who is
    /// editing the module, but prove no member absent.
    pub(super) writes_lost: bool,
}

/// Call sites whose receiver is open (skip arity and type checks) and arguments whose value
/// flows from an open source (treat argument as unknown in `arg_diagnostics`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct OpenArgSuppressions {
    pub(crate) calls: FxHashSet<ExprId>,
    pub(crate) args: FxHashSet<ExprId>,
}

impl OpenArgSuppressions {
    pub(super) fn heap_bytes(&self) -> usize {
        heap_estimate::map_table_bytes::<ExprId, ()>(self.calls.len())
            + heap_estimate::map_table_bytes::<ExprId, ()>(self.args.len())
    }
}

type OpenKey = (ExprId, bool, bool);

/// Tarjan-SCC memoised walk state for [`InferenceContext::value_may_be_open`].
///
/// `disc` holds only vertices currently on `scc_stack`, so every closed SCC is popped
/// straight into `known_closed` and removed from `disc`, and `finish_root(true)` drains
/// only the active stack in O(|scc_stack|) time without scanning map capacity.
pub(super) struct OpenWalk {
    known_open: FxHashSet<OpenKey>,
    known_closed: FxHashSet<OpenKey>,
    disc: FxHashMap<OpenKey, usize>,
    scc_stack: Vec<OpenKey>,
    next_disc: usize,
    low: usize,
}

impl Default for OpenWalk {
    fn default() -> Self {
        Self {
            known_open: FxHashSet::default(),
            known_closed: FxHashSet::default(),
            disc: FxHashMap::default(),
            scc_stack: Vec::new(),
            next_disc: 0,
            low: usize::MAX,
        }
    }
}

impl OpenWalk {
    pub(super) fn enter(&mut self, key: OpenKey) -> Result<(usize, usize), bool> {
        if self.known_open.contains(&key) {
            return Err(true);
        }
        if self.known_closed.contains(&key) {
            return Err(false);
        }
        if let Some(&d) = self.disc.get(&key) {
            self.low = self.low.min(d);
            return Err(false);
        }
        let my_disc = self.next_disc;
        self.next_disc += 1;
        self.disc.insert(key, my_disc);
        self.scc_stack.push(key);
        let prev_low = self.low;
        self.low = my_disc;
        Ok((my_disc, prev_low))
    }

    pub(super) fn leave(&mut self, key: OpenKey, (my_disc, prev_low): (usize, usize), open: bool) {
        let my_low = self.low;
        self.low = prev_low.min(my_low);
        if open {
            self.known_open.insert(key);
        } else if my_low == my_disc {
            while let Some(member) = self.scc_stack.pop() {
                self.disc.remove(&member);
                self.known_closed.insert(member);
                if member == key {
                    break;
                }
            }
        }
    }

    pub(super) fn finish_root(&mut self, open: bool) {
        if open {
            while let Some(member) = self.scc_stack.pop() {
                self.disc.remove(&member);
            }
        }
        debug_assert!(self.scc_stack.is_empty() && self.disc.is_empty());
        self.next_disc = 0;
        self.low = usize::MAX;
    }
}

/// A place that may assign a variable.
enum VariableWrite {
    Value(ExprId),
    /// A bare name given to a call that may write the argument back.
    Argument {
        call: ExprId,
        arg: ExprId,
    },
    /// A loop over the variable, an assignment through `ЭтотОбъект`.
    Opaque,
    /// `Выполнить`, which names no variable.
    Any,
}

struct CandidateWrite {
    /// The variable; `None` for a write that names none.
    name: Option<NormName>,
    stmt: Option<StmtId>,
    write: VariableWrite,
}

fn body_variable_writes_heap(v: &Arc<BodyVariableWrites>) -> usize {
    use heap_estimate::vec_bytes;
    std::mem::size_of::<BodyVariableWrites>()
        + vec_bytes::<(NormName, Option<Vec<TypeId>>)>(v.writes.len())
        + v.writes
            .iter()
            .filter_map(|(_, types)| types.as_ref())
            .map(|types| vec_bytes::<TypeId>(types.len()))
            .sum::<usize>()
}

fn variable_types_heap(v: &Arc<ModuleVariableTypes>) -> usize {
    std::mem::size_of::<ModuleVariableTypes>() + heap_estimate::vec_bytes::<TypeId>(v.types.len())
}

fn effective_variable_types_heap(v: &Arc<FxHashMap<NormName, Arc<ModuleVariableTypes>>>) -> usize {
    heap_estimate::map_table_bytes::<NormName, Arc<ModuleVariableTypes>>(v.len())
        + v.values().map(variable_types_heap).sum::<usize>()
}

/// The writes of one method to the variables of its module.
#[salsa::tracked(
    eviction(policy = sieve, capacity = 65536),
    heap_size = body_variable_writes_heap,
    returns(ref)
)]
pub fn method_variable_writes_query<'db>(
    db: &'db dyn HirDatabase,
    method: MethodIdInput<'db>,
) -> Arc<BodyVariableWrites> {
    let mid = method.method_id(db);
    let names = hir_def::module_variable_names_query(db, FileIdInput::new(db, mid.module.file_id));
    let body = db.method_body_ref(method);
    let owner = DefWithBodyId::Method(mid.local_id);
    Arc::new(body_variable_writes(owner, body, &names, || {
        Some(InferenceContext::new_for_method(db, method, body))
    }))
}

/// The writes of the module-level code to the variables of its module.
#[salsa::tracked(
    eviction(policy = sieve, capacity = 65536),
    heap_size = body_variable_writes_heap,
    returns(ref)
)]
pub fn module_code_variable_writes_query<'db>(
    db: &'db dyn HirDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<BodyVariableWrites> {
    let file_id = file_id_input.file_id(db);
    let names = hir_def::module_variable_names_query(db, file_id_input);
    let bodies = db.module_bodies_ref(hir_def::ModuleId::new(file_id));
    let Some(body) = bodies.module_code_arc() else {
        return Arc::default();
    };
    Arc::new(body_variable_writes(DefWithBodyId::ModuleCode, body, &names, || {
        Some(InferenceContext::new_for_module_code(db, file_id, body))
    }))
}

/// The types of one module variable.
#[salsa::tracked(
    eviction(policy = sieve, capacity = 65536),
    heap_size = variable_types_heap,
    returns(ref)
)]
pub fn module_variable_types_query<'db>(
    db: &'db dyn HirDatabase,
    key: ModuleNameInput<'db>,
) -> Arc<ModuleVariableTypes> {
    let file_id = key.file_id(db);
    let interface = db.module_interface_ref(hir_def::ModuleId::new(file_id));
    let name = key.name(db);
    if !assigned_by_its_module_alone(interface, name) {
        return Arc::default();
    }
    let bodies = interface
        .methods()
        .map(|method| &**method_variable_writes_query(db, MethodIdInput::new(db, method.id)))
        .chain([&**module_code_variable_writes_query(db, FileIdInput::new(db, file_id))]);
    joined_types(db, name, bodies)
}

/// [`module_variable_types_query`] for every variable of a module an extension changes through
/// `&ИзменениеИКонтроль`: a changed method counts with the body the extension gives it.
#[salsa::tracked(lru = 256, heap_size = effective_variable_types_heap, returns(ref))]
pub fn effective_module_variable_types_query<'db>(
    db: &'db dyn HirDatabase,
    eid: EffectiveModuleId<'db>,
) -> Arc<FxHashMap<NormName, Arc<ModuleVariableTypes>>> {
    let base_file = eid.base_file(db);
    let ext_file = eid.ext_file(db);
    let interface = hir_def::effective_module::module_interface_effective(db, eid);
    let names: FxHashSet<NormName> = interface
        .variables()
        .map(|variable| NormName::intern(variable.name.as_str()))
        .filter(|name| assigned_by_its_module_alone(&interface, *name))
        .collect();
    if names.is_empty() {
        return Arc::default();
    }
    let changed = hir_def::effective_module::changed_method_keys(db, eid);
    let bodies = hir_def::effective_module::module_bodies_effective(db, eid);
    let base_module = hir_def::ModuleId::new(base_file);
    let mut writes =
        vec![Arc::clone(module_code_variable_writes_query(db, FileIdInput::new(db, base_file)))];
    for method in interface.methods() {
        let local_id = method.id.local_id;
        if !changed.contains(&local_id) {
            let base = hir_def::MethodId { module: base_module, local_id };
            let base = MethodIdInput::new(db, base);
            writes.push(Arc::clone(method_variable_writes_query(db, base)));
            continue;
        }
        let Some(lowered) = bodies.lower_result(local_id) else { continue };
        let owner = DefWithBodyId::Method(local_id);
        writes.push(Arc::new(body_variable_writes(owner, &lowered.result.body, &names, || {
            routed_inference_context(db, ext_file, owner, Some(eid), None)
        })));
    }
    writes.extend(extension_writes(db, ext_file, &names));
    let types = names
        .into_iter()
        .map(|name| (name, joined_types(db, name, writes.iter().map(|writes| &**writes))))
        .collect();
    Arc::new(types)
}

pub(super) fn set_effective_module_variable_types_lru_capacity(
    db: &mut dyn HirDatabase,
    cap: usize,
) {
    effective_module_variable_types_query::set_lru_capacity(db, cap);
}

/// The assignments the extension's own bodies make to the base variables `names`. Their values
/// are inferred against the extension module, so only the fact of a write is taken from them.
fn extension_writes(
    db: &dyn HirDatabase,
    ext_file: FileId,
    names: &FxHashSet<NormName>,
) -> Option<Arc<BodyVariableWrites>> {
    let own = hir_def::module_variable_names_query(db, FileIdInput::new(db, ext_file));
    let borrowed: FxHashSet<NormName> = names.difference(&own).copied().collect();
    let ext_module = hir_def::ModuleId::new(ext_file);
    let methods = db
        .module_interface_ref(ext_module)
        .methods()
        .filter(|method| !method.directives.contains(&AnnotationKind::ChangeAndValidate))
        .map(|method| {
            let body = db.method_body_ref(MethodIdInput::new(db, method.id));
            (DefWithBodyId::Method(method.id.local_id), body)
        });
    let module_code = db.module_bodies_ref(ext_module).module_code_arc();
    let bodies = methods.chain(module_code.map(|body| (DefWithBodyId::ModuleCode, body)));
    let mut found = BodyVariableWrites::default();
    for (owner, body) in bodies {
        found.writes_lost |= hir_def::body::events::statements_incomplete(body);
        for candidate in candidate_writes(owner, body, &borrowed) {
            match candidate.name {
                Some(name) => found.writes.push((name, None)),
                None => found.assigns_any = true,
            }
        }
    }
    (found != BodyVariableWrites::default()).then(|| Arc::new(found))
}

/// An exported variable is assigned from other modules too.
fn assigned_by_its_module_alone(interface: &ModuleInterface, name: NormName) -> bool {
    let mut declarations = interface
        .variables()
        .filter(|variable| NormName::intern(variable.name.as_str()) == name)
        .peekable();
    declarations.peek().is_some() && declarations.all(|variable| !variable.is_export)
}

fn joined_types<'a>(
    db: &dyn HirDatabase,
    name: NormName,
    bodies: impl Iterator<Item = &'a BodyVariableWrites>,
) -> Arc<ModuleVariableTypes> {
    let undefined = db.undefined();
    let mut joined = ModuleVariableTypes::default();
    for body in bodies {
        if body.assigns_any {
            return Arc::default();
        }
        joined.writes_lost |= body.writes_lost;
        for (_, types) in body.writes.iter().filter(|(written, _)| *written == name) {
            let Some(types) = types else {
                return Arc::default();
            };
            for ty in types.iter().copied().filter(|ty| *ty != undefined) {
                if !joined.types.contains(&ty) {
                    joined.types.push(ty);
                }
            }
        }
    }
    Arc::new(joined)
}

/// Every place of `body` that may assign one of the module variables `names`, live or not.
fn candidate_writes(
    owner: DefWithBodyId,
    body: &Body,
    names: &FxHashSet<NormName>,
) -> Vec<CandidateWrite> {
    if names.is_empty() {
        return Vec::new();
    }
    // Module-level code declares the variables themselves; in a method a declaration of the
    // name takes it over. One inside `#Если` does so in some of the environments only.
    let mut own: FxHashSet<NormName> = FxHashSet::default();
    if matches!(owner, DefWithBodyId::Method(_)) {
        own.extend(body.params().map(|id| NormName::intern(body.binding(id).name.as_str())));
        for stmt in body.body_stmts_typed() {
            if let Stmt::VarDecl { bindings } = body.stmt_idx(*stmt) {
                own.extend(bindings.iter().map(|id| {
                    NormName::intern(body.binding(BindingId::from_idx(*id)).name.as_str())
                }));
            }
        }
    }
    let variable = |name: &Name| {
        let name = NormName::intern(name.as_str());
        (names.contains(&name) && !own.contains(&name)).then_some(name)
    };

    let mut found = Vec::new();
    for (stmt_id, stmt) in body.stmts_iter() {
        let (name, write) = match stmt {
            Stmt::Assign { target, value } => match body.expr_idx(*target) {
                Expr::Path(name) => {
                    (variable(name), VariableWrite::Value(ExprId::from_idx(*value)))
                }
                Expr::Field { base, field } => {
                    let through_self = matches!(body.expr_idx(*base), Expr::Path(base)
                        if is_self_name(&base.as_str().fold_lower()));
                    (variable(field).filter(|_| through_self), VariableWrite::Opaque)
                }
                _ => continue,
            },
            Stmt::For { var, .. } | Stmt::ForEach { var, .. } => {
                let name = &body.binding(BindingId::from_idx(*var)).name;
                (variable(name), VariableWrite::Opaque)
            }
            Stmt::Execute { .. } => {
                let write = VariableWrite::Any;
                found.push(CandidateWrite { name: None, stmt: Some(stmt_id), write });
                continue;
            }
            _ => continue,
        };
        if name.is_some() {
            found.push(CandidateWrite { name, stmt: Some(stmt_id), write });
        }
    }
    for (call_id, expr) in body.exprs_iter() {
        let (Expr::Call { args, .. } | Expr::MethodCall { args, .. }) = expr else { continue };
        for arg in args.iter() {
            let Expr::Path(name) = body.expr_idx(*arg) else { continue };
            let Some(name) = variable(name) else { continue };
            let write = VariableWrite::Argument { call: call_id, arg: ExprId::from_idx(*arg) };
            found.push(CandidateWrite { name: Some(name), stmt: None, write });
        }
    }
    found
}

/// The writes of `body` to the module variables `names`. The body is inferred only when it has
/// any, through `context`.
fn body_variable_writes<'db>(
    owner: DefWithBodyId,
    body: &Body,
    names: &FxHashSet<NormName>,
    context: impl FnOnce() -> Option<InferenceContext<'db>>,
) -> BodyVariableWrites {
    let writes_lost = !names.is_empty() && hir_def::body::events::statements_incomplete(body);
    let candidates = candidate_writes(owner, body, names);
    if candidates.is_empty() {
        return BodyVariableWrites { writes_lost, ..BodyVariableWrites::default() };
    }
    let _documented_only = crate::method_graph::ReturnInferenceSuspended::enter();
    let Some(mut ctx) = context() else {
        return BodyVariableWrites { assigns_any: true, ..BodyVariableWrites::default() };
    };
    ctx.module_variables_suspended = true;
    ctx.defer_query_facts();
    ctx.infer_all_without_definite_init();
    BodyVariableWrites { writes_lost, ..ctx.live_variable_writes(candidates) }
}

/// The type of a value kept between calls: what the value is, without what one body put into it.
/// Any other body may have added a key, a column or an element, and the fields of a query result
/// follow a text that is not weighed here.
fn without_contents(db: &dyn HirDatabase, ty: TypeId) -> TypeId {
    match db.lookup_type(ty) {
        TypeKind::Array(_) | TypeKind::QueryBatchResult { .. } => db.array(None),
        TypeKind::Map(_) => db.map(None, None),
        TypeKind::Structure(_) => db.structure(None),
        TypeKind::ValueList(_) => db.value_list(None),
        TypeKind::ValueTable(_) => db.value_table(None, TableSource::Unknown),
        TypeKind::ValueTableRow(_) => db.value_table_row(None, TableSource::Unknown),
        TypeKind::Query { .. } => db.query(Arc::from(Vec::new())),
        TypeKind::QueryResult(_) => db.query_result(None, ProjectionSource::Unknown),
        TypeKind::QueryResultSelection(_) => {
            db.query_result_selection(None, ProjectionSource::Unknown)
        }
        _ => ty,
    }
}

impl InferenceContext<'_> {
    fn live_variable_writes(&mut self, candidates: Vec<CandidateWrite>) -> BodyVariableWrites {
        self.global_export_map();
        let mut found = BodyVariableWrites::default();
        let mut summary_walk: Option<Option<PathWalk>> = None;
        let mut proved_receivers: FxHashMap<ExprId, bool> = FxHashMap::default();
        for CandidateWrite { name, stmt, write } in candidates {
            let stmt = match write {
                VariableWrite::Argument { arg, .. } => self.enclosing_stmt_of(arg),
                _ => stmt,
            };
            if stmt.is_some_and(|stmt| self.is_dead_stmt(stmt)) {
                continue;
            }
            let Some(name) = name else {
                found.assigns_any = true;
                continue;
            };
            let types = match write {
                VariableWrite::Value(value) => self.types_kept_from(value, &mut summary_walk),
                VariableWrite::Argument { call, arg } => {
                    use crate::possible_writes::{argument_rebinding, Rebinding};
                    let passing = argument_passing_of(self.db, &self.call_arg_bindings, arg);
                    if argument_rebinding(passing) == Rebinding::Cannot
                        && self.argument_call_receiver_proved(
                            call,
                            &mut summary_walk,
                            &mut proved_receivers,
                        )
                    {
                        continue;
                    }
                    None
                }
                VariableWrite::Opaque | VariableWrite::Any => None,
            };
            found.writes.push((name, types));
        }
        found
    }

    fn summary_path_walk<'a>(
        &self,
        slot: &'a mut Option<Option<PathWalk>>,
    ) -> Option<&'a mut PathWalk> {
        let walk = slot
            .get_or_insert_with(|| {
                let own_defs = self.executable_reaching_defs()?;
                Some(PathWalk {
                    inferred_leaves: true,
                    own_defs: Some(own_defs),
                    weigh_possible_writes: true,
                    require_known_on_every_path: true,
                    reject_shared_vars: true,
                    reject_by_ref_params: true,
                    call_bindings: self
                        .call_arg_bindings
                        .iter()
                        .enumerate()
                        .map(|(index, binding)| (binding.call_expr, index))
                        .collect(),
                    ..PathWalk::default()
                })
            })
            .as_mut()?;
        walk.resolved.clear();
        walk.no_flow_state = false;
        Some(walk)
    }

    fn argument_call_receiver_proved(
        &self,
        call: ExprId,
        summary_walk: &mut Option<Option<PathWalk>>,
        proved_receivers: &mut FxHashMap<ExprId, bool>,
    ) -> bool {
        if let Some(&proved) = proved_receivers.get(&call) {
            return proved;
        }
        let has_receiver = match self.body.expr(call) {
            Expr::New { .. } => {
                proved_receivers.insert(call, true);
                return true;
            }
            Expr::Call { callee, .. } => matches!(self.body.expr_idx(*callee), Expr::Field { .. }),
            Expr::MethodCall { .. } => true,
            _ => {
                proved_receivers.insert(call, false);
                return false;
            }
        };
        let proved = if !has_receiver {
            true
        } else {
            let Some(walk) = self.summary_path_walk(summary_walk) else {
                proved_receivers.insert(call, false);
                return false;
            };
            self.call_receiver_is_proved(call, walk)
        };
        proved_receivers.insert(call, proved);
        proved
    }

    /// Every type `value` can have where it is assigned, as another body will find it.
    fn types_kept_from(
        &mut self,
        value: ExprId,
        summary_walk: &mut Option<Option<PathWalk>>,
    ) -> Option<Vec<TypeId>> {
        if let Expr::Ternary { then_expr, else_expr, .. } = self.body.expr(value) {
            let (then_expr, else_expr) = (*then_expr, *else_expr);
            let mut types = self.types_kept_from(ExprId::from_idx(then_expr), summary_walk)?;
            types.extend(self.types_kept_from(ExprId::from_idx(else_expr), summary_walk)?);
            return Some(types);
        }
        if self.value_may_be_open(value, true, false, &mut OpenWalk::default()) {
            return None;
        }
        let walk = self.summary_path_walk(summary_walk)?;
        let mut kept = Vec::new();
        for ty in self.types_on_every_path(value, walk)? {
            let arms = match self.db.lookup_type(ty) {
                TypeKind::Union(arms) => arms.to_vec(),
                _ => vec![ty],
            };
            for arm in arms {
                if matches!(
                    self.db.lookup_type(arm),
                    TypeKind::Unknown | TypeKind::Any | TypeKind::Never
                ) {
                    return None;
                }
                kept.push(without_contents(self.db, arm));
            }
        }
        Some(kept)
    }

    /// Every type the module variable `name` can hold where `read` reads it, when all of them
    /// are known. A body that writes the name itself is typed by its own writes, and a branch
    /// that checked the runtime type of the variable by that check.
    pub(super) fn module_variable_types(
        &self,
        name: &Name,
        read: ExprId,
    ) -> Option<Arc<ModuleVariableTypes>> {
        if self.module_variables_suspended || self.body_writes_name(name) {
            return None;
        }
        let module = self.get_resolver().resolve_module_variable(self.db, name)?.module;
        if self.runtime_type_is_checked(name, read) {
            return None;
        }
        let key = NormName::intern(name.as_str());
        let types = match &self.local_symbols {
            Some(symbols) => {
                let base = symbols.module_id();
                let extension = self.effective_extension.filter(|_| module == base)?;
                let eid = EffectiveModuleId::new(self.db, base.file_id, extension.file_id);
                effective_module_variable_types_query(self.db, eid).get(&key)?
            }
            // A base variable read from an extension is assigned by both modules.
            None if module.file_id != self.context_file_id => return None,
            None => {
                let key = ModuleNameInput::new(self.db, module.file_id, key);
                module_variable_types_query(self.db, key)
            }
        };
        if types.types.is_empty() {
            return None;
        }
        if types.writes_lost {
            self.saw_lost_write_module_var.set(true);
        }
        Some(Arc::clone(types))
    }

    /// The type of a read of the module variable `name`, unknown when any assignment of it is.
    pub(super) fn module_variable_type(&self, name: &Name, read: ExprId) -> TypeId {
        let Some(shared) = self.module_variable_types(name, read) else {
            return self.db.unknown();
        };
        match shared.types.as_slice() {
            [ty] => *ty,
            types => self.db.union(types.to_vec()),
        }
    }

    /// Call sites whose receiver is open and arguments whose value flows from an open source
    /// (including a module variable with syntax-error lost writes or a user function returning
    /// one). Empty when this body neither read a lost-write variable nor called an open user
    /// method, so normal bodies pay nothing and add no extra Salsa dependencies.
    pub(super) fn collect_open_arg_suppressions(&mut self) -> OpenArgSuppressions {
        if self.call_arg_bindings.is_empty() {
            return OpenArgSuppressions::default();
        }
        let has_open_source = self.saw_lost_write_module_var.get()
            || self.user_call_targets.keys().any(|&callee| self.call_result_open(callee));
        if !has_open_source {
            return OpenArgSuppressions::default();
        }
        let entries: Vec<(ExprId, Option<ExprId>, Vec<ExprId>)> = self
            .call_arg_bindings
            .iter()
            .filter(|binding| !binding.in_dead_branch)
            .map(|binding| {
                let receiver = match self.body.expr(binding.call_expr) {
                    Expr::Field { base, .. } => Some(ExprId::from_idx(*base)),
                    Expr::MethodCall { receiver, .. } => Some(ExprId::from_idx(*receiver)),
                    _ => None,
                };
                (binding.call_expr, receiver, binding.args.clone())
            })
            .collect();
        let mut calls = FxHashSet::default();
        let mut args = FxHashSet::default();
        let mut walk = OpenWalk::default();
        for (call_expr, receiver, call_args) in entries {
            if let Some(recv) = receiver {
                let open = self.value_may_be_open(recv, false, false, &mut walk);
                walk.finish_root(open);
                if open {
                    calls.insert(call_expr);
                    continue;
                }
            }
            for arg in call_args {
                let open = self.value_may_be_open(arg, false, false, &mut walk);
                walk.finish_root(open);
                if open {
                    args.insert(arg);
                }
            }
        }
        OpenArgSuppressions { calls, args }
    }

    /// Whether this method may return a value of no known type: its return type is the union of
    /// the types it returns that are known, and says nothing of the others.
    pub(super) fn returns_open_value(&mut self) -> bool {
        if self.return_expr_ids.is_empty() {
            return false;
        }
        let return_exprs = self.return_expr_ids.clone();
        let mut walk = OpenWalk::default();
        return_exprs.into_iter().any(|expr| {
            if self.enclosing_stmt_of(expr).is_some_and(|stmt| self.is_dead_stmt(stmt)) {
                return false;
            }
            let open = self.value_may_be_open(expr, true, false, &mut walk);
            walk.finish_root(open);
            open
        })
    }

    /// Whether the receiver of a verdict may hold the result of a call that is open. Such a
    /// receiver has the type of the values the call is known to give and may be anything else.
    pub(super) fn receiver_may_hold_open_result(&mut self, receiver: ExprId) -> bool {
        (!self.user_call_targets.is_empty() || self.saw_lost_write_module_var.get())
            && self.value_may_be_open(receiver, false, false, &mut OpenWalk::default())
    }

    /// Linear openness check for a left-associative `+` chain: peels the chain once, short-circuits
    /// when the leftmost operand is proven to be a `Строка` on every path (without trusting unproved
    /// user-call returns), and otherwise checks the leftmost operand and every right-hand summand.
    pub(super) fn add_chain_may_be_open(
        &mut self,
        expr: ExprId,
        lhs: ExprIdx,
        rhs: ExprIdx,
        untyped: bool,
        member_read: bool,
        seen: &mut OpenWalk,
    ) -> bool {
        let mut root_lhs = ExprId::from_idx(lhs);
        let mut rhs_chain = vec![ExprId::from_idx(rhs)];
        let mut any_unknown = untyped
            && !self.is_expr_unknown(root_lhs)
            && !self.is_expr_unknown(ExprId::from_idx(rhs))
            && self.is_expr_unknown(expr);
        while let Expr::BinaryOp { lhs: next_lhs, rhs: next_rhs, op: hir_def::hir::BinaryOp::Add } =
            self.body.expr(root_lhs)
        {
            let next_lhs_id = ExprId::from_idx(*next_lhs);
            let next_rhs_id = ExprId::from_idx(*next_rhs);
            any_unknown |= untyped
                && !self.is_expr_unknown(next_lhs_id)
                && !self.is_expr_unknown(next_rhs_id)
                && self.is_expr_unknown(root_lhs);
            rhs_chain.push(next_rhs_id);
            root_lhs = next_lhs_id;
        }
        if self.is_string_on_every_path(root_lhs) {
            return false;
        }
        any_unknown
            || self.value_may_be_open(root_lhs, untyped, member_read, seen)
            || rhs_chain
                .into_iter()
                .any(|summand| self.value_may_be_open(summand, untyped, member_read, seen))
    }

    /// Whether `expr` calls a user method/function whose return type is not fixed to `expr`'s
    /// walked type by documentation across every reachable target declaration.
    pub(super) fn is_undocumented_user_call_expr(&self, expr: ExprId) -> bool {
        let targets = match self.body.expr(expr) {
            Expr::Call { callee, .. } => self
                .user_call_targets
                .get(&ExprId::from_idx(*callee))
                .or_else(|| self.user_call_targets.get(&expr)),
            Expr::MethodCall { .. } => self.user_call_targets.get(&expr),
            _ => None,
        };
        let Some(targets) = targets else {
            return false;
        };
        let Some(walked) = self.expr_types.get(&expr).copied() else {
            return true;
        };
        targets.is_empty()
            || targets.iter().any(|&method| {
                self.effective_local_return(method).is_some()
                    || !crate::method_resolution::documented_return_decides(self.db, method)
                    || self.db.interface_method(method).is_none_or(|decl| {
                        let sig = crate::method_resolution::materialise_signature_enriched(
                            self.db, method, &decl,
                        );
                        self.documented_return(method, sig.ret) != walked
                    })
            })
    }

    /// Whether `expr` is proven to evaluate to a `Строка` on every path reaching it.
    fn is_string_on_every_path(&self, expr: ExprId) -> bool {
        if matches!(self.body.expr(expr), Expr::Literal(hir_def::hir::Literal::String(_))) {
            return true;
        }
        if !self
            .expr_types
            .get(&expr)
            .is_some_and(|ty| matches!(self.db.lookup_type(*ty), TypeKind::String(_)))
            || self.reaching_defs_deferred
        {
            return false;
        }
        let Some(own_defs) = self.executable_reaching_defs() else {
            return false;
        };
        let mut walk = PathWalk {
            inferred_leaves: true,
            own_defs: Some(own_defs),
            weigh_possible_writes: true,
            require_known_on_every_path: true,
            reject_shared_vars: true,
            reject_by_ref_params: true,
            reject_open_calls: true,
            reject_undocumented_user_calls: true,
            ..PathWalk::default()
        };
        self.types_on_every_path(expr, &mut walk).is_some_and(|types| {
            !types.is_empty()
                && types.iter().all(|ty| matches!(self.db.lookup_type(*ty), TypeKind::String(_)))
        })
    }

    fn runtime_type_is_checked(&self, name: &Name, read: ExprId) -> bool {
        use crate::narrow::{branch_guards_for_stmt, Guard};
        let Some(stmt) = self.enclosing_stmt_of(read) else {
            return false;
        };
        branch_guards_for_stmt(&self.body, stmt).iter().any(|branch| match &branch.guard {
            Guard::TypeCheck { var, .. } | Guard::NotTypeCheck { var, .. } => {
                var.eq_ignore_case(name)
            }
            _ => false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{ExprId, OpenKey, OpenWalk};

    fn key(idx: u32) -> OpenKey {
        (ExprId::from_raw(idx.into()), false, false)
    }

    #[test]
    fn open_walk_disc_stays_empty_across_closed_and_open_roots() {
        let mut walk = OpenWalk::default();
        for i in 0..8192u32 {
            let k = key(i);
            let frame = walk.enter(k).expect("fresh closed node");
            walk.leave(k, frame, false);
            walk.finish_root(false);
        }
        assert!(walk.disc.is_empty());
        assert_eq!(walk.known_closed.len(), 8192);
        for i in 8192..16384u32 {
            let k = key(i);
            let frame = walk.enter(k).expect("fresh open node");
            walk.leave(k, frame, true);
            walk.finish_root(true);
        }
        assert!(walk.disc.is_empty());
        assert!(walk.scc_stack.is_empty());
        assert_eq!(walk.known_open.len(), 8192);
    }

    #[test]
    fn open_walk_does_not_close_cycle_member_before_open_exit() {
        // Cycle B <-> C with an open edge B -> D: after visiting root A -> B -> C -> B,
        // C must not be cached in known_closed when B subsequently hits open D.
        let mut walk = OpenWalk::default();
        let (a, b, c, d) = (key(0), key(1), key(2), key(3));

        let fa = walk.enter(a).unwrap();
        let fb = walk.enter(b).unwrap();
        let fc = walk.enter(c).unwrap();
        assert_eq!(walk.enter(b), Err(false));
        walk.leave(c, fc, false);
        let fd = walk.enter(d).unwrap();
        walk.leave(d, fd, true);
        walk.leave(b, fb, true);
        walk.leave(a, fa, true);
        walk.finish_root(true);

        assert!(!walk.known_closed.contains(&c));
        assert!(walk.known_open.contains(&b));
        assert!(walk.disc.is_empty());

        let fc2 = walk.enter(c).expect("c was not prematurely closed");
        assert_eq!(walk.enter(b), Err(true));
        walk.leave(c, fc2, true);
        walk.finish_root(true);
        assert!(walk.known_open.contains(&c));
    }
}
