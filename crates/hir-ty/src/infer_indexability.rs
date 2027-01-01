use bsl_types::kind::MetadataKind;
use hir_def::hir::{BinaryOp, UnaryOp};

use super::*;

/// Canonical English names of standalone platform scalar value types that never
/// support the `[...]` index operator in 1C:Enterprise. Kept strictly closed to
/// indisputable non-collection value types so unattested collections, dynamic
/// wrappers, and COM/XDTO objects never trigger false positives.
const NON_INDEXABLE_PLATFORM_SCALARS_EN: &[&str] = &[
    "BinaryData",
    "BinaryDataQualifiers",
    "Border",
    "Boundary",
    "Color",
    "DateQualifiers",
    "Font",
    "FormattedString",
    "NumberQualifiers",
    "Picture",
    "PointInTime",
    "StandardBeginningDate",
    "StandardPeriod",
    "StringQualifiers",
    "Type",
    "TypeDescription",
    "ValueStorage",
];

/// Platform type name a receiver answers to when its member surface may be judged
/// against platform attestations. Single owner shared by `infer` and `union_member`.
pub(crate) fn closed_platform_type_candidate(db: &dyn TypeKernelDb, ty: TypeId) -> Option<String> {
    match db.lookup_type(ty) {
        TypeKind::PlatformObject(facet) => Some(facet.name.clone()),
        TypeKind::FormControl { kind, .. } => {
            let chain = hir_def::ty::form_control_platform_type_chain(*kind);
            (chain.len() == 1).then(|| chain[0].to_string())
        }
        TypeKind::ValueTable(_) => Some("ТаблицаЗначений".to_string()),
        TypeKind::Array(_) => Some("Массив".to_string()),
        TypeKind::Map(_) => Some("Соответствие".to_string()),
        TypeKind::Structure(_) => Some("Структура".to_string()),
        TypeKind::ValueList(_) => Some("СписокЗначений".to_string()),
        TypeKind::Query { .. } => Some("Запрос".to_string()),
        TypeKind::QueryResultSelection(_) => Some("ВыборкаИзРезультатаЗапроса".to_string()),
        _ => None,
    }
}

fn is_non_indexable_metadata_ref_kind(kind: MetadataKind) -> bool {
    matches!(
        kind,
        MetadataKind::CatalogRef
            | MetadataKind::DocumentRef
            | MetadataKind::EnumRef
            | MetadataKind::TaskRef
            | MetadataKind::BusinessProcessRef
            | MetadataKind::ExchangePlanRef
            | MetadataKind::ChartOfAccountsRef
            | MetadataKind::ChartOfCharacteristicTypesRef
            | MetadataKind::ChartOfCalculationTypesRef
            | MetadataKind::InformationRegisterRef
            | MetadataKind::AccumulationRegisterRef
            | MetadataKind::AccountingRegisterRef
            | MetadataKind::CalculationRegisterRef
    )
}

fn is_non_indexable_platform_scalar(name: &str) -> bool {
    let canonical = bsl_platform::PlatformData::instance()
        .get_type(name)
        .map(|ty| ty.english_name.as_str())
        .unwrap_or(name);
    NON_INDEXABLE_PLATFORM_SCALARS_EN.iter().any(|scalar| canonical.eq_ignore_ascii_case(scalar))
}

/// Returns `true` only when every runtime value of `ty` is proven not to
/// support `[...]` with the given index shape in 1C:Enterprise.
///
/// Metadata references support dynamic attribute lookup by string key
/// (`Ссылка["Наименование"]`), so they are treated as non-indexable only when
/// the index expression is proven not to be a `String` (e.g. `Ссылка[0]`).
///
/// For unions, follows the strict policy: silent on mixed unions like
/// `Число | Массив` and on any union with an `Unknown`/`Any` arm.
pub(crate) fn is_proven_non_indexable(
    db: &dyn TypeKernelDb,
    ty: TypeId,
    index_may_be_string: bool,
) -> bool {
    match db.lookup_type(ty) {
        TypeKind::Number(_)
        | TypeKind::String(_)
        | TypeKind::Date(_)
        | TypeKind::Boolean
        | TypeKind::Null
        | TypeKind::Undefined
        | TypeKind::Uuid
        | TypeKind::ValueStorage
        | TypeKind::TypeDescriptor
        | TypeKind::CommonModule(_) => true,
        TypeKind::AnyRef | TypeKind::AnyMetadataRef { .. } => !index_may_be_string,
        TypeKind::MetadataRef(facet) => {
            !index_may_be_string && is_non_indexable_metadata_ref_kind(facet.kind)
        }
        TypeKind::PlatformObject(facet) => is_non_indexable_platform_scalar(&facet.name),
        TypeKind::Union(arms) => {
            !arms.is_empty()
                && arms.iter().all(|&arm| is_proven_non_indexable(db, arm, index_may_be_string))
        }
        _ => false,
    }
}

/// Bare callee IDs in `owner` whose call belongs to the platform global surface,
/// using the same shadowing and workspace-readiness checks as
/// [`unshadowed_platform_global_calls`], while allowing config-less editor buffers
/// when no existing global module body is unread.
pub fn unshadowed_platform_global_calls_for_policy<'db>(
    db: &'db dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    effective: Option<EffectiveModuleId<'db>>,
    weaving: Option<hir_def::weaving::WeavingModuleId<'db>>,
) -> FxHashSet<ExprId> {
    routed_inference_context(db, file_id, owner, effective, weaving)
        .map(|mut context| context.platform_global_calls_matching(true))
        .unwrap_or_default()
}

/// Whether `expr` may hold the result of an open call (a user method,
/// `ПродолжитьВызов`, effective `&ИзменениеИКонтроль` neighbor, or multi-export
/// global whose `open_result == true` was recorded by inference in
/// `open_result_calls`). Follows copies, branch joins, ternaries, member reads,
/// operations, and first-argument-typed builtins (`Макс`/`Мин`) using the body's
/// executable reaching definitions.
pub(crate) fn value_may_hold_open_result(
    db: &dyn HirDatabase,
    flow: &crate::body_flow::BodyFlow,
    open_result_calls: &[ExprId],
    expr: ExprId,
) -> bool {
    if open_result_calls.is_empty() {
        return false;
    }
    let body = flow.body();
    let enclosing_stmt = body.build_enclosing_stmt_index();
    let defs = flow.executable_reaching_defs(db);
    value_may_hold_open_result_with_index(
        body,
        open_result_calls,
        &enclosing_stmt,
        defs.as_deref(),
        None,
        expr,
    )
}

pub(crate) fn value_may_hold_open_result_with_index(
    body: &Body,
    open_result_calls: &[ExprId],
    enclosing_stmt: &[Option<StmtId>],
    defs: Option<&dataflow::reaching_defs::ReachingDefsResult>,
    stmt_reads: Option<&dataflow::reaching_defs::StatementReadIndex>,
    expr: ExprId,
) -> bool {
    if open_result_calls.is_empty() {
        return false;
    }
    let mut seen = FxHashSet::default();
    expr_holds_open_result(
        body,
        open_result_calls,
        enclosing_stmt,
        defs,
        stmt_reads,
        expr,
        &mut seen,
    )
}

fn expr_holds_open_result(
    body: &Body,
    open_result_calls: &[ExprId],
    enclosing_stmt: &[Option<StmtId>],
    defs: Option<&dataflow::reaching_defs::ReachingDefsResult>,
    stmt_reads: Option<&dataflow::reaching_defs::StatementReadIndex>,
    expr: ExprId,
    seen: &mut FxHashSet<ExprId>,
) -> bool {
    if !seen.insert(expr) {
        return false;
    }
    match body.expr(expr) {
        Expr::Call { callee, .. } => {
            let callee_id = ExprId::from_idx(*callee);
            if open_result_calls
                .binary_search_by_key(&callee_id.into_raw().into_u32(), |e| e.into_raw().into_u32())
                .is_ok()
            {
                return true;
            }
            match body.expr(callee_id) {
                Expr::Field { base, .. } => expr_holds_open_result(
                    body,
                    open_result_calls,
                    enclosing_stmt,
                    defs,
                    stmt_reads,
                    ExprId::from_idx(*base),
                    seen,
                ),
                _ => false,
            }
        }
        Expr::MethodCall { receiver, .. } => {
            if open_result_calls
                .binary_search_by_key(&expr.into_raw().into_u32(), |e| e.into_raw().into_u32())
                .is_ok()
            {
                return true;
            }
            expr_holds_open_result(
                body,
                open_result_calls,
                enclosing_stmt,
                defs,
                stmt_reads,
                ExprId::from_idx(*receiver),
                seen,
            )
        }
        Expr::Field { base, .. } | Expr::Index { base, .. } => expr_holds_open_result(
            body,
            open_result_calls,
            enclosing_stmt,
            defs,
            stmt_reads,
            ExprId::from_idx(*base),
            seen,
        ),
        Expr::Await { expr: inner } => expr_holds_open_result(
            body,
            open_result_calls,
            enclosing_stmt,
            defs,
            stmt_reads,
            ExprId::from_idx(*inner),
            seen,
        ),
        Expr::BinaryOp { lhs, rhs, op: BinaryOp::Add } => {
            expr_holds_open_result(
                body,
                open_result_calls,
                enclosing_stmt,
                defs,
                stmt_reads,
                ExprId::from_idx(*lhs),
                seen,
            ) || expr_holds_open_result(
                body,
                open_result_calls,
                enclosing_stmt,
                defs,
                stmt_reads,
                ExprId::from_idx(*rhs),
                seen,
            )
        }
        Expr::Ternary { then_expr, else_expr, .. } => {
            expr_holds_open_result(
                body,
                open_result_calls,
                enclosing_stmt,
                defs,
                stmt_reads,
                ExprId::from_idx(*then_expr),
                seen,
            ) || expr_holds_open_result(
                body,
                open_result_calls,
                enclosing_stmt,
                defs,
                stmt_reads,
                ExprId::from_idx(*else_expr),
                seen,
            )
        }
        Expr::Path(name) => {
            let Some(stmt) =
                enclosing_stmt.get(expr.into_raw().into_u32() as usize).copied().flatten()
            else {
                return false;
            };
            let Some(defs) = defs else {
                return false;
            };
            let Some(reaching) = crate::possible_writes::defs_reaching_read_with_index(
                body,
                defs,
                name.as_str(),
                expr,
                stmt,
                stmt_reads,
            ) else {
                return false;
            };
            reaching.iter().any(|def| match def.def_site {
                dataflow::reaching_defs::DefSite::Assignment(stmt_raw) => {
                    match body.stmt(StmtId::from_raw(stmt_raw)) {
                        Stmt::Assign { target, value }
                            if matches!(body.expr_idx(*target), Expr::Path(_)) =>
                        {
                            expr_holds_open_result(
                                body,
                                open_result_calls,
                                enclosing_stmt,
                                Some(defs),
                                stmt_reads,
                                ExprId::from_idx(*value),
                                seen,
                            )
                        }
                        _ => false,
                    }
                }
                _ => false,
            })
        }
        _ => false,
    }
}

/// Sound operator result typing shared by `infer_unary_op` / `infer_binary_op`,
/// `narrow::infer_rhs_value`, path-proven indexability, and `Тип(...)` checks.
pub(crate) fn eval_unary_op_type(
    db: &dyn TypeKernelDb,
    op: UnaryOp,
    operand: TypeId,
) -> Option<TypeId> {
    match op {
        UnaryOp::Not => Some(db.boolean()),
        UnaryOp::Neg | UnaryOp::Plus => match db.lookup_type(operand) {
            TypeKind::Number(_) => Some(db.number(None, None)),
            TypeKind::Union(arms) if !arms.is_empty() => arms
                .iter()
                .all(|&a| matches!(db.lookup_type(a), TypeKind::Number(_)))
                .then(|| db.number(None, None)),
            _ => None,
        },
    }
}

fn eval_binary_op_scalar(
    db: &dyn TypeKernelDb,
    op: BinaryOp,
    lhs: TypeId,
    rhs: TypeId,
) -> Option<TypeId> {
    let l = db.lookup_type(lhs);
    let r = db.lookup_type(rhs);
    if matches!(l, TypeKind::Unknown | TypeKind::Any | TypeKind::Never)
        || matches!(r, TypeKind::Unknown | TypeKind::Any | TypeKind::Never)
    {
        return None;
    }
    match op {
        BinaryOp::Eq
        | BinaryOp::Neq
        | BinaryOp::Lt
        | BinaryOp::Le
        | BinaryOp::Gt
        | BinaryOp::Ge
        | BinaryOp::And
        | BinaryOp::Or => Some(db.boolean()),
        BinaryOp::Add => {
            if matches!(l, TypeKind::String(_)) || matches!(r, TypeKind::String(_)) {
                Some(db.string(None, false))
            } else if matches!(l, TypeKind::Number(_)) && matches!(r, TypeKind::Number(_)) {
                Some(db.number(None, None))
            } else if matches!(l, TypeKind::Date(_)) && matches!(r, TypeKind::Number(_)) {
                Some(db.date(bsl_types::facet::DateComponent::DateTime))
            } else {
                None
            }
        }
        BinaryOp::Sub => match (l, r) {
            (TypeKind::Number(_), TypeKind::Number(_)) | (TypeKind::Date(_), TypeKind::Date(_)) => {
                Some(db.number(None, None))
            }
            (TypeKind::Date(_), TypeKind::Number(_)) => {
                Some(db.date(bsl_types::facet::DateComponent::DateTime))
            }
            _ => None,
        },
        BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => (matches!(l, TypeKind::Number(_))
            && matches!(r, TypeKind::Number(_)))
        .then(|| db.number(None, None)),
    }
}

fn is_definitely_string(db: &dyn TypeKernelDb, ty: TypeId) -> bool {
    match db.lookup_type(ty) {
        TypeKind::String(_) => true,
        TypeKind::Union(arms) if !arms.is_empty() => {
            arms.iter().all(|&a| matches!(db.lookup_type(a), TypeKind::String(_)))
        }
        _ => false,
    }
}

pub(crate) fn eval_binary_op_type(
    db: &dyn TypeKernelDb,
    op: BinaryOp,
    lhs: TypeId,
    rhs: TypeId,
) -> Option<TypeId> {
    if matches!(
        op,
        BinaryOp::Eq
            | BinaryOp::Neq
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge
            | BinaryOp::And
            | BinaryOp::Or
    ) {
        return Some(db.boolean());
    }
    if op == BinaryOp::Add && (is_definitely_string(db, lhs) || is_definitely_string(db, rhs)) {
        return Some(db.string(None, false));
    }
    let expand = |ty: TypeId| -> Option<Vec<TypeId>> {
        match db.lookup_type(ty) {
            TypeKind::Unknown | TypeKind::Any | TypeKind::Never => None,
            TypeKind::Union(arms) if !arms.is_empty() => {
                let mut out = Vec::with_capacity(arms.len());
                for &arm in arms.iter() {
                    if matches!(
                        db.lookup_type(arm),
                        TypeKind::Unknown | TypeKind::Any | TypeKind::Never
                    ) {
                        return None;
                    }
                    out.push(arm);
                }
                Some(out)
            }
            _ => Some(vec![ty]),
        }
    };
    let lhs_arms = expand(lhs)?;
    let rhs_arms = expand(rhs)?;
    let mut out = Vec::new();
    for &l in &lhs_arms {
        for &r in &rhs_arms {
            let res = eval_binary_op_scalar(db, op, l, r)?;
            if !out.contains(&res) {
                out.push(res);
            }
        }
    }
    match out.len() {
        0 => None,
        1 => Some(out[0]),
        _ => Some(db.union(out)),
    }
}

fn narrow_value_ty(
    db: &dyn TypeKernelDb,
    val: &crate::narrow::NarrowValue,
) -> Option<(TypeId, bool)> {
    use crate::narrow::NarrowValue;
    let (arms, opaque) = match val {
        NarrowValue::Narrowed(a) | NarrowValue::Base(a) if !a.is_empty() => (a, false),
        NarrowValue::Opaque(a) if !a.is_empty() => (a, true),
        _ => return None,
    };
    let ty = if arms.len() == 1 { arms[0] } else { db.union(arms.to_vec()) };
    Some((ty, opaque))
}

fn wrap_narrow_result(
    db: &dyn TypeKernelDb,
    ty: Option<TypeId>,
    opaque: bool,
) -> crate::narrow::NarrowValue {
    use crate::narrow::{arm_set_from_type_id, NarrowValue};
    match ty {
        Some(t) if opaque => NarrowValue::Opaque(arm_set_from_type_id(db, t)),
        Some(t) => NarrowValue::Narrowed(arm_set_from_type_id(db, t)),
        None => NarrowValue::Opaque(Box::new([])),
    }
}

fn eval_narrow_unary(
    db: &dyn TypeKernelDb,
    op: UnaryOp,
    operand: &crate::narrow::NarrowValue,
) -> crate::narrow::NarrowValue {
    if op == UnaryOp::Not {
        return wrap_narrow_result(db, Some(db.boolean()), false);
    }
    let Some((ty, opaque)) = narrow_value_ty(db, operand) else {
        return crate::narrow::NarrowValue::Opaque(Box::new([]));
    };
    wrap_narrow_result(db, eval_unary_op_type(db, op, ty), opaque)
}

fn eval_narrow_binary(
    db: &dyn TypeKernelDb,
    op: BinaryOp,
    lhs: &crate::narrow::NarrowValue,
    rhs: &crate::narrow::NarrowValue,
) -> crate::narrow::NarrowValue {
    if matches!(
        op,
        BinaryOp::Eq
            | BinaryOp::Neq
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge
            | BinaryOp::And
            | BinaryOp::Or
    ) {
        return wrap_narrow_result(db, Some(db.boolean()), false);
    }
    let l = narrow_value_ty(db, lhs);
    let r = narrow_value_ty(db, rhs);
    if op == BinaryOp::Add {
        let l_str = l.is_some_and(|(t, opq)| !opq && is_definitely_string(db, t));
        let r_str = r.is_some_and(|(t, opq)| !opq && is_definitely_string(db, t));
        if l_str || r_str {
            return wrap_narrow_result(db, Some(db.string(None, false)), false);
        }
    }
    let (Some((lt, l_opq)), Some((rt, r_opq))) = (l, r) else {
        return crate::narrow::NarrowValue::Opaque(Box::new([]));
    };
    wrap_narrow_result(db, eval_binary_op_type(db, op, lt, rt), l_opq || r_opq)
}

pub(crate) fn builtin_first_arg_callees(
    body: &Body,
    bindings: &[CallArgBinding],
) -> FxHashSet<ExprId> {
    bindings
        .iter()
        .filter_map(|b| {
            let Expr::Path(name) = body.expr(b.call_expr) else { return None };
            if !crate::builtin::returns_first_argument_type(name.as_str()) {
                return None;
            }
            let cands = b.candidate.candidates.as_slice();
            (!cands.is_empty()
                && cands
                    .iter()
                    .all(|c| matches!(c.id, crate::call_resolution::CandidateId::Builtin { .. })))
            .then_some(b.call_expr)
        })
        .collect()
}

/// Expands direct `MayWrite` rebound names with potential aliases in the same body:
/// writing a by-reference parameter may alias another by-reference parameter (`Тест(Х, Х)`)
/// or a module-level variable (`Тест(МодПерем)`), and writing a module-level variable may
/// alias a by-reference parameter.
pub(crate) fn expand_aliased_rebound_names(
    body: &Body,
    module_vars: &FxHashSet<Name>,
    names: &mut FxHashSet<Name>,
) {
    if names.is_empty() {
        return;
    }
    let by_ref: Vec<Name> = body
        .params()
        .filter(|&p| !body.binding(p).is_val)
        .map(|p| Name::new(NormName::intern(body.binding(p).name.as_str()).as_str()))
        .collect();
    if by_ref.is_empty() {
        return;
    }
    let touches_by_ref = by_ref.iter().any(|p| names.contains(p));
    let touches_module = module_vars.iter().any(|m| names.contains(m));
    if touches_by_ref {
        names.extend(by_ref.iter().cloned());
        names.extend(module_vars.iter().cloned());
    } else if touches_module {
        names.extend(by_ref);
    }
}

/// Whether `expr` contains a `Call` or `MethodCall` (including inside `New` arguments).
/// Constructors (`Expr::New`) themselves cannot rebind variables (`possible_writes::rebinding`
/// returns `Cannot`), so `Новый Массив(1)` without call arguments preserves active guards.
fn holds_mutating_call(body: &Body, expr: ExprIdx) -> bool {
    if matches!(body.expr_idx(expr), Expr::Call { .. } | Expr::MethodCall { .. }) {
        return true;
    }
    let mut found = false;
    hir_def::body::events::for_each_expr_child(body, expr, &mut |child| {
        if !found {
            found = holds_mutating_call(body, child);
        }
    });
    found
}

#[derive(Default)]
struct GuardOverrides {
    map: FxHashMap<NormName, (usize, crate::narrow::NarrowValue)>,
    /// Entries with `epoch < valid_from` were invalidated by a side-effecting call
    /// evaluated earlier along the current expression path.
    valid_from: usize,
    next_epoch: usize,
}

impl GuardOverrides {
    fn has_active(&self) -> bool {
        self.valid_from < self.next_epoch && !self.map.is_empty()
    }

    fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    fn get(&self, key: NormName) -> Option<crate::narrow::NarrowValue> {
        let (ep, val) = self.map.get(&key)?;
        if *ep >= self.valid_from {
            Some(val.clone())
        } else {
            // An outer guard invalidated by a call in this branch has an unknown
            // post-call type — never fall back to a stale pre-guard `lookup_var` type.
            Some(crate::narrow::NarrowValue::Opaque(Box::new([])))
        }
    }

    fn push(
        &mut self,
        key: NormName,
        value: crate::narrow::NarrowValue,
    ) -> Option<(usize, crate::narrow::NarrowValue)> {
        let ep = self.next_epoch;
        self.next_epoch += 1;
        self.map.insert(key, (ep, value))
    }

    fn pop(&mut self, key: NormName, prev: Option<(usize, crate::narrow::NarrowValue)>) {
        match prev {
            Some(old) => {
                self.map.insert(key, old);
            }
            None => {
                self.map.remove(&key);
            }
        }
    }

    fn invalidate_all(&mut self) {
        self.valid_from = self.next_epoch;
    }
}

pub(crate) type ApplyGuardSingle<'a> = &'a dyn Fn(
    &crate::narrow::Guard,
    bool,
    Option<&crate::narrow::NarrowValue>,
) -> Option<crate::narrow::NarrowValue>;

struct NarrowRhsCtx<'a> {
    db: &'a dyn TypeKernelDb,
    body: &'a Body,
    expr_types: Option<&'a FxHashMap<ExprId, TypeId>>,
    builtin_first_arg_callees: &'a FxHashSet<ExprId>,
    lookup_var: &'a dyn Fn(&Name) -> crate::narrow::NarrowValue,
    apply_guard_single: ApplyGuardSingle<'a>,
    is_guard_shadowed: &'a dyn Fn(&crate::narrow::GuardCallees) -> bool,
}

/// Evaluates RHS expressions for `narrow::infer_rhs_value` using flow-tracked operands
/// and an O(1) active-guard overlay for nested ternary branches.
#[allow(clippy::too_many_arguments, reason = "narrowing callbacks passed directly")]
pub(crate) fn eval_narrow_rhs(
    db: &dyn TypeKernelDb,
    body: &Body,
    value: ExprIdx,
    expr_types: Option<&FxHashMap<ExprId, TypeId>>,
    builtin_first_arg_callees: &FxHashSet<ExprId>,
    lookup_var: &dyn Fn(&Name) -> crate::narrow::NarrowValue,
    apply_guard_single: ApplyGuardSingle<'_>,
    is_guard_shadowed: &dyn Fn(&crate::narrow::GuardCallees) -> bool,
) -> crate::narrow::NarrowValue {
    let ctx = NarrowRhsCtx {
        db,
        body,
        expr_types,
        builtin_first_arg_callees,
        lookup_var,
        apply_guard_single,
        is_guard_shadowed,
    };
    ctx.eval(value, &mut GuardOverrides::default())
}

impl NarrowRhsCtx<'_> {
    fn eval(&self, value: ExprIdx, overrides: &mut GuardOverrides) -> crate::narrow::NarrowValue {
        use crate::narrow::{
            arm_set_from_type_id, guard_var, join_narrow_values, recognize_guard_callees,
            NarrowValue,
        };
        let (db, body) = (self.db, self.body);
        let expr_arms = || {
            self.expr_types
                .and_then(|map| map.get(&ExprId::from_idx(value)).copied())
                .map(|tid| arm_set_from_type_id(db, tid))
                .unwrap_or_default()
        };
        match body.expr_idx(value) {
            Expr::Literal(lit) => {
                let id = match lit {
                    Literal::Number(_) => db.number(None, None),
                    Literal::String(_) => db.string(None, false),
                    Literal::Date(_) => db.date(bsl_types::facet::DateComponent::DateTime),
                    Literal::Bool(_) => db.boolean(),
                    Literal::Undefined => db.undefined(),
                    Literal::Null => db.null(),
                };
                NarrowValue::Narrowed(arm_set_from_type_id(db, id))
            }
            Expr::Path(name) => {
                if !overrides.is_empty() {
                    if let Some(ov_val) = overrides.get(NormName::intern(name.as_str())) {
                        return ov_val;
                    }
                }
                (self.lookup_var)(name)
            }
            // Container elements (`М[0]`) are mutable at runtime, so copying an indexed element
            // into a variable must not seal a pre-mutation `facet.element` into `Opaque`.
            Expr::Index { base, index } => {
                if overrides.has_active()
                    && (holds_mutating_call(body, *base) || holds_mutating_call(body, *index))
                {
                    overrides.invalidate_all();
                }
                NarrowValue::Opaque(Box::new([]))
            }
            Expr::UnaryOp { expr, op } => {
                let inner = self.eval(*expr, overrides);
                eval_narrow_unary(db, *op, &inner)
            }
            Expr::BinaryOp { lhs, rhs, op } => {
                let l = self.eval(*lhs, overrides);
                let r = self.eval(*rhs, overrides);
                eval_narrow_binary(db, *op, &l, &r)
            }
            Expr::Ternary { condition, then_expr, else_expr } => {
                let guard = recognize_guard_callees(*condition, body)
                    .filter(|(_, callees)| !(self.is_guard_shadowed)(callees))
                    .map(|(g, _)| g);
                // Unshadowed recognized guards are pure builtins/comparisons; arbitrary conditions
                // may invoke user procedures that rebind variables before either branch runs.
                if guard.is_none()
                    && overrides.has_active()
                    && holds_mutating_call(body, *condition)
                {
                    overrides.invalidate_all();
                }
                let after_cond_vf = overrides.valid_from;
                let eval_branch =
                    |branch: ExprIdx, on_true: bool, overrides: &mut GuardOverrides| {
                        let pushed = guard.as_ref().and_then(|g| {
                            let g_norm = NormName::intern(guard_var(g).as_str());
                            let prev_val = overrides.get(g_norm);
                            let guarded = (self.apply_guard_single)(g, on_true, prev_val.as_ref())?;
                            let prev_slot = overrides.push(g_norm, guarded);
                            Some((g_norm, prev_slot))
                        });
                        let result = self.eval(branch, overrides);
                        if let Some((g_norm, prev_slot)) = pushed {
                            overrides.pop(g_norm, prev_slot);
                        }
                        result
                    };
                let t = eval_branch(*then_expr, true, overrides);
                let after_then_vf = overrides.valid_from;
                overrides.valid_from = after_cond_vf;
                let e = eval_branch(*else_expr, false, overrides);
                overrides.valid_from = after_then_vf.max(overrides.valid_from);
                join_narrow_values(Some(&t), Some(&e))
                    .unwrap_or_else(|| NarrowValue::Opaque(Box::new([])))
            }
            Expr::Call { callee, args } if matches!(body.expr_idx(*callee), Expr::Path(n) if crate::builtin::returns_first_argument_type(n.as_str())) =>
            {
                let opaque = NarrowValue::Opaque(expr_arms());
                if !self.builtin_first_arg_callees.contains(&ExprId::from_idx(*callee)) {
                    overrides.invalidate_all();
                    return opaque;
                }
                let res = args
                    .first()
                    .and_then(|&a| {
                        let v = self.eval(a, overrides);
                        join_narrow_values(Some(&v), Some(&opaque))
                    })
                    .unwrap_or_else(|| NarrowValue::Opaque(Box::new([])));
                if overrides.has_active()
                    && args.iter().skip(1).any(|&a| holds_mutating_call(body, a))
                {
                    overrides.invalidate_all();
                }
                res
            }
            _ => {
                if overrides.has_active() && holds_mutating_call(body, value) {
                    overrides.invalidate_all();
                }
                NarrowValue::Opaque(expr_arms())
            }
        }
    }
}

impl<'db> InferenceContext<'db> {
    pub(super) fn cached_executable_stmt_reads(
        &self,
        defs: &Arc<dataflow::reaching_defs::ReachingDefsResult>,
    ) -> Arc<dataflow::reaching_defs::StatementReadIndex> {
        Arc::clone(self.executable_stmt_reads.get_or_init(|| {
            Arc::new(dataflow::reaching_defs::StatementReadIndex::new(Arc::clone(defs)))
        }))
    }

    pub(super) fn finish_open_result_calls(&mut self) -> Box<[ExprId]> {
        if self.user_call_targets.is_empty() {
            return Box::default();
        }
        let mut out: Vec<ExprId> = self
            .user_call_targets
            .iter()
            .filter_map(|(&callee, targets)| {
                let open = targets.iter().any(|&method| {
                    let is_fn = self.effective_local_entry(method).is_some()
                        || self.db.interface_method(method).is_some_and(|decl| decl.is_function);
                    is_fn && self.method_result_open(method)
                });
                open.then_some(callee)
            })
            .collect();
        if !out.is_empty() {
            let first_arg_calls: Vec<(ExprId, Name, Box<[ExprIdx]>)> = self
                .body
                .exprs_iter()
                .filter_map(|(_, expr)| {
                    let Expr::Call { callee, args } = expr else { return None };
                    let Expr::Path(name) = self.body.expr_idx(*callee) else { return None };
                    (builtin::returns_first_argument_type(name.as_str()) && !args.is_empty())
                        .then(|| (ExprId::from_idx(*callee), name.clone(), args.clone()))
                })
                .collect();
            for (callee, name, args) in first_arg_calls {
                if !self.is_call_name_shadowed(&name)
                    && args.first().is_some_and(|&arg| {
                        self.receiver_may_hold_open_result(ExprId::from_idx(arg))
                    })
                {
                    out.push(callee);
                }
            }
        }
        out.sort_unstable_by_key(|e| e.into_raw().into_u32());
        out.dedup();
        out.into_boxed_slice()
    }

    /// Computes path-proven result types for unary and binary expressions using the
    /// shared `eval_unary_op_type` / `eval_binary_op_type` rules over every reachable
    /// operand type.
    pub(super) fn op_types_on_every_path(
        &self,
        expr: ExprId,
        walk: &mut PathWalk,
    ) -> Option<Vec<TypeId>> {
        match self.body.expr(expr) {
            Expr::UnaryOp { op: UnaryOp::Not, .. } => Some(vec![self.db.boolean()]),
            Expr::UnaryOp { expr: inner, op } => {
                let inner_types = self.types_on_every_path(ExprId::from_idx(*inner), walk)?;
                if inner_types.is_empty() {
                    return None;
                }
                let mut out = Vec::with_capacity(inner_types.len());
                for ty in inner_types {
                    let res = eval_unary_op_type(self.db, *op, ty)?;
                    if !out.contains(&res) {
                        out.push(res);
                    }
                }
                Some(out)
            }
            Expr::BinaryOp {
                op:
                    BinaryOp::Eq
                    | BinaryOp::Neq
                    | BinaryOp::Lt
                    | BinaryOp::Le
                    | BinaryOp::Gt
                    | BinaryOp::Ge
                    | BinaryOp::And
                    | BinaryOp::Or,
                ..
            } => Some(vec![self.db.boolean()]),
            Expr::BinaryOp { lhs, rhs, op } => {
                let lhs_types = self.types_on_every_path(ExprId::from_idx(*lhs), walk)?;
                let rhs_types = self.types_on_every_path(ExprId::from_idx(*rhs), walk)?;
                if lhs_types.is_empty() || rhs_types.is_empty() {
                    return None;
                }
                let mut out = Vec::new();
                for &l in &lhs_types {
                    for &r in &rhs_types {
                        let res = eval_binary_op_type(self.db, *op, l, r)?;
                        if !out.contains(&res) {
                            out.push(res);
                        }
                    }
                }
                (!out.is_empty()).then_some(out)
            }
            _ => None,
        }
    }

    pub(super) fn platform_global_calls_matching(
        &mut self,
        allow_missing_config: bool,
    ) -> FxHashSet<ExprId> {
        self.global_export_map();
        let global_surface_blocked = if allow_missing_config {
            self.global_surface_partly_unknown
        } else {
            self.global_surface_incomplete
        };
        let implicit_self_blocked =
            if allow_missing_config && !self.db.file_has_visible_config(self.context_file_id) {
                false
            } else {
                self.implicit_self_surface_blocks_global_call_proof()
            };
        if self.in_dead_branch
            || self.in_dead_mode
            || !self.db.workspace_load_complete()
            || global_surface_blocked
            || implicit_self_blocked
        {
            return FxHashSet::default();
        }
        // Methods whose header sits inside an alternate preprocessor branch (`#Если ... Функция ... #Иначе Функция ...`)
        // are omitted from the single-branch module interface, so they must still block platform ownership proofs.
        let mut torn: FxHashSet<NormName> = torn_method_names(self.db, self.context_file_id)
            .iter()
            .copied()
            .chain(self.torn_exports.iter().copied())
            .collect();
        if let Some(base) = self.weaving_base {
            torn.extend(torn_method_names(self.db, base.file_id).iter().copied());
        }
        if let Some(ext) = self.effective_extension {
            torn.extend(torn_method_names(self.db, ext.file_id).iter().copied());
        }
        let calls: Vec<_> = self
            .body
            .exprs_iter()
            .filter_map(|(call, expression)| {
                let Expr::Call { callee, args } = expression else { return None };
                let callee = ExprId::from_idx(*callee);
                let Expr::Path(name) = self.body.expr(callee) else { return None };
                (!self.body.is_recovered(call) && !self.body.is_recovered(callee))
                    .then(|| (callee, name.clone(), args.len()))
            })
            .collect();
        calls
            .into_iter()
            .filter_map(|(callee, name, argument_count)| {
                (platform_global_is_callable(&name)
                    && !torn.contains(&NormName::intern(name.as_str()))
                    && !self.is_call_name_shadowed(&name)
                    && !self.bare_receiver_shadows_global_call(&name, argument_count))
                .then_some(callee)
            })
            .collect()
    }
}
