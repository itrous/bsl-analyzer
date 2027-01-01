use super::*;

impl<'db> InferenceContext<'db> {
    /// The type name a `Новый(...)` names by value, trimmed once here so every
    /// consumer below sees the same spelling. A `Тип(...)` wrapper counts only
    /// when it really is the platform function: a nearer declaration takes the
    /// name over, in the Local → Module → Global-CM → Platform order the call
    /// path itself applies.
    pub(super) fn constructed_type_name<'b>(
        &mut self,
        body: &'b Body,
        arg: ExprIdx,
    ) -> Option<&'b str> {
        crate::type_literal::constructed_type_name(body, arg, |callee| {
            self.is_guard_call_shadowed(callee)
        })
    }

    /// The one member of a platform method's return union that its `Тип`
    /// argument names. Collections that create items of several kinds
    /// (`Элементы.Добавить(Имя, Тип("ГруппаФормы"), Родитель)`,
    /// `Отбор.Элементы.Добавить(Тип("ЭлементОтбораКомпоновкиДанных"))`, …)
    /// document the result as the union of every kind they can create, while
    /// the call creates exactly the kind it was asked for. Keeping the union
    /// makes the result unusable as an argument whose slot admits only some of
    /// the kinds — a group created to be a `Родитель` is rejected because a
    /// field could not be one.
    ///
    /// Only a literal `Тип("X")` decides, and only when X is one of the
    /// documented kinds: the platform rejects any other type at runtime, so a
    /// name outside the union is a different defect, not a reason to trust it.
    /// Only platform signatures reach this: a user method is bound before the
    /// platform lookup, and its documented `Тип` parameter would promise
    /// nothing about the result anyway.
    fn return_selected_by_type_argument(
        &mut self,
        body: &Body,
        signature: &crate::call_resolution::CallSignature,
        args: &[ExprIdx],
    ) -> Option<TypeId> {
        let TypeKind::Union(members) = self.db.lookup_type(signature.return_ty) else {
            return None;
        };
        let type_param = self.db.type_descriptor();
        let admits_type_param = |ty: TypeId| {
            ty == type_param
                || matches!(self.db.lookup_type(ty), TypeKind::Union(arms) if arms.contains(&type_param))
        };
        let position = signature.params.iter().position(|param| admits_type_param(param.ty))?;
        let named = self.literal_type_argument(body, *args.get(position)?)?;
        members
            .iter()
            .any(|member| crate::subtype::is_assignable(self.db, named, *member))
            .then_some(named)
    }

    /// [`Self::return_selected_by_type_argument`] applied to every signature,
    /// so overload selection and the call's recorded binding agree on it.
    pub(super) fn select_returns_by_type_argument(
        &mut self,
        candidates: &mut crate::call_resolution::CallCandidateSet,
        args: &[ExprIdx],
    ) {
        let body = Arc::clone(&self.body);
        for signature in candidates.signatures_mut() {
            if let Some(selected) = self.return_selected_by_type_argument(&body, signature, args) {
                signature.return_ty = selected;
            }
        }
    }

    /// The type a literal `Тип("X")` argument names, when `Тип` is the platform
    /// function and X lowers to a known type.
    fn literal_type_argument(&mut self, body: &Body, arg: ExprIdx) -> Option<TypeId> {
        let (callee, text) = crate::type_literal::type_ctor_literal(body, arg)?;
        if self.is_guard_call_shadowed(callee) {
            return None;
        }
        let named = crate::lower::type_string::lower_constructed_type_name_typeid(self.db, text);
        (named != self.db.unknown()).then_some(named)
    }

    /// The result of `Соответствие.Получить("ключ")` when the body's own construction proves the
    /// key's value types (see [`crate::map_keys`]), or else when the receiver's type carries the
    /// key from documentation. `None` keeps the platform signature.
    pub(super) fn map_key_answer(
        &mut self,
        call_expr: ExprId,
        base_id: ExprId,
        receiver_ty: TypeId,
        method_name: &Name,
        args: &[ExprId],
    ) -> Option<TypeId> {
        if !self.db.map_key_types_enabled()
            || !crate::method_lookup::is_platform_name(method_name, "Получить", "Get")
        {
            return None;
        }
        let [key] = args else { return None };
        let Expr::Literal(Literal::String(key)) = self.body.expr(*key) else { return None };
        let TypeKind::Map(facet) = self.db.lookup_type(receiver_ty) else { return None };
        let facts = self.map_key_facts.as_ref()?;
        if let Some(answer) = facts.answer(call_expr) {
            return Some(crate::map_keys::answer_type(self.db, answer));
        }

        let entries = facet.entries.clone()?;
        // The same folding that merged the documented items, so a lookup lands on the key the
        // merge built.
        let key = key.fold_lower();
        if !self.documented_map_receiver_is_intact(base_id) {
            return None;
        }
        let field = entries.fields.iter().find(|field| field.name.fold_lower() == key)?;
        if matches!(self.db.lookup_type(field.ty), TypeKind::Unknown) {
            return None;
        }
        // A documented key is not proven present.
        Some(self.db.union(vec![field.ty, self.db.undefined()]))
    }

    /// Whether the receiver still holds the map its documented type describes: a call result, or a
    /// name the body neither mutates, lets escape, nor reassigns. A local must have taken its value
    /// from a call: one copied from another name shares that name's map, and a mutation through
    /// the other name would be invisible here.
    fn documented_map_receiver_is_intact(&mut self, base_id: ExprId) -> bool {
        let name = match self.body.expr(base_id) {
            Expr::Call { .. } | Expr::MethodCall { .. } => return true,
            Expr::Path(name) => name.clone(),
            _ => return false,
        };
        let Some(facts) = self.map_key_facts.as_ref() else { return false };
        let stats = facts.name_stats(&name);
        if facts.opaque() || stats.touched || stats.written {
            return false;
        }
        let folded = name.as_str().fold_lower();
        let is_param = self
            .body
            .params()
            .any(|binding| self.body.binding(binding).name.as_str().fold_lower() == folded);
        if is_param {
            stats.assignments == 0
        } else {
            stats.assignments <= 1 && !stats.aliased && !self.owned_outside_body(&name)
        }
    }

    /// The result of the managed form's own `РеквизитФормыВЗначение(Имя[, Тип])`:
    /// the platform documents it as `Произвольный`, while the value is fixed by the
    /// call — by a literal `Тип` argument when one is given, otherwise by the
    /// declared type of the attribute the literal name points at.
    ///
    /// A second argument that is not a recognisable literal decides the type at
    /// run time, so it leaves the result unknown rather than falling back to the
    /// attribute: the two may legitimately differ.
    pub(super) fn form_attribute_to_value_return(
        &mut self,
        name: &hir_def::Name,
        args: &[ExprId],
    ) -> Option<TypeId> {
        let method = bsl_platform::PlatformData::instance()
            .get_method(crate::form_self::FORM_TYPE_NAME, name.as_str())?;
        if method.english_name != "FormAttributeToValue" {
            return None;
        }
        let resolver = self.get_resolver();
        if !crate::this_object::is_managed_form_module(self.db, &resolver) {
            return None;
        }
        let body = Arc::clone(&self.body);
        if let Some(type_arg) = args.get(1) {
            if !matches!(body.expr(*type_arg), Expr::Missing) {
                return self.literal_type_argument(&body, type_arg.to_idx());
            }
        }
        let attribute = crate::type_literal::bare_string_literal(&body, args.first()?.to_idx())?;
        crate::form_attr::resolve_form_attribute_value(self.db, &resolver, attribute)
    }

    pub(super) fn proven_platform_global_calls(&mut self) -> FxHashSet<ExprId> {
        self.global_export_map();
        if self.in_dead_branch
            || self.in_dead_mode
            || !self.db.workspace_load_complete()
            || self.global_surface_incomplete
            || self.implicit_self_surface_blocks_global_call_proof()
        {
            return FxHashSet::default();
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
                    && !self.is_call_name_shadowed(&name)
                    && !self.bare_receiver_shadows_global_call(&name, argument_count))
                .then_some(callee)
            })
            .collect()
    }

    pub(super) fn proven_call_effects(&mut self) -> FxHashMap<ExprId, CallEffect> {
        let globals = self.proven_platform_global_calls();
        let mut walk = PathWalk {
            inferred_leaves: true,
            weigh_possible_writes: true,
            require_known_on_every_path: true,
            call_bindings: self
                .call_arg_bindings
                .iter()
                .enumerate()
                .map(|(index, binding)| (binding.call_expr, index))
                .collect(),
            ..PathWalk::default()
        };
        let platform = bsl_platform::PlatformData::instance();
        self.body
            .exprs_iter()
            .filter_map(|(call, expression)| {
                if self.body.is_recovered(call) {
                    return None;
                }
                let effect = match expression {
                    Expr::Call { callee, args } => {
                        let callee = ExprId::from_idx(*callee);
                        if self.body.is_recovered(callee) {
                            return None;
                        }
                        match self.body.expr(callee) {
                            Expr::Field { .. } => self.proven_method_effect(call, &mut walk),
                            Expr::Path(_) if globals.contains(&callee) => {
                                let signature = self.bound_call_signature(callee, &walk)?;
                                let CandidateId::Builtin {
                                    callable: BuiltinCallableId::PlatformGlobal(id),
                                    ..
                                } = signature.id
                                else {
                                    return None;
                                };
                                proven_signature_effect(
                                    CallValueEffectTarget::GlobalFunction(id),
                                    signature,
                                    args.len(),
                                )
                            }
                            _ => return None,
                        }
                    }
                    Expr::MethodCall { .. } => self.proven_method_effect(call, &mut walk),
                    Expr::New { type_name: Some(name), args } => {
                        let ty = self.expr_types.get(&call).copied()?;
                        let owner = crate::method_lookup::platform_type_key_id(self.db, ty)?;
                        let named = platform.get_type(name.as_str())?;
                        if platform.is_ambiguous_type_name(name.as_str())
                            || platform.get_type(&owner)? != named
                        {
                            return None;
                        }
                        let signature = self.bound_call_signature(call, &walk)?;
                        let CandidateId::Platform { method_id, .. } = signature.id else {
                            return None;
                        };
                        proven_signature_effect(
                            CallValueEffectTarget::Constructor(method_id),
                            signature,
                            args.len(),
                        )
                    }
                    _ => None,
                }?;
                Some((call, effect))
            })
            .collect()
    }

    fn bound_call_signature(&self, callee: ExprId, walk: &PathWalk) -> Option<&CallSignature> {
        let index = *walk.call_bindings.get(&callee)?;
        selected_signature(&self.call_arg_bindings[index].candidate)
    }

    fn proven_method_effect(&self, call: ExprId, walk: &mut PathWalk) -> Option<CallEffect> {
        if self.body.is_recovered(call) {
            return None;
        }
        match self.body.expr(call) {
            Expr::Call { callee, args } => {
                let callee = ExprId::from_idx(*callee);
                let Expr::Field { base, field } = self.body.expr(callee) else { return None };
                if self.body.is_recovered(callee) {
                    return None;
                }
                let signature = self.bound_call_signature(callee, walk)?;
                let target = self.method_effect_target(*base, field, walk)?;
                proven_signature_effect(target, signature, args.len())
            }
            Expr::MethodCall { receiver, method, args } => {
                let target = self.method_effect_target(*receiver, method, walk)?;
                let ty = self.expr_types.get(&ExprId::from_idx(*receiver)).copied()?;
                let info = crate::method_lookup::lookup_method(self.db, ty, method)?;
                let arg_types = args
                    .iter()
                    .map(|arg| {
                        self.expr_types
                            .get(&ExprId::from_idx(*arg))
                            .copied()
                            .unwrap_or_else(|| self.db.unknown())
                    })
                    .collect::<Vec<_>>();
                let binding =
                    crate::call_binding::resolve_binding(self.db, info.candidates, &arg_types);
                let signature = selected_signature(&binding.semantic)?;
                proven_signature_effect(target, signature, args.len())
            }
            _ => None,
        }
    }

    pub(super) fn method_preserves_argument(
        &self,
        def: &dataflow::reaching_defs::Definition,
        defs: &dataflow::reaching_defs::ReachingDefsResult,
        walk: &mut PathWalk,
    ) -> bool {
        use dataflow::reaching_defs::{DefSite, WriteEventKind};

        let DefSite::MayWrite(id) = def.def_site else { return false };
        let Some(WriteEventKind::Argument { call, position, .. }) =
            defs.write(id).map(|write| write.kind)
        else {
            return false;
        };
        self.proven_method_effect(call, walk)
            .is_some_and(|effect| effect.preserved_arguments.contains(&(position as usize)))
    }

    fn method_effect_target(
        &self,
        receiver: ExprIdx,
        method: &Name,
        walk: &mut PathWalk,
    ) -> Option<CallValueEffectTarget> {
        let receiver = ExprId::from_idx(receiver);
        let ty = self.expr_types.get(&receiver).copied()?;
        let owner = crate::method_lookup::platform_type_key_id(self.db, ty)?;
        let platform = bsl_platform::PlatformData::instance();
        let target =
            CallValueEffectTarget::Method(platform.get_method(&owner, method.as_str())?.id);
        if platform.call_value_effects(target).is_empty()
            || platform.is_ambiguous_type_name(&owner)
            || hir_def::body::events::has_unresolved_jump(&self.body)
        {
            return None;
        }
        if walk.own_defs.is_none() {
            walk.own_defs = Some(self.flow.executable_reaching_defs(self.db)?);
        }
        match self.types_on_every_path(receiver, walk)?.as_slice() {
            [proved] if *proved == ty => Some(target),
            _ => None,
        }
    }

    pub(super) fn any_call_name_shadowed(&mut self, names: &[Name]) -> bool {
        names.iter().any(|name| self.is_guard_call_shadowed(name))
    }

    /// Whether an unread owner or form surface prevents ruling out an implicit-receiver shadow
    /// on this module, while preserving positive platform-call narrowing in config-less buffers
    /// whose `ModuleType` is `Unknown`.
    pub(super) fn implicit_self_surface_partly_unknown(&self) -> bool {
        match self.implicit_self_surface() {
            ImplicitSelfSurface::OrdinaryForm { owner, .. } => {
                self.get_resolver().object_module_has_unread_body(self.db, owner.0, &owner.1)
            }
            ImplicitSelfSurface::OrdinaryFormRead { .. } => true,
            ImplicitSelfSurface::Unreadable => self.get_resolver().module_id().is_some_and(|id| {
                self.db.module_metadata(id).module_type != bsl_metadata::ModuleType::Unknown
            }),
            _ => false,
        }
    }

    /// Whether `call` may mutate module-level `Перем` state: constructors and unshadowed pure
    /// guard built-ins (`ТипЗнч`, `Тип`, `ЗначениеЗаполнено`) cannot.
    pub(super) fn call_may_mutate_module_state(&mut self, call: ExprId) -> bool {
        match self.body.expr(call) {
            Expr::New { .. } => false,
            Expr::Call { callee, .. } => {
                let callee_name = match self.body.expr_idx(*callee) {
                    Expr::Path(name) if crate::narrow::is_guard_builtin_name(name) => {
                        Some(name.clone())
                    }
                    _ => None,
                };
                match callee_name {
                    Some(name) => self.is_guard_call_shadowed(&name),
                    None => true,
                }
            }
            _ => true,
        }
    }
}
