//! Where the value of an expression came from, proven on EVERY path that reaches it.
//!
//! The question a rule asks is "is every value this expression can hold the text of a type
//! name" (`Строка(ТипЗнч(О))`, kept through `ВРег`, a local, a branch). The answer has three
//! parts, and they are not symmetric:
//!
//! * [`ValueOrigin::TypeNameText`] - every path was seen and every one ends in such a text;
//! * [`ValueOrigin::Other`] - some value is definitely something else. One such value makes the
//!   statement "every value here is the text of a type name" FALSE, and that is a proven
//!   statement, so `Other` dominates everything it is met with;
//! * [`ValueOrigin::Unproven`] - the set of values could not be seen whole.
//!
//! The anchor is the INFERRED TYPE of the argument of a call whose parameter is flagged
//! `result_follows_argument_text` - the platform type `Тип` - never the callee's name.

use std::sync::Arc;

use dataflow::reaching_defs::{
    DefSite, Definition, ReachingDefsResult, StatementReadIndex, WriteEventKind, WriteId,
};
use hir_def::body::Body;
use hir_def::hir::{Expr, Literal, Stmt};
use hir_def::{DefWithBodyId, ExprId, IdConversion, MethodId, MethodIdInput, ModuleId, StmtId};
use intern::NormName;
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::CaseExt;
use vfs::FileId;

use bsl_platform::{CallValueEffect, CallValueEffectTarget, PlatformData};
use bsl_types::kind::{TypeId, TypeKind};

use crate::body_flow::BodyFlow;
use crate::call_resolution::{BuiltinCallableId, CallSignature, CandidateId};
use crate::db::HirDatabase;
use crate::infer::{
    selected_signature, BareNameOrigin, CallArgBinding, CandidateCallBinding, ImplicitLocalInfo,
    InferOwnerResult,
};
use crate::possible_writes::Rebinding;

/// What the walk proved about the values of an expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueOrigin {
    /// Every value on every path is the text of a type name.
    TypeNameText,
    /// Some value is definitely not: a proven negative.
    Other,
    /// The set of values could not be seen whole, for the stated reason.
    Unproven(Unproven),
}

/// Why the walk could not decide. The order of the variants is the order of the meet below.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unproven {
    /// The only obstacle is a call whose passing direction is not attested: the value may have
    /// been overwritten, or may not. A reader is allowed to look past this one and no other.
    RewriteDirectionUnknown,
    /// A writer the walk cannot see through can certainly write: `Выполнить`, or a call PROVEN
    /// to take the argument by reference.
    Rewritten,
    /// A definition the walk cannot read: `DefSite::Unknown`, no definition at all, or a value
    /// that comes from a call the walk cannot resolve to one callee.
    OpaqueDefinition,
    /// The walk stopped itself: the depth cap, or a value defined through itself.
    WalkLimit,
}

impl ValueOrigin {
    /// The meet of two definitions reaching one use.
    ///
    /// `Other` dominates `Unproven`, which dominates `TypeNameText`. Among `Unproven` reasons
    /// `RewriteDirectionUnknown` is the WEAKEST - a reader may choose to look past it - so any
    /// other reason survives the meet and replaces it. The remaining three are
    /// indistinguishable to any reader; their order is their declaration order and the walk
    /// keeps the first one it meets (`self`, the one met earlier), not whichever came last.
    fn meet(self, other: ValueOrigin) -> ValueOrigin {
        match (self, other) {
            (ValueOrigin::Other, _) | (_, ValueOrigin::Other) => ValueOrigin::Other,
            (ValueOrigin::TypeNameText, ValueOrigin::TypeNameText) => ValueOrigin::TypeNameText,
            (ValueOrigin::Unproven(reason), ValueOrigin::TypeNameText)
            | (ValueOrigin::TypeNameText, ValueOrigin::Unproven(reason)) => {
                ValueOrigin::Unproven(reason)
            }
            (ValueOrigin::Unproven(first), ValueOrigin::Unproven(second)) => {
                ValueOrigin::Unproven(match (first, second) {
                    (Unproven::RewriteDirectionUnknown, stronger) => stronger,
                    (kept, _) => kept,
                })
            }
        }
    }
}

/// Proven role of an expression in a text comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextFact {
    /// A complete type name, possibly through text-preserving calls.
    TypeNameText,
    /// A string literal on every reaching path.
    LiteralText,
    /// A call returning the position of a literal in the type name.
    NumericSearch,
    /// A call testing the type name against a literal.
    PredicateSearch,
    /// A prefix of a complete type name, only at the call itself.
    Prefix,
}

/// The two positive proofs are independent of the negative answer `Other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Proof {
    name: ValueOrigin,
    literal: bool,
    descriptor: bool,
}

impl Proof {
    const OTHER: Self = Self::name_only(ValueOrigin::Other);
    const LITERAL: Self = Self { literal: true, ..Self::OTHER };
    const OPAQUE: Self = Self::unproven(Unproven::OpaqueDefinition);
    const LIMIT: Self = Self::unproven(Unproven::WalkLimit);

    const fn name_only(name: ValueOrigin) -> Self {
        Self { name, literal: false, descriptor: false }
    }

    const fn unproven(reason: Unproven) -> Self {
        Self::name_only(ValueOrigin::Unproven(reason))
    }

    fn meet(self, other: Self) -> Self {
        Self {
            name: self.name.meet(other.name),
            literal: self.literal && other.literal,
            descriptor: self.descriptor && other.descriptor,
        }
    }
}

/// Facts in the coordinates of `flow`, using only platform calls proven in that same body.
/// The map includes searches even when no equality operands were requested.
/// Missing keys mean the walk could not prove a role.
pub fn text_comparison_facts(
    db: &dyn HirDatabase,
    flow: &BodyFlow,
    infer: &InferOwnerResult,
    globals: &FxHashSet<ExprId>,
    operands: &[ExprId],
) -> FxHashMap<ExprId, TextFact> {
    let normalized = normalized_flow(flow.body(), infer.owner());
    let flow = normalized.as_ref().unwrap_or(flow);
    let torn_methods = infer.text_flow().torn_methods(db);
    let compilations =
        infer.text_flow().compilations(flow.body(), infer.owner(), infer.implicit_locals());
    let enclosing = flow.body().build_enclosing_stmt_index();
    // A direct call needs no dataflow unless control can jump past it.
    let has_exits = flow.body().stmts_iter().any(|(_, stmt)| {
        matches!(
            stmt,
            Stmt::Return { .. } | Stmt::Raise { .. } | Stmt::Goto(_) | Stmt::Continue | Stmt::Break
        )
    });
    let mut agreed: FxHashMap<ExprId, Option<TextFact>> = FxHashMap::default();
    for compilation in compilations {
        let label_flow = compiled_labels(flow.body(), infer.owner(), &compilation.excluded);
        let flow = label_flow.as_ref().unwrap_or(flow);
        let active = |id: ExprId| {
            !flow.body().is_torn_expression(id)
                && enclosing[id.into_raw().into_u32() as usize]
                    .is_none_or(|stmt| !compilation.excluded.contains(&stmt))
        };
        let mut walk = ValueOriginWalk::new(
            db,
            flow,
            infer.call_arg_bindings(),
            infer.expr_types(),
            infer.implicit_locals(),
        );
        walk.globals = Some(globals);
        walk.torn_methods = Some(&torn_methods);
        walk.text_infer = Some(infer);
        walk.enclosing = Some(&enclosing);
        walk.compilation = Some(&compilation);
        walk.locality_compilation = Some(&compilation);
        walk.by_callee = walk.bindings.iter().map(|b| (b.call_expr, b)).collect();
        let mut facts = FxHashMap::default();
        for &operand in operands {
            if !active(operand) {
                continue;
            }
            let proof = walk.root(operand);
            let fact = if proof.name == ValueOrigin::TypeNameText {
                Some(TextFact::TypeNameText)
            } else if proof.literal {
                Some(TextFact::LiteralText)
            } else {
                walk.prefix_source(operand)
                    .filter(|&source| walk.root(source).name == ValueOrigin::TypeNameText)
                    .map(|_| TextFact::Prefix)
            };
            facts.insert(operand, fact);
        }
        // A search describes the comparison performed by a call, not the value of a local
        // to which its result may subsequently be assigned.
        for (id, expr) in flow.body().exprs_iter() {
            let Expr::Call { callee, .. } = expr else { continue };
            let Some(call) = walk.text_call(id, ExprId::from_idx(*callee)) else { continue };
            let Some(operation @ CallValueEffect::TextSearch { .. }) = call.operation else {
                continue;
            };
            if !active(id) {
                continue;
            }
            let fact = search_fact(operation, call.result, |i| Some(walk.root(call.argument(i)?)));
            facts.insert(id, fact);
        }
        // A compiled exit can prevent the read in just one environment. Only
        // proven absence of a path is neutral; a reached unknown still vetoes.
        if facts.is_empty() {
            continue;
        }
        let reaching = if has_exits { walk.reaching() } else { None };
        for (id, fact) in facts {
            if reaching.as_ref().is_some_and(|defs| defs.proves_unreachable(id)) {
                continue;
            }
            let previous = agreed.entry(id).or_insert(fact);
            if *previous != fact {
                *previous = None;
            }
        }
    }
    agreed.into_iter().filter_map(|(id, fact)| Some((id, fact?))).collect()
}

// The flow engine lowercases whole strings, while BSL identifiers fold per
// character. When those disagree (e.g. final sigma), solve this body's flow
// over canonical spellings, keeping every expression and statement ID intact.
fn normalized_flow(body: &Body, owner: DefWithBodyId) -> Option<BodyFlow> {
    let differs = |name: &hir_def::Name| {
        name.as_str().fold_lower() != NormName::intern(name.as_str()).as_str()
    };
    if !body.exprs_iter().any(|(_, expr)| matches!(expr, Expr::Path(name) if differs(name)))
        && !body.bindings_iter().any(|(_, binding)| differs(&binding.name))
    {
        return None;
    }
    let mut body = body.clone();
    let normalize = |name: &mut hir_def::Name| {
        if differs(name) {
            *name = hir_def::Name::new(NormName::intern(name.as_str()).as_str());
        }
    };
    for (_, expr) in body.exprs_mut().iter_mut() {
        if let Expr::Path(name) = expr {
            normalize(name);
        }
    }
    for (_, binding) in body.bindings_mut().iter_mut() {
        normalize(&mut binding.name);
    }
    Some(BodyFlow::detached(Arc::new(body), matches!(owner, DefWithBodyId::Method(_))))
}

// A forward jump binds to the first label during graph construction, before
// the solver sees any preprocessor edges. Keep the arena coordinates but
// omit excluded alternatives from the builder's traversal in such bodies.
pub(crate) fn compiled_labels(
    body: &Body,
    owner: DefWithBodyId,
    excluded: &FxHashSet<StmtId>,
) -> Option<BodyFlow> {
    if !excluded.iter().any(|&stmt| matches!(body.stmt(stmt), Stmt::Label(_))) {
        return None;
    }
    let mut body = body.clone();
    let omit = |branch: &mut Box<[hir_def::hir::StmtIdx]>| {
        if branch.first().is_some_and(|&id| excluded.contains(&StmtId::from_idx(id))) {
            *branch = Box::default();
        }
    };
    for (_, stmt) in body.stmts_mut().iter_mut() {
        if let Stmt::PreprocIf(directive) = stmt {
            omit(&mut directive.then_branch);
            for (_, _, branch) in directive.elsif_branches.iter_mut() {
                omit(branch);
            }
            if let Some(branch) = &mut directive.else_branch {
                omit(branch);
            }
        }
    }
    Some(BodyFlow::detached(Arc::new(body), matches!(owner, DefWithBodyId::Method(_))))
}

// The arena still holds the suppressed labels. A jump with no unique
// target among the surviving statements does not support a path proof.
fn compiled_jumps_resolve(body: &Body, excluded: &FxHashSet<StmtId>) -> bool {
    if !body.stmts_iter().any(|(_, stmt)| matches!(stmt, Stmt::Goto(_))) {
        return true;
    }
    let mut labels = FxHashMap::default();
    let mut targets = Vec::new();
    for (id, stmt) in body.stmts_iter() {
        if excluded.contains(&id) {
            continue;
        }
        match stmt {
            Stmt::Label(name) => {
                *labels.entry(hir_def::normalize_match_name(name)).or_insert(0usize) += 1
            }
            Stmt::Goto(name) => targets.push(hir_def::normalize_match_name(name)),
            _ => {}
        }
    }
    targets.iter().all(|target| labels.get(target) == Some(&1))
}

fn search_fact(
    operation: CallValueEffect,
    result: &TypeKind,
    mut proof: impl FnMut(usize) -> Option<Proof>,
) -> Option<TextFact> {
    let CallValueEffect::TextSearch { text, needle } = operation else { return None };
    let fact = match result {
        TypeKind::Number(_) => TextFact::NumericSearch,
        TypeKind::Boolean => TextFact::PredicateSearch,
        _ => return None,
    };
    (proof(text)?.name == ValueOrigin::TypeNameText && proof(needle)?.literal).then_some(fact)
}

struct TextCall<'a> {
    body: &'a Body,
    binding: &'a CallArgBinding,
    signature: &'a CallSignature,
    result: &'a TypeKind,
    operation: Option<CallValueEffect>,
}

impl TextCall<'_> {
    fn argument(&self, index: usize) -> Option<ExprId> {
        let &arg = self.binding.args.get(index)?;
        (!matches!(self.body.expr(arg), Expr::Missing)).then_some(arg)
    }
}

fn selected_global_signature(binding: &CandidateCallBinding) -> Option<(u32, &CallSignature)> {
    let signature = selected_signature(binding)?;
    match signature.id {
        CandidateId::Builtin {
            callable: BuiltinCallableId::PlatformGlobal(id),
            signature_ordinal: 0,
        } => Some((id, signature)),
        _ => None,
    }
}

// Use resolution's actual-to-formal mapping. A bounded or unbounded
// variadic tail can cover many positions with one passing direction.
fn platform_passing_for(
    binding: &CandidateCallBinding,
    candidate: CandidateId,
    position: usize,
) -> Option<bsl_platform::ParamPassing> {
    use crate::call_resolution::{ArgumentParameter, CandidateApplicability, CandidateEvaluation};
    if !matches!(
        candidate,
        CandidateId::Platform { .. }
            | CandidateId::Builtin { callable: BuiltinCallableId::PlatformGlobal(_), .. }
    ) {
        return None;
    }
    let signature =
        binding.candidates.as_slice().iter().find(|signature| signature.id == candidate)?;
    let fact = binding.resolution.candidates.iter().find(|f| f.id == candidate)?;
    let CandidateEvaluation::ArityCompatible { applicability, .. } = &fact.evaluation else {
        return None;
    };
    let arguments = match applicability {
        CandidateApplicability::Applicable { arguments }
        | CandidateApplicability::Indeterminate { arguments }
        | CandidateApplicability::Incompatible { arguments } => arguments,
    };
    let ArgumentParameter::Declared { index, .. } = arguments.get(position)?.parameter else {
        return None;
    };
    signature.params.get(index)?.passing
}

const DEPTH_CAP: u32 = 16;

/// Walks the definitions of an expression of one body. Lazy: the reaching definitions are
/// requested only when a local is met.
pub struct ValueOriginWalk<'a> {
    db: &'a dyn HirDatabase,
    flow: &'a BodyFlow,
    body: &'a Body,
    bindings: &'a [CallArgBinding],
    expr_types: &'a FxHashMap<ExprId, TypeId>,
    implicit_locals: &'a FxHashMap<String, ImplicitLocalInfo>,
    reaching: Option<Option<Arc<ReachingDefsResult>>>,
    memo: FxHashMap<(ExprId, u32), Proof>,
    active: FxHashSet<ExprId>,
    argument_directions: FxHashMap<ExprId, Rebinding>,
    globals: Option<&'a FxHashSet<ExprId>>,
    torn_methods: Option<&'a FxHashSet<NormName>>,
    text_infer: Option<&'a InferOwnerResult>,
    compilation: Option<&'a crate::infer::TextCompilation>,
    locality_compilation: Option<&'a crate::infer::TextCompilation>,
    fallback_local_names: Option<FxHashSet<NormName>>,
    stmt_reads: Option<StatementReadIndex>,
    enclosing: Option<&'a [Option<StmtId>]>,
    by_callee: FxHashMap<ExprId, &'a CallArgBinding>,
}

impl<'a> ValueOriginWalk<'a> {
    pub fn new(
        db: &'a dyn HirDatabase,
        flow: &'a BodyFlow,
        bindings: &'a [CallArgBinding],
        expr_types: &'a FxHashMap<ExprId, TypeId>,
        implicit_locals: &'a FxHashMap<String, ImplicitLocalInfo>,
    ) -> Self {
        Self {
            db,
            flow,
            body: flow.body(),
            bindings,
            expr_types,
            implicit_locals,
            reaching: None,
            memo: FxHashMap::default(),
            active: FxHashSet::default(),
            argument_directions: FxHashMap::default(),
            globals: None,
            torn_methods: None,
            text_infer: None,
            compilation: None,
            locality_compilation: None,
            fallback_local_names: None,
            stmt_reads: None,
            enclosing: None,
            by_callee: FxHashMap::default(),
        }
    }

    /// Whether the value of `expr` is the text of a type name on every path reaching it.
    pub fn value_origin_on_every_path(&mut self, expr: ExprId) -> ValueOrigin {
        self.walk(expr, 0).name
    }

    fn root(&mut self, expr: ExprId) -> Proof {
        // A depth limit reached from another operand says nothing about this one.
        self.memo.clear();
        self.walk(expr, 0)
    }

    fn walk(&mut self, expr: ExprId, depth: u32) -> Proof {
        if depth > DEPTH_CAP {
            return Proof::LIMIT;
        }
        // A shared tail may fit on only one branch. The legacy query memoizes
        // by expression alone; its answers are independent of the batch.
        let key = (expr, if self.globals.is_some() { depth } else { 0 });
        if let Some(known) = self.memo.get(&key) {
            return *known;
        }
        if !self.active.insert(expr) {
            return Proof::LIMIT;
        }
        let origin = match self.body.expr(expr) {
            // Inference binds a call under its callee expression, not the call itself.
            Expr::Call { callee, .. } => self.walk_call(expr, ExprId::from_idx(*callee), depth),
            Expr::Path(name) => self.walk_name(expr, name.as_str(), depth),
            Expr::Literal(Literal::String(_)) if self.globals.is_some() => Proof::LITERAL,
            _ => Proof::OTHER,
        };
        self.active.remove(&expr);
        self.memo.insert(key, origin);
        origin
    }

    fn torn_callee(&self, callee: ExprId) -> bool {
        let Expr::Path(name) = self.body.expr(callee) else { return false };
        self.torn_methods.is_some_and(|names| {
            !names.is_empty() && names.contains(&NormName::intern(name.as_str()))
        })
    }

    fn text_call(&self, call: ExprId, callee: ExprId) -> Option<TextCall<'a>> {
        if !self.globals?.contains(&callee)
            || !matches!(self.body.expr(callee), Expr::Path(_))
            || self.torn_callee(callee)
        {
            return None;
        }
        let binding = *self.by_callee.get(&callee)?;
        if binding.in_dead_branch {
            return None;
        }
        let (id, signature) = selected_global_signature(&binding.candidate)?;
        let result = self.db.lookup_type(*self.expr_types.get(&call)?);
        if matches!(result, TypeKind::TypeDescriptor) {
            // Interceptors can refine a generic result to the return type of
            // user code. The platform declaration itself must attest the type.
            let function = PlatformData::instance().global_function_by_id(id)?;
            let declared = crate::lower::type_string::lower_return_type_string_typeid(
                self.db,
                function.return_type.as_deref()?,
            );
            if !matches!(self.db.lookup_type(declared), TypeKind::TypeDescriptor) {
                return None;
            }
        }
        // Overlay validation permits at most one text operation per signature.
        let operation = PlatformData::instance()
            .call_value_effects(CallValueEffectTarget::GlobalFunction(id))
            .iter()
            .copied()
            .find(CallValueEffect::is_text_operation);
        Some(TextCall { body: self.body, binding, signature, result, operation })
    }

    // A prefix is not a full name. Keeping it outside `Proof` prevents propagation
    // through assignments, text-preserving wrappers and nested searches.
    fn prefix_source(&self, operand: ExprId) -> Option<ExprId> {
        let Expr::Call { callee, .. } = self.body.expr(operand) else { return None };
        let call = self.text_call(operand, ExprId::from_idx(*callee))?;
        let (CallValueEffect::TextPrefix(i), TypeKind::String(_)) = (call.operation?, call.result)
        else {
            return None;
        };
        call.argument(1)?;
        call.argument(i)
    }

    fn walk_call(&mut self, call: ExprId, callee: ExprId, depth: u32) -> Proof {
        let (binding, signature) = if self.globals.is_some() {
            let Some(call) = self.text_call(call, callee) else {
                return Proof::OPAQUE;
            };
            match call.result {
                TypeKind::TypeDescriptor if call.operation.is_none() => {
                    let descriptor = call
                        .signature
                        .params
                        .iter()
                        .enumerate()
                        .all(|(i, param)| param.has_default || call.argument(i).is_some());
                    return Proof { descriptor, ..Proof::OTHER };
                }
                TypeKind::String(_) => {
                    if let Some(CallValueEffect::LocalizedText(i)) = call.operation {
                        // The description itself must be a literal, not a local holding one.
                        return if call.argument(i).is_some_and(|arg| {
                            matches!(self.body.expr(arg), Expr::Literal(Literal::String(_)))
                        }) {
                            Proof::LITERAL
                        } else {
                            Proof::OTHER
                        };
                    }
                    // A specific operation takes precedence over a generic
                    // text-preservation flag supplied by an external corpus.
                    if call.operation.is_some() {
                        return Proof::OTHER;
                    }
                    (call.binding, call.signature)
                }
                _ => return Proof::OTHER,
            }
        } else {
            let Some(binding) = self.bindings.iter().find(|b| b.call_expr == callee) else {
                return Proof::OPAQUE;
            };
            let Some(signature) = selected_signature(&binding.candidate) else {
                return Proof::OPAQUE;
            };
            (binding, signature)
        };
        let mut followed = signature
            .params
            .iter()
            .enumerate()
            .filter(|(_, param)| param.result_follows_argument_text)
            .filter_map(|(index, _)| binding.args.get(index).copied())
            .filter(|&arg| self.globals.is_none() || !matches!(self.body.expr(arg), Expr::Missing));
        let Some(argument) = followed.next() else { return Proof::OTHER };
        if followed.next().is_some() {
            return Proof::OPAQUE;
        }
        // The single-expression query trusts the inferred type. The batch also checks
        // the descriptor's source, since inference can see through a shadowed builtin.
        if self.globals.is_none() && self.is_type_value(argument) {
            return Proof::name_only(ValueOrigin::TypeNameText);
        }
        let source = self.walk(argument, depth + 1);
        Proof::name_only(if source.descriptor { ValueOrigin::TypeNameText } else { source.name })
    }

    /// The inferred type of the argument is the platform type `Тип`.
    ///
    /// In this tree `TypeKind::TypeDescriptor` denotes `Тип`, whatever its Rust name suggests:
    /// `bsl-types/src/display.rs` prints it as `Тип` / `Type`, and `method_lookup.rs` maps it to
    /// the key `"Type"`. `ОписаниеТипов` is a different notion (`typedescription`, a constructor
    /// returning `Unknown`). The anchor matches the interned variant and nothing else - no name
    /// comparison: a variant is a stable identity, a facet name is not.
    fn is_type_value(&self, expr: ExprId) -> bool {
        self.expr_types
            .get(&expr)
            .is_some_and(|ty| matches!(self.db.lookup_type(*ty), TypeKind::TypeDescriptor))
    }

    fn walk_name(&mut self, expr: ExprId, name: &str, depth: u32) -> Proof {
        // A missing arm can hide a write, but the remaining graph can still
        // rule out direct comparisons behind an unconditional exit.
        if self.compilation.is_some() && self.body.has_torn_conditionals() {
            return Proof::OPAQUE;
        }
        // A module variable or a global is not a value this body wrote: stating "every value
        // here is a type name's text" about it is false for want of any such write, which is
        // a proven negative, not an unseen set. Locality is inference's own answer, not a
        // copy of its criterion.
        let local = match (self.text_infer, self.locality_compilation) {
            (Some(infer), Some(compilation)) => infer.owns_local_name(compilation, name),
            _ => {
                if self.fallback_local_names.is_none() {
                    self.fallback_local_names =
                        Some(crate::infer::unscoped_local_names(self.body, self.implicit_locals));
                }
                self.fallback_local_names
                    .as_ref()
                    .is_some_and(|names| names.contains(&NormName::intern(name)))
            }
        };
        if !local {
            return Proof::OTHER;
        }
        let Some(reaching) = self.reaching() else {
            return Proof::OPAQUE;
        };
        let Some(defs) = self.read_definitions(&reaching, expr, name) else {
            return Proof::OPAQUE;
        };
        let mut met: Option<Proof> = None;
        for def in &defs {
            let origin = match def.def_site {
                DefSite::Assignment(stmt_raw) => match self.body.stmt(StmtId::from_raw(stmt_raw)) {
                    // A write through an index reaches the container, but its
                    // RHS describes the element, not the value of the container.
                    Stmt::Assign { target, value }
                        if self.owns_assignment(ExprId::from_idx(*target)) =>
                    {
                        let value = ExprId::from_idx(*value);
                        self.walk(value, depth + 1)
                    }
                    _ => Proof::OPAQUE,
                },
                DefSite::Parameter(_)
                | DefSite::VarDecl(_)
                | DefSite::ForLoop(_)
                | DefSite::ForEachLoop(_) => Proof::OTHER,
                // A writer the walk cannot see through. `Выполнить` and a PROVEN by-reference
                // argument certainly can write: `Rewritten`. A call whose direction is not
                // attested may write or not: `RewriteDirectionUnknown`. One proven to take the
                // argument by value writes nothing and gives no definition. The meet below
                // settles what happens when such a write reaches a read beside an ordinary one.
                DefSite::MayWrite(id) => match self.rebinding(&reaching, def, id) {
                    Rebinding::Cannot => continue,
                    Rebinding::Certain => Proof::unproven(Unproven::Rewritten),
                    Rebinding::Unattested => Proof::unproven(Unproven::RewriteDirectionUnknown),
                },
                DefSite::Unknown => Proof::OPAQUE,
            };
            let merged = met.map_or(origin, |earlier| earlier.meet(origin));
            if merged == Proof::OTHER {
                return Proof::OTHER;
            }
            met = Some(merged);
        }
        let mut proof = met.unwrap_or(Proof::OPAQUE);
        proof.descriptor = proof.descriptor && self.is_type_value(expr);
        proof
    }

    fn owns_assignment(&self, target: ExprId) -> bool {
        match self.text_infer {
            Some(infer) => {
                infer.text_flow().local_writes.contains(&target)
                    || self
                        .compilation
                        .is_some_and(|compilation| compilation.declared_writes.contains(&target))
            }
            None => match self.body.expr(target) {
                Expr::Path(name) => !crate::infer::is_non_val_param(self.body, name.as_str()),
                _ => false,
            },
        }
    }

    fn read_definitions(
        &mut self,
        reaching: &Arc<ReachingDefsResult>,
        expr: ExprId,
        key: &str,
    ) -> Option<Vec<Definition>> {
        let stmt = if let Some(enclosing) = self.enclosing {
            self.stmt_reads.get_or_insert_with(|| StatementReadIndex::new(Arc::clone(reaching)));
            enclosing[expr.into_raw().into_u32() as usize]
        } else {
            self.body.enclosing_stmt(expr)
        }?;
        crate::possible_writes::defs_reaching_read_with_index(
            self.body,
            reaching,
            key,
            expr,
            stmt,
            self.stmt_reads.as_ref(),
        )
    }

    fn static_receiver(&self, expr: ExprId) -> bool {
        let Some(infer) = self.text_infer else { return false };
        match self.body.expr(expr) {
            Expr::Field { base, .. } => {
                infer.bare_name_read_origin(ExprId::from_idx(*base))
                    == Some(BareNameOrigin::ManagerCollection)
            }
            Expr::Path(_) => matches!(
                infer.bare_name_read_origin(expr),
                Some(BareNameOrigin::CommonModule | BareNameOrigin::SelfName)
            ),
            _ => false,
        }
    }

    // The inferred receiver type can reflect just the last branch. Require
    // every reaching copy to come from the same statically resolved target.
    fn receiver_matches(
        &mut self,
        reaching: &Arc<ReachingDefsResult>,
        expr: ExprId,
        expected: TypeId,
        depth: u32,
        memo: &mut FxHashMap<(ExprId, u32), bool>,
    ) -> bool {
        if depth > DEPTH_CAP || self.expr_types.get(&expr) != Some(&expected) {
            return false;
        }
        if self.static_receiver(expr) {
            return true;
        }
        let Expr::Path(name) = self.body.expr(expr) else { return false };
        if let Some(&known) = memo.get(&(expr, depth)) {
            return known;
        }
        let key = name.as_str().fold_lower();
        let Some(defs) = self.read_definitions(reaching, expr, &key) else { return false };
        let proven = !defs.is_empty()
            && defs.iter().all(|def| {
                let DefSite::Assignment(raw) = def.def_site else { return false };
                let Stmt::Assign { target, value } = self.body.stmt(StmtId::from_raw(raw)) else {
                    return false;
                };
                self.owns_assignment(ExprId::from_idx(*target))
                    && self.receiver_matches(
                        reaching,
                        ExprId::from_idx(*value),
                        expected,
                        depth + 1,
                        memo,
                    )
            });
        memo.insert((expr, depth), proven);
        proven
    }

    fn rebinding(&self, reaching: &ReachingDefsResult, def: &Definition, id: WriteId) -> Rebinding {
        if let Some(WriteEventKind::Argument { call, arg, .. }) = reaching.write(id).map(|w| w.kind)
        {
            if matches!(self.body.expr(call), Expr::New { .. }) {
                return Rebinding::Cannot;
            }
            if self.compilation.is_some() {
                return self
                    .argument_directions
                    .get(&arg)
                    .copied()
                    .unwrap_or(Rebinding::Unattested);
            }
        }
        crate::possible_writes::rebinding(self.db, self.body, self.bindings, reaching, def)
            .unwrap_or(Rebinding::Unattested)
    }

    fn argument_direction(&self, binding: &CallArgBinding, position: usize) -> Rebinding {
        use crate::call_resolution::{
            CallRejection, CallSelection, CandidateDisposition, CandidateRejection,
        };

        if self.torn_callee(binding.call_expr) || self.shadowed_by_value(binding) {
            return Rebinding::Unattested;
        }
        if let Some(candidate) = binding.candidate.resolution.selection.sole_candidate() {
            return self.candidate_argument_direction(binding, candidate, position);
        }
        if binding.candidate.resolution.selection != CallSelection::Rejected(CallRejection::Type) {
            return Rebinding::Unattested;
        }
        let mut consensus: Option<Rebinding> = None;
        for fact in binding.candidate.resolution.candidates.iter() {
            if !matches!(
                fact.disposition,
                CandidateDisposition::Rejected(CandidateRejection::TypeIncompatible { .. })
            ) {
                continue;
            }
            let direction = self.candidate_argument_direction(binding, fact.id, position);
            match consensus {
                None => consensus = Some(direction),
                Some(previous) if previous == direction => {}
                Some(_) => return Rebinding::Unattested,
            }
        }
        consensus.unwrap_or(Rebinding::Unattested)
    }

    fn candidate_argument_direction(
        &self,
        binding: &CallArgBinding,
        candidate: CandidateId,
        position: usize,
    ) -> Rebinding {
        if let (Some(infer), Some(compilation)) = (self.text_infer, self.compilation) {
            let flow = infer.text_flow();
            if let CandidateId::User { method, .. } = candidate {
                return flow.user_passing(self.db, compilation, method.into(), position);
            }
            if matches!(
                candidate,
                CandidateId::Builtin {
                    callable: BuiltinCallableId::PlatformGlobal(_),
                    signature_ordinal: 0,
                }
            ) {
                if let Expr::Path(name) = self.body.expr(binding.call_expr) {
                    if let Some(direction) =
                        flow.proceed_passing(self.db, compilation, name, position)
                    {
                        return direction;
                    }
                }
            }
        }
        crate::possible_writes::argument_rebinding(platform_passing_for(
            &binding.candidate,
            candidate,
            position,
        ))
    }

    fn shadowed_by_value(&self, binding: &CallArgBinding) -> bool {
        let Some(globals) = self.globals else { return false };
        if globals.contains(&binding.call_expr) {
            return false;
        }
        binding.candidate.candidates.as_slice().iter().any(|signature| {
            matches!(
                signature.id,
                CandidateId::Builtin { callable: BuiltinCallableId::PlatformGlobal(_), .. }
            )
        })
    }

    /// The executable definitions: a write the walk cannot read is one of them, and a value that
    /// only dead code wrote is not. A body whose lowering may have lost a write proves nothing.
    fn reaching(&mut self) -> Option<Arc<ReachingDefsResult>> {
        if let Some(solved) = &self.reaching {
            return solved.clone();
        }
        let solved = if let Some(c) = self.compilation {
            if !compiled_jumps_resolve(self.body, &c.excluded) {
                self.reaching = Some(None);
                return None;
            }
            // A call must not use its own unproven direction to establish
            // receiver identity. Solve first with those writes still present.
            let mut deferred = Vec::new();
            for binding in self.bindings {
                let receiver = match self.body.expr(binding.call_expr) {
                    Expr::Field { base, .. } => {
                        Some(ExprId::from_idx(*base)).filter(|&id| !self.static_receiver(id))
                    }
                    _ => None,
                };
                for (position, &arg) in binding.args.iter().enumerate() {
                    if matches!(self.body.expr(arg), Expr::Path(_)) {
                        let direction = self.argument_direction(binding, position);
                        if let Some(base) = receiver
                            .filter(|_| matches!(direction, Rebinding::Cannot | Rebinding::Certain))
                        {
                            deferred.push((base, arg, direction));
                        } else {
                            self.argument_directions.insert(arg, direction);
                        }
                    }
                }
            }
            // Constructors cannot rebind arguments, even when there is no
            // signature. Drop these writes before proving receiver copies too.
            for (_, expr) in self.body.exprs_iter() {
                if let Expr::New { args, .. } = expr {
                    for &arg in args {
                        self.argument_directions.insert(ExprId::from_idx(arg), Rebinding::Cannot);
                    }
                }
            }
            let solve = |walk: &Self| {
                walk.flow.compiled_reaching_defs(
                    walk.db,
                    dataflow::reaching_defs::ExecutionChoices {
                        branches: Some(c.choices.clone()),
                        argument_may_write: &|arg| {
                            walk.argument_directions.get(&arg) != Some(&Rebinding::Cannot)
                        },
                    },
                )
            };
            let mut solved = solve(self);
            // A proven copy may itself be the receiver of another call.
            // Stop at the same bound as the value walk; all remaining
            // directions stay unknown, including circular dependencies.
            for _ in 0..DEPTH_CAP {
                let Some(current) = &solved else { break };
                let mut memo = FxHashMap::default();
                let pending = deferred.len();
                deferred.retain(|&(base, arg, direction)| {
                    let Some(&ty) = self.expr_types.get(&base) else { return true };
                    if !self.receiver_matches(current, base, ty, 0, &mut memo) {
                        return true;
                    }
                    self.argument_directions.insert(arg, direction);
                    false
                });
                if pending == deferred.len() {
                    break;
                }
                self.stmt_reads = None;
                solved = solve(self);
            }
            solved
        } else if hir_def::body::events::hir_suppressed(self.body) {
            None
        } else {
            self.flow.executable_reaching_defs(self.db)
        };
        self.reaching = Some(solved.clone());
        solved
    }
}

/// The value origin of one expression of one body, with the walk assembled from the database:
/// the body and the inference result are fetched here, so a caller outside this crate needs
/// neither. A body that cannot be found proves nothing.
pub fn value_origin_of(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    expr: ExprId,
) -> ValueOrigin {
    match owner {
        DefWithBodyId::Method(local_id) => {
            let method = MethodId { module: ModuleId::new(file_id), local_id };
            let input = MethodIdInput::new(db, method);
            let flow = BodyFlow::for_method(db, input, db.method_body_ref(input));
            let infer = InferOwnerResult::Method(db.infer_method_ref(input).clone());
            value_origin_within_compilations(db, &flow, &infer, expr)
        }
        DefWithBodyId::ModuleCode => {
            let module_bodies = db.module_bodies_ref(ModuleId::new(file_id));
            let Some(body) = module_bodies.module_code_arc() else {
                return ValueOrigin::Unproven(Unproven::OpaqueDefinition);
            };
            let flow = BodyFlow::for_module_code(db, file_id, body);
            let infer = InferOwnerResult::ModuleCode(db.infer_module_code_ref(file_id).clone());
            value_origin_within_compilations(db, &flow, &infer, expr)
        }
    }
}

/// Every environment this body can compile for contributes one walk; an expression whose
/// compilation cannot reach the read is neutral, and the remaining origins meet.
fn value_origin_within_compilations(
    db: &dyn HirDatabase,
    flow: &BodyFlow,
    infer: &InferOwnerResult,
    expr: ExprId,
) -> ValueOrigin {
    let normalized = normalized_flow(flow.body(), infer.owner());
    let flow = normalized.as_ref().unwrap_or(flow);
    let compilations =
        infer.text_flow().compilations(flow.body(), infer.owner(), infer.implicit_locals());
    if compilations.is_empty() {
        let locality = infer.text_flow().unscoped_compilation(flow.body(), infer.implicit_locals());
        let mut walk = ValueOriginWalk::new(
            db,
            flow,
            infer.call_arg_bindings(),
            infer.expr_types(),
            infer.implicit_locals(),
        );
        walk.text_infer = Some(infer);
        walk.locality_compilation = Some(&locality);
        return walk.value_origin_on_every_path(expr);
    }
    let enclosing = flow.body().build_enclosing_stmt_index();
    let has_exits = flow.body().stmts_iter().any(|(_, stmt)| {
        matches!(
            stmt,
            Stmt::Return { .. } | Stmt::Raise { .. } | Stmt::Goto(_) | Stmt::Continue | Stmt::Break
        )
    });
    let torn_methods = infer.text_flow().torn_methods(db);
    let mut agreed: Option<ValueOrigin> = None;
    for compilation in compilations {
        let active = !flow.body().is_torn_expression(expr)
            && enclosing[expr.into_raw().into_u32() as usize]
                .is_none_or(|stmt| !compilation.excluded.contains(&stmt));
        if !active {
            continue;
        }
        let label_flow = compiled_labels(flow.body(), infer.owner(), &compilation.excluded);
        let flow = label_flow.as_ref().unwrap_or(flow);
        let mut walk = ValueOriginWalk::new(
            db,
            flow,
            infer.call_arg_bindings(),
            infer.expr_types(),
            infer.implicit_locals(),
        );
        walk.torn_methods = Some(&torn_methods);
        walk.text_infer = Some(infer);
        walk.enclosing = Some(&enclosing);
        walk.compilation = Some(&compilation);
        walk.locality_compilation = Some(&compilation);
        let origin = walk.value_origin_on_every_path(expr);
        if has_exits && walk.reaching().is_some_and(|reaching| reaching.proves_unreachable(expr)) {
            continue;
        }
        agreed = Some(match agreed {
            Some(earlier) => earlier.meet(origin),
            None => origin,
        });
    }
    agreed.unwrap_or(ValueOrigin::Unproven(Unproven::OpaqueDefinition))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIR: ValueOrigin = ValueOrigin::Unproven(Unproven::RewriteDirectionUnknown);
    const LIMIT: ValueOrigin = ValueOrigin::Unproven(Unproven::WalkLimit);
    const OPAQUE: ValueOrigin = ValueOrigin::Unproven(Unproven::OpaqueDefinition);
    const REWRITTEN: ValueOrigin = ValueOrigin::Unproven(Unproven::Rewritten);

    #[test]
    fn proof_meet_requires_each_bit_on_both_paths() {
        let descriptor = Proof { descriptor: true, ..Proof::OTHER };
        for proof in [Proof::LITERAL, descriptor] {
            assert_eq!(proof.meet(proof), proof);
            for other in [Proof::OPAQUE, Proof::LIMIT, Proof::OTHER] {
                assert_eq!(other.meet(proof), Proof::OTHER);
                assert_eq!(proof.meet(other), Proof::OTHER);
            }
        }
        assert_eq!(descriptor.meet(Proof::LITERAL), Proof::OTHER);
    }

    #[test]
    fn search_roles_follow_indices_and_result_type() {
        use bsl_types::builders::Builders;
        use bsl_types::intern::TypeKernelDb;
        let db = bsl_types::testing::InMemoryDb::new();
        let number = db.lookup_type(db.number(None, None));
        let name = Proof::name_only(ValueOrigin::TypeNameText);
        for (text, needle, args) in [(0, 1, [name, Proof::LITERAL]), (1, 0, [Proof::LITERAL, name])]
        {
            let op = CallValueEffect::TextSearch { text, needle };
            let check = |result| search_fact(op, result, |i| args.get(i).copied());
            assert_eq!(check(number), Some(TextFact::NumericSearch));
            assert_eq!(check(&TypeKind::Boolean), Some(TextFact::PredicateSearch));
            assert_eq!(check(&TypeKind::Unknown), None);
            assert_eq!(check(&TypeKind::TypeDescriptor), None);
            assert_eq!(search_fact(op, number, |i| (i == text).then_some(name)), None);
            assert_eq!(search_fact(op, number, |i| Some(args[1 - i])), None);
        }
    }

    #[test]
    fn selected_text_call_requires_one_platform_base_signature() {
        use crate::call_resolution::{
            CallCandidateSet, CallRejection, CallResolution, CallSelection,
        };
        let db = bsl_types::testing::InMemoryDb::new();
        let builtin = &crate::builtin::builtin_functions().get("String").unwrap()[0];
        let global = BuiltinCallableId::PlatformGlobal(1);
        let mut candidate = builtin.to_call_signature(&db, global, 0);
        let id = candidate.id;
        let other = CandidateId::Builtin { callable: global, signature_ordinal: 1 };
        let mut binding = CandidateCallBinding {
            resolution: CallResolution {
                selection: CallSelection::Unique { candidate: id },
                candidates: Box::default(),
                return_ty: candidate.return_ty,
            },
            candidates: CallCandidateSet::try_from(vec![candidate.clone()]).unwrap(),
        };
        assert!(selected_global_signature(&binding).is_some());
        binding.resolution.selection = CallSelection::Ambiguous { candidates: Box::new([id]) };
        assert!(selected_global_signature(&binding).is_some());
        binding.resolution.selection =
            CallSelection::Ambiguous { candidates: Box::new([id, other]) };
        assert!(selected_global_signature(&binding).is_none());
        binding.resolution.selection = CallSelection::Rejected(CallRejection::Type);
        assert!(selected_global_signature(&binding).is_none());
        for wrong in [other, CandidateId::FunctionValue] {
            candidate.id = wrong;
            binding.candidates = CallCandidateSet::try_from(vec![candidate.clone()]).unwrap();
            binding.resolution.selection = CallSelection::Unique { candidate: wrong };
            assert!(selected_global_signature(&binding).is_none());
        }
    }

    #[test]
    fn other_dominates_every_unproven_reason() {
        for unproven in [DIR, LIMIT, OPAQUE, REWRITTEN, ValueOrigin::TypeNameText] {
            assert_eq!(unproven.meet(ValueOrigin::Other), ValueOrigin::Other);
            assert_eq!(ValueOrigin::Other.meet(unproven), ValueOrigin::Other);
        }
    }

    #[test]
    fn the_weak_reason_yields_to_any_other_in_either_order() {
        assert_eq!(DIR.meet(LIMIT), LIMIT);
        assert_eq!(LIMIT.meet(DIR), LIMIT);
        assert_eq!(DIR.meet(REWRITTEN), REWRITTEN);
        assert_eq!(DIR.meet(DIR), DIR);
    }

    #[test]
    fn the_three_equal_reasons_keep_the_one_met_first() {
        assert_eq!(OPAQUE.meet(LIMIT), OPAQUE);
        assert_eq!(LIMIT.meet(REWRITTEN), LIMIT);
        assert_eq!(REWRITTEN.meet(OPAQUE), REWRITTEN);
    }

    #[test]
    fn a_text_of_a_type_name_yields_to_an_unproven_one() {
        assert_eq!(ValueOrigin::TypeNameText.meet(DIR), DIR);
        assert_eq!(
            ValueOrigin::TypeNameText.meet(ValueOrigin::TypeNameText),
            ValueOrigin::TypeNameText
        );
    }
}
