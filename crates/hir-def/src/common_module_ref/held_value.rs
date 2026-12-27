//! What one variable holds in each compilation environment while a body is walked.

use intern::NormName;

use super::EnvScope;
use crate::name::Name;

/// For one variable, the pairwise-disjoint `EnvScope` slices where it definitely holds
/// each common module or `Неопределено`. Any environment not covered here is unbound (unknown).
///
/// `Неопределено` has no methods, so it can never be the receiver of a call: unlike an unknown
/// value, it does not contradict a module at a join.
#[derive(Clone, Default)]
pub(super) struct VarEnvBinding {
    modules: Vec<(NormName, Name, EnvScope)>,
    undefined: EnvScope,
}

/// Value a variable definitely holds in one environment.
#[derive(Clone, Copy)]
pub(super) enum HeldValue<'a> {
    Undefined,
    Module(NormName, &'a Name),
}

impl VarEnvBinding {
    pub(super) fn is_empty(&self) -> bool {
        self.modules.is_empty() && self.undefined.is_dead()
    }

    pub(super) fn kill(&mut self, env: EnvScope) {
        self.undefined = self.undefined.without(env);
        self.modules.retain_mut(|(_, _, e)| {
            *e = e.without(env);
            !e.is_dead()
        });
    }

    pub(super) fn narrow(&mut self, env: EnvScope) {
        self.undefined = self.undefined.intersect(env);
        self.modules.retain_mut(|(_, _, e)| {
            *e = e.intersect(env);
            !e.is_dead()
        });
    }

    pub(super) fn set(&mut self, env: EnvScope, module: Name) {
        if env.is_dead() {
            return;
        }
        let key = NormName::intern(module.as_str());
        self.kill(env);
        if let Some((_, _, existing)) = self.modules.iter_mut().find(|(k, _, _)| *k == key) {
            *existing = existing.union(env);
        } else {
            self.modules.push((key, module, env));
        }
    }

    pub(super) fn set_undefined(&mut self, env: EnvScope) {
        self.kill(env);
        self.undefined = self.undefined.union(env);
    }

    pub(super) fn held_in(&self, bit_env: EnvScope) -> Option<HeldValue<'_>> {
        if self.undefined.may_overlap(bit_env) {
            return Some(HeldValue::Undefined);
        }
        self.modules
            .iter()
            .find(|(_, _, e)| e.may_overlap(bit_env))
            .map(|(key, name, _)| HeldValue::Module(*key, name))
    }

    pub(super) fn resolve(&self, use_env: EnvScope) -> Option<&Name> {
        let use_env = use_env.without(self.undefined);
        if use_env.is_dead() {
            return None;
        }
        self.modules.iter().find(|(_, _, env)| use_env.without(*env).is_dead()).map(|(_, n, _)| n)
    }
}
