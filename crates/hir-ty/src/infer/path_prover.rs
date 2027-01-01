use super::*;

impl<'db> InferenceContext<'db> {
    /// True when `receiver_expr` holds a metadata description with a closed member list on
    /// every path reaching it, and none of those descriptions has `field`.
    ///
    /// The walk types a local by its textually latest write, which at a merge (`Если`,
    /// a loop back-edge) is one path's type only, and a chain or a loop element read through
    /// such a local inherits that one path. A receiver whose types cannot all be vouched for
    /// leaves the member possibly present.
    pub(super) fn description_miss_holds_on_every_path(
        &self,
        receiver_expr: ExprId,
        field: &hir_def::Name,
    ) -> bool {
        self.miss_holds_on_every_path(receiver_expr, |ty| {
            crate::field_lookup::is_closed_metadata_description(self.db, ty)
                && self.lacks_field(ty, field)
        })
    }

    /// True when `receiver_expr` holds, on every path reaching it, the attribute collection
    /// of a declared object lacking `field`. The walk types a local by its textually latest
    /// write, so another path may hold the collection of an object that owns the name.
    pub(super) fn attribute_miss_holds_on_every_path(
        &self,
        receiver_expr: ExprId,
        field: &hir_def::Name,
    ) -> bool {
        let obj_resolver =
            crate::object_resolver::DbObjectResolver::new(self.db, self.context_file_id);
        self.miss_holds_on_every_path(receiver_expr, |ty| {
            crate::field_lookup::is_checked_attribute_collection(self.db, &obj_resolver, ty)
                && self.lacks_field(ty, field)
        })
    }

    /// True when `receiver_expr` holds, on every path reaching it, a platform object whose
    /// member surface the curated overlays attest as complete, and none of those objects has
    /// `field`.
    ///
    /// The attested surface answers for the type the walk saw, and the walk saw one path only:
    /// a local written with a structure before an `Если` and with a range inside it reads as
    /// the range after `КонецЕсли`, although the structure path may well own the member.
    pub(super) fn platform_field_miss_holds_on_every_path(
        &self,
        receiver_expr: ExprId,
        field: &hir_def::Name,
    ) -> bool {
        self.miss_holds_on_every_path(receiver_expr, |ty| {
            self.is_closed_platform_object(ty, MemberSurface::Fields) && self.lacks_field(ty, field)
        })
    }

    /// Whether `expr` names this managed form's own items collection (`Элементы`,
    /// `ЭтаФорма.Элементы`, `ЭтотОбъект.Элементы` — unshadowed), rather than another
    /// form's `Элементы` or a local that merely shares the `ВсеЭлементыФормы` type.
    fn is_current_form_items_expr(&self, expr: ExprId) -> bool {
        match self.body.expr(expr) {
            Expr::Path(name) => {
                crate::form_items::is_managed_items_name(name)
                    && matches!(
                        self.bare_name_resolutions.get(&expr),
                        Some((BareNameOrigin::FormMember, ty))
                            if crate::form_items::is_form_items_collection_ty(self.db, *ty)
                    )
            }
            Expr::Field { base, field } => {
                let base_id = ExprId::from_idx(*base);
                crate::form_items::is_managed_items_name(field)
                    && !self.in_method_without_form_context()
                    && matches!(
                        self.bare_name_resolutions.get(&base_id),
                        Some((BareNameOrigin::SelfName, _))
                    )
                    && self.expr_types.get(&expr).is_some_and(|ty| {
                        crate::form_items::is_form_items_collection_ty(self.db, *ty)
                    })
            }
            _ => false,
        }
    }

    /// Whether the receiver is a form control declared in this managed form's `Form.xml`
    /// whose item set the form itself fixes, which is the proof
    /// [`Self::types_on_every_path`] uses for such a field.
    ///
    /// The every-path gate guards against a receiver that is a local holding another type on
    /// another path. `Элементы.<Имя>` (or `ЭтаФорма.Элементы.<Имя>` /
    /// `ЭтотОбъект.Элементы.<Имя>`) is no such thing: the items collection of this managed
    /// form cannot be rebound, and an element already resolved to `TypeKind::FormControl`
    /// comes from the form description itself (platform-generated items absent from
    /// `Form.xml` remain `Unknown` and never reach here). We still require that the module
    /// never mutates the item set and that an extension's `Form.xml` does not list the same
    /// item name.
    fn form_control_fixed_by_the_form(&self, receiver_expr: ExprId) -> bool {
        let Expr::Field { base, field: item } = self.body.expr(receiver_expr) else {
            return false;
        };
        if !self
            .expr_types
            .get(&receiver_expr)
            .is_some_and(|ty| matches!(self.db.lookup_type(*ty), TypeKind::FormControl { .. }))
        {
            return false;
        }
        let items_expr = ExprId::from_idx(*base);
        if !self.is_current_form_items_expr(items_expr) {
            return false;
        }
        let resolver = self.get_resolver();
        crate::form_items::managed_form_items_closed(self.db, &resolver)
            && !self.extension_form_lists_item(item)
    }

    /// The method counterpart of [`Self::platform_field_miss_holds_on_every_path`]: a
    /// parameter written with a range on one path still holds the caller's value on the
    /// other, and that value may well have the method.
    pub(super) fn platform_method_miss_holds_on_every_path(
        &self,
        receiver_expr: ExprId,
        method: &hir_def::Name,
    ) -> bool {
        self.miss_holds_on_every_path(receiver_expr, |ty| {
            self.is_closed_platform_object(ty, MemberSurface::Methods)
                && (self.is_platform_member_removed(ty, method, false)
                    || crate::method_lookup::lookup_method(self.db, ty, method).is_none())
        })
    }

    /// The name a method miss on a union of register record sets is reported against, when
    /// no arm owns the method: neither a platform member of the set nor a method of the
    /// register's record set module. An arm that might own it — a module body nobody read
    /// included — keeps the call silent.
    pub(super) fn record_sets_miss_receiver_name(
        &self,
        receiver_ty: TypeId,
        method_name: &hir_def::Name,
    ) -> Option<hir_def::Name> {
        let TypeKind::Union(arms) = self.db.lookup_type(receiver_ty) else {
            return None;
        };
        let resolver = self.get_resolver();
        let mut names = Vec::with_capacity(arms.len());
        for arm in arms.iter().copied() {
            let TypeKind::MetadataRef(facet) = self.db.lookup_type(arm) else {
                return None;
            };
            if !is_record_set_kind(facet.kind) {
                return None;
            }
            if !matches!(
                crate::method_resolution::resolve_user_call(self.db, arm, method_name, &resolver),
                crate::method_resolution::UserCallTarget::NotUserMethod
            ) || crate::method_lookup::lookup_method(self.db, arm, method_name).is_some()
            {
                return None;
            }
            names.push(receiver_display_name(self.db, arm)?.as_str().to_string());
        }
        (!names.is_empty()).then(|| hir_def::Name::new(&names.join(", ")))
    }

    /// A platform object whose extracted `surface` (its methods or its properties, as the
    /// caller's verdict needs) is attested as complete for the served corpus. A homonym is
    /// refused here as well as by the verification itself, so the verdict does not rest on an
    /// unseen detail of the other module's contract.
    pub(super) fn is_closed_platform_object(&self, ty: TypeId, surface: MemberSurface) -> bool {
        let Some(name) = self.closed_platform_type_candidate(ty) else {
            return false;
        };
        let platform = bsl_platform::PlatformData::instance();
        platform_object_surface_is_closed(platform, &name, surface)
    }

    /// A system enumeration (`РежимДиалогаВопрос`, `Символы`) whose value list is attested as
    /// complete. The bare name denotes it on every path, since the platform names it globally
    /// and a local of that name is a different receiver, and a value it lacks fails at run
    /// time instead of reading as an unknown shape. An unread global body may export that
    /// name and shadow the enumeration, so then the bare name denotes nothing certain.
    fn is_attested_system_enum(&self, ty: TypeId) -> bool {
        if self.global_surface_partly_unknown {
            return false;
        }
        let TypeKind::PlatformObject(facet) = self.db.lookup_type(ty) else {
            return false;
        };
        let target = self.db.target_platform_version();
        bsl_platform::PlatformGlobalCatalog::instance()
            .lookup_for_target(target.as_deref(), &facet.name)
            .is_some_and(|symbol| symbol.kind == bsl_platform::PlatformGlobalKind::SystemEnum)
            // The values of a system enumeration are listed among its properties.
            && self.is_closed_platform_object(ty, MemberSurface::Fields)
    }

    /// The platform type name a receiver answers to when its member surface may be judged
    /// against the attestations: a platform object by its own name, a form control whose
    /// platform type chain has a single entry (such as `КнопкаФормы`, with no form-item
    /// extension type attached), and a value table, which the walk keeps as a kind of its own
    /// to carry its columns, by the platform type it is. The columns live on the rows, so the
    /// table's own members are the platform's whatever the columns.
    pub(super) fn closed_platform_type_candidate(&self, ty: TypeId) -> Option<String> {
        match self.db.lookup_type(ty) {
            TypeKind::PlatformObject(facet) => Some(facet.name.clone()),
            TypeKind::FormControl { kind, .. } => {
                let chain = hir_def::ty::form_control_platform_type_chain(*kind);
                (chain.len() == 1).then(|| chain[0].to_string())
            }
            TypeKind::ValueTable(_) => Some("ТаблицаЗначений".to_string()),
            // These kinds each denote exactly one platform type. The name is what the
            // attestation list is keyed by; a kind with no attestation simply stays open.
            TypeKind::Array(_) => Some("Массив".to_string()),
            TypeKind::Map(_) => Some("Соответствие".to_string()),
            TypeKind::Structure(_) => Some("Структура".to_string()),
            TypeKind::ValueList(_) => Some("СписокЗначений".to_string()),
            TypeKind::Query { .. } => Some("Запрос".to_string()),
            TypeKind::QueryResultSelection(_) => Some("ВыборкаИзРезультатаЗапроса".to_string()),
            _ => None,
        }
    }

    /// True when every type `receiver_expr` can hold on the paths reaching it is a closed
    /// receiver lacking the member; false when that set cannot be vouched for.
    fn miss_holds_on_every_path(
        &self,
        receiver_expr: ExprId,
        closed_without_member: impl Fn(TypeId) -> bool,
    ) -> bool {
        let Some(types) = self.types_on_every_path(receiver_expr, &mut PathWalk::default()) else {
            return false;
        };
        !types.is_empty() && types.iter().all(|ty| closed_without_member(*ty))
    }

    /// Whether neither the fields nor the manager members of `ty` answer to `field`.
    pub(super) fn lacks_field(&self, ty: TypeId, field: &hir_def::Name) -> bool {
        let obj_resolver =
            crate::object_resolver::DbObjectResolver::new(self.db, self.context_file_id);
        crate::field_lookup::lookup_field(self.db, &obj_resolver, ty, field)
            .filter(|info| {
                !matches!(info.origin, crate::field_enum::FieldOrigin::PlatformProperty { .. })
                    || !self.is_platform_member_removed(ty, field, true)
            })
            .is_none()
            && crate::manager_lookup::lookup_manager_field(self.db, &obj_resolver, ty, field)
                .is_none()
    }

    /// Every type `expr` can hold on the paths reaching it, or `None` when that set cannot be
    /// vouched for.
    ///
    /// A member read or an index takes its type from its receiver alone, so it is vouched for
    /// when the receiver's every type is the one the walk saw; a field `Элементы.<Имя>` of this
    /// managed form's own closed item set is vouched for by the form description through
    /// [`Self::form_control_fixed_by_the_form`], alongside a configuration metadata root and
    /// an attested system enum. A local is vouched for through
    /// the right-hand sides of the writes reaching it and the collection of the loop that
    /// binds it. A constructor that writes its type name is that type on every path. A local
    /// being resolved that is reached again — a write that reads its own
    /// target (`Описание = Описание.Родитель` in a loop) — vouches for nothing. With
    /// [`PathWalk::inferred_leaves`] a method call is vouched for like a member read, and any
    /// other call, a literal, a constructor and a global by their own inferred type, and a
    /// local by the writes reaching it, without the entry value of a path that never assigns
    /// it. A call or `Выполнить` that may have rebound the local unseen vouches for nothing
    /// when [`PathWalk::weigh_possible_writes`] is set, and is passed over otherwise.
    pub(super) fn types_on_every_path(
        &self,
        expr: ExprId,
        walk: &mut PathWalk,
    ) -> Option<Vec<TypeId>> {
        const MAX_DEPTH: usize = 16;
        if walk.reject_open_calls && self.is_open_call_expr(expr) {
            return None;
        }
        if walk.reject_user_calls && self.is_user_call_expr(expr) {
            return None;
        }
        if walk.reject_undocumented_user_calls && self.is_undocumented_user_call_expr(expr) {
            return None;
        }
        // A branch that checked the type fixed it on every path reaching the use inside it,
        // unless a by-reference parameter or shared variable may be overwritten through an alias.
        let skip_checked = matches!(
            self.body.expr(expr),
            Expr::Path(name)
                if (walk.reject_by_ref_params && is_non_val_param(&self.body, name.as_str()))
                    || (walk.reject_shared_vars && self.is_shared_var_at(name, expr))
        );
        if !skip_checked {
            if let Some(checked) = self.checked_receivers.get(&expr) {
                return Some(vec![*checked]);
            }
        }
        let has_fixed_schema = |ty: TypeId| {
            matches!(
                self.db.lookup_type(ty),
                TypeKind::MetadataRef(_)
                    | TypeKind::ThisObject { .. }
                    | TypeKind::ObjectManager(_)
                    | TypeKind::ThisManager { .. }
                    | TypeKind::CommonModule(_)
            )
        };
        let through_receiver =
            |receiver: &hir_def::hir::ExprIdx, walk: &mut PathWalk, allow_fixed_schema: bool| {
                let receiver = ExprId::from_idx(*receiver);
                let walked = self.expr_types.get(&receiver).copied()?;
                let prev_follow = walk.follow_in_place_writes;
                if !(allow_fixed_schema && has_fixed_schema(walked)) {
                    walk.follow_in_place_writes = false;
                }
                let receiver_types = self.types_on_every_path(receiver, walk);
                walk.follow_in_place_writes = prev_follow;
                let receiver_types = receiver_types?;
                if receiver_types.is_empty() || receiver_types.iter().any(|ty| *ty != walked) {
                    return None;
                }
                Some(vec![self.expr_types.get(&expr).copied()?])
            };
        match self.body.expr(expr) {
            Expr::Field { .. } if self.form_control_fixed_by_the_form(expr) => {
                Some(vec![self.expr_types.get(&expr).copied()?])
            }
            Expr::Field { base, field } if walk.resolve_register_records_members => {
                let base_id = ExprId::from_idx(*base);
                let walked = self.expr_types.get(&base_id).copied()?;
                let receiver_types = self.types_on_every_path(base_id, walk)?;
                if receiver_types.is_empty() || receiver_types.iter().any(|ty| *ty != walked) {
                    return None;
                }
                if let Some(ty) = self.register_records_member_ty(base_id, walked, field) {
                    return Some(vec![ty]);
                }
                Some(vec![self.expr_types.get(&expr).copied()?])
            }
            Expr::Field { base, .. } => through_receiver(base, walk, true),
            Expr::Index { base, .. } => through_receiver(base, walk, false),
            Expr::MethodCall { receiver, .. } if walk.inferred_leaves => {
                through_receiver(receiver, walk, true)
            }
            Expr::Call { callee, args } if walk.inferred_leaves => {
                let callee_id = ExprId::from_idx(*callee);
                if walk.weigh_possible_writes && self.call_result_open(callee_id) {
                    return None;
                }
                match self.body.expr_idx(*callee) {
                    Expr::Field { base, .. } => through_receiver(base, walk, true),
                    Expr::Path(name)
                        if builtin::returns_first_argument_type(name.as_str())
                            && !self.user_call_targets.contains_key(&callee_id) =>
                    {
                        through_receiver(args.first()?, walk, false)
                    }
                    _ => Some(vec![self.expr_types.get(&expr).copied()?]),
                }
            }
            Expr::Ternary { then_expr, else_expr, .. }
                if walk.inferred_leaves
                    && (walk.weigh_possible_writes || walk.own_defs.is_some()) =>
            {
                let mut types = self.types_on_every_path(ExprId::from_idx(*then_expr), walk)?;
                types.extend(self.types_on_every_path(ExprId::from_idx(*else_expr), walk)?);
                let mut seen = FxHashSet::default();
                types.retain(|ty| seen.insert(*ty));
                Some(types)
            }
            Expr::Literal(_) | Expr::New { .. } | Expr::Array(_) if walk.inferred_leaves => {
                Some(vec![self.expr_types.get(&expr).copied()?])
            }
            Expr::BinaryOp { lhs, op: hir_def::hir::BinaryOp::Add, .. } if walk.inferred_leaves => {
                let mut root = ExprId::from_idx(*lhs);
                while let Expr::BinaryOp { lhs: next, op: hir_def::hir::BinaryOp::Add, .. } =
                    self.body.expr(root)
                {
                    root = ExprId::from_idx(*next);
                }
                let types = self.types_on_every_path(root, walk)?;
                (!types.is_empty()
                    && types
                        .iter()
                        .all(|ty| matches!(self.db.lookup_type(*ty), TypeKind::String(_))))
                .then(|| vec![self.db.string(None, false)])
            }
            Expr::Path(name) => {
                let cache_key = (expr, walk.follow_in_place_writes);
                if let Some(known) = walk.resolved.get(&cache_key) {
                    return known.clone();
                }
                if walk.active.contains(&expr) || walk.active.len() >= MAX_DEPTH {
                    return None;
                }
                // A module-level `Перем` or application-module export (not shadowed by a local
                // declaration or parameter) can be mutated by any call without being passed as
                // an argument, so intraprocedural reaching definitions cannot vouch for its type.
                if walk.reject_shared_vars && self.is_shared_var_at(name, expr) {
                    return None;
                }
                if walk.reject_by_ref_params && is_non_val_param(&self.body, name.as_str()) {
                    return None;
                }
                if !self.body_writes_name(name) {
                    if let Some(shared) = self.module_variable_types(name, expr) {
                        // The variable holds no value before its first assignment.
                        let proven = !walk.require_known_on_every_path && !shared.writes_lost;
                        return proven.then(|| shared.types.clone());
                    }
                    // Not a local: only the configuration root and an attested system
                    // enumeration, which the platform names globally, are the same on every
                    // path, unless the walk trusts the value's own inferred type.
                    let ty = self.expr_types.get(&expr).copied()?;
                    return (walk.inferred_leaves
                        || crate::field_lookup::is_configuration_metadata_root(self.db, ty)
                        || self.is_attested_system_enum(ty))
                    .then(|| vec![ty]);
                }
                let use_stmt = self.enclosing_stmt_of(expr)?;
                let reaching = match walk.own_defs.clone() {
                    Some(defs) => {
                        let found_opt = if walk.weigh_possible_writes {
                            crate::possible_writes::defs_reaching_read_with_index(
                                &self.body,
                                &defs,
                                name.as_str(),
                                expr,
                                use_stmt,
                                walk.stmt_reads.as_deref(),
                            )
                        } else {
                            use hir_def::body::events::EvalPoint;
                            let point =
                                defs.events().point_of(expr).unwrap_or(EvalPoint::Stmt(use_stmt));
                            match point {
                                EvalPoint::Header(header) => {
                                    defs.defs_for_var_at_header(name.as_str(), header)
                                }
                                EvalPoint::Stmt(_) => {
                                    defs.defs_for_var_at_stmt(name.as_str(), use_stmt)
                                }
                            }
                        };
                        let Some(mut found) = found_opt else {
                            if walk.active.is_empty() {
                                walk.no_flow_state = true;
                            }
                            return None;
                        };
                        // A path that never assigns the local gives no value of its own: what
                        // the walk vouches for is the values the body gives it.
                        if !walk.require_known_on_every_path {
                            found.retain(|def| {
                                !matches!(def.def_site, dataflow::reaching_defs::DefSite::Unknown)
                            });
                        }
                        if walk.weigh_possible_writes {
                            // A possible write can lead back to this read through the callee's
                            // receiver. A cycle supplies no proof that the write is harmless.
                            walk.active.push(expr);
                            found.retain(|def| {
                                match crate::possible_writes::rebinding(
                                    self.db,
                                    &self.body,
                                    &self.call_arg_bindings,
                                    &defs,
                                    def,
                                ) {
                                    Some(crate::possible_writes::Rebinding::Cannot) => {
                                        !self.rebinding_cannot_is_proved(def, &defs, walk)
                                    }
                                    Some(crate::possible_writes::Rebinding::Unattested)
                                        if walk.require_known_on_every_path =>
                                    {
                                        !self.method_preserves_argument(def, &defs, walk)
                                    }
                                    _ => true,
                                }
                            });
                            walk.active.pop();
                        } else {
                            found.retain(|def| {
                                !matches!(
                                    def.def_site,
                                    dataflow::reaching_defs::DefSite::MayWrite(_)
                                )
                            });
                        }
                        let reaching = self.reaching_defs_of(found);
                        if walk.follow_in_place_writes && !walk.weigh_possible_writes {
                            self.expand_in_place_index_writes(&defs, name.as_str(), reaching, walk)?
                        } else {
                            reaching
                        }
                    }
                    None => {
                        let point = self.read_point(use_stmt)?;
                        let mut defs = self.reaching_definitions_at(point, name.as_str())?;
                        let interrupted =
                            self.writes_reaching_through_a_handler(point, name.as_str(), &defs)?;
                        defs.extend(interrupted);
                        self.reaching_defs_of(defs)
                    }
                };
                // A write the analysis cannot read leaves a value no definition accounts for:
                // the executable reaching definitions carry it as a possible write at the place
                // that may perform it, so it reaches a read ordered after it and no other.
                if !walk.inferred_leaves
                    && self.rebinding_write_may_reach(expr, name.as_str(), use_stmt)
                {
                    return None;
                }
                let use_stmt = use_stmt.to_idx();
                // Executable reaching definitions already track `ForLoop` / `ForEachLoop`
                // bindings along executable edges and kill them on reassignment or `Continue`/
                // `Break`, so translate them directly rather than synthesizing a loop header def.
                let sources = if walk.own_defs.is_some() {
                    reaching.iter().map(|def| self.definition_source(def)).collect()
                } else {
                    self.loop_aware_definitions(name.as_str(), use_stmt, reaching)?
                };
                walk.active.push(expr);
                let types = self.types_of_definitions(&sources, walk);
                walk.active.pop();
                walk.resolved.insert(cache_key, types.clone());
                types
            }
            Expr::New { type_name: Some(_), .. } => {
                Some(vec![self.expr_types.get(&expr).copied()?])
            }
            _ => None,
        }
    }

    /// Whether `name` read at `expr` refers to a module variable or application-module export
    /// rather than a definitely-declared local binding.
    fn is_shared_var_at(&self, name: &hir_def::Name, expr: ExprId) -> bool {
        let read_scope =
            self.enclosing_stmt_of(expr).and_then(|stmt| self.body_stmt_scopes.get(&stmt).copied());
        let shadowed_by_local = !matches!(self.owner, DefWithBodyId::ModuleCode)
            && self.body_definitely_declares_binding_at(name, read_scope);
        !shadowed_by_local
            && (self.get_resolver().resolve_module_variable(self.db, name).is_some()
                || self
                    .global_read_exports
                    .as_ref()
                    .is_some_and(|e| e.contains_key(&NormName::intern(name.as_str()))))
    }

    /// Whether the body declares `name` or writes it, i.e. whether it names a local rather
    /// than a global.
    pub(super) fn body_writes_name(&self, name: &hir_def::Name) -> bool {
        let written = self.body_written_names.get_or_init(|| {
            let mut names = FxHashSet::default();
            for (_, binding) in self.body.bindings_iter() {
                names.insert(NormName::intern(binding.name.as_str()));
            }
            for (_, stmt) in self.body.stmts_iter() {
                if let Stmt::Assign { target, .. } = stmt {
                    if let Expr::Path(written) = self.body.expr_idx(*target) {
                        names.insert(NormName::intern(written.as_str()));
                    }
                }
            }
            names
        });
        written.contains(&NormName::intern(name.as_str()))
    }

    /// The statement at which reaching definitions are taken for a read in `stmt`.
    ///
    /// A loop header is not a statement of any block, so for a read in it (the collection of
    /// `Для Каждого`, the bounds of `Для`) the definitions are taken at the first statement
    /// of the loop body: those made before the loop together with those coming round the
    /// back-edge, which is no narrower than what the header reads.
    pub(super) fn read_point(&self, stmt: StmtId) -> Option<StmtId> {
        match self.body.stmt(stmt) {
            Stmt::For { body, .. } | Stmt::ForEach { body, .. } => {
                body.first().map(|first| StmtId::from_idx(*first))
            }
            _ => Some(stmt),
        }
    }

    pub(super) fn definition_source(&self, def: &ReachingDef) -> DefinitionSource {
        if def.possible_write {
            return DefinitionSource::Opaque;
        }
        if let Some(binding) = def.binding {
            if let Some(loop_stmt) = self.loop_stmt_of_binding(binding) {
                if let Stmt::ForEach { collection, .. } = self.body.stmt(loop_stmt) {
                    return DefinitionSource::LoopElement(ExprId::from_idx(*collection));
                }
            }
            return match def.ty {
                Some(ty) if !self.is_unknown(ty) => DefinitionSource::Binding(ty),
                _ => DefinitionSource::Opaque,
            };
        }
        match def.stmt.map(|stmt| self.body.stmt(stmt)) {
            Some(Stmt::Assign { target, value })
                if matches!(self.body.expr_idx(*target), Expr::Path(_)) =>
            {
                DefinitionSource::Value(ExprId::from_idx(*value))
            }
            _ => DefinitionSource::Opaque,
        }
    }

    /// The definitions of `var_key` reaching `use_expr`. `None` overall when
    /// reaching definitions are unavailable for the owner.
    pub(super) fn reaching_assignment_types(
        &self,
        use_expr: ExprId,
        var_key: &str,
    ) -> Option<Vec<ReachingDef>> {
        self.reaching_assignment_types_at(self.enclosing_stmt_of(use_expr)?, var_key)
    }

    /// The definitions of `var_key` reaching the start of `stmt_id`.
    fn reaching_assignment_types_at(
        &self,
        stmt_id: StmtId,
        var_key: &str,
    ) -> Option<Vec<ReachingDef>> {
        Some(self.reaching_defs_of(self.reaching_definitions_at(stmt_id, var_key)?))
    }

    /// The assignments of `var_key` that reach the start of `stmt_id` only through the handler
    /// of a `Попытка`, absent from `seen`. Reaching definitions over every edge hand the handler
    /// the state before the protected statements, so an assignment an exception interrupts part
    /// way through them is missing there; the executable solution follows the exceptional exit
    /// of each protected point and carries it. Only assignments are taken: the executable
    /// solution also sees a loop header rebind its variable, which the caller puts back itself.
    /// A statement no execution reaches has no state there and no write reaches it this way.
    /// `None` when the executable solution is unavailable: the set of writes is then unproven.
    fn writes_reaching_through_a_handler(
        &self,
        stmt_id: StmtId,
        var_key: &str,
        seen: &[dataflow::reaching_defs::Definition],
    ) -> Option<Vec<dataflow::reaching_defs::Definition>> {
        use dataflow::reaching_defs::DefSite;

        let executable = self.executable_reaching_defs()?;
        let defs = executable.defs_for_var_at_stmt(var_key, stmt_id).unwrap_or_default();
        Some(
            defs.into_iter()
                .filter(|def| matches!(def.def_site, DefSite::Assignment(_)))
                .filter(|def| !seen.contains(def))
                .collect(),
        )
    }

    /// The definitions of `var_key` reaching the start of `stmt_id`, over every edge.
    fn reaching_definitions_at(
        &self,
        stmt_id: StmtId,
        var_key: &str,
    ) -> Option<Vec<dataflow::reaching_defs::Definition>> {
        let body_defs = self.reaching_defs()?;
        body_defs.defs_for_var_at_stmt(var_key, stmt_id)
    }

    /// Whether a call or `Выполнить` may have rebound `key` before `read` in `stmt`. A body
    /// whose lowering may have lost a write proves no absence of one.
    pub(super) fn rebinding_write_may_reach(&self, read: ExprId, key: &str, stmt: StmtId) -> bool {
        if hir_def::body::events::hir_suppressed(&self.body) {
            return true;
        }
        let Some(defs) = self.executable_reaching_defs() else {
            return true;
        };
        crate::possible_writes::rebinding_write_reaches(
            self.db,
            &self.body,
            &self.call_arg_bindings,
            &defs,
            key,
            read,
            stmt,
        )
    }

    /// The values the definitions give, for typing a read. A possible write
    /// gives no known value: whether the callee or `Выполнить` wrote anything
    /// is not known here, so it stays among the definitions as a source of
    /// unknown type, and no value is proved on a path it reaches.
    pub(super) fn reaching_defs_of(
        &self,
        defs: Vec<dataflow::reaching_defs::Definition>,
    ) -> Vec<ReachingDef> {
        defs.into_iter()
            .map(|def| match def.def_site {
                dataflow::reaching_defs::DefSite::Assignment(stmt_raw) => {
                    let stmt = StmtId::from_raw(stmt_raw);
                    let ty = match self.body.stmt(stmt) {
                        Stmt::Assign { value, .. } => {
                            self.expr_types.get(&ExprId::from_idx(*value)).copied()
                        }
                        _ => None,
                    };
                    ReachingDef { stmt: Some(stmt), binding: None, ty, possible_write: false }
                }
                // A binding is not a statement, but inference does record a
                // type for it when it could work one out — a `Для` counter
                // has one, a BSL parameter usually does not.
                dataflow::reaching_defs::DefSite::Parameter(binding)
                | dataflow::reaching_defs::DefSite::VarDecl(binding)
                | dataflow::reaching_defs::DefSite::ForLoop(binding)
                | dataflow::reaching_defs::DefSite::ForEachLoop(binding) => ReachingDef {
                    stmt: None,
                    binding: Some(binding),
                    ty: self.binding_types.get(&binding).copied(),
                    possible_write: false,
                },
                dataflow::reaching_defs::DefSite::Unknown => {
                    ReachingDef { stmt: None, binding: None, ty: None, possible_write: false }
                }
                dataflow::reaching_defs::DefSite::MayWrite(_) => {
                    ReachingDef { stmt: None, binding: None, ty: None, possible_write: true }
                }
            })
            .collect()
    }
}
