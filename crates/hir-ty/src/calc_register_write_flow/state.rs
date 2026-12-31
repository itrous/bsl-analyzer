use hir_def::body::Body;
use hir_def::hir::{Expr, ExprIdx, Literal, Stmt};
use hir_def::{BindingId, MethodKey};
use rustc_hash::FxHashMap;
use stdx::case::{eq_ignore_case, fold_lower_per_char};

use crate::query_text_dataflow_state::{FlowDomain, FlowState};

/// What a name or expression of the module denotes; absent means untracked (`Unbound`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Value {
    ThisObject,
    /// `Движения` / `RegisterRecords`.
    AllSets,
    /// The record set of the register at this index.
    Set(usize),
    /// That record set on some paths only.
    MaybeSet(usize),
    /// A record of that set.
    Record(usize),
    /// Top: conflicting values joined across paths (already marked escaped).
    Conflict,
}

/// What happened to one record set on paths reaching the current program point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct Facts {
    /// Both tables were written, on every path (`true < false`, join is `&=`).
    pub(super) written: bool,
    /// A resource was assigned since the last write, on some path (join is `|=`).
    pub(super) calculated: bool,
    /// Something other than a resource/attribute may have changed since the last full write.
    pub(super) changed: bool,
    /// The set escaped to untracked storage or external code on some path (sticky).
    pub(super) escaped: bool,
}

impl Facts {
    pub(super) fn join_in_place(&mut self, other: &Self) {
        self.written &= other.written;
        self.calculated |= other.calculated;
        self.changed |= other.changed;
        self.escaped |= other.escaped;
    }

    /// Joins only safety-weakening facts (`written`, `changed`, `escaped`) without promoting
    /// `calculated`, so an exception path never inherits a resource calculation that may not
    /// have executed before the failure.
    pub(super) fn join_safety_in_place(&mut self, other: &Self) {
        self.written &= other.written;
        self.changed |= other.changed;
        self.escaped |= other.escaped;
    }
}

/// Exception-path effects accumulated in the current method's frame: safety-weakening record-set
/// facts plus any variable bindings written before a failure (including callee by-ref parameters).
#[derive(Debug, Clone, Default)]
pub(super) struct ExcSummary {
    pub(super) sets: Option<Vec<Facts>>,
    pub(super) names: FxHashMap<String, Option<Value>>,
}

impl ExcSummary {
    pub(super) fn join_safety_sets(&mut self, other: &[Facts]) {
        match &mut self.sets {
            Some(existing) => {
                for (dst, src) in existing.iter_mut().zip(other) {
                    dst.join_safety_in_place(src);
                }
            }
            None => {
                self.sets = Some(
                    other
                        .iter()
                        .map(|f| Facts {
                            written: f.written,
                            calculated: false,
                            changed: f.changed,
                            escaped: f.escaped,
                        })
                        .collect(),
                );
            }
        }
    }

    pub(super) fn escape_value(&mut self, value: Value, set_count: usize) {
        let sets = self
            .sets
            .get_or_insert_with(|| vec![Facts { written: true, ..Facts::default() }; set_count]);
        match value {
            Value::ThisObject | Value::AllSets => {
                for f in sets.iter_mut() {
                    f.escaped = true;
                }
            }
            Value::Set(set) | Value::MaybeSet(set) | Value::Record(set) => {
                if let Some(f) = sets.get_mut(set) {
                    f.escaped = true;
                }
            }
            Value::Conflict => {}
        }
    }

    pub(super) fn join_name(&mut self, name: String, value: Option<Value>, set_count: usize) {
        let Some(&left) = self.names.get(&name) else {
            self.names.insert(name, value);
            return;
        };
        let (joined, escaped) = join_value_pair(left, value);
        for v in escaped.into_iter().flatten() {
            self.escape_value(v, set_count);
        }
        self.names.insert(name, joined);
    }
}

fn join_value_pair(
    left: Option<Value>,
    right: Option<Value>,
) -> (Option<Value>, [Option<Value>; 2]) {
    use Value::{Conflict, MaybeSet, Record, Set};
    match (left, right) {
        (a, b) if a == b => (a, [None, None]),
        (Some(Conflict), other) | (other, Some(Conflict)) => (Some(Conflict), [other, None]),
        (Some(Set(a) | MaybeSet(a)), Some(Set(b) | MaybeSet(b))) if a == b => {
            (Some(MaybeSet(a)), [None, None])
        }
        (Some(Set(set) | MaybeSet(set)), None) | (None, Some(Set(set) | MaybeSet(set))) => {
            (Some(MaybeSet(set)), [None, None])
        }
        (Some(Record(set)), None) | (None, Some(Record(set))) => (Some(Record(set)), [None, None]),
        (left, right) => (Some(Conflict), [left, right]),
    }
}

/// Record-set facts and tracked local bindings at one point in a method.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct State {
    pub(super) sets: Vec<Facts>,
    pub(super) names: FxHashMap<String, Value>,
    /// Evaluated collection values of `Для Каждого` loops, populated at `LoopEntry`.
    pub(super) loop_collections: FxHashMap<BindingId, Value>,
    /// Joined return value at normal method exit.
    pub(super) return_value: Option<Value>,
}

impl State {
    pub(super) fn new(sets: usize) -> Self {
        Self {
            sets: vec![Facts::default(); sets],
            names: FxHashMap::default(),
            loop_collections: FxHashMap::default(),
            return_value: None,
        }
    }

    pub(super) fn join_sets(&mut self, other: &[Facts]) {
        for (dst, src) in self.sets.iter_mut().zip(other) {
            dst.join_in_place(src);
        }
    }

    pub(super) fn join_safety_sets(&mut self, other: &[Facts]) {
        for (dst, src) in self.sets.iter_mut().zip(other) {
            dst.join_safety_in_place(src);
        }
    }

    pub(super) fn join_names_from(&mut self, other: &FxHashMap<String, Value>) {
        let mut names = std::mem::take(&mut self.names);
        self.join_map(&mut names, other);
        self.names = names;
    }

    pub(super) fn join_exc_summary(&mut self, summary: &ExcSummary) {
        if let Some(sets) = &summary.sets {
            self.join_safety_sets(sets);
        }
        for (name, &val) in &summary.names {
            let left = self.names.get(name).copied();
            match self.join_values(left, val) {
                Some(joined) => {
                    self.names.insert(name.clone(), joined);
                }
                None => {
                    self.names.remove(name);
                }
            }
        }
    }

    pub(super) fn repeats_the_period(&self, set: usize) -> bool {
        let facts = self.sets[set];
        facts.written && facts.calculated && !facts.changed && !facts.escaped
    }

    pub(super) fn written_in_full(&mut self, set: usize) {
        self.sets[set] =
            Facts { written: true, escaped: self.sets[set].escaped, ..Facts::default() };
    }

    pub(super) fn written_main_table(&mut self, set: usize) {
        self.sets[set].calculated = false;
    }

    pub(super) fn calculated(&mut self, set: usize) {
        self.sets[set].calculated = true;
    }

    pub(super) fn changed(&mut self, value: Value) {
        self.each(value, |facts| facts.changed = true);
    }

    pub(super) fn unknown(&mut self, value: Value) {
        self.each(value, |facts| {
            facts.written = false;
            facts.changed = true;
        });
    }

    pub(super) fn escaped(&mut self, value: Value) {
        self.each(value, |facts| facts.escaped = true);
    }

    fn each(&mut self, value: Value, change: impl Fn(&mut Facts)) {
        match value {
            Value::ThisObject | Value::AllSets => self.sets.iter_mut().for_each(change),
            Value::Set(set) | Value::MaybeSet(set) | Value::Record(set) => {
                change(&mut self.sets[set])
            }
            Value::Conflict => {}
        }
    }

    pub(super) fn set_name(&mut self, name: String, value: Option<Value>) {
        match value {
            Some(value) => {
                self.names.insert(name, value);
            }
            None => {
                self.names.remove(&name);
            }
        }
    }

    pub(super) fn join_values(
        &mut self,
        left: Option<Value>,
        right: Option<Value>,
    ) -> Option<Value> {
        let (joined, escaped) = join_value_pair(left, right);
        for value in escaped.into_iter().flatten() {
            self.escaped(value);
        }
        joined
    }

    fn join_map<K: Eq + std::hash::Hash + Clone>(
        &mut self,
        target: &mut FxHashMap<K, Value>,
        other: &FxHashMap<K, Value>,
    ) {
        let mut keys: Vec<K> = target.keys().cloned().collect();
        for key in other.keys() {
            if !target.contains_key(key) {
                keys.push(key.clone());
            }
        }
        for key in keys {
            let left = target.get(&key).copied();
            let right = other.get(&key).copied();
            match self.join_values(left, right) {
                Some(joined) => {
                    target.insert(key, joined);
                }
                None => {
                    target.remove(&key);
                }
            }
        }
    }
}

impl FlowDomain for State {
    fn join_in_place(&mut self, other: &Self) {
        self.join_sets(&other.sets);

        let mut names = std::mem::take(&mut self.names);
        self.join_map(&mut names, &other.names);
        self.names = names;

        let mut loop_collections = std::mem::take(&mut self.loop_collections);
        self.join_map(&mut loop_collections, &other.loop_collections);
        self.loop_collections = loop_collections;

        self.return_value = self.join_values(self.return_value, other.return_value);
    }

    fn work_weight(&self) -> usize {
        self.sets
            .len()
            .saturating_add(self.names.len())
            .saturating_add(self.loop_collections.len())
            .max(1)
    }
}

pub(super) type RecordFlowState = FlowState<State>;

#[derive(Debug, Clone, Copy)]
pub(super) struct EvalOut {
    pub(super) value: Option<Value>,
    pub(super) const_bool: Option<bool>,
}

impl EvalOut {
    pub(super) const NONE: Self = Self { value: None, const_bool: None };

    pub(super) fn value(value: Option<Value>) -> Self {
        Self { value, const_bool: None }
    }
}

pub(super) struct WriteRecord {
    pub(super) method: MethodKey,
    pub(super) call: ExprIdx,
    pub(super) register: Option<usize>,
    pub(super) always_repeats: bool,
}

#[derive(Default)]
pub(super) struct Observations {
    pub(super) writes: Vec<WriteRecord>,
}

impl Observations {
    pub(super) fn record(
        &mut self,
        method: MethodKey,
        call: ExprIdx,
        register: Option<usize>,
        repeats: bool,
    ) {
        let valid = repeats && register.is_some();
        match self.writes.iter_mut().find(|w| w.method == method && w.call == call) {
            Some(existing) => {
                existing.always_repeats &= valid && existing.register == register;
            }
            None => {
                self.writes.push(WriteRecord { method, call, register, always_repeats: valid });
            }
        }
    }
}

/// Arguments handed to external or unanalyzed code may both mutate the records and store a
/// reference to the set for later use.
pub(super) fn pass_args_external(args: &[(ExprIdx, Option<Value>)], state: &mut State) {
    for value in args.iter().filter_map(|(_, value)| *value) {
        state.changed(value);
        state.escaped(value);
    }
}

#[derive(Clone, Copy)]
pub(super) enum WriteMode {
    /// Both the main table and the actual action period table are written.
    Full {
        /// `false` when the 4th parameter (`ЗаписьПерерасчетов`) is non-constant or explicitly
        /// requests recalculation writes, where replacing with `Записать(, Истина)` would drop it.
        recommend_write_only: bool,
    },
    MainTable,
    /// Arguments are computed, replace is false, or extra arguments are present.
    Unknown,
}

impl WriteMode {
    /// `Записать(Замещать, ТолькоЗапись, ЗаписьФактическогоПериодаДействия, ЗаписьПерерасчетов)`.
    pub(super) fn of(body: &Body, args: &[ExprIdx]) -> Self {
        if args.len() > 4 {
            return Self::Unknown;
        }
        let flag = |position: usize, default: bool| match args
            .get(position)
            .map(|&arg| body.expr_idx(arg))
        {
            None | Some(Expr::Missing) => Some(default),
            Some(Expr::Literal(Literal::Bool(value))) => Some(*value),
            Some(_) => None,
        };
        let recommend_write_only = matches!(
            args.get(3).map(|&arg| body.expr_idx(arg)),
            None | Some(Expr::Missing | Expr::Literal(Literal::Bool(false)))
        );
        match (flag(0, true), flag(1, false), flag(2, true)) {
            (Some(true), Some(true), _) | (Some(true), _, Some(false)) => Self::MainTable,
            (Some(true), Some(false), Some(true)) => Self::Full { recommend_write_only },
            _ => Self::Unknown,
        }
    }
}

pub(super) type Names = &'static [&'static str];

pub(super) const WRITE: Names = &["Записать", "Write"];
pub(super) const GET_RECORD: Names = &["Получить", "Get"];
pub(super) const ADD_RECORD: Names = &["Добавить", "Add", "Вставить", "Insert"];
pub(super) const LOAD_COLUMN: Names = &["ЗагрузитьКолонку", "LoadColumn"];
pub(super) const READ_ONLY: Names = &[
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
pub(super) const NEUTRAL_PROPERTIES: Names = &["Записывать", "Write"];

pub(super) fn is_one_of(name: &str, names: Names) -> bool {
    names.iter().any(|it| eq_ignore_case(it, name))
}

pub(super) fn is_records(name: &str) -> bool {
    is_one_of(name, &["Движения", "RegisterRecords"])
}

pub(super) fn is_this_object(name: &str) -> bool {
    is_one_of(name, &["ЭтотОбъект", "ThisObject"])
}

pub(super) fn is_own_write(name: &str) -> bool {
    is_one_of(name, &["Записать", "Write", "Прочитать", "Read"])
}

pub(super) fn is_eval(name: &str) -> bool {
    is_one_of(name, &["Вычислить", "Eval"])
}

/// True when `name` is explicitly declared as a method parameter or local `Перем` (not merely
/// referenced as a `For`/`ForEach` loop variable, which still binds to a module variable in 1C).
pub(super) fn is_declared(body: &Body, name: &str) -> bool {
    if body.params().any(|param| eq_ignore_case(body.binding(param).name.as_str(), name)) {
        return true;
    }
    body.stmts_iter().any(|(_, stmt)| match stmt {
        Stmt::VarDecl { bindings } => {
            bindings.iter().any(|&b| eq_ignore_case(body.binding_idx(b).name.as_str(), name))
        }
        _ => false,
    })
}

pub(super) fn folded(name: &str) -> String {
    fold_lower_per_char(name)
}
