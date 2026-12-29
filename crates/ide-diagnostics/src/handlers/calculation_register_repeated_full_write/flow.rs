use std::sync::Arc;

use bsl_metadata::Register;
use hir::{
    BinaryOp, Body, Expr, ExprId, ExprIdx, IdConversion, Literal, MethodId, MethodKey,
    ModuleBodies, ModuleId, Stmt, StmtIdx,
};
use rustc_hash::FxHashSet;
use stdx::case::{eq_ignore_case, fold_lower_per_char};

use super::state::{join, Flow, State, Value};
use crate::DiagnosticsContext;

/// Statements visited in one module before the rule gives up on it. A method is walked again for
/// every call, so a deep tree of calls costs more than its text.
const STATEMENT_LIMIT: usize = 100_000;
const CALL_DEPTH_LIMIT: usize = 32;
/// The state of a loop grows at every pass, and a few passes are enough for it to stop.
const LOOP_PASS_LIMIT: usize = 8;

pub(super) struct RepeatedWrite {
    pub(super) method: MethodKey,
    pub(super) call: ExprId,
    pub(super) register: usize,
}

/// The full writes that repeat the actual period in every context that reaches them.
pub(super) fn repeated_full_writes(
    ctx: &DiagnosticsContext,
    bodies: &ModuleBodies,
    registers: &[Arc<Register>],
) -> Vec<RepeatedWrite> {
    let calls = LocalCalls::collect(bodies);
    let mut walker = Walker {
        bodies,
        registers,
        relevant: calls.relevant,
        stack: Vec::new(),
        state: None,
        frame: Frame::default(),
        silent: false,
        statements: 0,
        writes: Vec::new(),
    };
    let module = ModuleId::new(ctx.file_id);
    for (key, body) in bodies.iter_bodies() {
        let called_from_outside = !calls.called.contains(&key)
            || ctx
                .interface_method(MethodId { module, local_id: key })
                .is_none_or(|method| method.is_export);
        if !called_from_outside || !walker.relevant.contains(&key) {
            continue;
        }
        ctx.check_cancellation();
        walker.state = Some(State::new(registers.len()));
        walker.run(key, body, &[]);
        if walker.statements > STATEMENT_LIMIT {
            return Vec::new();
        }
    }
    walker
        .writes
        .into_iter()
        .filter(|write| write.always_repeats)
        .map(|write| RepeatedWrite {
            method: write.method,
            call: ExprId::from_idx(write.call),
            register: write.register,
        })
        .collect()
}

/// Which methods of the module are called inside it and which can reach the records.
struct LocalCalls {
    called: FxHashSet<MethodKey>,
    relevant: FxHashSet<MethodKey>,
}

impl LocalCalls {
    fn collect(bodies: &ModuleBodies) -> Self {
        let mut called = FxHashSet::default();
        let mut relevant = FxHashSet::default();
        let mut edges = Vec::new();
        for (key, body) in bodies.iter_bodies() {
            for (_, expr) in body.exprs_iter() {
                match expr {
                    Expr::Path(name)
                        if is_records(name.as_str())
                            || is_this_object(name.as_str())
                            || is_own_write(name.as_str())
                            || is_eval(name.as_str()) =>
                    {
                        relevant.insert(key);
                    }
                    Expr::Call { callee, .. } => {
                        let name = match body.expr_idx(*callee) {
                            Expr::Path(name) => name,
                            Expr::Field { base, field } if is_this_path(body, *base) => field,
                            _ => continue,
                        };
                        let callee = MethodKey::first(name.as_str());
                        if bodies.body(callee).is_some() {
                            called.insert(callee);
                            edges.push((key, callee));
                        }
                    }
                    _ => {}
                }
            }
            if body.stmts_iter().any(|(_, stmt)| matches!(stmt, Stmt::Execute { .. })) {
                relevant.insert(key);
            }
        }
        loop {
            let before = relevant.len();
            for (caller, callee) in &edges {
                if relevant.contains(callee) {
                    relevant.insert(*caller);
                }
            }
            if relevant.len() == before {
                return Self { called, relevant };
            }
        }
    }
}

struct Write {
    method: MethodKey,
    call: ExprIdx,
    register: usize,
    always_repeats: bool,
}

/// How control leaves the method being walked.
#[derive(Default)]
struct Frame {
    returned: Flow,
    /// The outer `None`: no `Возврат` with a value was met yet.
    result: Option<Option<Value>>,
    loops: Vec<LoopExits>,
}

#[derive(Default)]
struct LoopExits {
    broken: Flow,
    continued: Flow,
}

struct Walker<'a> {
    bodies: &'a ModuleBodies,
    registers: &'a [Arc<Register>],
    relevant: FxHashSet<MethodKey>,
    stack: Vec<MethodKey>,
    state: Flow,
    frame: Frame,
    /// A loop is being walked only to learn the state at its head.
    silent: bool,
    statements: usize,
    writes: Vec<Write>,
}

impl<'a> Walker<'a> {
    fn update(&mut self, change: impl FnOnce(&mut State)) {
        if let Some(state) = &mut self.state {
            change(state);
        }
    }

    /// Walks the method from the current state and leaves the state after it.
    fn run(
        &mut self,
        key: MethodKey,
        body: &'a Body,
        args: &[(ExprIdx, Option<Value>)],
    ) -> Option<Value> {
        let Some(state) = &mut self.state else { return None };
        let caller_names = std::mem::take(&mut state.names);
        for (param, (_, value)) in body.params().zip(args) {
            state.set_name(folded(body.binding(param).name.as_str()), *value);
        }
        let caller_frame = std::mem::take(&mut self.frame);
        self.stack.push(key);

        let unreadable = body.is_lowering_incomplete()
            || body.has_torn_conditionals()
            || body.stmts_iter().any(|(_, stmt)| matches!(stmt, Stmt::Goto(_)));
        if unreadable {
            self.update(|state| state.unknown(Value::AllSets));
        } else {
            self.walk(body, body.body_stmts_typed());
        }

        self.stack.pop();
        let frame = std::mem::replace(&mut self.frame, caller_frame);
        self.state = join(self.state.take(), frame.returned);
        let bodies = self.bodies;
        let state = self.state.as_mut()?;
        let callee_names = std::mem::replace(&mut state.names, caller_names);
        // A parameter without `Знач` is the caller's variable.
        if let Some(caller) = self.stack.last().and_then(|key| bodies.body(*key)) {
            for (param, (arg, before)) in body.params().zip(args) {
                let binding = body.binding(param);
                let after = callee_names.get(&folded(binding.name.as_str())).copied();
                if !binding.is_val
                    && after != *before
                    && matches!(caller.expr_idx(*arg), Expr::Path(_))
                {
                    self.store(caller, *arg, after);
                }
            }
        }
        frame.result.flatten()
    }

    fn walk(&mut self, body: &'a Body, stmts: &'a [StmtIdx]) {
        for &stmt in stmts {
            self.statements += 1;
            if self.state.is_none() || self.statements > STATEMENT_LIMIT {
                return;
            }
            self.statement(body, body.stmt_idx(stmt));
        }
    }

    fn statement(&mut self, body: &'a Body, stmt: &'a Stmt) {
        match stmt {
            Stmt::Expr(expr) => {
                self.eval(body, *expr);
            }
            Stmt::Assign { target, value } => {
                let value = self.eval(body, *value);
                self.store(body, *target, value);
            }
            Stmt::VarDecl { bindings } => {
                for &binding in bindings.iter() {
                    let name = folded(body.binding_idx(binding).name.as_str());
                    self.update(|state| state.set_name(name, None));
                }
            }
            Stmt::If(stmt) => {
                self.eval(body, stmt.condition);
                let mut skipped = self.state.clone();
                self.walk(body, &stmt.then_branch);
                let mut after = self.state.take();
                for (condition, branch) in stmt.elsif_branches.iter() {
                    self.state = skipped;
                    self.eval(body, *condition);
                    skipped = self.state.clone();
                    self.walk(body, branch);
                    after = join(after, self.state.take());
                }
                self.state = skipped;
                if let Some(branch) = &stmt.else_branch {
                    self.walk(body, branch);
                }
                self.state = join(after, self.state.take());
            }
            Stmt::PreprocIf(stmt) => {
                let before = self.state.take();
                let mut after = if stmt.else_branch.is_some() { None } else { before.clone() };
                let branches = std::iter::once(&stmt.then_branch)
                    .chain(stmt.elsif_branches.iter().map(|(_, _, branch)| branch))
                    .chain(stmt.else_branch.as_ref());
                for branch in branches {
                    self.state = before.clone();
                    self.walk(body, branch);
                    after = join(after, self.state.take());
                }
                self.state = after;
            }
            Stmt::While { condition, body: inner } => {
                self.repeat(body, inner, |walker| {
                    walker.eval(body, *condition);
                });
            }
            Stmt::For { var, from, to, body: inner } => {
                self.eval(body, *from);
                self.eval(body, *to);
                let name = folded(body.binding_idx(*var).name.as_str());
                self.repeat(body, inner, |walker| {
                    walker.update(|state| state.set_name(name.clone(), None));
                });
            }
            Stmt::ForEach { var, collection, body: inner } => {
                let collection = self.eval(body, *collection);
                let name = folded(body.binding_idx(*var).name.as_str());
                self.repeat(body, inner, |walker| {
                    walker.update(|state| {
                        let item = match collection {
                            Some(Value::Set(set) | Value::MaybeSet(set)) => {
                                Some(Value::Record(set))
                            }
                            // The variable denotes each set in turn.
                            Some(Value::AllSets) => {
                                state.unknown(Value::AllSets);
                                None
                            }
                            _ => None,
                        };
                        state.set_name(name.clone(), item);
                    });
                });
            }
            Stmt::Try { body: inner, except } => {
                let before = self.state.clone();
                self.walk(body, inner);
                let after = self.state.take();
                // The exception may come from any point of the block.
                self.state = join(before.clone(), after.clone()).map(|mut state| {
                    if let Some(before) = &before {
                        state.unknown_where_differ(before, &after);
                    }
                    state
                });
                self.walk(body, except);
                self.state = join(after, self.state.take());
            }
            Stmt::Return { value } => {
                if let Some(value) = value {
                    let value = self.eval(body, *value);
                    let earlier = self.frame.result;
                    if let Some(state) = &mut self.state {
                        self.frame.result = Some(match earlier {
                            Some(earlier) => state.join_values(earlier, value),
                            None => value,
                        });
                    }
                }
                self.frame.returned = join(self.frame.returned.take(), self.state.take());
            }
            Stmt::Raise { value } => {
                if let Some(value) = value {
                    self.eval(body, *value);
                }
                self.state = None;
            }
            Stmt::Break => {
                let state = self.state.take();
                if let Some(exits) = self.frame.loops.last_mut() {
                    exits.broken = join(exits.broken.take(), state);
                }
            }
            Stmt::Continue => {
                let state = self.state.take();
                if let Some(exits) = self.frame.loops.last_mut() {
                    exits.continued = join(exits.continued.take(), state);
                }
            }
            Stmt::Execute { expr } => {
                self.eval(body, *expr);
                self.update(|state| state.unknown(Value::AllSets));
            }
            Stmt::AddHandler { event, handler } | Stmt::RemoveHandler { event, handler } => {
                self.eval(body, *event);
                self.eval(body, *handler);
            }
            Stmt::Goto(_) | Stmt::Label(_) => {}
        }
    }

    /// Walks a loop; `head` is what every pass starts with, the last check included.
    fn repeat(&mut self, body: &'a Body, inner: &'a [StmtIdx], head: impl Fn(&mut Self)) {
        let was_silent = std::mem::replace(&mut self.silent, true);
        let mut at_head = self.state.clone();
        let mut settled = false;
        for _ in 0..LOOP_PASS_LIMIT {
            self.state = at_head.clone();
            head(self);
            let (_, exits) = self.pass(body, inner);
            let next = join(at_head.clone(), join(self.state.take(), exits.continued));
            settled = next == at_head;
            if settled {
                break;
            }
            at_head = next;
        }
        self.silent = was_silent;
        self.state = at_head;
        if !settled {
            self.update(|state| state.escaped(Value::AllSets));
        }
        head(self);
        let (after_head, exits) = self.pass(body, inner);
        self.state = join(after_head, exits.broken);
    }

    fn pass(&mut self, body: &'a Body, inner: &'a [StmtIdx]) -> (Flow, LoopExits) {
        let after_head = self.state.clone();
        self.frame.loops.push(LoopExits::default());
        self.walk(body, inner);
        (after_head, self.frame.loops.pop().unwrap_or_default())
    }

    fn eval(&mut self, body: &'a Body, expr: ExprIdx) -> Option<Value> {
        self.state.as_ref()?;
        match body.expr_idx(expr) {
            Expr::Missing | Expr::Literal(_) => None,
            Expr::Path(name) => self.name(body, name.as_str()),
            Expr::Field { base, field } => {
                let base = self.eval(body, *base)?;
                self.member(base, field.as_str())
            }
            Expr::Index { base, index } => {
                let base = self.eval(body, *base);
                self.eval(body, *index);
                match (base?, body.expr_idx(*index)) {
                    (Value::Set(set) | Value::MaybeSet(set), _) => Some(Value::Record(set)),
                    (base, Expr::Literal(Literal::String(name))) => self.member(base, name),
                    (Value::AllSets, _) => {
                        self.update(|state| state.escaped(Value::AllSets));
                        None
                    }
                    (Value::ThisObject | Value::Record(_), _) => None,
                }
            }
            Expr::Call { callee, args } => match body.expr_idx(*callee) {
                Expr::Path(name) => {
                    let args = self.args(body, args);
                    self.call(name.as_str(), &args)
                }
                Expr::Field { base, field } => {
                    self.method_call(body, expr, *base, field.as_str(), args)
                }
                _ => {
                    self.eval(body, *callee);
                    let args = self.args(body, args);
                    self.pass_args(&args);
                    None
                }
            },
            Expr::MethodCall { receiver, method, args } => {
                self.method_call(body, expr, *receiver, method.as_str(), args)
            }
            Expr::BinaryOp { lhs, rhs, op } => {
                self.eval(body, *lhs);
                let short = matches!(op, BinaryOp::And | BinaryOp::Or).then(|| self.state.clone());
                self.eval(body, *rhs);
                if let Some(short) = short {
                    self.state = join(short, self.state.take());
                }
                None
            }
            Expr::UnaryOp { expr, .. } => {
                self.eval(body, *expr);
                None
            }
            Expr::Ternary { condition, then_expr, else_expr } => {
                self.eval(body, *condition);
                let before = self.state.clone();
                let then_value = self.eval(body, *then_expr);
                let after_then = std::mem::replace(&mut self.state, before);
                let else_value = self.eval(body, *else_expr);
                self.state = join(after_then, self.state.take());
                self.state.as_mut()?.join_values(then_value, else_value)
            }
            Expr::New { args, .. } => {
                for (_, value) in self.args(body, args) {
                    self.escape(value);
                }
                None
            }
            Expr::Array(items) => {
                for (_, value) in self.args(body, items) {
                    self.escape(value);
                }
                None
            }
            Expr::Await { expr } => self.eval(body, *expr),
        }
    }

    fn args(&mut self, body: &'a Body, args: &[ExprIdx]) -> Vec<(ExprIdx, Option<Value>)> {
        args.iter().map(|&arg| (arg, self.eval(body, arg))).collect()
    }

    /// The arguments went to code that is not read.
    fn pass_args(&mut self, args: &[(ExprIdx, Option<Value>)]) {
        for value in args.iter().filter_map(|(_, value)| *value) {
            self.update(|state| state.changed(value));
        }
    }

    fn escape(&mut self, value: Option<Value>) {
        if let Some(value) = value {
            self.update(|state| state.escaped(value));
        }
    }

    fn name(&self, body: &Body, name: &str) -> Option<Value> {
        if let Some(value) = self.state.as_ref()?.names.get(&folded(name)) {
            return Some(*value);
        }
        let value = if is_records(name) {
            Value::AllSets
        } else if is_this_object(name) {
            Value::ThisObject
        } else {
            return None;
        };
        (!is_declared(body, name) && !self.is_module_variable(name)).then_some(value)
    }

    fn is_module_variable(&self, name: &str) -> bool {
        self.bodies.module_vars().iter().any(|var| eq_ignore_case(&var.name, name))
    }

    fn member(&self, base: Value, member: &str) -> Option<Value> {
        match base {
            Value::ThisObject if is_records(member) => Some(Value::AllSets),
            Value::AllSets => self
                .registers
                .iter()
                .position(|register| eq_ignore_case(register.name(), member))
                .map(Value::Set),
            Value::ThisObject | Value::Set(_) | Value::MaybeSet(_) if is_this_object(member) => {
                Some(base)
            }
            _ => None,
        }
    }

    fn store(&mut self, body: &'a Body, target: ExprIdx, value: Option<Value>) {
        match body.expr_idx(target) {
            Expr::Path(name) => {
                let name = name.as_str();
                if self.is_module_variable(name) && !is_declared(body, name) {
                    self.escape(value);
                } else {
                    self.update(|state| state.set_name(folded(name), value));
                }
            }
            Expr::Field { base, field } => {
                let base = self.eval(body, *base);
                self.store_member(base, Some(field.as_str()));
                self.escape(value);
            }
            Expr::Index { base, index } => {
                let base = self.eval(body, *base);
                self.eval(body, *index);
                let field = match body.expr_idx(*index) {
                    Expr::Literal(Literal::String(name)) => Some(name.as_str()),
                    _ => None,
                };
                self.store_member(base, field);
                self.escape(value);
            }
            _ => {
                self.eval(body, target);
                self.escape(value);
            }
        }
    }

    fn store_member(&mut self, base: Option<Value>, member: Option<&str>) {
        match (base, member) {
            (Some(Value::Record(set)), Some(field)) => self.field_assigned(set, field),
            (Some(Value::Set(_) | Value::MaybeSet(_)), Some(property))
                if is_one_of(property, NEUTRAL_PROPERTIES) => {}
            (
                Some(
                    value
                    @ (Value::Record(_) | Value::Set(_) | Value::MaybeSet(_) | Value::AllSets),
                ),
                _,
            ) => self.update(|state| state.changed(value)),
            // A property of the document itself is not a record.
            (Some(Value::ThisObject) | None, _) => {}
        }
    }

    /// A resource and an attribute live in the main table only; a dimension, a period or the
    /// calculation type decides the actual period.
    fn field_assigned(&mut self, set: usize, field: &str) {
        let register = &self.registers[set];
        if register.resources().iter().any(|it| eq_ignore_case(it.name(), field)) {
            self.update(|state| state.calculated(set));
        } else if !register
            .attributes()
            .iter()
            .any(|it| it.name_en().is_none() && eq_ignore_case(it.name(), field))
        {
            self.update(|state| state.changed(Value::Record(set)));
        }
    }

    /// A call without a receiver: a method of the module, of the object or of the platform.
    fn call(&mut self, name: &str, args: &[(ExprIdx, Option<Value>)]) -> Option<Value> {
        let key = MethodKey::first(name);
        let Some(body) = self.bodies.body(key) else {
            self.pass_args(args);
            if is_own_write(name) || is_eval(name) {
                self.update(|state| state.unknown(Value::AllSets));
            }
            return None;
        };
        if !self.relevant.contains(&key) && args.iter().all(|(_, value)| value.is_none()) {
            return None;
        }
        let ambiguous = self.bodies.body(MethodKey::nth(name, 1)).is_some();
        if ambiguous || self.stack.contains(&key) || self.stack.len() >= CALL_DEPTH_LIMIT {
            for (_, value) in args {
                self.escape(*value);
            }
            self.update(|state| state.unknown(Value::AllSets));
            return None;
        }
        self.run(key, body, args)
    }

    fn method_call(
        &mut self,
        body: &'a Body,
        call: ExprIdx,
        receiver: ExprIdx,
        method: &str,
        args: &'a [ExprIdx],
    ) -> Option<Value> {
        let receiver_value = self.eval(body, receiver);
        let values = self.args(body, args);
        match receiver_value {
            Some(Value::ThisObject) => return self.call(method, &values),
            Some(value @ (Value::Set(set) | Value::MaybeSet(set))) => {
                if is_one_of(method, WRITE) {
                    let key = *self.stack.last()?;
                    self.write(key, call, value, set, WriteMode::of(body, args));
                    return None;
                }
                if is_one_of(method, READ_ONLY) {
                    return None;
                }
                if is_one_of(method, GET_RECORD) {
                    return Some(Value::Record(set));
                }
                if is_one_of(method, LOAD_COLUMN) {
                    match args.get(1).map(|&field| body.expr_idx(field)) {
                        Some(Expr::Literal(Literal::String(field))) => {
                            self.field_assigned(set, field)
                        }
                        _ => self.update(|state| state.changed(value)),
                    }
                    return None;
                }
                self.pass_args(&values);
                self.update(|state| state.changed(value));
                return is_one_of(method, ADD_RECORD).then_some(Value::Record(set));
            }
            Some(Value::AllSets) => {
                self.pass_args(&values);
                self.update(|state| {
                    state.unknown(Value::AllSets);
                    // Such as `Найти`, whose result is one of the sets.
                    if !is_one_of(method, WRITE) {
                        state.escaped(Value::AllSets);
                    }
                });
            }
            Some(record @ Value::Record(_)) => {
                self.pass_args(&values);
                self.update(|state| state.changed(record));
            }
            None => {
                if let Some(set) = self.set_behind(body, receiver) {
                    self.update(|state| state.unknown(set));
                }
                if is_one_of(method, STORING) {
                    for (_, value) in values {
                        self.escape(value);
                    }
                } else {
                    self.pass_args(&values);
                }
            }
        }
        None
    }

    /// The record set that the expression is a part of, such as its filter.
    fn set_behind(&self, body: &Body, expr: ExprIdx) -> Option<Value> {
        let Expr::Field { base, .. } = body.expr_idx(expr) else { return None };
        match self.place(body, *base) {
            Some(set @ (Value::Set(_) | Value::MaybeSet(_))) => Some(set),
            _ => self.set_behind(body, *base),
        }
    }

    /// The value of a chain of names, which nothing has to be run for.
    fn place(&self, body: &Body, expr: ExprIdx) -> Option<Value> {
        match body.expr_idx(expr) {
            Expr::Path(name) => self.name(body, name.as_str()),
            Expr::Field { base, field } => self.member(self.place(body, *base)?, field.as_str()),
            _ => None,
        }
    }

    fn write(
        &mut self,
        method: MethodKey,
        call: ExprIdx,
        value: Value,
        register: usize,
        mode: WriteMode,
    ) {
        let Some(state) = &mut self.state else { return };
        match (mode, value) {
            (WriteMode::MainTable, _) => state.written_main_table(register),
            (WriteMode::Full, Value::Set(_)) => {
                let repeats = state.repeats_the_period(register);
                state.written_in_full(register);
                self.record(method, call, register, repeats);
            }
            (WriteMode::Full, _) => {
                state.unknown(value);
                self.record(method, call, register, false);
            }
            (WriteMode::Unknown, _) => state.unknown(value),
        }
    }

    fn record(&mut self, method: MethodKey, call: ExprIdx, register: usize, repeats: bool) {
        if self.silent {
            return;
        }
        match self.writes.iter_mut().find(|write| write.method == method && write.call == call) {
            Some(write) => write.always_repeats &= repeats && write.register == register,
            None => self.writes.push(Write { method, call, register, always_repeats: repeats }),
        }
    }
}

#[derive(Clone, Copy)]
enum WriteMode {
    /// The main table and the table of the actual action period.
    Full,
    MainTable,
    /// The arguments are computed, or the set is not replaced.
    Unknown,
}

impl WriteMode {
    /// `Записать(Замещать, ТолькоЗапись, ЗаписьФактическогоПериодаДействия, ЗаписьПерерасчетов)`.
    fn of(body: &Body, args: &[ExprIdx]) -> Self {
        let flag = |position: usize, default: bool| match args
            .get(position)
            .map(|&arg| body.expr_idx(arg))
        {
            None | Some(Expr::Missing) => Some(default),
            Some(Expr::Literal(Literal::Bool(value))) => Some(*value),
            Some(_) => None,
        };
        match (flag(0, true), flag(1, false), flag(2, true)) {
            (Some(true), Some(true), _) | (Some(true), _, Some(false)) => Self::MainTable,
            (Some(true), Some(false), Some(true)) => Self::Full,
            _ => Self::Unknown,
        }
    }
}

/// Spellings in both languages.
type Names = &'static [&'static str];

const WRITE: Names = &["Записать", "Write"];
const GET_RECORD: Names = &["Получить", "Get"];
const ADD_RECORD: Names = &["Добавить", "Add", "Вставить", "Insert"];
const LOAD_COLUMN: Names = &["ЗагрузитьКолонку", "LoadColumn"];
const READ_ONLY: Names = &[
    "Количество",
    "Count",
    "Индекс",
    "IndexOf",
    "Итог",
    "Total",
    "Выбран",
    "Selected",
    "Модифицированность",
    "Modified",
    "Метаданные",
    "Metadata",
    "Выгрузить",
    "Unload",
    "ВыгрузитьКолонку",
    "UnloadColumn",
    "ВыгрузитьКолонки",
    "UnloadColumns",
    "ПолучитьДополнение",
    "GetAddition",
    "ПолучитьФактическийПериодДействия",
    "GetAdjustedEffectivePeriod",
];
/// Methods of the platform collections that keep their argument.
const STORING: Names = &["Вставить", "Insert", "Добавить", "Add", "Установить", "Set"];
/// Properties of a record set that leave its records as they are.
const NEUTRAL_PROPERTIES: Names = &["Записывать", "Write"];

fn is_one_of(name: &str, names: Names) -> bool {
    names.iter().any(|it| eq_ignore_case(it, name))
}

fn is_records(name: &str) -> bool {
    is_one_of(name, &["Движения", "RegisterRecords"])
}

fn is_this_object(name: &str) -> bool {
    is_one_of(name, &["ЭтотОбъект", "ThisObject"])
}

/// Methods of the document that write or replace its records along with it.
fn is_own_write(name: &str) -> bool {
    is_one_of(name, &["Записать", "Write", "Прочитать", "Read"])
}

fn is_eval(name: &str) -> bool {
    is_one_of(name, &["Вычислить", "Eval"])
}

fn is_this_path(body: &Body, expr: ExprIdx) -> bool {
    matches!(body.expr_idx(expr), Expr::Path(name) if is_this_object(name.as_str()))
}

fn is_declared(body: &Body, name: &str) -> bool {
    body.bindings_iter().any(|(_, binding)| eq_ignore_case(binding.name.as_str(), name))
}

fn folded(name: &str) -> String {
    fold_lower_per_char(name)
}
