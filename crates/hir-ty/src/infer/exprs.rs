use super::*;

impl<'db> InferenceContext<'db> {
    pub(super) fn try_synthesise_query_projections(
        &self,
        args: &[ExprIdx],
    ) -> Arc<[Option<Arc<Projection>>]> {
        let Some(arg_idx) = args.first().copied() else {
            return Arc::from([]);
        };
        let arg_id = ExprId::from_idx(arg_idx);
        if !matches!(self.body.expr(arg_id), Expr::Literal(Literal::String(_))) {
            return Arc::from([]);
        }
        let Some(pkg) =
            hir_def::sdbl_package_for(self.db, self.context_file_id, self.owner, arg_id)
        else {
            return Arc::from([]);
        };
        crate::sdbl_bridge::package_to_projections(self.db, &pkg).into()
    }

    pub(super) fn infer_expr(&mut self, expr_id: ExprId) -> TypeId {
        if let Some(ty) = self.expr_types.get(&expr_id) {
            return *ty;
        }

        let expr = self.body.expr(expr_id).clone();
        trace!("inferring expr {:?}: {:?}", expr_id, expr);

        let ty = match &expr {
            Expr::Missing => self.db.unknown(),

            Expr::Literal(lit) => self.infer_literal(lit),

            Expr::Path(name) => self.infer_path_name(name, expr_id),

            Expr::BinaryOp { lhs, rhs, op } => {
                self.infer_binary_op(ExprId::from_idx(*lhs), ExprId::from_idx(*rhs), *op)
            }

            Expr::UnaryOp { expr, op } => self.infer_unary_op(ExprId::from_idx(*expr), *op),

            Expr::Ternary { condition, then_expr, else_expr } => {
                self.infer_expr(ExprId::from_idx(*condition));
                let then_ty = self.infer_expr(ExprId::from_idx(*then_expr));
                let else_ty = self.infer_expr(ExprId::from_idx(*else_expr));

                if then_ty == else_ty {
                    then_ty
                } else {
                    let joined = self.db.forget_described(then_ty);
                    if joined == self.db.forget_described(else_ty) {
                        joined
                    } else {
                        self.db.unknown()
                    }
                }
            }

            Expr::Call { callee, args } => {
                self.note_query_call_site(expr_id);
                if !self.in_dead_branch && !self.in_dead_mode {
                    let body = Arc::clone(&self.body);
                    if let Some((callee_name, _)) =
                        crate::type_literal::type_ctor_literal(&body, expr_id.to_idx())
                    {
                        if !self.is_guard_call_shadowed(callee_name) {
                            self.platform_type_ctor_calls.insert(expr_id);
                        }
                    }
                }
                let converted_args: Vec<ExprId> =
                    args.iter().map(|&arg| ExprId::from_idx(arg)).collect();
                self.infer_call(expr_id, ExprId::from_idx(*callee), &converted_args)
            }

            Expr::MethodCall { receiver, method, args } => {
                self.note_query_call_site(expr_id);
                let receiver_ty = self.infer_expr(ExprId::from_idx(*receiver));
                for &arg in args.iter() {
                    self.infer_expr(ExprId::from_idx(arg));
                }

                match (!self.is_platform_member_removed(receiver_ty, method, false))
                    .then(|| crate::method_lookup::lookup_method(self.db, receiver_ty, method))
                    .flatten()
                {
                    Some(info) => {
                        self.check_member_env(expr_id, method, info.env, EnvMemberKind::Method);
                        self.check_min_platform_type_member(expr_id, receiver_ty, method, false);
                        info.return_ty
                    }
                    None => self.db.unknown(),
                }
            }

            Expr::Index { base, index } => {
                let base_ty = self.infer_expr(ExprId::from_idx(*base));
                self.infer_expr(ExprId::from_idx(*index));

                let base_kind = self.db.lookup_type(base_ty);
                match base_kind {
                    TypeKind::Array(facet) => facet.element.unwrap_or_else(|| self.db.unknown()),
                    TypeKind::QueryBatchResult { per_query } => {
                        let index_expr = self.body.expr(ExprId::from_idx(*index));
                        let projection = const_eval_literal_index(index_expr)
                            .and_then(|i| per_query.get(i).cloned())
                            .flatten();
                        self.db.query_result(projection, ProjectionSource::Unknown)
                    }
                    _ => self.db.unknown(),
                }
            }

            Expr::Field { base, field } => {
                let base_ty = self.infer_expr(ExprId::from_idx(*base));
                let base_ty = crate::method_resolution::data_object_or_empty(self.db, base_ty)
                    .unwrap_or(base_ty);

                let resolver = self.get_resolver();
                let obj_resolver =
                    crate::object_resolver::DbObjectResolver::new(self.db, self.context_file_id);
                let form_attribute =
                    self.form_self_receiver_name(ExprId::from_idx(*base)).and_then(|_| {
                        crate::form_attr::resolve_form_attribute(self.db, &resolver, field)
                    });
                if let Some(ty) = form_attribute {
                    ty
                } else if let Some(info) =
                    self.form_member_field(ExprId::from_idx(*base), base_ty, field)
                {
                    if let crate::field_enum::FieldOrigin::PlatformProperty { env } = info.origin {
                        self.check_member_env(expr_id, field, env, EnvMemberKind::Property);
                    }
                    info.ty
                } else if let Some(info) =
                    crate::field_lookup::lookup_field(self.db, &obj_resolver, base_ty, field)
                        .filter(|info| {
                            !matches!(
                                info.origin,
                                crate::field_enum::FieldOrigin::PlatformProperty { .. }
                            ) || !self.is_platform_member_removed(base_ty, field, true)
                        })
                {
                    if self.loop_depth > 0 && self.is_object_reference(base_ty) {
                        let predefined = match self.body.expr(ExprId::from_idx(*base)) {
                            Expr::Field { base, .. } => {
                                self.expr_types.get(&ExprId::from_idx(*base)).is_some_and(|ty| {
                                    matches!(self.db.lookup_type(*ty), TypeKind::ObjectManager(_))
                                })
                            }
                            _ => false,
                        };
                        if !predefined {
                            self.push_inference_diagnostic(
                                InferenceDiagnostic::ImplicitDatabaseRead {
                                    expr: expr_id,
                                    kind: ImplicitDatabaseReadKind::RefAttribute {
                                        field: field.clone(),
                                    },
                                },
                            );
                        }
                    }
                    self.push_deprecated_platform_member_diagnostic(expr_id, base_ty, field, true);
                    if let crate::field_enum::FieldOrigin::PlatformProperty { env } = info.origin {
                        self.check_member_env(expr_id, field, env, EnvMemberKind::Property);
                        self.check_min_platform_type_member(expr_id, base_ty, field, true);
                        self.check_compat_mode_type_member(expr_id, base_ty, field);
                    }
                    info.ty
                } else if let Some(info) = crate::manager_lookup::lookup_manager_field(
                    self.db,
                    &obj_resolver,
                    base_ty,
                    field,
                ) {
                    info.ty
                } else if let Some(info) = crate::form_attr::lookup_form_additional_column(
                    self.db, &resolver, base_ty, field,
                ) {
                    info.ty
                } else {
                    let base_kind = self.db.lookup_type(base_ty);
                    // A metadata collection is as closed a receiver as an object: its
                    // members are exactly the configuration's objects of that kind, so a
                    // miss is a real defect and not an unknown shape. Reporting it here is
                    // what keeps `Справочники.НетТакого.Метод()` from going silent now that
                    // the chain is no longer folded into one node.
                    //
                    // A name the author has not finished writing (`Справочники.`) is not a
                    // miss: lowering keeps the incomplete field as the missing placeholder,
                    // and accusing the configuration on every keystroke would be noise.
                    //
                    // An object a common attribute may reach without the reader being able
                    // to say so has an open field set, and a miss on it proves nothing.
                    // A platform type is as closed a receiver as a metadata
                    // collection where the curated overlays attest that the
                    // extract lists its whole member surface: a miss is then a
                    // defect of the checked code, not a gap in the corpus. The
                    // attestation holds for one type at a known platform
                    // release, so anything less — a corpus older than the
                    // attested release, a corpus of unknown version — keeps the
                    // receiver open, and so does a homonym, whose namesake may
                    // well own the name. Like a metadata description, the
                    // receiver must hold such a type on every path reaching the
                    // read, not only on the one the walk saw last.
                    let base_id = ExprId::from_idx(*base);
                    let closed_platform_object = self
                        .is_closed_platform_object(base_ty, MemberSurface::Fields)
                        && self.platform_field_miss_holds_on_every_path(base_id, field);
                    // A metadata object read through a local is typed by the local's textually
                    // latest write; after `Если … ИначеЕсли` another branch may have written an
                    // object of another kind that owns the field, so the miss must hold for
                    // every write reaching the read.
                    let closed_metadata_object = match base_kind {
                        TypeKind::MetadataRef(_) | TypeKind::ThisObject { .. } => {
                            self.metadata_miss_holds_on_every_write(base_id, field)
                        }
                        _ => true,
                    };
                    let metadata_receiver =
                        matches!(base_kind, TypeKind::MetadataRef(_) | TypeKind::ThisObject { .. })
                            || (matches!(base_kind, TypeKind::ManagerCollection(_))
                                && self.db.file_has_visible_config(self.context_file_id));
                    let closed_receiver = (metadata_receiver
                        && !crate::field_enum::metadata_fields_open(
                            self.db,
                            &obj_resolver,
                            base_ty,
                        )
                        && closed_metadata_object)
                        || crate::structure_returns::is_closed_structure_without_field(
                            self.db,
                            base_ty,
                            field.as_str(),
                        )
                        || crate::manager_lookup::manager_members_closed(
                            self.db,
                            &obj_resolver,
                            base_ty,
                        )
                        || self.closed_form_data_field_receiver(
                            base_id,
                            base_ty,
                            &obj_resolver,
                            field,
                        )
                        || closed_platform_object;
                    let returned_structure =
                        self.returned_structure_without_field(base_id, base_ty, field);
                    // `Метаданные.Справочники` is closed on the same grounds as the manager
                    // collection, but only where the configuration is visible: an external
                    // processor or a loose module names objects of a configuration this
                    // file cannot see, and there a miss proves nothing.
                    let closed_metadata_collection =
                        matches!(base_kind, TypeKind::MetadataObjectCollection(_))
                            && self.db.file_has_visible_config(self.context_file_id);
                    // A metadata-description object (`Метаданные.Справочники.X`) is closed by the
                    // platform, not by the configuration — its members are the same for every catalog.
                    // The receiver is closed only when it holds such a description lacking the member
                    // on every path reaching this read: the walk types a local by its textually latest
                    // write, so after `Если … Иначе` or around a loop back-edge it can name one path's
                    // kind while another path holds `Метаданные[Вид][Имя]`, and a chain or a loop
                    // element read through that local inherits the one path.
                    let closed_description =
                        crate::field_lookup::is_closed_metadata_description(self.db, base_ty)
                            && self.description_miss_holds_on_every_path(base_id, field);
                    // The attribute collection of a described object lists exactly the
                    // attributes the configuration declares for it. As with the
                    // description itself, the receiver must be such a collection on every
                    // path reaching the read.
                    let closed_attribute_collection =
                        crate::field_lookup::is_checked_attribute_collection(
                            self.db,
                            &obj_resolver,
                            base_ty,
                        ) && self.attribute_miss_holds_on_every_path(base_id, field);
                    // An ordinary form's controls are exactly the ones its dialog lists,
                    // unless the module adds controls or lets other code at the form.
                    let closed_ordinary_controls =
                        crate::form_items::is_ordinary_controls_collection_ty(self.db, base_ty)
                            && crate::form_items::ordinary_controls_closed(self.db, &resolver);
                    // A managed form's items are the ones its `Form.xml` describes, unless
                    // the module changes the set itself or the platform generates the item:
                    // a command placed into a command bar or a context menu becomes an item
                    // the dump never lists.
                    let closed_managed_items = crate::form_items::is_form_items_collection_ty(self.db, base_ty)
                            && crate::form_items::managed_form_items_closed(self.db, &resolver)
                            && !crate::form_items::may_be_generated_item_name(
                                self.db, &resolver, field,
                            )
                            // The splice is inferred against the base form, which does not
                            // list items the extension's own Form.xml adds.
                            && !self.extension_form_lists_item(field);
                    if !field.is_missing()
                        && (closed_receiver
                            || returned_structure.is_some()
                            || closed_metadata_collection
                            || closed_description
                            || closed_attribute_collection
                            || closed_ordinary_controls
                            || closed_managed_items)
                        && !self.receiver_may_hold_open_result(base_id)
                    {
                        self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedField {
                            expr: expr_id,
                            receiver_ty: returned_structure.unwrap_or_else(|| {
                                crate::structure_returns::closed_structure_display_ty(
                                    self.db, base_ty,
                                )
                            }),
                            field_name: field.clone(),
                        });
                    }
                    self.db.unknown()
                }
            }

            Expr::New { type_name, args } => {
                for &arg in args.iter() {
                    self.infer_expr(ExprId::from_idx(arg));
                }

                // `Новый("X")` / `Новый(Тип("X"))`: имя типа приходит значением.
                // Список аргументов у этой формы — `(<Тип>, <МассивПараметров>)`,
                // то есть НЕ позиционные аргументы конструктора, поэтому ниже она
                // не участвует ни в привязке к перегрузкам, ни в синтезе проекций
                // запроса — иначе имя типа было бы разобрано как первый параметр.
                let body = Arc::clone(&self.body);
                let dynamic_name = match (type_name, args.first()) {
                    (None, Some(&first)) => self.constructed_type_name(&body, first),
                    _ => None,
                };
                if let Some(name) = type_name {
                    let is_type_description = matches!(
                        name.as_str().fold_lower().as_str(),
                        "описаниетипов" | "typedescription"
                    );
                    if is_type_description {
                        let arg_ids: Vec<ExprId> =
                            args.iter().copied().map(ExprId::from_idx).collect();
                        self.check_type_description_arguments(&arg_ids);
                    }
                    let platform = bsl_platform::PlatformDataInner::instance();
                    let platform_type = platform.get_type(name.as_str());
                    let environment = platform_type.map_or(
                        hir_def::execution_env::EnvFlags::ALL,
                        |platform_type| {
                            hir_def::execution_env::EnvFlags::from_platform_context(
                                platform_type.context.as_ref(),
                            )
                        },
                    );
                    self.record_notify_constructor_environment(expr_id, name.as_str(), environment);
                    if !platform.is_ambiguous_type_name(name.as_str()) && platform_type.is_some() {
                        self.check_member_env(expr_id, name, environment, EnvMemberKind::Type);
                        self.check_min_platform(expr_id, name, || {
                            crate::min_platform::constructed_type(name.as_str())
                        });
                    }
                    self.check_unknown_constructed_type(expr_id, name);
                    let ctors = platform.get_constructors(name.as_str());
                    if !ctors.is_empty() {
                        if let Ok(mut candidates) = builtin::candidates::constructor_candidates(
                            self.db,
                            &ctors,
                            environment,
                        ) {
                            if is_type_description {
                                self.accept_type_list_as_source_description(&mut candidates, args);
                            }
                            let min_platform = self.effective_min_platform();
                            if let Some(minimum) = min_platform {
                                candidates.lower_to_platform(minimum);
                            }
                            let arg_ids: Vec<ExprId> =
                                args.iter().copied().map(ExprId::from_idx).collect();
                            let argument_types = arg_ids
                                .iter()
                                .map(|arg| {
                                    self.expr_types
                                        .get(arg)
                                        .copied()
                                        .unwrap_or_else(|| self.db.unknown())
                                })
                                .collect::<Vec<_>>();
                            let projection = crate::call_binding::resolve_binding(
                                self.db,
                                candidates,
                                &argument_types,
                            );
                            if !self.body.is_recovered(expr_id) {
                                self.call_arg_bindings.push(CallArgBinding {
                                    owner: self.owner,
                                    call_expr: expr_id,
                                    args: arg_ids,
                                    candidate: projection.semantic,
                                    in_dead_branch: self.in_dead_branch,
                                    min_platform,
                                });
                            }
                        }
                    }
                }

                if let Some(raw) = dynamic_name {
                    self.check_constructed_type_env(expr_id, raw);
                }

                // Обе формы обязаны сходиться на одном типе, иначе `Новый Запрос`
                // и `Новый("Запрос")` начали бы конфликтовать между собой.
                let ctor_name = type_name.as_ref().map(Name::as_str).or(dynamic_name);
                let is_query_ctor =
                    ctor_name.is_some_and(crate::metadata_symbol::is_query_constructor_name);
                if is_query_ctor {
                    let projections = match type_name {
                        Some(_) => self.try_synthesise_query_projections(args),
                        None => Arc::from([]),
                    };
                    self.db.query(projections.iter().cloned().collect())
                } else {
                    match (type_name, dynamic_name) {
                        (Some(name), _) => {
                            TyLoweringContext::new().lower_bare_name_id(self.db, name)
                        }
                        (None, Some(raw)) => {
                            crate::lower::type_string::lower_constructed_type_name_typeid(
                                self.db, raw,
                            )
                        }
                        (None, None) => self.db.unknown(),
                    }
                }
            }

            Expr::Array(elements) => {
                for &elem in elements.iter() {
                    self.infer_expr(ExprId::from_idx(elem));
                }

                self.db.array(None)
            }

            Expr::Await { expr } => {
                let inner = self.infer_expr(ExprId::from_idx(*expr));
                crate::platform_type_name::unwrap_awaited_promise(self.db, inner)
            }
        };

        if let Some((receiver, output, key)) =
            crate::structure_keys::property_out_arg(&self.body, expr_id.to_idx())
        {
            let output = output.clone();
            let receiver_ty =
                self.expr_types.get(&receiver).copied().unwrap_or_else(|| self.db.unknown());
            let receiver_kind = self.db.lookup_type(receiver_ty);
            let value = match &receiver_kind {
                // The function may have written another value under the key after constructing it.
                TypeKind::Structure(facet)
                    if facet.closed && !self.holds_returned_structure(receiver) =>
                {
                    key.and_then(|key| {
                        crate::structure_keys::structure_projection_field(facet, key)
                    })
                }
                _ => None,
            };
            if matches!(receiver_kind, TypeKind::Structure(_) | TypeKind::Unknown | TypeKind::Any)
                && (self.body_declares_binding(&output) || !self.owned_outside_body(&output))
            {
                let output = NormName::intern(output.as_str());
                match value.filter(|value| !self.is_unknown(*value)) {
                    Some(value) => self.record_local_type(output, value),
                    None => self.reset_local_type(output),
                }
            }
        }
        let ty = if self.body.is_await_expression(expr_id.to_idx()) {
            crate::platform_type_name::unwrap_awaited_promise(self.db, ty)
        } else {
            ty
        };
        self.expr_types.insert(expr_id, ty);
        ty
    }

    pub(super) fn infer_literal(&self, lit: &Literal) -> TypeId {
        match lit {
            Literal::Number(_) => self.db.number(None, None),
            Literal::String(_) => self.db.string(None, false),
            Literal::Date(_) => self.db.date(DateComponent::DateTime),
            Literal::Bool(_) => self.db.boolean(),
            Literal::Undefined => self.db.undefined(),
            Literal::Null => self.db.null(),
        }
    }

    pub(super) fn infer_binary_op(&mut self, lhs: ExprId, rhs: ExprId, op: BinaryOp) -> TypeId {
        let lhs_ty = self.infer_expr(lhs);
        let rhs_ty = self.infer_expr(rhs);

        if op == BinaryOp::Add && self.loop_depth > 0 {
            let lhs_is_string = matches!(self.db.lookup_type(lhs_ty), TypeKind::String(_));
            let rhs_is_string = matches!(self.db.lookup_type(rhs_ty), TypeKind::String(_));
            for (operand, operand_ty, other_is_string) in
                [(lhs, lhs_ty, rhs_is_string), (rhs, rhs_ty, lhs_is_string)]
            {
                if other_is_string && self.is_object_reference(operand_ty) {
                    self.push_inference_diagnostic(InferenceDiagnostic::ImplicitDatabaseRead {
                        expr: operand,
                        kind: ImplicitDatabaseReadKind::RefPresentation {
                            cause: RefPresentationCause::Concat,
                        },
                    });
                }
            }
        }

        eval_binary_op_type(self.db, op, lhs_ty, rhs_ty).unwrap_or_else(|| self.db.unknown())
    }

    pub(super) fn infer_unary_op(&mut self, expr: ExprId, op: UnaryOp) -> TypeId {
        let expr_ty = self.infer_expr(expr);
        eval_unary_op_type(self.db, op, expr_ty).unwrap_or_else(|| self.db.unknown())
    }

    /// The plural as the SOURCE spells it, for a receiver literally written
    /// `<Collection>.<Object>` — or `None` when the chain is not spelled that way.
    ///
    /// Two conditions, and both are needed. The root name must be a spelling of the
    /// very collection the receiver resolved to: a variable can HOLD a collection
    /// (`Catalogs = Документы`), and then the spelling names one kind while the type is
    /// another — taking the plural from the source and the object from the type would
    /// have the adapter check a signature of a different metadata object entirely.
    /// And the name must not be held by a declared owner, which is the same verdict
    /// every other surface asks (`manager_collection_shadowed`): a local named
    /// `Документы` owns its name, so nothing about it is a global collection.
    ///
    /// The two-step form (`М = Справочники.Товары; М.Метод()`) fails the first
    /// condition and gets no verdict — nothing in that call is spelled redundantly,
    /// and there is no plural in it to name.
    pub(super) fn spelled_out_collection_root(
        &mut self,
        receiver: ExprId,
        resolved_mdo: bsl_metadata::MdoType,
    ) -> Option<Name> {
        let Expr::Field { base: root, .. } = self.body.expr(receiver) else { return None };
        let root_id = ExprId::from_idx(*root);
        let Expr::Path(plural) = self.body.expr(root_id) else { return None };
        let plural = plural.clone();
        if bsl_metadata::MdoType::from_plural(plural.as_str()) != Some(resolved_mdo) {
            return None;
        }
        (!self.manager_collection_shadowed(&plural)).then_some(plural)
    }

    /// A common module named like the manager whose module this is still denotes
    /// the common module (it extends the global context), so a call through it is
    /// not the self-qualified access that verdict names.
    pub(super) fn in_manager_module(&self) -> bool {
        crate::this_object::resolve_this_manager_owner(self.db, &self.get_resolver()).is_some()
    }

    pub(super) fn report_self_qualified_manager_diagnostic(
        &mut self,
        call_expr: ExprId,
        receiver: ExprId,
        receiver_ty: TypeId,
    ) {
        let Expr::Path(receiver_name) = self.body.expr(receiver) else { return };
        let receiver_key = NormName::intern(receiver_name.as_str());
        if self.var_types.contains_key(&receiver_key) || self.body_declares_binding(receiver_name) {
            return;
        }
        let TypeKind::ObjectManager(facet) = self.db.lookup_type(receiver_ty) else { return };
        let resolver = self.get_resolver();
        if resolver.resolve_module_variable(self.db, receiver_name).is_some() {
            return;
        }
        let Some((owner_kind, owner_name)) =
            crate::this_object::resolve_this_manager_owner(self.db, &resolver)
        else {
            return;
        };
        if facet.mdo == owner_kind
            && facet.name.as_str().fold_lower() == owner_name.as_str().fold_lower()
            && receiver_name.as_str().fold_lower() == owner_name.as_str().fold_lower()
        {
            self.push_inference_diagnostic(InferenceDiagnostic::RedundantAccessToObjectTwoLevel {
                expr: call_expr,
                module: receiver_name.clone(),
            });
        }
    }

    /// The two verdicts a spelled-out manager chain carries: the object may be the
    /// enclosing module's own (`Справочники.Товары.Метод()` inside the manager module
    /// of `Товары` is a detour), and the call may omit required parameters.
    ///
    /// Lowering decided both from three strings, and both need the ownership verdict,
    /// which lowering does not have — that is why they live here now. Whether either
    /// APPLIES is still the adapter's call: it reads the module's metadata and the
    /// callee's signature and returns nothing when they do not fit. Emitting before
    /// the method is resolved keeps that division exactly where it was.
    pub(super) fn report_spelled_out_chain_diagnostics(
        &mut self,
        call_expr: ExprId,
        receiver: ExprId,
        resolved_mdo: bsl_metadata::MdoType,
        mdo_name: &Name,
        method_name: &Name,
        args: &[ExprId],
    ) {
        let Some(plural) = self.spelled_out_collection_root(receiver, resolved_mdo) else { return };
        self.push_inference_diagnostic(InferenceDiagnostic::RedundantAccessToObjectThreeLevel {
            expr: call_expr,
            mdo_type: plural.clone(),
            mdo_name: mdo_name.clone(),
        });
        let arg_presence: Vec<bool> =
            args.iter().map(|arg_id| !matches!(self.body.expr(*arg_id), Expr::Missing)).collect();
        self.push_inference_diagnostic(InferenceDiagnostic::MissedRequiredParameterManagerModule {
            expr: call_expr,
            callee: method_name.clone(),
            mdo_type: plural,
            mdo_name: mdo_name.clone(),
            args: arg_presence,
        });
    }

    pub(super) fn note_query_call_site(&mut self, call: ExprId) {
        if !self.in_dead_branch {
            self.query_call_sites.push((call, self.loop_depth > 0));
        }
    }
}
