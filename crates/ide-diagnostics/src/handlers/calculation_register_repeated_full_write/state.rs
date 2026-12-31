use rustc_hash::FxHashMap;

/// What a name or an expression of the module denotes; anything else is not tracked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Value {
    ThisObject,
    /// `Движения`.
    AllSets,
    /// The record set of the register with this index.
    Set(usize),
    /// The same record set on some of the paths only.
    MaybeSet(usize),
    /// A record of that set.
    Record(usize),
}

/// What happened to one record set on the way here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Facts {
    /// Both tables were written, on every path.
    written: bool,
    /// A resource was assigned since then, on some path.
    calculated: bool,
    /// Something else could have changed since then, on some path.
    changed: bool,
    /// The set is reachable through something that is not followed, on some path.
    escaped: bool,
}

/// The record sets and the local names that denote them, at one point of the module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct State {
    sets: Vec<Facts>,
    pub(super) names: FxHashMap<String, Value>,
}

/// `None` is a point no path reaches.
pub(super) type Flow = Option<State>;

impl State {
    pub(super) fn new(sets: usize) -> Self {
        Self { sets: vec![Facts::default(); sets], names: FxHashMap::default() }
    }

    /// Whether writing both tables of the set again only repeats the actual period.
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

    /// The value was handed to code that is not read: it may have changed the records.
    pub(super) fn changed(&mut self, value: Value) {
        self.each(value, |facts| facts.changed = true);
    }

    /// Nothing is known about the records any more, until the next full write.
    pub(super) fn unknown(&mut self, value: Value) {
        self.each(value, |facts| {
            facts.written = false;
            facts.changed = true;
        });
    }

    /// The value was stored where it is not followed.
    pub(super) fn escaped(&mut self, value: Value) {
        self.each(value, |facts| facts.escaped = true);
    }

    fn each(&mut self, value: Value, change: impl Fn(&mut Facts)) {
        match value {
            Value::ThisObject | Value::AllSets => self.sets.iter_mut().for_each(change),
            Value::Set(set) | Value::MaybeSet(set) | Value::Record(set) => {
                change(&mut self.sets[set])
            }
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

    /// The value of an expression that is `left` on one path and `right` on another.
    pub(super) fn join_values(
        &mut self,
        left: Option<Value>,
        right: Option<Value>,
    ) -> Option<Value> {
        use Value::{MaybeSet, Record, Set};
        match (left, right) {
            (left, right) if left == right => left,
            (Some(Set(a) | MaybeSet(a)), Some(Set(b) | MaybeSet(b))) if a == b => Some(MaybeSet(a)),
            (Some(Set(set) | MaybeSet(set)), None) | (None, Some(Set(set) | MaybeSet(set))) => {
                Some(MaybeSet(set))
            }
            (Some(Record(set)), None) | (None, Some(Record(set))) => Some(Record(set)),
            (left, right) => {
                for value in [left, right].into_iter().flatten() {
                    self.escaped(value);
                }
                None
            }
        }
    }

    /// Forgets every set that a block took from `before` to another state in `after`.
    pub(super) fn unknown_where_differ(&mut self, before: &State, after: &Flow) {
        for set in 0..self.sets.len() {
            if after.as_ref().is_none_or(|after| after.sets[set] != before.sets[set]) {
                self.unknown(Value::Set(set));
            }
        }
    }

    fn join(mut self, other: Self) -> Self {
        for (facts, other) in self.sets.iter_mut().zip(&other.sets) {
            facts.written &= other.written;
            facts.calculated |= other.calculated;
            facts.changed |= other.changed;
            facts.escaped |= other.escaped;
        }
        let names = std::mem::take(&mut self.names);
        let mut other_names = other.names;
        let mut joined = FxHashMap::default();
        for (name, value) in names {
            let other = other_names.remove(&name);
            if let Some(value) = self.join_values(Some(value), other) {
                joined.insert(name, value);
            }
        }
        for (name, value) in other_names {
            if let Some(value) = self.join_values(None, Some(value)) {
                joined.insert(name, value);
            }
        }
        self.names = joined;
        self
    }
}

pub(super) fn join(left: Flow, right: Flow) -> Flow {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.join(right)),
        (left, right) => left.or(right),
    }
}
