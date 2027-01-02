use super::*;

impl<'db> InferenceContext<'db> {
    pub(super) fn check_platform_property_assignment(
        &mut self,
        value: ExprId,
        expected: TypeId,
        actual: TypeId,
    ) {
        if self.in_uncompiled_branch || self.in_dead_branch {
            return;
        }
        if !crate::subtype::is_assignable(self.db, actual, expected)
            && !crate::subtype::is_form_item_choice(self.db, actual, expected)
        {
            self.push_inference_diagnostic(InferenceDiagnostic::PropertyAssignmentTypeMismatch {
                expr: value,
                expected,
                actual,
            });
        }
    }

    pub(super) fn infer_stmts(&mut self, stmts: &[StmtIdx]) {
        for &stmt_idx in stmts {
            self.infer_stmt(stmt_idx);
        }
    }

    pub(super) fn infer_stmt(&mut self, stmt_idx: StmtIdx) {
        if self.in_uncompiled_branch {
            self.uncompiled_stmts.push(StmtId::from_idx(stmt_idx));
        }
        if self.in_dead_branch {
            self.dead_stmts.push(StmtId::from_idx(stmt_idx));
        }
        let stmt = self.body.stmt_idx(stmt_idx).clone();
        match &stmt {
            Stmt::Assign { target, value } => {
                let value_ty = self.infer_expr(ExprId::from_idx(*value));
                let target_id = ExprId::from_idx(*target);
                let mut infer_target = true;
                let mut reset_after_target = None;

                let target_expr = self.body.expr_idx(*target).clone();
                match &target_expr {
                    Expr::Path(name) => {
                        let resolver = self.get_resolver();
                        let resolved_name = resolver.resolve_name(self.db, name);
                        let existing_module_variable = matches!(
                            resolved_name,
                            Some(hir_def::resolver::Resolution::Variable(_))
                        );
                        let user_shadows = matches!(
                            resolved_name,
                            Some(hir_def::resolver::Resolution::Method(_))
                                | Some(hir_def::resolver::Resolution::Variable(_))
                        ) || self.body_declares_binding(name);
                        let form_self_resolution = if user_shadows
                            || self.in_method_without_form_context()
                        {
                            None
                        } else {
                            crate::form_self::resolve_form_self_property(self.db, &resolver, name)
                        };
                        let unwritable =
                            crate::platform_global_lookup::unassignable_global_property(
                                name,
                                self.body_env,
                            )
                            .filter(|_| !self.manager_collection_shadowed(name));
                        let unheld_collection = bsl_metadata::MdoType::from_plural(name.as_str())
                            .filter(|mdo| mdo.manager_type_prefix().is_some())
                            .filter(|_| unwritable.is_some());
                        match form_self_resolution {
                            Some(prop) => {
                                if prop.is_readonly {
                                    self.rejected_assignment_targets.insert(target_id);
                                    let form_ty = self.db.platform_object(
                                        crate::form_self::FORM_TYPE_NAME.to_string(),
                                    );
                                    self.push_inference_diagnostic(
                                        InferenceDiagnostic::ReadOnlyPropertyAssignment {
                                            lhs: ExprId::from_idx(*target),
                                            receiver_ty: form_ty,
                                            field_name: name.clone(),
                                        },
                                    );
                                } else {
                                    self.check_platform_property_assignment(
                                        ExprId::from_idx(*value),
                                        prop.return_ty,
                                        value_ty,
                                    );
                                }
                            }
                            None if existing_module_variable => {}
                            // The platform refuses a write to a Global-context property it
                            // defines in every environment of this body and declares no local;
                            // where the name is missing from an environment it IS a plain
                            // local, so that case falls through to the implicit-local arm.
                            None if unwritable.is_some() => {
                                self.rejected_assignment_targets.insert(target_id);
                                self.push_inference_diagnostic(
                                    InferenceDiagnostic::GlobalPropertyNotWritable {
                                        lhs: target_id,
                                        name: name.clone(),
                                    },
                                );
                                if let Some(mdo) = unheld_collection {
                                    let collection = self.db.manager_collection(mdo);
                                    self.expr_types.insert(target_id, collection);
                                } else if let Some(value_type) =
                                    unwritable.and_then(|symbol| symbol.value_type.as_deref())
                                {
                                    let ty = self.db.platform_object(value_type.to_string());
                                    self.expr_types.insert(target_id, ty);
                                }
                                infer_target = false;
                            }
                            None => {
                                let key = name.as_str().fold_lower();
                                let norm_key = NormName::intern(name.as_str());
                                self.assigned_var_names.insert(norm_key);
                                let unknown = self.db.unknown();
                                self.implicit_locals
                                    .entry(key.clone())
                                    .and_modify(|info| {
                                        info.assignments.push(ImplicitLocalAssignment {
                                            target: target_id,
                                            ty: value_ty,
                                        });
                                        if info.ty == unknown && value_ty != unknown {
                                            info.ty = value_ty;
                                        }
                                    })
                                    .or_insert_with(|| ImplicitLocalInfo {
                                        name: name.clone(),
                                        first_assignment: target_id,
                                        ty: value_ty,
                                        assignments: vec![ImplicitLocalAssignment {
                                            target: target_id,
                                            ty: value_ty,
                                        }],
                                    });
                                if self.is_unknown(value_ty) {
                                    reset_after_target = Some(norm_key);
                                } else {
                                    self.record_local_type(norm_key, value_ty);
                                }
                            }
                        }
                    }
                    Expr::Field { base, field } => {
                        let base_ty = self.infer_expr(ExprId::from_idx(*base));
                        let resolver = self.get_resolver();
                        let obj_resolver = crate::object_resolver::DbObjectResolver::new(
                            self.db,
                            self.context_file_id,
                        );
                        let form_attribute =
                            self.form_self_receiver_name(ExprId::from_idx(*base)).and_then(|_| {
                                crate::form_attr::resolve_form_attribute(self.db, &resolver, field)
                            });
                        if let Some(ty) = form_attribute {
                            self.expr_types.insert(target_id, ty);
                            infer_target = false;
                        } else if let Some(info) =
                            self.form_member_field(ExprId::from_idx(*base), base_ty, field)
                        {
                            if let crate::field_enum::FieldOrigin::PlatformProperty { env } =
                                info.origin
                            {
                                self.check_member_env(
                                    target_id,
                                    field,
                                    env,
                                    EnvMemberKind::Property,
                                );
                            }
                            if info.is_readonly {
                                self.push_inference_diagnostic(
                                    InferenceDiagnostic::ReadOnlyPropertyAssignment {
                                        lhs: target_id,
                                        receiver_ty: base_ty,
                                        field_name: field.clone(),
                                    },
                                );
                            }
                            if !info.is_readonly
                                && matches!(
                                    info.origin,
                                    crate::field_enum::FieldOrigin::PlatformProperty { .. }
                                )
                            {
                                self.check_platform_property_assignment(
                                    ExprId::from_idx(*value),
                                    info.ty,
                                    value_ty,
                                );
                            }
                            self.expr_types.insert(target_id, info.ty);
                            infer_target = false;
                        } else if let Some(info) = crate::field_lookup::lookup_field(
                            self.db,
                            &obj_resolver,
                            base_ty,
                            field,
                        )
                        .filter(|info| {
                            !matches!(
                                info.origin,
                                crate::field_enum::FieldOrigin::PlatformProperty { .. }
                            ) || !self.is_platform_member_removed(base_ty, field, true)
                        }) {
                            self.push_deprecated_platform_member_diagnostic(
                                target_id, base_ty, field, true,
                            );
                            if let crate::field_enum::FieldOrigin::PlatformProperty { env } =
                                info.origin
                            {
                                self.check_member_env(
                                    target_id,
                                    field,
                                    env,
                                    EnvMemberKind::Property,
                                );
                                self.check_min_platform_type_member(
                                    target_id, base_ty, field, true,
                                );
                                self.check_compat_mode_type_member(target_id, base_ty, field);
                            }
                            if info.is_readonly
                                && (!self.needs_readonly_path_proof(base_ty)
                                    || self.readonly_field_holds_on_every_write(
                                        ExprId::from_idx(*base),
                                        base_ty,
                                        field,
                                    ))
                            {
                                self.push_inference_diagnostic(
                                    InferenceDiagnostic::ReadOnlyPropertyAssignment {
                                        lhs: target_id,
                                        receiver_ty: base_ty,
                                        field_name: field.clone(),
                                    },
                                );
                            }
                            if !info.is_readonly
                                && matches!(
                                    info.origin,
                                    crate::field_enum::FieldOrigin::PlatformProperty { .. }
                                )
                            {
                                self.check_platform_property_assignment(
                                    ExprId::from_idx(*value),
                                    info.ty,
                                    value_ty,
                                );
                            }
                            self.expr_types.insert(target_id, info.ty);
                            infer_target = false;
                        }
                    }
                    _ => {}
                }

                if infer_target {
                    if matches!(target_expr, Expr::Path(_)) {
                        self.assignment_targets.insert(target_id);
                    }
                    self.infer_expr(target_id);
                }
                // The target itself keeps the type the local had before this write: it is
                // the slot being written, and completion takes the expected type of the
                // right-hand side from it (`Сумма = <incomplete>`). Reads after the write
                // see the reset.
                if let Some(name) = reset_after_target {
                    self.reset_local_type(name);
                }
            }

            Stmt::Expr(expr_idx) => {
                self.infer_expr(ExprId::from_idx(*expr_idx));
            }

            Stmt::If(if_stmt) => {
                self.infer_if_stmt(if_stmt);
            }

            Stmt::PreprocIf(preproc) => {
                // Availability checks inside a branch see only the
                // environments its condition compiles for; nesting works
                // because each frame restores its own parent mask.
                // Unknown conditions may leave an environment in several
                // branches, but each branch still has to admit it.
                let parent = self.body_env;
                let parent_possible = self.possible_env;
                let parent_st = self.possible_server_true;
                let parent_sf = self.possible_server_false;
                let parent_mobile = self.possible_mobile;
                let parent_uncompiled = self.in_uncompiled_branch;
                let parent_dead = self.in_dead_branch;
                let parent_dead_mode = self.in_dead_mode;
                let mut cursor = PreprocBranchCursor::from_state(PreprocBranchState {
                    definite: parent,
                    possible: parent_possible,
                    possible_known: self.possible_env_known,
                    server_true: parent_st,
                    server_false: parent_sf,
                    definite_mobile: parent_mobile,
                    mobile: parent_mobile,
                    in_dead_branch: parent_dead,
                    in_dead_mode: parent_dead_mode,
                });
                let enter = |this: &mut Self, state: PreprocBranchState| {
                    this.body_env = state.definite;
                    this.possible_env = state.possible;
                    this.possible_server_true = state.server_true;
                    this.possible_server_false = state.server_false;
                    this.possible_mobile = state.mobile;
                    this.in_uncompiled_branch = parent_uncompiled || state.definite.is_empty();
                    this.in_dead_branch = state.in_dead_branch;
                    this.in_dead_mode = state.in_dead_mode;
                };
                enter(
                    self,
                    cursor.enter_in_mode(Some(&preproc.condition), self.initial_server_mode),
                );
                self.infer_stmts(&preproc.then_branch);
                for (idx, (_, _, branch)) in preproc.elsif_branches.iter().enumerate() {
                    enter(
                        self,
                        cursor.enter_in_mode(
                            preproc.elsif_conditions.get(idx),
                            self.initial_server_mode,
                        ),
                    );
                    self.infer_stmts(branch);
                }
                if let Some(else_branch) = &preproc.else_branch {
                    enter(self, cursor.enter_else());
                    self.infer_stmts(else_branch);
                }
                self.body_env = parent;
                self.possible_env = parent_possible;
                self.possible_server_true = parent_st;
                self.possible_server_false = parent_sf;
                self.possible_mobile = parent_mobile;
                self.in_uncompiled_branch = parent_uncompiled;
                self.in_dead_branch = parent_dead;
                self.in_dead_mode = parent_dead_mode;
            }

            Stmt::While { condition, body } => {
                self.infer_expr(ExprId::from_idx(*condition));
                self.loop_depth += 1;
                self.infer_stmts(body);
                self.loop_depth -= 1;
            }

            Stmt::For { var, from, to, body } => {
                self.infer_expr(ExprId::from_idx(*from));
                self.infer_expr(ExprId::from_idx(*to));
                let var_name = NormName::intern(self.body.binding_idx(*var).name.as_str());
                let number = self.db.number(None, None);
                self.record_local_type(var_name, number);
                self.binding_types.insert(BindingId::from_idx(*var), number);
                self.loop_depth += 1;
                self.infer_stmts(body);
                self.loop_depth -= 1;
            }

            Stmt::ForEach { var, collection, body } => {
                let collection = ExprId::from_idx(*collection);
                let coll_ty = self.infer_expr(collection);
                let var_name = NormName::intern(self.body.binding_idx(*var).name.as_str());
                match self
                    .register_records_element_ty(collection, coll_ty)
                    .or_else(|| crate::iteration_lookup::resolve_iter_element_ty(self.db, coll_ty))
                    .filter(|elem_ty| !self.is_unknown(*elem_ty))
                {
                    Some(elem_ty) => {
                        self.record_local_type(var_name, elem_ty);
                        self.binding_types.insert(BindingId::from_idx(*var), elem_ty);
                    }
                    // The loop rebinds the name even when the element is unknown, so a type
                    // left by an earlier loop or assignment of the same name is stale here.
                    None => self.reset_local_type(var_name),
                }
                self.loop_depth += 1;
                self.infer_stmts(body);
                self.loop_depth -= 1;
            }

            Stmt::Try { body, except } => {
                self.infer_stmts(body);
                self.infer_stmts(except);
            }

            Stmt::Return { value } => {
                if let Some(expr_idx) = value {
                    let expr_id = ExprId::from_idx(*expr_idx);
                    self.infer_expr(expr_id);
                    self.return_expr_ids.push(expr_id);
                }
            }

            Stmt::Raise { value } => {
                if let Some(expr_idx) = value {
                    self.infer_expr(ExprId::from_idx(*expr_idx));
                }
            }

            Stmt::Execute { expr } => {
                self.infer_expr(ExprId::from_idx(*expr));
            }

            Stmt::AddHandler { event, handler } | Stmt::RemoveHandler { event, handler } => {
                self.infer_expr(ExprId::from_idx(*event));
                self.infer_expr(ExprId::from_idx(*handler));
            }

            Stmt::VarDecl { .. }
            | Stmt::Break
            | Stmt::Continue
            | Stmt::Goto(_)
            | Stmt::Label(_) => {}
        }
    }
}
